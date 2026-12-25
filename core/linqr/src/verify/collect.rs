use super::*;

// ============================================================================
// Constraint Collection & Finite Representative Synthesis
// ============================================================================

#[derive(Clone, Default)]
pub(super) struct FieldConstraints {
    pub(super) cuts: BTreeSet<Scalar>,
    pub(super) prefixes: BTreeSet<String>,
    pub(super) suffixes: BTreeSet<String>,
    pub(super) uses_order: bool,
}

impl FieldConstraints {
    pub(super) fn uses_affix(&self) -> bool {
        !self.prefixes.is_empty() || !self.suffixes.is_empty()
    }
}

#[derive(Default)]
pub(super) struct Collected {
    pub(super) fields: BTreeMap<FieldId, FieldConstraints>,
    pub(super) links: Vec<(FieldId, FieldId)>,
}

impl Collected {
    fn touch(&mut self, f: FieldId) -> &mut FieldConstraints {
        self.fields.entry(f).or_default()
    }
}

pub(super) fn collect_plan<T: Queryable>(plan: &Rule<T>, out: &mut Collected) -> Option<()> {
    if plan.validate().is_err() {
        return None;
    }
    if let Some(known) = plan.known_filter() {
        let mut scratch = PlanArena::for_schema(T::schema());
        let id = known.lower(&mut scratch);
        return collect_expr(&scratch, id, out);
    }
    for stage in plan.stages() {
        let LogicalStage::Filter(e) = stage else {
            return None;
        };
        collect_expr(plan.arena(), *e, out)?;
    }
    Some(())
}

pub(super) fn collect_expr(a: &PlanArena, id: ExprId, out: &mut Collected) -> Option<()> {
    match a.node(id) {
        N::ConstBool(_) | N::Param(_) => {}
        N::Field(f) => {
            out.touch(*f);
        }
        N::Not(e) | N::IsNull(e) | N::IsNotNull(e) => collect_expr(a, *e, out)?,
        N::And(es) | N::Or(es) => {
            for e in es {
                collect_expr(a, *e, out)?;
            }
        }
        node @ (N::Cmp(_, x, y) | N::EqNullable(x, y) | N::NeNullable(x, y)) => {
            if let Some(cmp) = node.field_comparison(a.nodes()) {
                let fc = out.touch(cmp.field);
                fc.uses_order |= cmp.op.is_ordered();
                insert_scalar_cuts(a.param(cmp.param), &mut fc.cuts)?;
            } else if let (N::Field(f1), N::Field(f2)) = (a.node(*x), a.node(*y)) {
                let ordered = matches!(node, N::Cmp(op, ..) if op.is_ordered());
                out.touch(*f1).uses_order |= ordered;
                out.touch(*f2).uses_order |= ordered;
                if f1 != f2 {
                    out.links.push((*f1, *f2));
                }
            } else {
                return None;
            }
        }
        N::InSet(x, pid) => {
            let N::Field(f) = a.node(*x) else {
                return None;
            };
            let fc = out.touch(*f);
            insert_scalar_cuts(&a.params[pid.0 as usize], &mut fc.cuts)?;
        }
        N::StartsWith(x, pid) => {
            let N::Field(f) = a.node(*x) else {
                return None;
            };
            let Scalar::Str(s) = &a.params[pid.0 as usize] else {
                return None;
            };
            out.touch(*f).prefixes.insert(s.clone());
        }
        N::EndsWith(x, pid) => {
            let N::Field(f) = a.node(*x) else {
                return None;
            };
            let Scalar::Str(s) = &a.params[pid.0 as usize] else {
                return None;
            };
            out.touch(*f).suffixes.insert(s.clone());
        }
        _ => return None,
    }
    Some(())
}

pub(super) fn insert_scalar_cuts(scalar: &Scalar, cuts: &mut BTreeSet<Scalar>) -> Option<()> {
    match scalar {
        Scalar::Invalid(_) => return None,
        Scalar::List(items) => {
            for item in items {
                insert_scalar_cuts(item, cuts)?;
            }
        }
        other => {
            cuts.insert(other.clone());
        }
    }
    Some(())
}
