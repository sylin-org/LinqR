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
    if let Some(refusal) = demand.veil_refusal {
        if grants.veils(demand.col) {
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
/// Every caller-referenced column use is validated against `grants` (when present) and recorded
/// in exact original request order before any IR simplification runs. Prepared artifacts replay
/// the recorded demands against current source grants on every bind/run before touching the source.
pub(crate) struct DemandRecorder<'a> {
    grants: Option<&'a dyn ColumnAccess>,
    demands: Vec<WireColumnDemand>,
}

impl<'a> DemandRecorder<'a> {
    pub(crate) fn new(grants: Option<&'a dyn ColumnAccess>) -> Self {
        Self {
            grants,
            demands: Vec::new(),
        }
    }

    pub(crate) fn grants(&self) -> Option<&'a dyn ColumnAccess> {
        self.grants
    }

    pub(crate) fn require(&mut self, demand: WireColumnDemand) -> Result<(), WireError> {
        if let Some(grants) = self.grants {
            check_wire_demand(demand, grants)?;
        }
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
// Filter, Sort, Window & Plan Compilation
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
    rec: &mut DemandRecorder<'_>,
) -> Result<Vec<(FieldId, SortDir)>, WireError> {
    // A field sorts once, so a request has at most one key per column.
    let mut specs: Vec<(FieldId, SortDir)> = Vec::new();
    for item in order_by {
        let (fid, col) = rec.resolve_column(schema, &item.field, ColumnUsage::Sort)?;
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
    rec: &mut DemandRecorder<'_>,
) -> Result<Filter<T>, WireError> {
    let Some(ref root) = wire.filter else {
        return Ok(Filter::empty());
    };
    let mut list_values = 0;
    Filter::try_build(|arena| compile_filter_node(T::schema(), arena, rec, &mut list_values, root))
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
    rec: &mut DemandRecorder<'_>,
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
                let (fid, col) = rec.resolve_column(schema, name, ColumnUsage::Project)?;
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


fn refuse_op(
    operation: &'static str,
    delivery: WireDelivery,
    alternative: Option<&'static str>,
) -> WireError {
    WireError::UnsupportedOperation {
        operation,
        delivery,
        alternative,
    }
}

/// Exhaustively validates all [`WireQuery`] fields for [`WireDelivery::Rows`].
pub(crate) fn validate_rows_delivery(
    wire: &WireQuery,
    allow_distinct: bool,
    allow_select: bool,
) -> Result<(), WireError> {
    let WireQuery {
        filter: _,
        order_by: _,
        select,
        distinct,
        terminal,
        summarize,
        group_by,
        aggregates,
        skip: _,
        take: _,
        cursor: _,
    } = wire;
    if !allow_select && select.is_some() {
        return Err(refuse_op(
            "select",
            WireDelivery::Rows,
            Some("compile_scalar_plan / execute_sync for projected rows"),
        ));
    }
    if *distinct && !allow_distinct {
        return Err(refuse_op(
            "distinct",
            WireDelivery::Rows,
            Some("compile_scalar_plan or answer_sync"),
        ));
    }
    if terminal.is_some() {
        return Err(refuse_op(
            "terminal",
            WireDelivery::Rows,
            Some("answer_sync / answer_async / compile_answer"),
        ));
    }
    if summarize.is_some() {
        return Err(refuse_op(
            "summarize",
            WireDelivery::Rows,
            Some("answer_sync / answer_async / compile_answer"),
        ));
    }
    if group_by.is_some() {
        return Err(refuse_op(
            "group_by",
            WireDelivery::Rows,
            Some("answer_sync / answer_async / compile_answer"),
        ));
    }
    if aggregates.is_some() {
        return Err(refuse_op(
            "aggregates",
            WireDelivery::Rows,
            Some("group_by with answer_sync / answer_async"),
        ));
    }
    Ok(())
}

/// Exhaustively validates all [`WireQuery`] fields for [`WireDelivery::SeekPage`].
pub(crate) fn validate_seek_delivery(wire: &WireQuery) -> Result<(), WireError> {
    let WireQuery {
        filter: _,
        order_by: _,
        select: _,
        distinct,
        terminal,
        summarize,
        group_by,
        aggregates,
        skip: _,
        take: _,
        cursor: _,
    } = wire;
    if *distinct {
        return Err(refuse_op(
            "distinct",
            WireDelivery::SeekPage,
            Some("execute_sync / answer_sync without cursor"),
        ));
    }
    if terminal.is_some() {
        return Err(refuse_op(
            "terminal",
            WireDelivery::SeekPage,
            Some("answer_sync / answer_async"),
        ));
    }
    if summarize.is_some() {
        return Err(refuse_op(
            "summarize",
            WireDelivery::SeekPage,
            Some("answer_sync / answer_async"),
        ));
    }
    if group_by.is_some() {
        return Err(refuse_op(
            "group_by",
            WireDelivery::SeekPage,
            Some("answer_sync / answer_async"),
        ));
    }
    if aggregates.is_some() {
        return Err(refuse_op(
            "aggregates",
            WireDelivery::SeekPage,
            Some("group_by with answer_sync / answer_async"),
        ));
    }
    Ok(())
}

/// Exhaustively validates all [`WireQuery`] fields for [`WireDelivery::Answer`].
pub(crate) fn validate_answer_delivery(wire: &WireQuery) -> Result<(), WireError> {
    validate_analytical_mode(wire)?;
    let WireQuery {
        filter: _,
        order_by,
        select,
        distinct,
        terminal,
        summarize,
        group_by,
        aggregates,
        skip,
        take,
        cursor,
    } = wire;

    if terminal.is_some() || summarize.is_some() {
        let alt = Some("a row query without terminal/summarize");
        if !order_by.is_empty() {
            return Err(refuse_op("order_by", WireDelivery::Answer, alt));
        }
        if select.is_some() {
            return Err(refuse_op("select", WireDelivery::Answer, alt));
        }
        if *distinct {
            return Err(refuse_op("distinct", WireDelivery::Answer, alt));
        }
        if aggregates.is_some() {
            return Err(refuse_op(
                "aggregates",
                WireDelivery::Answer,
                Some("summarize or group_by"),
            ));
        }
        if skip.is_some() {
            return Err(refuse_op("skip", WireDelivery::Answer, alt));
        }
        if take.is_some() {
            return Err(refuse_op("take", WireDelivery::Answer, alt));
        }
        if cursor.is_some() {
            return Err(refuse_op("cursor", WireDelivery::Answer, Some("execute_seek_sync")));
        }
        return Ok(());
    }

    if group_by.is_some() {
        if select.is_some() {
            return Err(refuse_op(
                "select",
                WireDelivery::Answer,
                Some("group_by keys and aggregates"),
            ));
        }
        if *distinct {
            return Err(refuse_op(
                "distinct",
                WireDelivery::Answer,
                Some("group_by without distinct"),
            ));
        }
        if cursor.is_some() {
            return Err(refuse_op(
                "cursor",
                WireDelivery::Answer,
                Some("skip/take with group_by"),
            ));
        }
        return Ok(());
    }

    if aggregates.is_some() {
        return Err(refuse_op(
            "aggregates",
            WireDelivery::Answer,
            Some("group_by with aggregates, or summarize"),
        ));
    }
    Ok(())
}

/// Exhaustively validates all [`WireQuery`] fields for [`WireDelivery::KeyedSnapshot`].
pub(crate) fn validate_keyed_snapshot_delivery(wire: &WireQuery) -> Result<(), WireError> {
    let WireQuery {
        filter: _,
        order_by,
        select: _,
        distinct,
        terminal,
        summarize,
        group_by,
        aggregates,
        skip,
        take,
        cursor,
    } = wire;
    if !order_by.is_empty() {
        return Err(refuse_op(
            "order_by",
            WireDelivery::KeyedSnapshot,
            Some("execute_sync / answer_sync for ordered snapshots"),
        ));
    }
    if *distinct {
        return Err(refuse_op(
            "distinct",
            WireDelivery::KeyedSnapshot,
            Some("answer_sync for distinct projections"),
        ));
    }
    if terminal.is_some() {
        return Err(refuse_op(
            "terminal",
            WireDelivery::KeyedSnapshot,
            Some("watch_on for scalar refreshes, or answer_sync"),
        ));
    }
    if summarize.is_some() {
        return Err(refuse_op(
            "summarize",
            WireDelivery::KeyedSnapshot,
            Some("watch_on for summary refreshes, or answer_sync"),
        ));
    }
    if group_by.is_some() {
        return Err(refuse_op(
            "group_by",
            WireDelivery::KeyedSnapshot,
            Some("answer_sync for grouped results"),
        ));
    }
    if aggregates.is_some() {
        return Err(refuse_op(
            "aggregates",
            WireDelivery::KeyedSnapshot,
            Some("group_by with answer_sync"),
        ));
    }
    if skip.is_some() {
        return Err(refuse_op(
            "skip",
            WireDelivery::KeyedSnapshot,
            Some("execute_sync for windowed reads"),
        ));
    }
    if take.is_some() {
        return Err(refuse_op(
            "take",
            WireDelivery::KeyedSnapshot,
            Some("max_rows snapshot capacity budget"),
        ));
    }
    if cursor.is_some() {
        return Err(refuse_op(
            "cursor",
            WireDelivery::KeyedSnapshot,
            Some("execute_seek_sync for cursor pagination"),
        ));
    }
    Ok(())
}

/// Validates that `schema` has declared keys and every key column is selected, permitted, and
/// unmasked under `rec` / `bound`. Authorizes and records all required key columns before
/// reporting `EmptyProjection` or `MissingKeyColumn`, and never injects a hidden or unselected
/// key column.
pub(crate) fn resolve_keyed_projection(
    schema: &'static Schema,
    select: Option<&[String]>,
    rec: &mut DemandRecorder<'_>,
    bound: Option<&dyn ColumnAccess>,
) -> Result<(Vec<FieldId>, Vec<&'static ColumnDef>, Vec<usize>), WireError> {
    if schema.key.is_empty() {
        return Err(WireError::MissingKeyColumn {
            field: "<key>".into(),
            reason: "entity declares no key columns",
        });
    }
    // Preserve grant-denial precedence on all required key columns before checking projection
    // emptiness or missing explicit key components.
    for &key_fid in schema.key {
        let key_col = schema.col(key_fid);
        let demand = WireColumnDemand {
            col: key_col,
            usages: PROJECT_ONLY_USAGES,
            veil_refusal: None,
        };
        if let Some(access) = bound {
            check_wire_demand(demand, access)?;
        }
        rec.require(demand)?;
    }
    let (ids, columns) = resolve_projection(schema, select, rec, bound)?;
    let mut key_positions = Vec::with_capacity(schema.key.len());
    for &key_fid in schema.key {
        let key_col = schema.col(key_fid);
        let key_name = key_col.path.join(".");
        let Some(pos) = ids.iter().position(|&fid| fid == key_fid) else {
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
        if let Some(access) = bound {
            check_wire_demand(veil_demand, access)?;
        }
        rec.require(veil_demand)?;
        key_positions.push(pos);
    }
    Ok((ids, columns, key_positions))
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

#[allow(clippy::type_complexity)]
pub(crate) fn resolve_distinct_specs(
    schema: &'static Schema,
    wire: &WireQuery,
    rec: &mut DemandRecorder<'_>,
    limits: WireLimits,
) -> Result<(Vec<FieldId>, Vec<&'static ColumnDef>, Vec<(usize, SortDir)>, usize), WireError> {
    if wire.cursor.is_some() {
        return Err(WireError::InvalidCursor(
            "distinct cannot be combined with cursor pagination".into(),
        ));
    }
    let grants = rec.grants();
    let (ids, columns) = match wire.select.as_deref() {
        Some(fields) => resolve_projection(schema, Some(fields), rec, None)?,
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
                let field = spec.field.as_deref().ok_or_else(|| WireError::TypeMismatch {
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
    rec: &mut DemandRecorder<'_>,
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
        let (fid, col) = lookup_column(schema, name)?;
        rec.require(WireColumnDemand {
            col,
            usages: GROUP_KEY_USAGES,
            veil_refusal: Some(VeilRefusal::AccessDenied(
                ColumnUsage::Filter,
                "veiled columns cannot be used as group_by keys",
            )),
        })?;
        if key_ids.contains(&fid) {
            return Err(WireError::DuplicateProjection(name.clone()));
        }
        key_ids.push(fid);
        out_names.push(name.clone());
    }

    let (agg_names, aggs) = match &wire.aggregates {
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

