use super::*;

pub(super) fn evaluate_filter_row<T: Queryable>(plan: &Rule<T>, row: &[Scalar]) -> Option<bool> {
    if let Some(known) = plan.known_filter() {
        return Some(match known {
            crate::ir::KnownExpr::Field(f) => row[f.0 as usize] == Scalar::Bool(true),
            crate::ir::KnownExpr::Signed(f, op, rhs) => match &row[f.0 as usize] {
                Scalar::I64(lhs) => op.test(*lhs, rhs),
                _ => false,
            },
            crate::ir::KnownExpr::Unsigned(f, op, rhs) => match &row[f.0 as usize] {
                Scalar::U64(lhs) => op.test(*lhs, rhs),
                _ => false,
            },
        });
    }
    let a = plan.arena();
    for stage in plan.stages() {
        let LogicalStage::Filter(e) = stage else {
            return None;
        };
        match eval_fields(&a.nodes, &a.params, *e, &|f| {
            crate::ir::FieldValue::borrowed(&row[usize::from(f.0)])
        })
        .ok()?
        {
            Scalar::Bool(true) => {}
            Scalar::Bool(false) | Scalar::Null => return Some(false),
            _ => return None,
        }
    }
    Some(true)
}

/// Whether two columns compared with each other can share sampling points. Columns of one
/// domain always can. Integer columns of different widths can, because their bounds become
/// shared cuts. Any other pair is left undecided.
pub(super) fn domains_link(a: &crate::entity::ColumnDef, b: &crate::entity::ColumnDef) -> bool {
    a.domain == b.domain
        || matches!(
            (a.domain, b.domain),
            (ScalarDomain::Signed { .. }, ScalarDomain::Signed { .. })
                | (ScalarDomain::Unsigned { .. }, ScalarDomain::Unsigned { .. })
        )
}

/// The least and greatest value of an integer domain, as cut points.
pub(super) fn domain_bounds(domain: ScalarDomain) -> Vec<Scalar> {
    match domain {
        ScalarDomain::Signed { min, max } => vec![Scalar::I64(min), Scalar::I64(max)],
        ScalarDomain::Unsigned { min, max } => vec![Scalar::U64(min), Scalar::U64(max)],
        _ => Vec::new(),
    }
}

pub(super) fn search<T: Queryable>(
    a: &Rule<T>,
    b: &Rule<T>,
    test: fn(bool, bool) -> bool,
) -> Satisfiability<T> {
    use Satisfiability::*;
    let mut collected = Collected::default();
    if collect_plan(a, &mut collected).is_none() || collect_plan(b, &mut collected).is_none() {
        return Unknown;
    }

    let schema = T::schema();

    // Connected components of field-to-field comparisons share cut points and use `density = comp.len()`.
    let field_ids: Vec<FieldId> = collected.fields.keys().copied().collect();
    let mut parent: BTreeMap<FieldId, FieldId> = field_ids.iter().map(|&f| (f, f)).collect();
    fn find(parent: &mut BTreeMap<FieldId, FieldId>, x: FieldId) -> FieldId {
        let p = parent[&x];
        if p == x {
            x
        } else {
            let root = find(parent, p);
            parent.insert(x, root);
            root
        }
    }
    for &(u, v) in &collected.links {
        if schema.col(u).ty != schema.col(v).ty || !domains_link(schema.col(u), schema.col(v)) {
            return Unknown;
        }
        let ru = find(&mut parent, u);
        let rv = find(&mut parent, v);
        if ru != rv {
            parent.insert(ru, rv);
        }
    }

    let mut components: BTreeMap<FieldId, Vec<FieldId>> = BTreeMap::new();
    for &f in &field_ids {
        let root = find(&mut parent, f);
        components.entry(root).or_default().push(f);
    }

    let mut merged_constraints: BTreeMap<FieldId, (FieldConstraints, usize)> = BTreeMap::new();
    for members in components.values() {
        let density = members.len();
        if density > 1 {
            let mut shared = FieldConstraints::default();
            for &m in members {
                let fc = &collected.fields[&m];
                if fc.uses_affix() {
                    return Unknown;
                }
                shared.cuts.extend(fc.cuts.iter().cloned());
                shared.uses_order |= fc.uses_order;
            }
            // Members whose ranges differ sample around every member's bounds. A value of
            // one member then always has a representative that the other members sample.
            let first = schema.col(members[0]).domain;
            if members.iter().any(|&m| schema.col(m).domain != first) {
                for &m in members {
                    shared.cuts.extend(domain_bounds(schema.col(m).domain));
                }
            }
            for &m in members {
                merged_constraints.insert(m, (shared.clone(), density));
            }
        } else {
            let m = members[0];
            merged_constraints.insert(m, (collected.fields[&m].clone(), 1));
        }
    }

    let mut axes = Vec::with_capacity(merged_constraints.len());
    let mut size = 1usize;
    let mut all_complete = true;
    for (id, (fc, density)) in &merged_constraints {
        let col = schema.col(*id);
        let Some(sampled) = T::visit_column(
            *id,
            Representatives {
                col,
                constraints: fc,
                density: *density,
            },
        ) else {
            return Unknown;
        };
        all_complete &= sampled.complete;
        let values = sampled.values;
        if values.is_empty() {
            return if all_complete { Unsatisfiable } else { Unknown };
        }
        if values.len() > PRODUCT_BUDGET / size {
            return Unknown;
        }
        size *= values.len();
        axes.push((*id, values));
    }

    let mut row = vec![Scalar::Null; schema.columns.len()];
    for index in 0..size {
        let mut cursor = index;
        for (id, values) in &axes {
            row[id.0 as usize] = values[cursor % values.len()].clone();
            cursor /= values.len();
        }
        let (Some(x), Some(y)) = (evaluate_filter_row(a, &row), evaluate_filter_row(b, &row))
        else {
            return Unknown;
        };
        if test(x, y) {
            let fields = axes
                .iter()
                .map(|(f, _)| {
                    let i = f.0 as usize;
                    (schema.columns[i].path.clone(), row[i].clone())
                })
                .collect();
            let witness = Witness::<T>(fields, PhantomData);
            let entity = match witness.complete() {
                Ok(None) => continue,
                Ok(Some(entity)) => entity,
                Err(_) => {
                    all_complete = false;
                    continue;
                }
            };
            match (a.matches(&entity), b.matches(&entity)) {
                (Ok(x), Ok(y)) if test(x, y) => return Satisfiable(witness),
                _ => all_complete = false,
            }
        }
    }
    if all_complete { Unsatisfiable } else { Unknown }
}
