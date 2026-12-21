use super::*;
use super::parse::parse_non_null_scalar;

// ============================================================================
// Schema Resolution & Type-Checked Scalar Parsing
// ============================================================================

/// Non-generic column authorization and veil interface so wire schema generation,
/// filter compilation, projection, and aggregate validation compile once rather than
/// monomorphizing per entity type.
pub(crate) trait ColumnAccess {
    fn check(&self, col: &ColumnDef, usage: ColumnUsage) -> Result<(), Denied>;
    fn allows(&self, col: &ColumnDef, usage: ColumnUsage) -> bool;
    fn veils(&self, col: &ColumnDef) -> bool;
}

impl<T: Queryable> ColumnAccess for Columns<'_, T> {
    fn check(&self, col: &ColumnDef, usage: ColumnUsage) -> Result<(), Denied> {
        self.check_column(col, usage)
    }

    fn allows(&self, col: &ColumnDef, usage: ColumnUsage) -> bool {
        Columns::allows(self, col, usage)
    }

    fn veils(&self, col: &ColumnDef) -> bool {
        Columns::veils(self, col)
    }
}

impl<T: Queryable> ColumnAccess for Permit<T> {
    fn check(&self, col: &ColumnDef, usage: ColumnUsage) -> Result<(), Denied> {
        self.check_column(col, usage)
    }

    fn allows(&self, col: &ColumnDef, usage: ColumnUsage) -> bool {
        self.is_column_allowed(col, usage)
    }

    fn veils(&self, col: &ColumnDef) -> bool {
        self.veils_column(col)
    }
}

/// Resolve a field and ask the grants in force for this use before any operand is read,
/// so a refused column reports the refusal and nothing about its type or domain.
pub(crate) fn resolve_column(
    schema: &'static Schema,
    grants: Option<&dyn ColumnAccess>,
    path: &str,
    usage: ColumnUsage,
) -> Result<(FieldId, &'static ColumnDef), WireError> {
    let (idx, col) = schema
        .columns
        .iter()
        .enumerate()
        .find(|(_, col)| col.path.join(".") == path)
        .ok_or_else(|| WireError::UnknownField(path.to_owned()))?;
    if let Some(grants) = grants {
        grants.check(col, usage)?;
    }
    Ok((FieldId(idx as u16), col))
}


// ============================================================================
// Filter, Sort, Window & Plan Compilation
// ============================================================================

/// `list_values` counts the `in` values of the whole filter so far.
fn compile_predicate<'id>(
    schema: &'static Schema,
    arena: &mut PredicateBuilder<'id>,
    grants: Option<&dyn ColumnAccess>,
    list_values: &mut usize,
    field: &str,
    op: WireOp,
    value: Option<&Value>,
) -> Result<PredicateExpr<'id>, WireError> {
    let (fid, col) = resolve_column(schema, grants, field, ColumnUsage::Filter)?;

    let field_expr = arena.intern(ExprNode::Field(fid));

    match op {
        WireOp::IsNull | WireOp::IsNotNull => {
            if let Some(v) = value {
                if !v.is_null() {
                    return Err(WireError::TypeMismatch {
                        field: field.to_owned(),
                        expected: "null or omitted value".into(),
                        detail: format!("`{}` does not accept {v}", op.as_str()),
                    });
                }
            }
            Ok(arena.intern(if op == WireOp::IsNull {
                ExprNode::IsNull(field_expr)
            } else {
                ExprNode::IsNotNull(field_expr)
            }))
        }
        WireOp::Eq | WireOp::Ne => {
            let v = value.ok_or_else(|| WireError::TypeMismatch {
                field: field.to_owned(),
                expected: "comparison value".into(),
                detail: format!("missing `value` for `{}`", op.as_str()),
            })?;
            if v.is_null() {
                if !col.nullable {
                    return Err(WireError::TypeMismatch {
                        field: field.to_owned(),
                        expected: "non-null value".into(),
                        detail: "cannot compare non-nullable column to null".into(),
                    });
                }
                return Ok(arena.intern(if op == WireOp::Eq {
                    ExprNode::IsNull(field_expr)
                } else {
                    ExprNode::IsNotNull(field_expr)
                }));
            }
            let scalar = parse_non_null_scalar(field, col, v)?;
            Ok(arena.compare_literal(if op == WireOp::Ne { CmpOp::Ne } else { CmpOp::Eq }, field_expr, scalar))
        }
        WireOp::Lt | WireOp::Le | WireOp::Gt | WireOp::Ge => {
            if matches!(col.ty, ColType::Bool | ColType::Vector(_)) {
                return Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: "ordered column".into(),
                    detail: format!(
                        "operator `{}` is not supported on unordered columns",
                        op.as_str()
                    ),
                });
            }
            let v = value.ok_or_else(|| WireError::TypeMismatch {
                field: field.to_owned(),
                expected: "comparison value".into(),
                detail: format!("missing `value` for `{}`", op.as_str()),
            })?;
            if v.is_null() {
                return Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: "non-null value".into(),
                    detail: format!("operator `{}` requires a non-null operand", op.as_str()),
                });
            }
            let scalar = parse_non_null_scalar(field, col, v)?;
            let cmp_op = match op {
                WireOp::Lt => CmpOp::Lt,
                WireOp::Le => CmpOp::Le,
                WireOp::Gt => CmpOp::Gt,
                WireOp::Ge => CmpOp::Ge,
                _ => unreachable!(),
            };
            Ok(arena.compare_literal(cmp_op, field_expr, scalar))
        }
        WireOp::In => {
            let v = value.ok_or_else(|| WireError::TypeMismatch {
                field: field.to_owned(),
                expected: "array".into(),
                detail: "missing `value` for `in`".into(),
            })?;
            let Some(arr) = v.as_array() else {
                return Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: "array".into(),
                    detail: format!("got {v}"),
                });
            };
            *list_values = list_values.saturating_add(arr.len());
            if *list_values > MAX_IN_VALUES {
                return Err(WireError::TooManyListValues {
                    field: field.to_owned(),
                    max: MAX_IN_VALUES,
                });
            }
            let mut scalars = Vec::with_capacity(arr.len());
            for item in arr {
                if item.is_null() {
                    return Err(WireError::TypeMismatch {
                        field: field.to_owned(),
                        expected: "non-null list element".into(),
                        detail: "null elements are not allowed in `in` lists; use `is_null`"
                            .into(),
                    });
                }
                scalars.push(parse_non_null_scalar(field, col, item)?);
            }
            let pid = arena.alloc_param_id(Scalar::List(scalars));
            Ok(arena.intern(ExprNode::InSet(field_expr, pid)))
        }
        WireOp::Contains
        | WireOp::StartsWith
        | WireOp::EndsWith
        | WireOp::Icontains
        | WireOp::IstartsWith
        | WireOp::IendsWith
        | WireOp::Ieq => {
            if col.ty != ColType::Text || matches!(col.domain, ScalarDomain::Char) {
                return Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: "text column".into(),
                    detail: format!("operator `{}` requires a string column", op.as_str()),
                });
            }
            let v = value.ok_or_else(|| WireError::TypeMismatch {
                field: field.to_owned(),
                expected: "string".into(),
                detail: format!("missing `value` for `{}`", op.as_str()),
            })?;
            let Some(text) = v.as_str() else {
                return Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: "string".into(),
                    detail: format!("got {v}"),
                });
            };
            Ok(match op {
                WireOp::Contains => {
                    let pid = arena.alloc_param_id(Scalar::Str(text.to_owned()));
                    arena.intern(ExprNode::Contains(field_expr, pid))
                }
                WireOp::StartsWith => {
                    let pid = arena.alloc_param_id(Scalar::Str(text.to_owned()));
                    arena.intern(ExprNode::StartsWith(field_expr, pid))
                }
                WireOp::EndsWith => {
                    let pid = arena.alloc_param_id(Scalar::Str(text.to_owned()));
                    arena.intern(ExprNode::EndsWith(field_expr, pid))
                }
                WireOp::Icontains => arena.icontains(field_expr, text),
                WireOp::IstartsWith => arena.istarts_with(field_expr, text),
                WireOp::IendsWith => arena.iends_with(field_expr, text),
                WireOp::Ieq => arena.ieq(field_expr, text),
                _ => unreachable!(),
            })
        }
    }
}

fn compile_filter_node<'id>(
    schema: &'static Schema,
    arena: &mut PredicateBuilder<'id>,
    grants: Option<&dyn ColumnAccess>,
    list_values: &mut usize,
    node: &WireFilter,
) -> Result<PredicateExpr<'id>, WireError> {
    match node {
        WireFilter::And { and } => {
            if and.is_empty() {
                return Ok(arena.intern(ExprNode::ConstBool(true)));
            }
            let mut acc = compile_filter_node(schema, arena, grants, list_values, &and[0])?;
            for child in &and[1..] {
                let rhs = compile_filter_node(schema, arena, grants, list_values, child)?;
                acc = arena.mk_and(acc, rhs);
            }
            Ok(acc)
        }
        WireFilter::Or { or } => {
            if or.is_empty() {
                return Ok(arena.intern(ExprNode::ConstBool(false)));
            }
            let mut acc = compile_filter_node(schema, arena, grants, list_values, &or[0])?;
            for child in &or[1..] {
                let rhs = compile_filter_node(schema, arena, grants, list_values, child)?;
                acc = arena.mk_or(acc, rhs);
            }
            Ok(acc)
        }
        WireFilter::Not { not } => {
            let inner = compile_filter_node(schema, arena, grants, list_values, not)?;
            Ok(arena.mk_negated(inner))
        }
        WireFilter::Predicate { field, op, value } => {
            compile_predicate(schema, arena, grants, list_values, field, *op, value.as_ref())
        }
    }
}

/// The row limit of a request. One that names no `take` receives the default, so every
/// request has a limit and none exceeds `max_take`.
pub(crate) fn resolve_take(requested: Option<usize>, limits: WireLimits) -> Result<usize, WireError> {
    match requested {
        Some(n) if n > limits.max_take => Err(WireError::TakeExceedsLimit {
            requested: n,
            max: limits.max_take,
        }),
        Some(n) => Ok(n),
        None => Ok(limits.default_take.min(limits.max_take)),
    }
}

pub(crate) fn resolve_sort_specs(
    schema: &'static Schema,
    order_by: &[WireSort],
    grants: Option<&dyn ColumnAccess>,
) -> Result<Vec<(FieldId, SortDir)>, WireError> {
    // A field sorts once, so a request has at most one key per column.
    let mut specs: Vec<(FieldId, SortDir)> = Vec::new();
    for item in order_by {
        let (fid, col) = resolve_column(schema, grants, &item.field, ColumnUsage::Sort)?;
        if matches!(col.ty, ColType::Vector(_)) {
            return Err(WireError::TypeMismatch {
                field: item.field.clone(),
                expected: "ordered column".into(),
                detail: "vector columns cannot be sorted directly".into(),
            });
        }
        if specs.iter().any(|(seen, _)| *seen == fid) {
            return Err(WireError::DuplicateSort(item.field.clone()));
        }
        specs.push((fid, SortDir::from(item.dir)));
    }
    Ok(specs)
}

pub(crate) fn map_seek_error<E: fmt::Display>(err: SeekError<E>) -> WireError {
    match err {
        SeekError::ZeroLimit => WireError::InvalidCursor("seek limit must be greater than zero".into()),
        SeekError::RequiresOrderBy => {
            WireError::InvalidCursor("cursor pagination requires non-empty order_by".into())
        }
        SeekError::RequiresUniqueSortKey => {
            WireError::InvalidCursor("cursor pagination requires a unique sort key".into())
        }
        SeekError::WindowBeforeSeek => {
            WireError::InvalidCursor("skip/take cannot precede cursor pagination".into())
        }
        SeekError::InvalidCursor(reason) => WireError::InvalidCursor(reason),
        SeekError::Source(e) => WireError::InvalidCursor(e.to_string()),
        other => WireError::InvalidCursor(other.to_string()),
    }
}

pub(crate) fn compile_user_filter<T: Queryable>(
    wire: &WireQuery,
    grants: Option<&dyn ColumnAccess>,
) -> Result<Filter<T>, WireError> {
    let Some(ref root) = wire.filter else {
        return Ok(Filter::empty());
    };
    let mut list_values = 0;
    Filter::try_build(|arena| compile_filter_node(T::schema(), arena, grants, &mut list_values, root))
}

impl From<PlanAlgebraError> for WireError {
    fn from(error: PlanAlgebraError) -> Self {
        match error {
            PlanAlgebraError::Capture(cap) => Self::QueryComplexity(cap.to_string()),
            other => Self::TypeMismatch {
                field: "<filter>".into(),
                expected: "boolean predicate".into(),
                detail: other.to_string(),
            },
        }
    }
}

/// A row is a JSON object keyed by field name, so each name appears at most once.
/// An implicit selection is every column the bound source lets the caller project.
pub(crate) fn resolve_projection(
    schema: &'static Schema,
    select: Option<&[String]>,
    grants: Option<&dyn ColumnAccess>,
    bound: Option<&dyn ColumnAccess>,
) -> Result<(Vec<FieldId>, Vec<&'static ColumnDef>), WireError> {
    match select {
        Some(fields) => {
            if fields.is_empty() {
                return Err(WireError::EmptyProjection);
            }
            let mut ids = Vec::with_capacity(fields.len());
            let mut cols = Vec::with_capacity(fields.len());
            for name in fields {
                let (fid, col) = resolve_column(schema, grants, name, ColumnUsage::Project)?;
                if ids.contains(&fid) {
                    return Err(WireError::DuplicateProjection(name.clone()));
                }
                ids.push(fid);
                cols.push(col);
            }
            Ok((ids, cols))
        }
        None => {
            let mut ids = Vec::new();
            let mut cols = Vec::new();
            for (idx, col) in schema.columns.iter().enumerate() {
                if bound.is_none_or(|grants| grants.allows(col, ColumnUsage::Project)) {
                    ids.push(FieldId(idx as u16));
                    cols.push(col);
                }
            }
            if ids.is_empty() {
                return Err(WireError::EmptyProjection);
            }
            Ok((ids, cols))
        }
    }
}


pub(crate) fn validate_analytical_mode(wire: &WireQuery) -> Result<(), WireError> {
    let mode_count = usize::from(wire.terminal.is_some())
        + usize::from(wire.summarize.is_some())
        + usize::from(wire.group_by.is_some());
    if mode_count > 1 {
        return Err(WireError::TypeMismatch {
            field: "query".into(),
            expected: "at most one of terminal, summarize, or group_by".into(),
            detail: "multiple analytical modes specified".into(),
        });
    }
    Ok(())
}

pub(crate) fn resolve_distinct_specs(
    schema: &'static Schema,
    wire: &WireQuery,
    grants: Option<&dyn ColumnAccess>,
    limits: WireLimits,
) -> Result<(Vec<FieldId>, Vec<&'static ColumnDef>, Vec<(usize, SortDir)>, usize), WireError> {
    if wire.cursor.is_some() {
        return Err(WireError::InvalidCursor(
            "distinct cannot be combined with cursor pagination".into(),
        ));
    }
    let (ids, columns) = match wire.select.as_deref() {
        Some(fields) => {
            let (ids, columns) = resolve_projection(schema, Some(fields), grants, None)?;
            if let Some(grants) = grants {
                for col in &columns {
                    if grants.veils(col) {
                        return Err(WireError::AccessDenied(Denied {
                            field: col.path.join("."),
                            usage: ColumnUsage::Filter,
                            reason: "veiled columns cannot be used with distinct".into(),
                        }));
                    }
                }
            }
            (ids, columns)
        }
        None => {
            let mut ids = Vec::new();
            let mut cols = Vec::new();
            for (idx, col) in schema.columns.iter().enumerate() {
                if grants.is_none_or(|g| g.allows(col, ColumnUsage::Project) && !g.veils(col)) {
                    ids.push(FieldId(idx as u16));
                    cols.push(col);
                }
            }
            if ids.is_empty() {
                return Err(WireError::EmptyProjection);
            }
            (ids, cols)
        }
    };
    let mut order = Vec::with_capacity(wire.order_by.len());
    for sort in &wire.order_by {
        let (fid, col) = resolve_column(schema, grants, &sort.field, ColumnUsage::Sort)?;
        if matches!(col.ty, ColType::Vector(_)) {
            return Err(WireError::TypeMismatch {
                field: sort.field.clone(),
                expected: "ordered column".into(),
                detail: "vector columns cannot be sorted directly".into(),
            });
        }
        let Some(slot_idx) = ids.iter().position(|&id| id == fid) else {
            return Err(WireError::TypeMismatch {
                field: sort.field.clone(),
                expected: "a column present in `select`".into(),
                detail: "`order_by` with `distinct` may only reference selected columns".into(),
            });
        };
        if order.iter().any(|(seen, _)| *seen == slot_idx) {
            return Err(WireError::DuplicateSort(sort.field.clone()));
        }
        order.push((slot_idx, SortDir::from(sort.dir)));
    }
    let take = resolve_take(wire.take, limits)?;
    Ok((ids, columns, order, take))
}

pub(crate) fn resolve_wire_aggs(
    schema: &'static Schema,
    map: &std::collections::BTreeMap<String, WireAggregate>,
    grants: &dyn ColumnAccess,
) -> Result<(Vec<String>, Vec<FieldAggregate>), WireError> {
    if map.is_empty() {
        return Err(WireError::EmptyProjection);
    }
    let mut names = Vec::with_capacity(map.len());
    let mut aggs = Vec::with_capacity(map.len());
    for (alias, spec) in map {
        let agg = match spec.op {
            WireAggOp::Count => {
                if spec.field.is_some() {
                    return Err(WireError::TypeMismatch {
                        field: alias.clone(),
                        expected: "no field for count".into(),
                        detail: "`count` does not take a `field`".into(),
                    });
                }
                FieldAggregate::Count
            }
            WireAggOp::Sum | WireAggOp::Avg | WireAggOp::Min | WireAggOp::Max => {
                let field = spec.field.as_deref().ok_or_else(|| WireError::TypeMismatch {
                    field: alias.clone(),
                    expected: "field name".into(),
                    detail: format!("`{:?}` requires a `field`", spec.op),
                })?;
                let (fid, col) = resolve_column(schema, Some(grants), field, ColumnUsage::Filter)?;
                resolve_column(schema, Some(grants), field, ColumnUsage::Project)?;
                if grants.veils(col) {
                    return Err(WireError::AccessDenied(Denied {
                        field: col.path.join("."),
                        usage: ColumnUsage::Project,
                        reason: "veiled columns cannot be aggregated".into(),
                    }));
                }
                if matches!(spec.op, WireAggOp::Min | WireAggOp::Max)
                    && matches!(col.ty, ColType::Vector(_))
                {
                    return Err(WireError::TypeMismatch {
                        field: field.to_owned(),
                        expected: "ordered column".into(),
                        detail: format!("`{:?}` is not supported on vector columns", spec.op),
                    });
                }
                if matches!(spec.op, WireAggOp::Sum | WireAggOp::Avg)
                    && !matches!(
                        col.ty,
                        ColType::I64 | ColType::U64 | ColType::F64 | ColType::Decimal
                    )
                {
                    return Err(WireError::TypeMismatch {
                        field: field.to_owned(),
                        expected: "numeric column".into(),
                        detail: format!("`{:?}` requires a numeric column", spec.op),
                    });
                }
                match spec.op {
                    WireAggOp::Sum => FieldAggregate::Sum(fid),
                    WireAggOp::Avg => FieldAggregate::Avg(fid),
                    WireAggOp::Min => FieldAggregate::Min(fid),
                    WireAggOp::Max => FieldAggregate::Max(fid),
                    WireAggOp::Count => unreachable!(),
                }
            }
        };
        names.push(alias.clone());
        aggs.push(agg);
    }
    Ok((names, aggs))
}

#[allow(clippy::type_complexity)]
pub(crate) fn resolve_group_specs(
    schema: &'static Schema,
    wire: &WireQuery,
    key_names: &[String],
    grants: &dyn ColumnAccess,
    limits: WireLimits,
) -> Result<(Vec<FieldId>, Vec<FieldAggregate>, Vec<(usize, SortDir)>, Vec<String>, usize), WireError>
{
    if key_names.is_empty() || key_names.len() > 8 {
        return Err(WireError::TypeMismatch {
            field: "group_by".into(),
            expected: "1..=8 columns".into(),
            detail: format!("got {} group_by keys", key_names.len()),
        });
    }
    let mut key_ids = Vec::with_capacity(key_names.len());
    let mut out_names = Vec::with_capacity(key_names.len());
    for name in key_names {
        let (fid, col) = resolve_column(schema, Some(grants), name, ColumnUsage::Filter)?;
        resolve_column(schema, Some(grants), name, ColumnUsage::Sort)?;
        resolve_column(schema, Some(grants), name, ColumnUsage::Project)?;
        if grants.veils(col) {
            return Err(WireError::AccessDenied(Denied {
                field: col.path.join("."),
                usage: ColumnUsage::Filter,
                reason: "veiled columns cannot be used as group_by keys".into(),
            }));
        }
        if key_ids.contains(&fid) {
            return Err(WireError::DuplicateProjection(name.clone()));
        }
        key_ids.push(fid);
        out_names.push(name.clone());
    }

    let (agg_names, aggs) = match &wire.aggregates {
        Some(map) => resolve_wire_aggs(schema, map, grants)?,
        None => (Vec::new(), Vec::new()),
    };
    for name in &agg_names {
        if out_names.contains(name) {
            return Err(WireError::DuplicateProjection(name.clone()));
        }
        out_names.push(name.clone());
    }

    let mut order = Vec::with_capacity(wire.order_by.len());
    for sort in &wire.order_by {
        let Some(slot_idx) = out_names.iter().position(|n| n == &sort.field) else {
            return Err(WireError::UnknownField(sort.field.clone()));
        };
        order.push((slot_idx, sort.dir.into()));
    }

    let take = resolve_take(wire.take, limits)?;
    Ok((key_ids, aggs, order, out_names, take))
}

pub(crate) fn encode_summary_row(names: Vec<String>, row: &ScalarRow) -> WireResponse {
    let mut map = Map::with_capacity(names.len());
    for (name, val) in names.into_iter().zip(row.as_slice().iter()) {
        map.insert(name, scalar_to_json(val));
    }
    WireResponse::Summary(map)
}

pub(crate) fn encode_group_rows(out_names: &[String], rows: Vec<ScalarRow>) -> WireResponse {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let mut map = Map::with_capacity(out_names.len());
        for (name, val) in out_names.iter().zip(row.as_slice().iter()) {
            map.insert(name.clone(), scalar_to_json(val));
        }
        out.push(Value::Object(map));
    }
    WireResponse::Groups(out)
}

