use super::parse::parse_non_null_scalar;
use super::*;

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

pub(crate) fn lookup_column(
    schema: &'static Schema,
    path: &str,
) -> Result<(FieldId, &'static ColumnDef), WireError> {
    schema
        .columns
        .iter()
        .enumerate()
        .find(|(_, col)| col.path.join(".") == path)
        .map(|(idx, col)| (FieldId(idx as u16), col))
        .ok_or_else(|| WireError::UnknownField(path.to_owned()))
}

pub(crate) const FILTER_ONLY_USAGES: &[ColumnUsage] = &[ColumnUsage::Filter];
pub(crate) const SORT_ONLY_USAGES: &[ColumnUsage] = &[ColumnUsage::Sort];
pub(crate) const PROJECT_ONLY_USAGES: &[ColumnUsage] = &[ColumnUsage::Project];
pub(crate) const CURSOR_ONLY_USAGES: &[ColumnUsage] = &[ColumnUsage::Cursor];
pub(crate) const EXPLAIN_ONLY_USAGES: &[ColumnUsage] = &[ColumnUsage::Explain];
pub(crate) const AGG_OPERAND_USAGES: &[ColumnUsage] = &[ColumnUsage::Filter, ColumnUsage::Project];
pub(crate) const GROUP_KEY_USAGES: &[ColumnUsage] =
    &[ColumnUsage::Filter, ColumnUsage::Sort, ColumnUsage::Project];

#[derive(Clone, Copy, Debug)]
pub(crate) enum VeilRefusal {
    AccessDenied(ColumnUsage, &'static str),
    MissingKey(&'static str),
}

/// Wire-specific column authorization and veil demand shared verbatim between compilation
/// and bind/run execution so preparing a query early can never lose a simplified-away filter
/// reference or widen what a caller can do later.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WireColumnDemand {
    pub(crate) col: &'static ColumnDef,
    pub(crate) usages: &'static [ColumnUsage],
    pub(crate) veil_refusal: Option<VeilRefusal>,
}

pub(crate) fn check_wire_demand(
    demand: WireColumnDemand,
    grants: &dyn ColumnAccess,
) -> Result<(), WireError> {
    for &usage in demand.usages {
        grants.check(demand.col, usage)?;
    }
    if let Some(refusal) = demand.veil_refusal
        && grants.veils(demand.col)
    {
        return Err(match refusal {
            VeilRefusal::AccessDenied(usage, reason) => WireError::AccessDenied(Denied {
                field: demand.col.path.join("."),
                usage,
                reason: reason.into(),
            }),
            VeilRefusal::MissingKey(reason) => WireError::MissingKeyColumn {
                field: demand.col.path.join("."),
                reason,
            },
        });
    }
    Ok(())
}

pub(crate) fn check_wire_demands(
    demands: &[WireColumnDemand],
    grants: &dyn ColumnAccess,
) -> Result<(), WireError> {
    for &demand in demands {
        check_wire_demand(demand, grants)?;
    }
    Ok(())
}

/// Single authorization and demand-recording pipeline used by all wire compilation paths.
///
/// Every caller-referenced column use is validated against `grants` and recorded
/// in exact original request order before any IR simplification runs. Prepared artifacts replay
/// the recorded demands against current source grants on every ask before touching the source.
pub(crate) struct DemandRecorder<'a> {
    grants: &'a dyn ColumnAccess,
    demands: Vec<WireColumnDemand>,
}

impl<'a> DemandRecorder<'a> {
    pub(crate) fn new(grants: &'a dyn ColumnAccess) -> Self {
        Self {
            grants,
            demands: Vec::new(),
        }
    }

    pub(crate) fn require(&mut self, demand: WireColumnDemand) -> Result<(), WireError> {
        check_wire_demand(demand, self.grants)?;
        self.demands.push(demand);
        Ok(())
    }

    /// Resolve a field, check `usage` before any operand is read, and record the demand.
    pub(crate) fn resolve_column(
        &mut self,
        schema: &'static Schema,
        path: &str,
        usage: ColumnUsage,
    ) -> Result<(FieldId, &'static ColumnDef), WireError> {
        let (fid, col) = lookup_column(schema, path)?;
        let usages = match usage {
            ColumnUsage::Filter => FILTER_ONLY_USAGES,
            ColumnUsage::Sort => SORT_ONLY_USAGES,
            ColumnUsage::Project => PROJECT_ONLY_USAGES,
            ColumnUsage::Cursor => CURSOR_ONLY_USAGES,
            ColumnUsage::Explain => EXPLAIN_ONLY_USAGES,
        };
        self.require(WireColumnDemand {
            col,
            usages,
            veil_refusal: None,
        })?;
        Ok((fid, col))
    }

    pub(crate) fn finish(self) -> Vec<WireColumnDemand> {
        self.demands
    }
}

// ============================================================================
// Rule, Sort, Window & Plan Compilation
// ============================================================================

/// `list_values` counts the `in` values of the whole filter so far.
fn compile_predicate<'id>(
    schema: &'static Schema,
    arena: &mut PredicateBuilder<'id>,
    rec: &mut DemandRecorder<'_>,
    list_values: &mut usize,
    field: &str,
    op: WireOp,
    value: Option<&Value>,
) -> Result<PredicateExpr<'id>, WireError> {
    let (fid, col) = rec.resolve_column(schema, field, ColumnUsage::Filter)?;

    let field_expr = arena.intern(ExprNode::Field(fid));

    match op {
        WireOp::IsNull | WireOp::IsNotNull => {
            if let Some(v) = value
                && !v.is_null()
            {
                return Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: "null or omitted value".into(),
                    detail: format!("`{}` does not accept {v}", op.as_str()),
                });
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
            Ok(arena.compare_literal(
                if op == WireOp::Ne {
                    CmpOp::Ne
                } else {
                    CmpOp::Eq
                },
                field_expr,
                scalar,
            ))
        }
        WireOp::Lt | WireOp::Le | WireOp::Gt | WireOp::Ge => {
            if matches!(
                col.ty,
                ColType::Bool | ColType::Vector(_) | ColType::Array(_)
            ) {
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
                        detail: "null elements are not allowed in `in` lists; use `is_null`".into(),
                    });
                }
                scalars.push(parse_non_null_scalar(field, col, item)?);
            }
            let pid = arena.alloc_param_id(Scalar::List(scalars));
            Ok(arena.intern(ExprNode::InSet(field_expr, pid)))
        }
        WireOp::Contains => {
            if let ColType::Array(elem_ty) = col.ty {
                let v = value.ok_or_else(|| WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: "array element".into(),
                    detail: "missing `value` for `contains`".into(),
                })?;
                if v.is_null() {
                    return Err(WireError::TypeMismatch {
                        field: field.to_owned(),
                        expected: "non-null array element".into(),
                        detail: "`contains` requires a non-null element".into(),
                    });
                }
                let elem_col = crate::parse::array_elem_column_def(col, elem_ty);
                let scalar = parse_non_null_scalar(field, &elem_col, v)?;
                let param = arena.bind_param(scalar);
                return Ok(arena.intern(ExprNode::ArrayContains(field_expr, param)));
            }
            if col.ty != ColType::Text || matches!(col.domain, ScalarDomain::Char) {
                return Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: "text or array column".into(),
                    detail: "operator `contains` requires a string or array column".into(),
                });
            }
            let v = value.ok_or_else(|| WireError::TypeMismatch {
                field: field.to_owned(),
                expected: "string".into(),
                detail: "missing `value` for `contains`".into(),
            })?;
            let Some(text) = v.as_str() else {
                return Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: "string".into(),
                    detail: format!("got {v}"),
                });
            };
            let pid = arena.alloc_param_id(Scalar::Str(text.to_owned()));
            Ok(arena.intern(ExprNode::Contains(field_expr, pid)))
        }
        WireOp::StartsWith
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
    rec: &mut DemandRecorder<'_>,
    list_values: &mut usize,
    node: &WireFilter,
) -> Result<PredicateExpr<'id>, WireError> {
    match node {
        WireFilter::And { and } => {
            if and.is_empty() {
                return Ok(arena.intern(ExprNode::ConstBool(true)));
            }
            let mut acc = compile_filter_node(schema, arena, rec, list_values, &and[0])?;
            for child in &and[1..] {
                let rhs = compile_filter_node(schema, arena, rec, list_values, child)?;
                acc = arena.mk_and(acc, rhs);
            }
            Ok(acc)
        }
        WireFilter::Or { or } => {
            if or.is_empty() {
                return Ok(arena.intern(ExprNode::ConstBool(false)));
            }
            let mut acc = compile_filter_node(schema, arena, rec, list_values, &or[0])?;
            for child in &or[1..] {
                let rhs = compile_filter_node(schema, arena, rec, list_values, child)?;
                acc = arena.mk_or(acc, rhs);
            }
            Ok(acc)
        }
        WireFilter::Not { not } => {
            let inner = compile_filter_node(schema, arena, rec, list_values, not)?;
            Ok(arena.mk_negated(inner))
        }
        WireFilter::Predicate { field, op, value } => {
            compile_predicate(schema, arena, rec, list_values, field, *op, value.as_ref())
        }
    }
}

/// The row limit of a request. One that names no `take` receives the default, so every
/// request has a limit and none exceeds `max_take`.
pub(crate) fn resolve_take(
    requested: Option<usize>,
    limits: WireLimits,
) -> Result<usize, WireError> {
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
    rec: &mut DemandRecorder<'_>,
) -> Result<Vec<(FieldId, SortDir)>, WireError> {
    // A field sorts once, so a request has at most one key per column.
    let mut specs: Vec<(FieldId, SortDir)> = Vec::new();
    for item in order_by {
        let (fid, col) = rec.resolve_column(schema, &item.field, ColumnUsage::Sort)?;
        if matches!(col.ty, ColType::Vector(_) | ColType::Array(_)) {
            return Err(WireError::TypeMismatch {
                field: item.field.clone(),
                expected: "ordered column".into(),
                detail: "vector and array columns cannot be sorted directly".into(),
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
        SeekError::ZeroLimit => {
            WireError::InvalidCursor("seek limit must be greater than zero".into())
        }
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
    rec: &mut DemandRecorder<'_>,
) -> Result<Rule<T>, WireError> {
    let Some(ref root) = wire.filter else {
        return Ok(Rule::empty());
    };
    let mut list_values = 0;
    Rule::try_build(|arena| compile_filter_node(T::schema(), arena, rec, &mut list_values, root))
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
    select: Option<&[impl AsRef<str>]>,
    rec: &mut DemandRecorder<'_>,
    distinct: bool,
) -> Result<(Vec<FieldId>, Vec<&'static ColumnDef>), WireError> {
    match select {
        Some(fields) => {
            if fields.is_empty() {
                return Err(WireError::EmptyProjection);
            }
            let mut ids = Vec::with_capacity(fields.len());
            let mut cols = Vec::with_capacity(fields.len());
            for name in fields {
                let name = name.as_ref();
                let (fid, col) = rec.resolve_column(schema, name, ColumnUsage::Project)?;
                if ids.contains(&fid) {
                    return Err(WireError::DuplicateProjection(name.to_owned()));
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
                if rec.grants.allows(col, ColumnUsage::Project)
                    && !(distinct && rec.grants.veils(col))
                {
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

/// Each accepted clause must have one consumer. Destructure exhaustively so a
/// new wire operation cannot disappear into a less expressive delivery.
pub(crate) fn validate(wire: &WireQuery, delivery: WireDelivery) -> Result<(), WireError> {
    validate_options(wire, delivery, false)
}

pub(crate) fn validate_options(
    wire: &WireQuery,
    delivery: WireDelivery,
    ordered: bool,
) -> Result<(), WireError> {
    let WireQuery {
        filter: _,
        per_group,
        order_by,
        select,
        distinct,
        terminal,
        aggregate,
        group_by,
        skip,
        take,
        page,
        cursor,
    } = wire;
    let answer = delivery == WireDelivery::Answer;
    let grouped = group_by.is_some();
    let has_per_group = per_group.is_some();
    if answer && terminal.is_some() && (aggregate.is_some() || grouped || has_per_group) {
        return Err(WireError::TypeMismatch {
            field: "query".into(),
            expected: "terminal alone or measures with optional grouping".into(),
            detail: "terminal excludes aggregate, group_by, and per_group".into(),
        });
    }
    if answer && has_per_group && (aggregate.is_some() || grouped || *distinct) {
        return Err(WireError::TypeMismatch {
            field: "per_group".into(),
            expected: "per_group without aggregate, group_by, or distinct".into(),
            detail: "per_group cannot be combined with aggregate, group_by, or distinct".into(),
        });
    }
    let window = answer && terminal.is_none() && (grouped || aggregate.is_none());
    let rows = window && !grouped;
    for (operation, refused) in [
        ("per_group", has_per_group && !rows),
        ("order_by", !order_by.is_empty() && !window && !ordered),
        (
            "select",
            select.is_some() && !(rows || delivery == WireDelivery::KeyedSnapshot),
        ),
        ("distinct", *distinct && !rows),
        ("terminal", terminal.is_some() && !answer),
        ("aggregate", aggregate.is_some() && !answer),
        ("group_by", grouped && !answer),
        ("skip", skip.is_some() && !window),
        ("take", take.is_some() && !window),
        ("page", *page && !rows),
        ("cursor", cursor.is_some() && !rows),
    ] {
        if refused {
            return Err(WireError::UnsupportedOperation {
                operation,
                delivery,
            });
        }
    }
    if (*page || cursor.is_some()) && (*distinct || skip.is_some() || has_per_group) {
        return Err(WireError::InvalidCursor(
            "pagination excludes distinct, skip, and per_group".into(),
        ));
    }
    Ok(())
}

type KeyedProjection = (Vec<FieldId>, Vec<&'static ColumnDef>, Vec<usize>);

/// Declared keys must be selected. Host keys can be internal projection slots.
pub(crate) fn resolve_keyed_projection(
    schema: &'static Schema,
    select: Option<&[impl AsRef<str>]>,
    rec: &mut DemandRecorder<'_>,
    host: Option<&[String]>,
) -> Result<KeyedProjection, WireError> {
    let mut custom = Vec::new();
    let keys = if let Some(names) = host {
        for name in names {
            let (id, _) = lookup_column(schema, name)?;
            if custom.contains(&id) {
                return Err(WireError::DuplicateProjection(name.clone()));
            }
            custom.push(id);
        }
        custom.as_slice()
    } else {
        schema.key
    };
    if host.is_none() && keys.is_empty() {
        return Err(WireError::MissingKeyColumn {
            field: "<key>".into(),
            reason: "entity declares no key columns",
        });
    }
    // Preserve grant-denial precedence on all required key columns before checking projection
    // emptiness or missing explicit key components.
    for &key_fid in keys {
        let key_col = schema.col(key_fid);
        let demand = WireColumnDemand {
            col: key_col,
            usages: PROJECT_ONLY_USAGES,
            veil_refusal: None,
        };
        rec.require(demand)?;
    }
    let (mut ids, columns) = resolve_projection(schema, select, rec, false)?;
    let mut key_positions = Vec::with_capacity(keys.len());
    for &key_fid in keys {
        let key_col = schema.col(key_fid);
        let key_name = key_col.path.join(".");
        let pos = if let Some(pos) = ids.iter().position(|&fid| fid == key_fid) {
            pos
        } else if host.is_some() {
            ids.push(key_fid);
            ids.len() - 1
        } else {
            return Err(WireError::MissingKeyColumn {
                field: key_name,
                reason: "key column must be selected for keyed snapshot delivery",
            });
        };
        let veil_demand = WireColumnDemand {
            col: key_col,
            usages: &[],
            veil_refusal: Some(VeilRefusal::MissingKey(
                "veiled key column cannot identify keyed rows",
            )),
        };
        rec.require(veil_demand)?;
        key_positions.push(pos);
    }
    Ok((ids, columns, key_positions))
}

#[allow(clippy::type_complexity)]
pub(crate) fn resolve_distinct_specs(
    schema: &'static Schema,
    wire: &WireQuery,
    rec: &mut DemandRecorder<'_>,
    limits: WireLimits,
) -> Result<
    (
        Vec<FieldId>,
        Vec<&'static ColumnDef>,
        Vec<(usize, SortDir)>,
        usize,
    ),
    WireError,
> {
    let (ids, columns) = resolve_projection(schema, wire.select.as_deref(), rec, true)?;
    for &col in &columns {
        rec.require(WireColumnDemand {
            col,
            usages: PROJECT_ONLY_USAGES,
            veil_refusal: Some(VeilRefusal::AccessDenied(
                ColumnUsage::Filter,
                "veiled columns cannot be used with distinct",
            )),
        })?;
    }
    let mut order = Vec::with_capacity(wire.order_by.len());
    for sort in &wire.order_by {
        let (fid, col) = rec.resolve_column(schema, &sort.field, ColumnUsage::Sort)?;
        if matches!(col.ty, ColType::Vector(_) | ColType::Array(_)) {
            return Err(WireError::TypeMismatch {
                field: sort.field.clone(),
                expected: "ordered column".into(),
                detail: "vector and array columns cannot be sorted directly".into(),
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
    rec: &mut DemandRecorder<'_>,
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
                let field = spec
                    .field
                    .as_deref()
                    .ok_or_else(|| WireError::TypeMismatch {
                        field: alias.clone(),
                        expected: "field name".into(),
                        detail: format!("`{:?}` requires a `field`", spec.op),
                    })?;
                let (fid, col) = lookup_column(schema, field)?;
                rec.require(WireColumnDemand {
                    col,
                    usages: AGG_OPERAND_USAGES,
                    veil_refusal: Some(VeilRefusal::AccessDenied(
                        ColumnUsage::Project,
                        "veiled columns cannot be aggregated",
                    )),
                })?;
                if matches!(spec.op, WireAggOp::Min | WireAggOp::Max)
                    && matches!(col.ty, ColType::Vector(_) | ColType::Array(_))
                {
                    return Err(WireError::TypeMismatch {
                        field: field.to_owned(),
                        expected: "ordered column".into(),
                        detail: format!(
                            "`{:?}` is not supported on vector or array columns",
                            spec.op
                        ),
                    });
                }
                if matches!(spec.op, WireAggOp::Sum | WireAggOp::Avg)
                    && !(spec.op == WireAggOp::Sum && col.ty == ColType::Duration)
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
    rec: &mut DemandRecorder<'_>,
    limits: WireLimits,
) -> Result<
    (
        Vec<FieldId>,
        Vec<FieldAggregate>,
        Vec<(usize, SortDir)>,
        Vec<String>,
        usize,
    ),
    WireError,
> {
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
        let (fid, col) = lookup_column(schema, name)?;
        rec.require(WireColumnDemand {
            col,
            usages: GROUP_KEY_USAGES,
            veil_refusal: Some(VeilRefusal::AccessDenied(
                ColumnUsage::Filter,
                "veiled columns cannot be used as group_by keys",
            )),
        })?;
        if matches!(col.ty, ColType::Array(_)) {
            return Err(WireError::TypeMismatch {
                field: name.clone(),
                expected: "groupable column".into(),
                detail: "array columns cannot be used as group_by keys".into(),
            });
        }
        if key_ids.contains(&fid) {
            return Err(WireError::DuplicateProjection(name.clone()));
        }
        key_ids.push(fid);
        out_names.push(name.clone());
    }

    let (agg_names, aggs) = match &wire.aggregate {
        Some(map) => resolve_wire_aggs(schema, map, rec)?,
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
        if slot_idx < key_ids.len()
            && matches!(
                schema.col(key_ids[slot_idx]).ty,
                ColType::Vector(_) | ColType::Array(_)
            )
        {
            return Err(WireError::TypeMismatch {
                field: sort.field.clone(),
                expected: "ordered column".into(),
                detail: "vector and array columns cannot be sorted directly".into(),
            });
        }
        if order.iter().any(|&(slot, _)| slot == slot_idx) {
            return Err(WireError::DuplicateSort(sort.field.clone()));
        }
        order.push((slot_idx, sort.dir.into()));
    }

    let take = resolve_take(wire.take, limits)?;
    Ok((key_ids, aggs, order, out_names, take))
}

pub(crate) type ResolvedGroupWindow = (Vec<FieldId>, Vec<(FieldId, SortDir)>, usize, usize);

pub(crate) fn resolve_group_window(
    schema: &'static Schema,
    window: &WireGroupWindow,
    rec: &mut DemandRecorder<'_>,
    max_per_group: usize,
) -> Result<ResolvedGroupWindow, WireError> {
    if window.group_by.is_empty() || window.group_by.len() > 8 {
        return Err(WireError::TypeMismatch {
            field: "per_group.group_by".into(),
            expected: "1..=8 columns".into(),
            detail: format!("got {} per_group keys", window.group_by.len()),
        });
    }
    if window.order_by.is_empty() {
        return Err(WireError::TypeMismatch {
            field: "per_group.order_by".into(),
            expected: "at least one sort column".into(),
            detail: "per_group requires non-empty order_by".into(),
        });
    }
    if window.take == 0 {
        return Err(WireError::TypeMismatch {
            field: "per_group.take".into(),
            expected: "positive integer".into(),
            detail: "per_group.take must be at least 1".into(),
        });
    }
    if window.take > max_per_group {
        return Err(WireError::PerGroupExceedsLimit {
            requested: window.take,
            max: max_per_group,
        });
    }

    let mut key_ids = Vec::with_capacity(window.group_by.len());
    for name in &window.group_by {
        let (fid, col) = lookup_column(schema, name)?;
        rec.require(WireColumnDemand {
            col,
            usages: GROUP_KEY_USAGES,
            veil_refusal: Some(VeilRefusal::AccessDenied(
                ColumnUsage::Filter,
                "veiled columns cannot be used as per_group keys",
            )),
        })?;
        if matches!(
            col.ty,
            ColType::F64 | ColType::Vector(_) | ColType::Array(_)
        ) {
            return Err(WireError::TypeMismatch {
                field: name.clone(),
                expected: "groupable non-float, non-vector, non-array column".into(),
                detail: "per_group partition keys cannot be float, vector, or array columns".into(),
            });
        }
        if matches!(col.ty, ColType::Array(_)) {
            return Err(WireError::TypeMismatch {
                field: name.clone(),
                expected: "groupable column".into(),
                detail: "array columns cannot be used as group_by keys".into(),
            });
        }
        if key_ids.contains(&fid) {
            return Err(WireError::DuplicateProjection(name.clone()));
        }
        key_ids.push(fid);
    }

    let mut order = Vec::with_capacity(window.order_by.len());
    for sort in &window.order_by {
        let (fid, col) = lookup_column(schema, &sort.field)?;
        rec.require(WireColumnDemand {
            col,
            usages: SORT_ONLY_USAGES,
            veil_refusal: Some(VeilRefusal::AccessDenied(
                ColumnUsage::Sort,
                "veiled columns cannot be used to sort per_group windows",
            )),
        })?;
        if matches!(col.ty, ColType::Vector(_) | ColType::Array(_)) {
            return Err(WireError::TypeMismatch {
                field: sort.field.clone(),
                expected: "ordered column".into(),
                detail: "vector and array columns cannot be sorted directly".into(),
            });
        }
        if order.iter().any(|&(seen, _)| seen == fid) {
            return Err(WireError::DuplicateSort(sort.field.clone()));
        }
        order.push((fid, SortDir::from(sort.dir)));
    }

    Ok((key_ids, order, window.skip.unwrap_or(0), window.take))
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
