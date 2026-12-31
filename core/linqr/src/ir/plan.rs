use super::*;

// ============================================================================
// Ordered logical stages, `OrderState` and `Plan`
// ============================================================================

/// One key expression and sort direction within a [`LogicalStage::Sort`] or [`GroupWindowSpec`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SortSpec {
    /// Expression producing the sort key.
    pub expr: ExprId,
    /// Ascending or descending sort direction.
    pub dir: SortDir,
}

/// How a plan or diagnostic uses an input column. Access decisions belong to the binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ColumnUsage {
    /// Read inside a filter predicate.
    Filter,
    /// Read as a sort, grouping, or partition key.
    Sort,
    /// Read for row projection or aggregate output.
    Project,
    /// Value included in a resumable cursor, independent of row presentation.
    Cursor,
    /// Referenced in query explanation or diagnostics.
    Explain,
}

/// One ordered logical pipeline stage in a [`LogicalPlan`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogicalStage {
    /// Retains rows for which the boolean expression evaluates to `true`.
    Filter(ExprId),
    /// Stably orders surviving rows by one or more [`SortSpec`] keys.
    Sort(Vec<SortSpec>),
    /// Discards the first `usize` surviving rows.
    Skip(usize),
    /// Retains at most `usize` surviving rows.
    Take(usize),
    /// Partitions rows by key and folds each partition into group slots.
    Group(GroupSpec),
    /// Partitions rows by key, optionally sorts each partition, and slices a per-group window.
    GroupWindow(GroupWindowSpec),
    /// Enriches every surviving row with partition/order-based analytic window functions.
    Analytic(AnalyticSpec),
}

impl LogicalStage {
    /// Copy this stage and its operands together when lowering a completed plan.
    pub fn import_into(&self, dst: &mut PlanArena, src: &PlanArena) -> Self {
        self.remap(0, &mut |id| dst.import_expr(src, id))
    }

    fn remap(&self, offset: u16, map: &mut impl FnMut(ExprId) -> ExprId) -> Self {
        match self {
            Self::Filter(expr) => Self::Filter(map(*expr)),
            Self::Sort(keys) => Self::Sort(
                keys.iter()
                    .map(|key| SortSpec {
                        expr: map(key.expr),
                        dir: key.dir,
                    })
                    .collect(),
            ),
            Self::Skip(n) => Self::Skip(*n),
            Self::Take(n) => Self::Take(*n),
            Self::Group(spec) => Self::Group(spec.remap(offset, map)),
            Self::GroupWindow(spec) => Self::GroupWindow(spec.remap(map)),
            Self::Analytic(spec) => Self::Analytic(spec.remap(offset, map)),
        }
    }

    /// A failing expression observes its input order through the first error.
    pub fn checked(&self, arena: &PlanArena) -> bool {
        match self {
            Self::Filter(id) => arena.can_error(*id),
            Self::Sort(keys) => keys.iter().any(|k| arena.can_error(k.expr)),
            Self::Group(group) => group.can_error(arena),
            Self::GroupWindow(window) => window.can_error(arena),
            Self::Analytic(analytic) => analytic.can_error(arena),
            Self::Skip(_) | Self::Take(_) => false,
        }
    }

    /// Prefix whose stable sorts are observable even when the terminal ignores order.
    /// Stage indices are retained across intervening operations such as joins.
    pub fn ordered_prefix<'a>(
        arena: &PlanArena,
        stages: impl Iterator<Item = (usize, &'a Self)>,
    ) -> usize {
        let mut through = 0;
        let mut pending_check = false;
        for (i, stage) in stages {
            // A sort after a checked filter is a real materialization boundary,
            // even when the terminal does not otherwise observe its order.
            if stage.checked(arena)
                || matches!(
                    stage,
                    Self::Skip(1..) | Self::Take(_) | Self::GroupWindow(_) | Self::Analytic(_)
                )
                || (pending_check && matches!(stage, Self::Sort(_)))
            {
                through = i + 1;
            }
            match stage {
                Self::Filter(_) => pending_check |= stage.checked(arena),
                Self::Sort(_) | Self::Group(_) | Self::GroupWindow(_) | Self::Analytic(_) => {
                    pending_check = false
                }
                _ => {}
            }
        }
        through
    }
}

/// First-class semantic ordering state of a pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderState {
    /// Unordered multiset: a source that promises no row order.
    UnorderedBag,
    /// Sorted by non-unique columns; the relative order of ties is unspecified.
    PartialOrder,
    /// Sorted by keys including a unique key (`Schema::key`), or a sequence with a fixed order.
    TotalOrder,
}

/// Statically guaranteed filter-only mode: no sort, window, or projection stages exist.
#[derive(Clone, Copy, Debug)]
pub struct Predicate;
/// Identity queries can yield references into their source.
#[derive(Clone, Copy, Debug)]
pub struct WholeRow;
/// A projection computes its own result values.
#[derive(Clone, Copy, Debug)]
pub struct Projected;

/// Modes whose output is the un-projected entity `T` (borrowing `&'a T` from slice sources).
pub trait WholeRowMode {}
impl WholeRowMode for Predicate {}
impl WholeRowMode for WholeRow {}

/// A statically guaranteed filter-only plan over `T`.
pub type Rule<T> = Plan<T, T, Predicate>;

/// A change between two visible answers. See [`Delta::matching`] and [`Delta::between`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Delta<R> {
    /// A row was absent before and is now visible.
    Entered(R),
    /// A row remained visible with a changed value.
    Modified {
        /// Previously visible value.
        before: R,
        /// Newly visible value.
        after: R,
    },
    /// A previously visible row is no longer present or no longer matches.
    Exited(R),
}

impl<R> Delta<R> {
    /// Compare the answers after membership and presentation. Equal answers
    /// and two absences are silent.
    pub fn between(before: Option<R>, after: Option<R>) -> Option<Self>
    where
        R: PartialEq,
    {
        Self::try_between(before, after, |a, b| {
            Ok::<_, std::convert::Infallible>(a == b)
        })
        .unwrap_or_else(|never| match never {})
    }

    /// Compare whole rows that match `rule`, including every queryable field.
    /// For a permitted projection, use the selection's `change` instead. Only
    /// the selection knows which fields and rows this listener can see.
    pub fn matching<T: Queryable>(
        rule: &Rule<T>,
        before: Option<R>,
        after: Option<R>,
    ) -> Result<Option<Self>, EvalError>
    where
        R: std::borrow::Borrow<T>,
    {
        let (before, after) = rule.members(before, after)?;
        Self::try_between(before, after, |a, b| {
            let (a, b) = (a.borrow(), b.borrow());
            let mut equal = true;
            for i in 0..T::LEAVES {
                let fid = FieldId(i as u16);
                let lhs = a.field_scalar(fid).checked()?;
                let rhs = b.field_scalar(fid).checked()?;
                if lhs != rhs {
                    equal = false;
                }
            }
            Ok(equal)
        })
    }

    fn try_between<E>(
        before: Option<R>,
        after: Option<R>,
        equal: impl FnOnce(&R, &R) -> Result<bool, E>,
    ) -> Result<Option<Self>, E> {
        Ok(match (before, after) {
            (None, Some(row)) => Some(Self::Entered(row)),
            (Some(row), None) => Some(Self::Exited(row)),
            (Some(before), Some(after)) if !equal(&before, &after)? => {
                Some(Self::Modified { before, after })
            }
            _ => None,
        })
    }

    /// Transform the sides of an already decided change, preserving its kind.
    pub fn map<U>(self, mut f: impl FnMut(R) -> U) -> Delta<U> {
        match self {
            Self::Entered(row) => Delta::Entered(f(row)),
            Self::Exited(row) => Delta::Exited(f(row)),
            Self::Modified { before, after } => Delta::Modified {
                before: f(before),
                after: f(after),
            },
        }
    }
}

/// A dynamically-typed row of [`Scalar`] values produced by [`Plan::select_fields`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ScalarRow(pub Vec<Scalar>);

impl ScalarRow {
    /// Wraps a vector of column [`Scalar`] values as a [`ScalarRow`].
    pub fn new(values: Vec<Scalar>) -> Self {
        Self(values)
    }
    /// Returns the number of columns in this row.
    pub fn len(&self) -> usize {
        self.0.len()
    }
    /// Returns `true` if this row has zero columns.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    /// Borrows the underlying slice of [`Scalar`] column values.
    pub fn as_slice(&self) -> &[Scalar] {
        &self.0
    }
    /// Consumes `self` and returns the underlying `Vec<Scalar>`.
    pub fn into_vec(self) -> Vec<Scalar> {
        self.0
    }
    /// Returns a reference to the column value at `index`, if in bounds.
    pub fn get(&self, index: usize) -> Option<&Scalar> {
        self.0.get(index)
    }
}

impl std::ops::Index<usize> for ScalarRow {
    type Output = Scalar;
    fn index(&self, index: usize) -> &Self::Output {
        &self.0[index]
    }
}

impl IntoIterator for ScalarRow {
    type Item = Scalar;
    type IntoIter = std::vec::IntoIter<Scalar>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a> IntoIterator for &'a ScalarRow {
    type Item = &'a Scalar;
    type IntoIter = std::slice::Iter<'a, Scalar>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl FromRow for ScalarRow {
    const WIDTH: usize = 0;
    fn try_from_row(it: &mut dyn Iterator<Item = Scalar>) -> Result<Self, DecodeError> {
        Ok(Self(it.collect()))
    }
    fn take_row(values: &mut Vec<Scalar>) -> Result<Self, DecodeError> {
        Ok(Self(std::mem::take(values)))
    }
}

/// A reusable specification, including the type and ownership of its output.
pub struct Plan<T: Queryable, Out = T, Mode = WholeRow> {
    pub(crate) logical: LogicalPlan<T>,
    output: PhantomData<fn() -> (Out, Mode)>,
}

impl<T: Queryable, O, M> Clone for Plan<T, O, M> {
    fn clone(&self) -> Self {
        Self::from_logical(self.logical.clone())
    }
}
impl<T: Queryable, O, M> From<Plan<T, O, M>> for LogicalPlan<T> {
    fn from(plan: Plan<T, O, M>) -> Self {
        plan.logical
    }
}
impl<T: Queryable> AsRef<LogicalPlan<T>> for LogicalPlan<T> {
    fn as_ref(&self) -> &Self {
        self
    }
}
impl<T: Queryable, O, M> AsRef<LogicalPlan<T>> for Plan<T, O, M> {
    fn as_ref(&self) -> &LogicalPlan<T> {
        &self.logical
    }
}
impl<T: Queryable, O, M> std::ops::Deref for Plan<T, O, M> {
    type Target = LogicalPlan<T>;
    fn deref(&self) -> &Self::Target {
        &self.logical
    }
}
impl<T: Queryable, O, M> fmt::Debug for Plan<T, O, M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.logical.fmt(f)
    }
}
impl<T: Queryable, O, M> Plan<T, O, M> {
    pub(crate) fn from_logical(logical: LogicalPlan<T>) -> Self {
        Self {
            logical,
            output: PhantomData,
        }
    }
}
impl<T: Queryable, O: Queryable, M> Plan<T, O, M> {
    /// Import the completed prefix under the current projection. Group slots
    /// and the stages that produce them move by the same generation offset.
    pub(crate) fn append_logical(mut self, other: &LogicalPlan<O>) -> LogicalPlan<T> {
        // The terminal belongs to the whole question even when the prefix
        // refused capture. Only completed expressions can cross that boundary.
        let mut reduction = other.reduction.clone();
        if self.capture_error().is_none() {
            let plan = self.logical.data_mut();
            let start = plan.stages.len();
            let gen_offset = plan
                .stages
                .iter()
                .filter_map(|s| match s {
                    LogicalStage::Group(spec) => Some(spec.generation + 1),
                    LogicalStage::Analytic(spec) => Some(spec.generation + 1),
                    _ => None,
                })
                .max()
                .unwrap_or(0);
            let mut import = |id| {
                plan.arena.import_mapped_shifted(
                    other.arena(),
                    id,
                    FieldMap::Projection(&plan.projections),
                    gen_offset,
                )
            };
            for stage in other.stages() {
                plan.stages.push(stage.remap(gen_offset, &mut import));
            }
            plan.cursor_keys
                .extend(other.cursor_keys().iter().copied().map(&mut import));
            if let Snapshot::Built(data) = &other.snapshot {
                plan.cursor_requires_entity_key |= data.cursor_requires_entity_key;
                plan.cursor_stage = plan
                    .cursor_stage
                    .or(data.cursor_stage.map(|index| start + index));
            }
            if let crate::question::Reduction::Measures(ops) = &mut reduction {
                ops.remap(&mut import);
            }
            if !other.projections().is_empty() {
                plan.projections = other.projections().iter().copied().map(import).collect();
            }
            // Column checks must see the same completed stages as a directly bound plan.
            if let Some(error) = other.capture_error() {
                plan.arena.refuse(error);
            }
        } else if let crate::question::Reduction::Measures(ops) = &mut reduction {
            *ops = crate::question::Operations::build(|_| {});
        }
        self.logical.reduction = reduction;
        self.logical
    }
}
/// Dynamic aggregate specification over entity leaf fields (used by dynamic wire/analytics builders).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldAggregate {
    /// Row count (`u64`).
    Count,
    /// Checked sum of the given numeric column.
    Sum(FieldId),
    /// Arithmetic mean of the given numeric column (`Option<f64>`).
    Avg(FieldId),
    /// Minimum non-null value of the given column.
    Min(FieldId),
    /// Maximum non-null value of the given column.
    Max(FieldId),
}

fn validate_field_agg<T: Queryable>(
    arena: &mut PlanArena,
    agg: FieldAggregate,
) -> Result<AggregateOp, DecodeError> {
    let check_fid = |fid: FieldId| -> Result<(), DecodeError> {
        if usize::from(fid.0) >= T::LEAVES {
            return Err(DecodeError::new(format!(
                "field index {} is out of range for {} ({} columns)",
                fid.0,
                T::NAME,
                T::LEAVES
            )));
        }
        Ok(())
    };
    Ok(match agg {
        FieldAggregate::Count => AggregateOp::Count,
        FieldAggregate::Sum(fid) => {
            check_fid(fid)?;
            let expr = arena.intern(ExprNode::Field(fid));
            let total = arena.ty(expr).kind;
            if !matches!(
                total,
                ValueKind::I64
                    | ValueKind::U64
                    | ValueKind::F64
                    | ValueKind::Decimal
                    | ValueKind::Duration
            ) {
                return Err(DecodeError::new(format!(
                    "sum requires a numeric column, got {total:?}"
                )));
            }
            AggregateOp::Sum { expr, total }
        }
        FieldAggregate::Avg(fid) => {
            check_fid(fid)?;
            let expr = arena.intern(ExprNode::Field(fid));
            let kind = arena.ty(expr).kind;
            if !matches!(
                kind,
                ValueKind::I64 | ValueKind::U64 | ValueKind::F64 | ValueKind::Decimal
            ) {
                return Err(DecodeError::new(format!(
                    "avg requires a numeric column, got {kind:?}"
                )));
            }
            AggregateOp::Avg { expr }
        }
        FieldAggregate::Min(fid) => {
            check_fid(fid)?;
            let expr = arena.intern(ExprNode::Field(fid));
            let kind = arena.ty(expr).kind;
            if matches!(kind, ValueKind::Vector(_) | ValueKind::Array(_)) {
                return Err(DecodeError::new(format!(
                    "min requires an ordered column, got {kind:?}"
                )));
            }
            AggregateOp::Min { expr }
        }
        FieldAggregate::Max(fid) => {
            check_fid(fid)?;
            let expr = arena.intern(ExprNode::Field(fid));
            let kind = arena.ty(expr).kind;
            if matches!(kind, ValueKind::Vector(_) | ValueKind::Array(_)) {
                return Err(DecodeError::new(format!(
                    "max requires an ordered column, got {kind:?}"
                )));
            }
            AggregateOp::Max { expr }
        }
    })
}

impl<T: Queryable, M: WholeRowMode> Plan<T, T, M> {
    /// Projects a runtime-selected list of leaf `FieldId`s into [`ScalarRow`] outputs.
    pub fn select_fields(
        mut self,
        fields: &[FieldId],
    ) -> Result<Plan<T, ScalarRow, Projected>, DecodeError> {
        if fields.is_empty() {
            return Err(DecodeError::new(
                "select_fields requires at least one column",
            ));
        }
        for &fid in fields {
            if usize::from(fid.0) >= T::LEAVES {
                return Err(DecodeError::new(format!(
                    "field index {} is out of range for {} ({} columns)",
                    fid.0,
                    T::NAME,
                    T::LEAVES
                )));
            }
        }
        if self.logical.capture_error().is_some() {
            return Ok(Plan::from_logical(self.logical));
        }
        let data = self.logical.data_mut();
        let projections = fields
            .iter()
            .map(|&fid| data.arena.intern(ExprNode::Field(fid)))
            .collect();
        data.projections = projections;
        Ok(Plan::from_logical(self.logical))
    }

    /// Computes runtime-selected whole-query aggregate measures into a single [`ScalarRow`].
    pub fn aggregate_fields(
        mut self,
        aggs: &[FieldAggregate],
    ) -> Result<crate::Question<T, crate::question::Measures<ScalarRow>>, DecodeError> {
        if aggs.is_empty() {
            return Err(DecodeError::new(
                "aggregate_fields requires at least one aggregate",
            ));
        }
        let mut built = Vec::with_capacity(aggs.len());
        if self.logical.capture_error().is_none() {
            let data = self.logical.data_mut();
            for &agg in aggs {
                built.push(validate_field_agg::<T>(&mut data.arena, agg)?);
            }
        }
        let ops = crate::question::Operations::build(|out| {
            for op in built {
                out(op);
            }
        });
        Ok(crate::Question::reduce(self.logical, ops))
    }

    /// Groups by runtime-selected leaf `FieldId`s and computes `aggs`, yielding one [`ScalarRow`]
    /// per group with columns `[keys..., aggs...]`, optionally ordered by `(slot_index, SortDir)`.
    pub fn group_by_fields(
        mut self,
        keys: &[FieldId],
        aggs: &[FieldAggregate],
        order: &[(usize, SortDir)],
    ) -> Result<Plan<T, ScalarRow, Projected>, DecodeError> {
        if keys.is_empty() || keys.len() > 8 {
            return Err(DecodeError::new(
                "group_by_fields requires between 1 and 8 key columns",
            ));
        }
        let schema = T::schema();
        for &fid in keys {
            if usize::from(fid.0) >= T::LEAVES {
                return Err(DecodeError::new(format!(
                    "field index {} is out of range for {} ({} columns)",
                    fid.0,
                    T::NAME,
                    T::LEAVES
                )));
            }
            if matches!(schema.col(fid).ty, ColType::Array(_)) {
                return Err(DecodeError::new(
                    "group_by_fields keys cannot be array columns",
                ));
            }
        }
        let total_slots = keys.len() + aggs.len();
        for &(slot_idx, _) in order {
            if slot_idx >= total_slots {
                return Err(DecodeError::new(format!(
                    "group sort slot {slot_idx} is out of range ({total_slots} slots)"
                )));
            }
        }
        if self.logical.capture_error().is_some() {
            return Ok(Plan::from_logical(self.logical));
        }
        let data = self.logical.data_mut();
        let key_exprs: Vec<ExprId> = keys
            .iter()
            .map(|&fid| data.arena.intern(ExprNode::Field(fid)))
            .collect();
        let mut slots = Vec::with_capacity(total_slots);
        for i in 0..key_exprs.len() {
            slots.push(GroupSlot::Key(i));
        }
        for &agg in aggs {
            let op = validate_field_agg::<T>(&mut data.arena, agg)?;
            slots.push(GroupSlot::Aggregate(op));
        }

        crate::group::append_slots(&mut self.logical, key_exprs, slots, aggs.is_empty());
        if !order.is_empty() {
            let data = self.logical.data_mut();
            let sort_specs = order
                .iter()
                .map(|&(slot_idx, dir)| SortSpec {
                    expr: data.projections[slot_idx],
                    dir,
                })
                .collect();
            data.stages.push(LogicalStage::Sort(sort_specs));
        }
        Ok(Plan::from_logical(self.logical))
    }

    /// Partitions rows by runtime-selected leaf `keys`, orders each partition by `order`,
    /// skips `skip` rows per partition, and retains at most `take` rows per partition.
    pub fn group_window_fields(
        mut self,
        keys: &[FieldId],
        order: &[(FieldId, SortDir)],
        skip: usize,
        take: usize,
    ) -> Result<Plan<T>, DecodeError> {
        if keys.is_empty() || keys.len() > 8 {
            return Err(DecodeError::new(
                "group_window_fields requires between 1 and 8 partition key columns",
            ));
        }
        if order.is_empty() {
            return Err(DecodeError::new(
                "group_window_fields requires at least one sort column",
            ));
        }
        let schema = T::schema();
        for &fid in keys {
            if usize::from(fid.0) >= T::LEAVES {
                return Err(DecodeError::new(format!(
                    "field index {} is out of range for {} ({} columns)",
                    fid.0,
                    T::NAME,
                    T::LEAVES
                )));
            }
            if matches!(
                schema.col(fid).ty,
                ColType::F64 | ColType::Vector(_) | ColType::Array(_)
            ) {
                return Err(DecodeError::new(
                    "group_window_fields partition keys cannot be float, vector, or array columns",
                ));
            }
        }
        for &(fid, _) in order {
            if usize::from(fid.0) >= T::LEAVES {
                return Err(DecodeError::new(format!(
                    "field index {} is out of range for {} ({} columns)",
                    fid.0,
                    T::NAME,
                    T::LEAVES
                )));
            }
            if matches!(schema.col(fid).ty, ColType::Vector(_) | ColType::Array(_)) {
                return Err(DecodeError::new(
                    "group_window_fields sort keys cannot be vector or array columns",
                ));
            }
        }
        if self.logical.capture_error().is_some() {
            return Ok(Plan::from_logical(self.logical));
        }
        let data = self.logical.data_mut();
        let key_exprs = keys
            .iter()
            .map(|&fid| data.arena.intern(ExprNode::Field(fid)))
            .collect();
        let order_specs = order
            .iter()
            .map(|&(fid, dir)| SortSpec {
                expr: data.arena.intern(ExprNode::Field(fid)),
                dir,
            })
            .collect();
        data.stages.push(LogicalStage::GroupWindow(GroupWindowSpec {
            keys: key_exprs,
            order: order_specs,
            skip,
            take: Some(take),
        }));
        Ok(Plan::from_logical(self.logical))
    }
}
impl<T: Queryable> Default for Plan<T> {
    fn default() -> Self {
        Self::new()
    }
}
impl<T: Queryable> Plan<T> {
    /// Creates an empty whole-row [`Plan`] with no stages or projections.
    pub fn new() -> Self {
        Self::from_logical(LogicalPlan {
            reduction: crate::question::Reduction::Rows,
            snapshot: Snapshot::Inline {
                filter: None,
                tree: OnceLock::new(),
            },
        })
    }
}
impl<T: Queryable> Default for Rule<T> {
    fn default() -> Self {
        Self::empty()
    }
}
impl<T: Queryable> Rule<T> {
    /// Creates an unconstrained [`Rule`] matching every row.
    pub fn empty() -> Self {
        Self::from_logical(Plan::new().logical)
    }
    /// A refused predicate can have zero stages and must still fail on execution.
    pub(crate) fn is_identity(&self) -> bool {
        match &self.logical.snapshot {
            Snapshot::Inline { filter, .. } => filter.is_none(),
            Snapshot::Built(data) => data.stages.is_empty() && data.arena.capture_error().is_none(),
        }
    }
}
impl<T: Queryable> From<Rule<T>> for Plan<T> {
    fn from(filter: Rule<T>) -> Self {
        Self::from_logical(filter.logical)
    }
}
/// Origin of a projected leaf, in the order emitted by either projection frontend.
/// The same output type can be bound to different inputs on different plans.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColumnOrigin {
    /// An unmodified input leaf. Its opaque notes are on `schema.col(field)`.
    Direct {
        /// Original input schema, including for a joined projection.
        schema: &'static Schema,
        /// Leaf index relative to that schema.
        field: FieldId,
    },
    /// An operator, group output or literal. Use [`LogicalPlan::visit_projection_sources`]
    /// to inspect its operands without assigning them to the result.
    Derived,
}

/// Read-only query instructions passed to evaluators and compilers.
/// Clones share an immutable snapshot. Extending a shared query creates a new snapshot.
pub struct LogicalPlan<T: Queryable> {
    pub(super) snapshot: Snapshot<T>,
    // Keep terminal demand outside the shared snapshot, so a saved predicate
    // can answer different questions without copying its arena.
    pub(crate) reduction: crate::question::Reduction,
}

pub(super) enum Snapshot<T: Queryable> {
    Built(Arc<PlanData<T>>),
    Inline {
        filter: Option<KnownExpr>,
        // Build the tree when an inspector or another handle needs it.
        tree: OnceLock<Arc<PlanData<T>>>,
    },
}

pub(crate) struct PlanData<T: Queryable> {
    pub(crate) arena: PlanArena,
    pub(crate) stages: Vec<LogicalStage>,
    pub(crate) projections: Vec<ExprId>,
    // Key expressions consumed by bounded cursor windows, independent of the final output.
    pub(crate) cursor_keys: Vec<ExprId>,
    // Preserve the proof at the cursor window. Later stages may change the row domain.
    pub(crate) cursor_requires_entity_key: bool,
    // The stage that resumes after a cursor's position. It compares the cursor keys and
    // nothing else, so it is a use of the cursor and not a filter the caller wrote.
    pub(crate) cursor_stage: Option<usize>,
    // Provider-only plans and one-shot predicates never allocate collection execution state.
    local: OnceLock<Box<crate::collections::prepared::Recipe<T>>>,
}

impl<T: Queryable> Clone for LogicalPlan<T> {
    fn clone(&self) -> Self {
        let snapshot = match &self.snapshot {
            Snapshot::Built(data) => Snapshot::Built(data.clone()),
            Snapshot::Inline { filter, tree } => {
                // Copy the compact expression without forcing arena construction.
                Snapshot::Inline {
                    filter: *filter,
                    tree: tree.clone(),
                }
            }
        };
        Self {
            snapshot,
            reduction: self.reduction.clone(),
        }
    }
}

impl<T: Queryable> Clone for PlanData<T> {
    fn clone(&self) -> Self {
        Self {
            arena: self.arena.clone(),
            stages: self.stages.clone(),
            projections: self.projections.clone(),
            cursor_keys: self.cursor_keys.clone(),
            cursor_requires_entity_key: self.cursor_requires_entity_key,
            cursor_stage: self.cursor_stage,
            local: OnceLock::new(),
        }
    }
}

// `fmt::Debug` is redacted by construction: it never prints parameter values, which may hold PII.
impl<T: Queryable> fmt::Debug for LogicalPlan<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Plan")
            .field("stages", &self.data().stages.len())
            .field(
                "params",
                &format!("[REDACTED; {} bound]", self.data().arena.params.len()),
            )
            .finish()
    }
}

/// Borrowed evidence that capture succeeded. Only a valid snapshot can bind a recipe.
pub struct PreparedPlan<'a, T: Queryable>(&'a LogicalPlan<T>);

impl<'a, T: Queryable> PreparedPlan<'a, T> {
    /// Returns the validated [`LogicalPlan`] wrapped by this handle.
    pub fn plan(&self) -> &'a LogicalPlan<T> {
        self.0
    }

    /// A fresh destination for the fully composed expressions of this snapshot.
    /// Normalization happens during import, without copying an intermediate plan.
    pub fn execution_arena(&self) -> PlanArena {
        PlanArena::for_execution(self.0.schema())
    }

    /// Earlier sorts observed by windows or checked work in this plan.
    pub(crate) fn ordered_prefix(&self) -> usize {
        LogicalStage::ordered_prefix(self.0.arena(), self.0.stages().iter().enumerate())
    }

    pub(crate) fn recipe(&self) -> &'a crate::collections::prepared::Recipe<T> {
        self.0
            .data()
            .local
            .get_or_init(|| Box::new(crate::collections::prepared::Recipe::bind(self)))
    }
}

impl From<CaptureError> for EvalError {
    fn from(error: CaptureError) -> Self {
        Self::Capture(error)
    }
}

impl<T: Queryable> LogicalPlan<T> {
    /// Returns the static [`Schema`] of entity `T`.
    pub fn schema(&self) -> &'static Schema {
        T::schema()
    }

    /// The first capture refusal, if this query could not build its expressions.
    pub fn capture_error(&self) -> Option<CaptureError> {
        match &self.snapshot {
            Snapshot::Inline { .. } => None,
            Snapshot::Built(data) => data.arena.capture_error(),
        }
    }

    /// Check capture before touching the source, including for an empty input.
    pub fn prepare(&self) -> Result<PreparedPlan<'_, T>, CaptureError> {
        match self.capture_error() {
            Some(error) => Err(error),
            None => Ok(PreparedPlan(self)),
        }
    }

    /// For sources which only need to check capture before opening their input.
    pub fn validate(&self) -> Result<(), EvalError> {
        self.prepare().map(drop).map_err(EvalError::from)
    }

    /// The expression arena the stages and projections refer to.
    pub fn arena(&self) -> &PlanArena {
        &self.data().arena
    }

    /// Projected expressions; empty for a query that yields its entity.
    pub fn projections(&self) -> &[ExprId] {
        match &self.snapshot {
            Snapshot::Inline { .. } => &[],
            Snapshot::Built(data) => &data.projections,
        }
    }

    /// Classify each explicit projection slot without allocating. An entity
    /// selection has no explicit slots, just like [`Self::projections`].
    pub fn projection_origins(&self) -> impl ExactSizeIterator<Item = ColumnOrigin> + '_ {
        self.projections()
            .iter()
            .map(|&id| match self.arena().node(id) {
                ExprNode::Field(f) => {
                    let (schema, field) = T::source_leaf(*f);
                    ColumnOrigin::Direct { schema, field }
                }
                _ => ColumnOrigin::Derived,
            })
    }

    /// Visit the input leaves of one explicit projection slot in expression
    /// order, including repeats. A literal has none. Returns false for a missing slot.
    pub fn visit_projection_sources(
        &self,
        slot: usize,
        mut visit: impl FnMut(&'static Schema, FieldId),
    ) -> bool {
        let Some(&id) = self.projections().get(slot) else {
            return false;
        };
        self.visit_column_expr(id, ColumnUsage::Project, &mut |f, _| {
            let (schema, field) = T::source_leaf(f);
            visit(schema, field);
        });
        true
    }

    /// Keys read by a cursor window even after its output has been reprojected.
    pub fn cursor_keys(&self) -> &[ExprId] {
        match &self.snapshot {
            Snapshot::Inline { .. } => &[],
            Snapshot::Built(data) => &data.cursor_keys,
        }
    }

    /// Whether any prepared cursor depends on uniqueness of the input entity key.
    /// A complete group key establishes its own order even on repeated observations.
    pub fn cursor_requires_entity_key(&self) -> bool {
        matches!(&self.snapshot, Snapshot::Built(data) if data.cursor_requires_entity_key)
    }

    /// Returns the terminal reduction requested for this plan (rows, count, or measures).
    pub fn reduction(&self) -> &crate::question::Reduction {
        &self.reduction
    }

    /// Returns the aggregate measures requested by this plan, or an empty slice for row/count plans.
    pub fn measures(&self) -> &[AggregateOp] {
        match &self.reduction {
            crate::question::Reduction::Measures(ops) => ops.as_slice(),
            _ => &[],
        }
    }

    /// Attach the count requested by a terminal, preserving its input stages.
    pub fn counting(mut self, limit: Option<usize>) -> Self {
        self.reduction = crate::question::Reduction::Count(limit);
        self
    }

    /// Returns the optional upper bound on a count reduction, or `None` if unbounded or not a count.
    pub fn count_limit(&self) -> Option<usize> {
        match self.reduction {
            crate::question::Reduction::Count(limit) => limit,
            _ => None,
        }
    }

    /// Lower a bounded count to the final ordered window for sequential sources.
    /// An engine with a native count bound can consume the reduction directly.
    pub fn into_count_input(mut self) -> Self {
        if let Some(n) = self.count_limit() {
            self.data_mut().stages.push(LogicalStage::Take(n));
        }
        self.reduction = crate::question::Reduction::Rows;
        self
    }

    /// Output expressions a reduction must still evaluate, in output order.
    /// The projection of an unconsumed row is never required.
    pub fn projection_checks(&self) -> impl Iterator<Item = ExprId> + '_ {
        self.projections()
            .iter()
            .copied()
            .filter(|&id| self.checks_output(id))
    }

    fn checks_output(&self, id: ExprId) -> bool {
        self.count_limit() != Some(0) && self.arena().can_error(id)
    }

    /// A reduction consumes checked outputs before its operands. A row
    /// terminal consumes the whole projection.
    pub fn output_expressions(&self) -> impl Iterator<Item = ExprId> + '_ {
        use crate::question::Reduction;
        self.projections()
            .iter()
            .copied()
            .filter(|&id| match self.reduction {
                Reduction::Rows => true,
                Reduction::Measures(_) | Reduction::Count(_) => self.checks_output(id),
            })
            .chain(self.measures().iter().filter_map(|op| op.expr()))
    }

    /// Returns the ordered sequence of [`LogicalStage`]s in this plan.
    pub fn stages(&self) -> &[LogicalStage] {
        &self.data().stages
    }

    /// Returns the bound parameter [`Scalar`] values without redaction (for execution engines).
    pub fn params_unredacted(&self) -> &[Scalar] {
        &self.data().arena.params
    }

    /// Walk source columns in the finished plan. A reference to a group output
    /// inherits its use at the point of reference, including a subsequent sort or filter.
    /// The stage that resumes after a bound cursor reads its keys as `Cursor`.
    pub fn visit_columns(&self, whole_row: bool, mut visit: impl FnMut(FieldId, ColumnUsage)) {
        let mut read = |expr, usage| self.visit_column_expr(expr, usage, &mut visit);
        let cursor_stage = match &self.snapshot {
            Snapshot::Inline { .. } => None,
            Snapshot::Built(data) => data.cursor_stage,
        };
        for (index, stage) in self.stages().iter().enumerate() {
            match stage {
                LogicalStage::Filter(expr) if cursor_stage == Some(index) => {
                    read(*expr, ColumnUsage::Cursor)
                }
                LogicalStage::Filter(expr) => read(*expr, ColumnUsage::Filter),
                LogicalStage::Sort(keys) => {
                    for key in keys {
                        read(key.expr, ColumnUsage::Sort);
                    }
                }
                LogicalStage::Group(spec) => {
                    for &key in &spec.keys {
                        read(key, ColumnUsage::Sort);
                    }
                    for expr in spec.aggregates().filter_map(AggregateOp::expr) {
                        read(expr, ColumnUsage::Project);
                    }
                }
                LogicalStage::GroupWindow(spec) => {
                    for &key in &spec.keys {
                        read(key, ColumnUsage::Sort);
                    }
                    for key in &spec.order {
                        read(key.expr, ColumnUsage::Sort);
                    }
                }
                LogicalStage::Analytic(spec) => {
                    for &key in &spec.partition_by {
                        read(key, ColumnUsage::Sort);
                    }
                    for key in &spec.order_by {
                        read(key.expr, ColumnUsage::Sort);
                    }
                    for slot in &spec.slots {
                        if let Some(expr) = slot.expr() {
                            read(expr, ColumnUsage::Project);
                        }
                    }
                }
                LogicalStage::Skip(_) | LogicalStage::Take(_) => {}
            }
        }
        for &expr in self.cursor_keys() {
            read(expr, ColumnUsage::Cursor);
        }
        for expr in self
            .cursor_keys()
            .iter()
            .copied()
            .chain(self.output_expressions())
        {
            read(expr, ColumnUsage::Project);
        }
        if whole_row
            && matches!(self.reduction, crate::question::Reduction::Rows)
            && self.projections().is_empty()
            && !self.has_group()
        {
            for index in 0..T::LEAVES {
                visit(FieldId(index as u16), ColumnUsage::Project);
            }
        }
    }

    fn visit_column_expr(
        &self,
        expr: ExprId,
        usage: ColumnUsage,
        visit: &mut impl FnMut(FieldId, ColumnUsage),
    ) {
        match self.arena().node(expr) {
            ExprNode::Field(fid) => visit(*fid, usage),
            ExprNode::GroupSlot {
                generation, slot, ..
            } => {
                let operand = self.stages().iter().rev().find_map(|stage| match stage {
                    LogicalStage::Group(g) if g.generation == *generation => {
                        match g.slots.get(usize::from(*slot)) {
                            Some(GroupSlot::Key(k)) => g.keys.get(*k).copied(),
                            Some(GroupSlot::Aggregate(op)) => op.expr(),
                            None => None,
                        }
                    }
                    LogicalStage::Analytic(a) if a.generation == *generation => {
                        a.slots.get(usize::from(*slot)).and_then(|s| s.expr())
                    }
                    _ => None,
                });
                if let Some(id) = operand {
                    self.visit_column_expr(id, usage, visit);
                }
            }
            node => node.visit_children(|id| self.visit_column_expr(id, usage, visit)),
        }
    }

    /// Returns `true` if any stage, cursor key, projection, or measure references column `fid`.
    pub fn mentions(&self, fid: FieldId) -> bool {
        let mut found = false;
        self.visit_columns(false, |field, _| found |= field == fid);
        found
    }

    /// Whether this plan can be composed as a single whole-row predicate.
    pub fn is_filter_only(&self) -> bool {
        if !matches!(self.reduction, crate::question::Reduction::Rows) {
            return false;
        }
        match &self.snapshot {
            Snapshot::Inline { .. } => true,
            Snapshot::Built(data) => {
                data.projections.is_empty()
                    && data
                        .stages
                        .iter()
                        .all(|s| matches!(s, LogicalStage::Filter(_)))
            }
        }
    }

    pub(crate) fn has_window(&self) -> bool {
        self.stages()
            .iter()
            .any(|s| matches!(s, LogicalStage::Skip(_) | LogicalStage::Take(_)))
    }

    /// True if any stage in this plan performs a `group_by` fold or analytic window.
    pub fn has_group(&self) -> bool {
        match &self.snapshot {
            Snapshot::Inline { .. } => false,
            Snapshot::Built(data) => data
                .stages
                .iter()
                .any(|s| matches!(s, LogicalStage::Group(_) | LogicalStage::Analytic(_))),
        }
    }

    /// Leaf `FieldId`s of `T` actually needed to evaluate this plan.
    /// With `projects_whole_row` an unprojected row fetch also reads all source fields.
    /// Counts and measures read only the expressions they need.
    pub fn needed_fields(&self, projects_whole_row: bool) -> Vec<FieldId> {
        let mut fields = Vec::new();
        self.visit_columns(projects_whole_row, |field, _| fields.push(field));
        fields.sort_unstable_by_key(|field| field.0);
        fields.dedup();
        fields
    }

    pub(crate) fn from_known_filter(filter: KnownExpr) -> Self {
        Self {
            reduction: crate::question::Reduction::Rows,
            snapshot: Snapshot::Inline {
                filter: Some(filter),
                tree: OnceLock::new(),
            },
        }
    }

    pub(crate) fn known_filter(&self) -> Option<KnownExpr> {
        match &self.snapshot {
            Snapshot::Inline { filter, .. } => *filter,
            Snapshot::Built(_) => None,
        }
    }

    pub(crate) fn is_empty_plan(&self) -> bool {
        matches!(self.snapshot, Snapshot::Inline { filter: None, .. })
    }

    pub(crate) fn is_shared(&self) -> bool {
        match &self.snapshot {
            Snapshot::Built(data) => Arc::strong_count(data) > 1,
            Snapshot::Inline { tree, .. } => {
                tree.get().is_some_and(|data| Arc::strong_count(data) > 1)
            }
        }
    }

    fn data(&self) -> &PlanData<T> {
        match &self.snapshot {
            Snapshot::Built(data) => data,
            Snapshot::Inline { filter, tree } => {
                tree.get_or_init(|| Arc::new(PlanData::from_filter(*filter)))
            }
        }
    }

    pub(crate) fn data_mut(&mut self) -> &mut PlanData<T> {
        if let Snapshot::Inline { filter, tree } = &mut self.snapshot {
            let data = tree
                .take()
                .unwrap_or_else(|| Arc::new(PlanData::from_filter(*filter)));
            self.snapshot = Snapshot::Built(data);
        }
        let Snapshot::Built(data) = &mut self.snapshot else {
            unreachable!()
        };
        let data = Arc::make_mut(data);
        data.local.take();
        data
    }

    pub(crate) fn field_expr(&mut self, field: FieldId) -> ExprId {
        if let Some(id) = self.arena().existing_field(field) {
            return id;
        }
        self.data_mut().arena.intern(ExprNode::Field(field))
    }
}

/// Uniqueness domain governing when a composite sort key establishes a [`OrderState::TotalOrder`].
#[derive(Clone, Copy, Debug)]
pub enum UniqueDomain<'a> {
    /// Uniqueness determined by the entity's declared primary key columns.
    Entity(&'a [FieldId]),
    /// Uniqueness determined by the grouping keys of a [`GroupSpec`].
    Group(&'a GroupSpec),
}

/// Drops sort keys that cannot change row order (duplicate expressions and keys following the
/// domain's unique key), while retaining fallible expressions so checked arithmetic errors are
/// never optimized away. Returns `(normalized_keys, establishes_unique_order)`.
pub fn normalize_sort_keys_with_uniqueness(
    arena: &PlanArena,
    keys: Vec<SortSpec>,
    domain: &UniqueDomain<'_>,
) -> (Vec<SortSpec>, bool) {
    let mut out: Vec<SortSpec> = Vec::with_capacity(keys.len());
    let mut total = matches!(domain, UniqueDomain::Group(spec) if spec.keys.is_empty());
    let mut covered_keys = match domain {
        UniqueDomain::Entity(key_fields) => vec![false; key_fields.len()],
        UniqueDomain::Group(spec) => vec![false; spec.keys.len()],
    };
    for k in keys {
        let fallible = arena.is_fallible(k.expr);
        if (total || out.iter().any(|o| o.expr == k.expr)) && !fallible {
            continue;
        }
        match domain {
            UniqueDomain::Entity(key_fields) if !key_fields.is_empty() => {
                if let ExprNode::Field(f) = arena.node(k.expr)
                    && let Some(pos) = key_fields.iter().position(|kf| kf == f)
                {
                    covered_keys[pos] = true;
                    if covered_keys.iter().all(|&c| c) {
                        total = true;
                    }
                }
            }
            UniqueDomain::Entity(_) => {}
            UniqueDomain::Group(spec) => {
                if let ExprNode::GroupSlot {
                    generation, slot, ..
                } = arena.node(k.expr)
                    && *generation == spec.generation
                    && let Some(GroupSlot::Key(idx)) = spec.slots.get(*slot as usize)
                {
                    covered_keys[*idx] = true;
                    if covered_keys.iter().all(|&c| c) {
                        total = true;
                    }
                }
            }
        }
        out.push(k);
    }
    (out, total)
}

/// Authoritative ordering summary of a [`LogicalPlan`] from an `initial` source order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectiveOrder {
    /// Resulting semantic [`OrderState`] after all stages in the plan.
    pub state: OrderState,
    /// Inherited composite sort keys in the plan's final row domain (`[primary, ..., tie_breaker]`).
    pub keys: Vec<SortSpec>,
    /// True iff `keys` alone uniquely identify every row in the final row domain.
    pub keys_unique: bool,
    /// True iff any non-zero `Skip` or `Take` ran while `state != OrderState::TotalOrder`.
    pub has_nondeterministic_window: bool,
}

impl<T: Queryable> LogicalPlan<T> {
    /// Computes the authoritative [`EffectiveOrder`] across all stages starting from `initial`.
    pub fn effective_order(&self, initial: OrderState) -> EffectiveOrder {
        self.order_with_domain(initial).0
    }

    pub(crate) fn order_with_domain(
        &self,
        initial: OrderState,
    ) -> (EffectiveOrder, UniqueDomain<'_>) {
        let data = self.data();
        let arena = &data.arena;
        let mut state = initial;
        let mut domain = UniqueDomain::Entity(T::KEY);
        let mut keys: Vec<SortSpec> = Vec::new();
        let mut keys_unique = false;
        let mut has_nondeterministic_window = false;

        for st in &data.stages {
            match st {
                LogicalStage::Group(spec) => {
                    domain = UniqueDomain::Group(spec);
                    keys.clear();
                    keys_unique = spec.keys.is_empty();
                    state = if keys_unique
                        || (initial == OrderState::TotalOrder && state == OrderState::TotalOrder)
                    {
                        OrderState::TotalOrder
                    } else {
                        OrderState::UnorderedBag
                    };
                }
                LogicalStage::GroupWindow(spec) => {
                    let (_, order_unique) =
                        normalize_sort_keys_with_uniqueness(arena, spec.order.clone(), &domain);
                    if (spec.skip > 0 || spec.take.is_some())
                        && !order_unique
                        && state != OrderState::TotalOrder
                    {
                        has_nondeterministic_window = true;
                    }
                    keys.clear();
                    keys_unique = false;
                    state = if initial == OrderState::TotalOrder && state == OrderState::TotalOrder
                    {
                        OrderState::TotalOrder
                    } else {
                        OrderState::UnorderedBag
                    };
                }
                LogicalStage::Analytic(_) => {
                    domain = UniqueDomain::Entity(&[]);
                    keys.clear();
                    keys_unique = false;
                    state = if initial == OrderState::TotalOrder && state == OrderState::TotalOrder
                    {
                        OrderState::TotalOrder
                    } else {
                        OrderState::UnorderedBag
                    };
                }
                LogicalStage::Sort(new_keys) if !new_keys.is_empty() => {
                    let mut merged = new_keys.clone();
                    merged.extend(keys);
                    let (norm, unique) =
                        normalize_sort_keys_with_uniqueness(arena, merged, &domain);
                    keys = norm;
                    keys_unique = unique;
                    state = if unique || state == OrderState::TotalOrder {
                        OrderState::TotalOrder
                    } else {
                        OrderState::PartialOrder
                    };
                }
                LogicalStage::Skip(n) | LogicalStage::Take(n)
                    if *n > 0 && state != OrderState::TotalOrder =>
                {
                    has_nondeterministic_window = true;
                }
                _ => {}
            }
        }

        let order = EffectiveOrder {
            state,
            keys,
            keys_unique,
            has_nondeterministic_window,
        };
        (order, domain)
    }

    /// Computes semantic `OrderState` starting from `initial` (`UnorderedBag` for a source with no row order, `TotalOrder` for a slice).
    pub fn order_state(&self, initial: OrderState) -> OrderState {
        self.effective_order(initial).state
    }

    /// True if `Skip` or `Take` is applied while ordering is not `TotalOrder` (non-deterministic row selection).
    pub fn has_nondeterministic_window(&self, initial: OrderState) -> bool {
        self.effective_order(initial).has_nondeterministic_window
    }
}

impl<T: Queryable> PlanData<T> {
    fn new() -> Self {
        Self {
            arena: PlanArena::for_schema(T::schema()),
            stages: Vec::new(),
            projections: Vec::new(),
            cursor_keys: Vec::new(),
            cursor_requires_entity_key: false,
            cursor_stage: None,
            local: OnceLock::new(),
        }
    }

    fn from_filter(filter: Option<KnownExpr>) -> Self {
        let mut data = Self::new();
        if let Some(filter) = filter {
            let id = filter.lower(&mut data.arena);
            data.stages.push(LogicalStage::Filter(id));
        }
        data
    }
}
