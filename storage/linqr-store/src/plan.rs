//! Shared query translation and execution contracts for LinqR database adapters.
//!
//! The core engine defines what a query means. This module prepares it for a
//! database and provides a reference evaluator to check that translation.
//!
//! 1. [`lower_to_physical`], [`lower_relation_to_physical`] and
//!    [`lower_join_to_physical`] combine compatible stages into blocks and make
//!    inherited ordering explicit. The resulting [`PhysicalTemplate`] carries
//!    parameter types. The values travel separately.
//! 2. An adapter implements [`PlanCompiler`] to turn the template into a native
//!    artifact. [`ArtifactCache`](crate::cache::ArtifactCache) lets executions reuse that artifact.
//! 3. The adapter binds values, executes the request and decodes the answer.
//!    [`StorageError`] preserves both the failure category and the underlying cause.
//!
//! [`eval_fused_rows`] and [`eval_fused_multi_projected`] interpret templates
//! independently of a database. The logical plan types are re-exported here.

pub use linqr::entity::{
    ColType, ColumnDef, DecodeError, EncodeError, FromRow, Queryable, QueryableEnum,
    Schema, SymVal,
};
pub use linqr::ir::*;
pub use linqr::join::*;
pub use linqr::query::{AsyncExecutor, BoxFuture, Collect, Executor, Fetch, LinqSource, Query};
pub use linqr::value::{Date, Decimal, Timestamp, Uuid};

use std::collections::HashSet;
use std::fmt;

/// An adapter's own account of what went wrong: any error type it defines.
pub type Reason = Box<dyn std::error::Error + Send + Sync + 'static>;

/// The outcome of an adapter operation that did not succeed. It is one type for every adapter.
///
/// Match the variant to handle a failure across providers. Use [`reason`](StorageError::reason)
/// to inspect an adapter's own error when the caller knows its type.
///
/// ```
/// use linqr_store::StorageError;
/// use std::io::{Error, ErrorKind};
///
/// let error = StorageError::engine(Error::from(ErrorKind::ConnectionReset));
/// assert_eq!(error.reason::<Error>().unwrap().kind(), ErrorKind::ConnectionReset);
/// ```
///
/// A layer between an adapter and the caller may wrap the adapter's reason in its own error,
/// keeping the original as that error's source.
#[derive(Debug)]
pub enum StorageError {
    /// The adapter cannot express this query, and says so instead of approximating it.
    Unsupported(Reason),
    /// The adapter cannot hold, bind or return this value exactly.
    Value(Reason),
    /// The query itself fails, as it would over a Rust collection (overflow, division by zero).
    Eval(EvalError),
    /// The engine reported a failure.
    Engine(Reason),
}

impl StorageError {
    pub fn unsupported(reason: impl Into<Reason>) -> Self {
        StorageError::Unsupported(reason.into())
    }
    pub fn value(reason: impl Into<Reason>) -> Self {
        StorageError::Value(reason.into())
    }
    pub fn engine(reason: impl Into<Reason>) -> Self {
        StorageError::Engine(reason.into())
    }

    /// True when the adapter declined rather than failed.
    pub fn is_refusal(&self) -> bool {
        matches!(self, StorageError::Unsupported(_) | StorageError::Value(_))
    }

    /// The reason, if it is a `T`. Looks through wrapping errors, so a reason an intermediate
    /// layer wrapped is still found.
    pub fn reason<T: std::error::Error + 'static>(&self) -> Option<&T> {
        let mut next = std::error::Error::source(self);
        while let Some(error) = next {
            if let Some(found) = error.downcast_ref::<T>() {
                return Some(found);
            }
            next = error.source();
        }
        None
    }
}

/// Decode a normalized row after the driver has converted native values to scalars.
pub fn decode_row<Out: FromRow>(row: Vec<Scalar>) -> Result<Out, StorageError> {
    Out::try_from_row(&mut row.into_iter()).map_err(StorageError::engine)
}

/// Decode a result set in order, stopping at the first malformed row.
pub fn decode_rows<Out: FromRow>(rows: Vec<Vec<Scalar>>) -> Result<Vec<Out>, StorageError> {
    rows.into_iter().map(decode_row).collect()
}

impl From<EvalError> for StorageError {
    fn from(e: EvalError) -> Self {
        StorageError::Eval(e)
    }
}
impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StorageError::Unsupported(reason) => {
                write!(f, "the adapter cannot express this query: {reason}")
            }
            StorageError::Value(reason) => {
                write!(f, "the adapter cannot hold this value: {reason}")
            }
            StorageError::Eval(error) => write!(f, "the query failed: {error}"),
            StorageError::Engine(reason) => write!(f, "the engine failed: {reason}"),
        }
    }
}
impl std::error::Error for StorageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StorageError::Unsupported(reason)
            | StorageError::Value(reason)
            | StorageError::Engine(reason) => Some(reason.as_ref()),
            StorageError::Eval(error) => Some(error),
        }
    }
}

/// True if a string value, or a string inside a list, contains a NUL character. Several engines
/// cannot hold one.
pub fn contains_nul(value: &Scalar) -> bool {
    match value {
        Scalar::Str(s) => s.contains('\0'),
        Scalar::List(items) => items.iter().any(contains_nul),
        _ => false,
    }
}

/// The value of an enum whose variant is called `name`, or `None` if it has no such variant.
pub fn enum_value(meta: EnumMeta, name: &str) -> Option<Scalar> {
    meta.rank(name).map(|ord| {
        Scalar::Sym(SymVal {
            ord: ord as u16,
            variants: meta.variants,
        })
    })
}

/// What a query is asked to return, in the terms of a template.
impl From<Fetch> for TerminalDemand {
    fn from(fetch: Fetch) -> Self {
        match fetch {
            Fetch::All => TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
            Fetch::First => TerminalDemand::First(ProjectionShape::AllEntityColumns),
        }
    }
}

// ============================================================================
// Physical template (holds no parameter or relation values) and stage fuser
// ============================================================================

/// Zero-based index into the sidecar `relations: Vec<Meta>` slice produced during multi-relation
/// lowering (`0` = base/leftmost relation, `1..` = semi-joined or joined foreign relations).
/// Carries no table or collection name so [`PhysicalTemplate`] remains value-free and cacheable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RelationSlot(pub u16);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PhysicalOrdering {
    Unordered,
    By(Vec<SortSpec>), // Guaranteed non-empty when `By`
}

/// The shape of a fused window. Each parameter points to an unsigned row count in the
/// execution bindings, including windows on joined inputs and before grouping.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PhysicalWindow {
    Unbounded,
    Empty,
    Take(ParamId),
    Offset {
        skip: ParamId,
        take: Option<ParamId>,
    },
}

impl PhysicalWindow {
    /// Resolve the current request's offset and limit.
    pub fn resolve(self, params: &[Scalar]) -> WindowBounds {
        match self {
            Self::Unbounded => WindowBounds { skip: 0, take: None },
            Self::Empty => WindowBounds { skip: 0, take: Some(0) },
            Self::Take(take) => WindowBounds {
                skip: 0,
                take: Some(window_param(params, take)),
            },
            Self::Offset { skip, take } => WindowBounds {
                skip: window_param(params, skip),
                take: take.map(|id| window_param(params, id)),
            },
        }
    }
}

/// Values of a window for one execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowBounds {
    pub skip: u64,
    pub take: Option<u64>,
}

fn window_param(params: &[Scalar], id: ParamId) -> u64 {
    let Scalar::U64(n) = params[id.0 as usize] else {
        unreachable!("a window parameter is an unsigned row count");
    };
    n
}

fn next_slot(existing: usize, additional: usize) -> Result<ParamId, EvalError> {
    // Shared inputs are individually bounded, but their combined parameter indexes
    // and independent window bindings must also fit the representation.
    if additional == 0 {
        return Ok(ParamId(0));
    }
    if existing.saturating_add(additional) > usize::from(u16::MAX) + 1 {
        return Err(EvalError::Capture(CaptureError::ArenaParameters));
    }
    Ok(ParamId(existing as u16))
}

fn push_window_param(params: &mut Vec<Scalar>, n: usize) -> Result<ParamId, EvalError> {
    // Allocate by position. Equal offsets, limits, and expression values must still
    // have independent slots so their later values can differ without changing the shape.
    let id = next_slot(params.len(), 1)?;
    params.push(Scalar::U64(n as u64));
    Ok(id)
}

/// Value-free physical lowering of a join or semi-join input relation.
/// Every [`ParamId`] inside `nodes` indexes into the enclosing [`PhysicalTemplate`]'s `param_kinds`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PhysicalSubquery {
    pub schema: &'static Schema,
    pub nodes: Vec<TypedNode>,
    pub groups: Vec<GroupSegment>,
    pub blocks: Vec<QueryBlock>,
}

/// Correlated `EXISTS` (`presence == true`, `.with(..)` / `.has(..)`) or `NOT EXISTS`
/// (`presence == false`, `.without(..)` / `.lacks(..)`) semi-join predicate evaluated within a [`QueryBlock`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PhysicalSemiJoin {
    pub relation_slot: RelationSlot,
    pub presence: bool,
    /// Non-null equijoin key pairs `(left_key_in_enclosing_relation, right_key_in_right_schema)`.
    pub key_pairs: Vec<(FieldId, FieldId)>,
    pub right: PhysicalSubquery,
}

impl PhysicalSemiJoin {
    /// A qualified branch projects the original keys in its leading group slots.
    pub fn key_slots(&self) -> impl Iterator<Item = (FieldId, usize)> + '_ {
        let grouped = !self.right.groups.is_empty();
        self.key_pairs.iter().enumerate().map(move |(idx, &(lk, rk))| {
            (lk, if grouped { idx } else { usize::from(rk.0) })
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PhysicalJoinKind {
    Inner,
    Left,
}

/// One `INNER JOIN` or `LEFT JOIN` step appending `right` onto the accumulated left relation.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PhysicalJoinStep {
    pub kind: PhysicalJoinKind,
    pub relation_slot: RelationSlot,
    pub right: PhysicalSubquery,
    /// Non-null equijoin key pairs `(left_key_in_0..left_width, right_key_in_right_schema)`.
    pub key_pairs: Vec<(FieldId, FieldId)>,
    /// Leaf column count of the accumulated left shape prior to this join step.
    pub left_width: u16,
    /// Leaf column count of `right.schema`.
    pub right_width: u16,
    /// Any `.query(..)` predicates attached directly to `Joined` after this join step
    /// (interned in the root [`PhysicalTemplate`]'s `nodes`).
    pub filters: Vec<ExprId>,
}

/// Multi-relation `INNER JOIN` / `LEFT JOIN` tree feeding the root [`PhysicalTemplate`]'s `groups` and `blocks`.
/// The root template's `schema` is the synthetic `Pair<..>` schema covering `base` followed by each `steps[i].right`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PhysicalJoinSpec {
    /// Base leftmost relation (`RelationSlot(0)`).
    pub base: PhysicalSubquery,
    /// Ordered join steps (`1..`).
    pub steps: Vec<PhysicalJoinStep>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct QueryBlock {
    /// A preceding stage must finish even when this block produces no rows.
    pub requires_input: bool,
    pub filter: Option<ExprId>,
    pub semi_joins: Vec<PhysicalSemiJoin>,
    /// Expressions this stage must evaluate in order, even if the ordering is redundant.
    /// Inherited tie breakers belong to their original stage.
    pub order_checks: Vec<ExprId>,
    pub ordering: PhysicalOrdering,
    pub window: PhysicalWindow,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ProjectionShape {
    AllEntityColumns,
    Exprs(Vec<ExprId>),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TerminalDemand {
    Rows(ProjectionShape),
    First(ProjectionShape),
    Aggregate(Vec<AggregateOp>),
    Count,
    Exists,
}

/// Inspection uses the same terminal and final physical window as execution.
/// A bounded decision is a count whose limit is applied after all user stages.
pub struct Inspection {
    pub demand: TerminalDemand,
    pub bound: Option<usize>,
}

impl<K: Into<TerminalDemand>> From<K> for Inspection {
    fn from(k: K) -> Self {
        Self {
            demand: k.into(),
            bound: None,
        }
    }
}

impl From<linqr::cardinality::Cardinality> for Inspection {
    fn from(question: linqr::cardinality::Cardinality) -> Self {
        let bound = question.bound();
        Self {
            demand: TerminalDemand::Count,
            bound: i64::try_from(bound).is_ok().then_some(bound),
        }
    }
}

impl Inspection {
    pub fn lower<T: Queryable>(
        self,
        scope: Option<&LogicalPlan<T>>,
        plan: &LogicalPlan<T>,
    ) -> Result<(PhysicalTemplate, Vec<Scalar>), EvalError> {
        match self.bound {
            Some(bound) => lower_bounded_count(scope, plan, bound),
            None => lower_to_physical(scope, plan, self.demand),
        }
    }
}

impl From<linqr::question::RowCount> for TerminalDemand {
    fn from(_: linqr::question::RowCount) -> Self {
        Self::Count
    }
}
impl From<linqr::question::Exists> for TerminalDemand {
    fn from(_: linqr::question::Exists) -> Self {
        Self::Exists
    }
}
impl From<linqr::question::NotExists> for TerminalDemand {
    fn from(_: linqr::question::NotExists) -> Self {
        Self::Exists
    }
}
impl<O> From<linqr::question::Measures<O>> for TerminalDemand {
    fn from(measures: linqr::question::Measures<O>) -> Self {
        Self::Aggregate(measures.into_ops())
    }
}
impl<Out, Mode> From<linqr::exec::AllOp<Out, Mode>> for TerminalDemand {
    fn from(_: linqr::exec::AllOp<Out, Mode>) -> Self {
        Self::Rows(ProjectionShape::AllEntityColumns)
    }
}
impl<Out, Mode> From<linqr::exec::OneOp<Out, Mode>> for TerminalDemand {
    fn from(_: linqr::exec::OneOp<Out, Mode>) -> Self {
        Self::First(ProjectionShape::AllEntityColumns)
    }
}
impl<Out, Dest: Collect<Out>, Mode> From<linqr::exec::CollectOp<Out, Dest, Mode>>
    for TerminalDemand
{
    fn from(_: linqr::exec::CollectOp<Out, Dest, Mode>) -> Self {
        Dest::FETCH.into()
    }
}
impl<Out> From<linqr::exec::SeekOp<Out>> for TerminalDemand {
    fn from(_: linqr::exec::SeekOp<Out>) -> Self {
        Self::Rows(ProjectionShape::AllEntityColumns)
    }
}
impl<T: Queryable> From<linqr::exec::AuditOp<T>> for TerminalDemand {
    fn from(_: linqr::exec::AuditOp<T>) -> Self {
        Self::Rows(ProjectionShape::AllEntityColumns)
    }
}

impl QueryBlock {
    pub fn checked_filter(&self, nodes: &[TypedNode]) -> bool {
        self.filter
            .is_some_and(|id| expression_is_fallible(nodes, id))
    }

    pub fn checked_order(&self) -> bool {
        !self.order_checks.is_empty()
    }

    fn can_error(&self, nodes: &[TypedNode]) -> bool {
        self.checked_filter(nodes)
            || self.checked_order()
            || self.semi_joins.iter().any(|sj| subquery_can_error(&sj.right))
    }
}

/// A pipeline of fused [`QueryBlock`]s feeding a [`GroupSpec`] partition-and-fold barrier.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GroupSegment {
    pub blocks: Vec<QueryBlock>,
    pub group: GroupSpec,
    /// Consume the entire partition and fold before a later stage can discard results.
    pub must_evaluate: bool,
}

/// Pure structural compilation input: AST nodes, `ParamKind`s, and `RelationSlot`s, never runtime
/// `Scalar` values or table/collection names. An artifact compiled from a `PhysicalTemplate`
/// therefore cannot retain stale parameter values.
#[derive(Clone, Debug, PartialEq, Eq, Hash)] // comparable, so it can key the artifact cache
pub struct PhysicalTemplate {
    pub schema: &'static Schema,
    pub nodes: Vec<TypedNode>,
    pub param_kinds: Vec<ScalarKind>,
    /// Present when lowered from a join (`Joined` / `JoinedSource`).
    pub join: Option<PhysicalJoinSpec>,
    /// Zero or more `(blocks -> GroupSpec)` barriers executed inner-to-outer ahead of `blocks`.
    pub groups: Vec<GroupSegment>,
    /// Post-group (or ungrouped) pipeline blocks (len >= 1).
    pub blocks: Vec<QueryBlock>,
    /// Fallible outputs consumed by count or existence after all windows.
    pub projection_checks: Vec<ExprId>,
    pub demand: TerminalDemand,
}

impl PhysicalTemplate {
    pub fn node(&self, id: ExprId) -> &ExprNode {
        &self.nodes[id.0 as usize].op
    }

    /// The type of an expression, as recorded when it was built.
    pub fn ty(&self, id: ExprId) -> ValueType {
        self.nodes[id.0 as usize].ty
    }

    /// True if this template references more than one relation (via `join` or `semi_joins`).
    pub fn is_multi_relation(&self) -> bool {
        self.join.is_some()
            || self
                .groups
                .iter()
                .flat_map(|g| &g.blocks)
                .chain(&self.blocks)
                .any(|b| !b.semi_joins.is_empty())
    }

    /// The type of each value in a row of the result, in order: the projection's expressions,
    /// the last group's output slots, whole-query aggregate outputs, or the entity's columns.
    /// Empty for a count or an existence check. An adapter decodes what its engine returns against these.
    pub fn output_types(&self) -> Vec<ValueType> {
        match &self.demand {
            TerminalDemand::Rows(shape) | TerminalDemand::First(shape) => match shape {
                ProjectionShape::AllEntityColumns => match self.groups.last() {
                    Some(seg) => seg
                        .group
                        .slots
                        .iter()
                        .map(|s| s.output_type_nodes(&self.nodes, &seg.group.keys))
                        .collect(),
                    None => self
                        .schema
                        .columns
                        .iter()
                        .map(ColumnDef::value_type)
                        .collect(),
                },
                ProjectionShape::Exprs(exprs) => exprs.iter().map(|e| self.ty(*e)).collect(),
            },
            TerminalDemand::Aggregate(ops) => ops
                .iter()
                .map(|op| op.output_type_nodes(&self.nodes))
                .collect(),
            TerminalDemand::Count | TerminalDemand::Exists => Vec::new(),
        }
    }
}

enum LoweredStage {
    Logical(LogicalStage),
    SemiJoin(PhysicalSemiJoin),
}

fn subquery_can_error(sub: &PhysicalSubquery) -> bool {
    sub.groups.iter().any(|g| g.must_evaluate)
        || sub.blocks.iter().any(|block| block.can_error(&sub.nodes))
}

#[derive(Default)]
struct BlockBuilder {
    filter: Option<ExprId>,
    semi_joins: Vec<PhysicalSemiJoin>,
    sorts: Vec<SortSpec>,
    order_checks: Vec<ExprId>,
    skip: usize,
    take: Option<usize>,
}

impl BlockBuilder {
    fn has_window(&self) -> bool {
        self.skip > 0 || self.take.is_some()
    }

    fn is_noop(&self) -> bool {
        self.filter.is_none()
            && self.semi_joins.is_empty()
            && self.sorts.is_empty()
            && !self.has_window()
    }

    fn build(self, params: &mut Vec<Scalar>) -> Result<QueryBlock, EvalError> {
        let ordering = if self.sorts.is_empty() {
            PhysicalOrdering::Unordered
        } else {
            PhysicalOrdering::By(self.sorts)
        };

        let window = match (self.skip, self.take) {
            (_, Some(0)) => PhysicalWindow::Empty,
            (0, None) => PhysicalWindow::Unbounded,
            (0, Some(take)) => PhysicalWindow::Take(push_window_param(params, take)?),
            (skip, take) => PhysicalWindow::Offset {
                skip: push_window_param(params, skip)?,
                take: take.map(|n| push_window_param(params, n)).transpose()?,
            },
        };

        Ok(QueryBlock {
            requires_input: false,
            filter: self.filter,
            semi_joins: self.semi_joins,
            order_checks: self.order_checks,
            ordering,
            window,
        })
    }
}

fn normalize_sort_keys(
    arena: &PlanArena,
    keys: Vec<SortSpec>,
    domain: &UniqueDomain<'_>,
) -> Vec<SortSpec> {
    normalize_sort_keys_with_uniqueness(arena, keys, domain).0
}

fn fuse_stage_slice(
    arena: &mut PlanArena,
    stages: Vec<LoweredStage>,
    domain: UniqueDomain<'_>,
    order_sensitive: bool,
) -> Result<Vec<QueryBlock>, EvalError> {
    let mut blocks: Vec<QueryBlock> = Vec::new();
    let mut cur = BlockBuilder::default();

    // Only a materialization boundary can demand input before an explicit
    // zero take. Physical blocks (for example a filter after a limit) cannot.
    let mut stages = stages;
    if let Some(zero) = stages
        .iter()
        .rposition(|s| matches!(s, LoweredStage::Logical(LogicalStage::Take(0))))
    {
        let start = stages[..zero]
            .iter()
            .rposition(|s| matches!(s, LoweredStage::Logical(LogicalStage::Sort(_))))
            .map_or(0, |sort| sort + 1);
        stages.drain(start..zero);
    }
    let ordered_prefix = if order_sensitive {
        stages.len()
    } else {
        LogicalStage::ordered_prefix(
            arena,
            stages.iter().enumerate().filter_map(|(i, stage)| match stage {
                LoweredStage::Logical(stage) => Some((i, stage)),
                LoweredStage::SemiJoin(_) => None,
            }),
        )
    };
    for (index, stage) in stages.into_iter().enumerate() {
        // Adjacent filters make one ordered decision per row. Sorts and windows
        // fix which rows the next checked operation can observe.
        let boundary = match &stage {
            // Skipping the entire bounded result still pulls that prefix. A
            // literal take(0), in contrast, never requests the first row.
            LoweredStage::Logical(LogicalStage::Skip(n)) => {
                cur.take.is_some_and(|k| k > 0 && *n >= k)
                    && cur.filter.is_some_and(|id| arena.can_error(id))
            }
            LoweredStage::Logical(LogicalStage::Take(_)) => false,
            LoweredStage::Logical(stage) => {
                cur.has_window()
                    || !cur.order_checks.is_empty()
                    || (matches!(stage, LogicalStage::Sort(_))
                        && cur.filter.is_some_and(|id| arena.can_error(id)))
                    || (stage.checked(arena)
                        && (!cur.sorts.is_empty() || !cur.semi_joins.is_empty()))
            }
            LoweredStage::SemiJoin(sj) => {
                cur.has_window()
                    || !cur.order_checks.is_empty()
                    || cur.filter.is_some_and(|f| arena.can_error(f))
                    || (subquery_can_error(&sj.right) && !cur.is_noop())
            }
        };
        if boundary {
            blocks.push(std::mem::take(&mut cur).build(&mut arena.params)?);
        }
        match stage {
            LoweredStage::Logical(LogicalStage::Filter(f)) => {
                cur.filter = Some(match cur.filter {
                    Some(prev) => arena.mk_and(prev, f),
                    None => f,
                });
            }
            LoweredStage::SemiJoin(sj) => cur.semi_joins.push(sj),
            LoweredStage::Logical(LogicalStage::Sort(new_keys)) => {
                if new_keys.is_empty() || index >= ordered_prefix {
                    continue;
                }
                cur.order_checks.extend(
                    new_keys
                        .iter()
                        .map(|k| k.expr)
                        .filter(|&id| arena.is_fallible(id)),
                );
                let mut merged = new_keys;
                merged.extend(cur.sorts.drain(..));
                cur.sorts = normalize_sort_keys(arena, merged, &domain);
            }
            LoweredStage::Logical(LogicalStage::Skip(n)) => {
                if n == 0 {
                    continue;
                }
                match cur.take {
                    None => {
                        cur.skip = cur.skip.saturating_add(n);
                    }
                    Some(rem) => {
                        let new_rem = rem.saturating_sub(n);
                        if new_rem == 0 {
                            cur.take = Some(0);
                        } else {
                            cur.skip = cur.skip.saturating_add(n);
                            cur.take = Some(new_rem);
                        }
                    }
                }
            }
            LoweredStage::Logical(LogicalStage::Take(n)) => {
                cur.take = Some(cur.take.map_or(n, |rem| rem.min(n)));
            }
            LoweredStage::Logical(LogicalStage::Group(_)) => {
                unreachable!("Group barriers split stage slices beforehand")
            }
        }
    }

    if !cur.is_noop() || blocks.is_empty() {
        blocks.push(cur.build(&mut arena.params)?);
    }

    // Make inherited order explicit across inner-to-outer blocks within this segment.
    let mut inherited: Vec<SortSpec> = Vec::new();
    let last = blocks.len() - 1;
    let mut streaming_check = false;
    for (i, b) in blocks.iter_mut().enumerate() {
        let establishes_order = matches!(b.ordering, PhysicalOrdering::By(_));
        let mut effective: Vec<SortSpec> = match &b.ordering {
            PhysicalOrdering::By(keys) => keys.clone(),
            PhysicalOrdering::Unordered => Vec::new(),
        };
        effective.extend(inherited.iter().copied());
        let effective = normalize_sort_keys(arena, effective, &domain);
        let needs_order = b.window != PhysicalWindow::Unbounded
            || establishes_order
            || (i == last && order_sensitive);
        // A checked filter already consumes ordered input. Sorting again after
        // filtering would inspect rows beyond a downstream limit.
        streaming_check =
            !establishes_order && (streaming_check || b.checked_filter(&arena.nodes));
        if !effective.is_empty() && needs_order && !streaming_check {
            b.ordering = PhysicalOrdering::By(effective.clone());
        } else {
            b.ordering = PhysicalOrdering::Unordered;
        }
        inherited = effective;
    }

    Ok(blocks)
}

fn demand_is_order_sensitive(arena: &PlanArena, demand: &TerminalDemand) -> bool {
    match demand {
        TerminalDemand::Count | TerminalDemand::Exists => false,
        TerminalDemand::Rows(_) | TerminalDemand::First(_) => true,
        TerminalDemand::Aggregate(ops) => ops.iter().any(|op| op.can_error(arena)),
    }
}

fn shift_local_params(
    nodes: &mut [TypedNode],
    groups: &mut [GroupSegment],
    blocks: &mut [QueryBlock],
    offset: u16,
) {
    if offset == 0 {
        return;
    }
    for node in nodes {
        match &mut node.op {
            ExprNode::Param(p)
            | ExprNode::StartsWith(_, p)
            | ExprNode::EndsWith(_, p)
            | ExprNode::Contains(_, p)
            | ExprNode::Matches(_, p, _)
            | ExprNode::InSet(_, p) => {
                p.0 += offset;
            }
            _ => {}
        }
    }
    // The nested semi-join subqueries already use the shared parameter indexes.
    for block in groups.iter_mut().flat_map(|g| &mut g.blocks).chain(blocks) {
        match &mut block.window {
            PhysicalWindow::Unbounded | PhysicalWindow::Empty => {}
            PhysicalWindow::Take(take) => take.0 += offset,
            PhysicalWindow::Offset { skip, take } => {
                skip.0 += offset;
                if let Some(take) = take {
                    take.0 += offset;
                }
            }
        }
    }
}

fn import_logical_stage(dst: &mut PlanArena, src: &PlanArena, st: &LogicalStage) -> LogicalStage {
    match st {
        LogicalStage::Filter(e) => LogicalStage::Filter(dst.import_expr(src, *e)),
        LogicalStage::Sort(keys) => LogicalStage::Sort(
            keys.iter()
                .map(|k| SortSpec {
                    expr: dst.import_expr(src, k.expr),
                    dir: k.dir,
                })
                .collect(),
        ),
        LogicalStage::Skip(n) => LogicalStage::Skip(*n),
        LogicalStage::Take(n) => LogicalStage::Take(*n),
        LogicalStage::Group(spec) => LogicalStage::Group(spec.import_into(dst, src)),
    }
}

fn map_demand<T: Queryable>(
    arena: &mut PlanArena,
    prepared: PreparedPlan<'_, T>,
    demand: TerminalDemand,
) -> (TerminalDemand, Vec<ExprId>) {
    let user_plan = prepared.plan();
    let checks = if matches!(demand, TerminalDemand::Count | TerminalDemand::Exists) {
        user_plan
            .projection_checks()
            .map(|id| arena.import_expr(user_plan.arena(), id))
            .collect()
    } else {
        Vec::new()
    };
    let mapped = match demand {
        TerminalDemand::Aggregate(ops) => TerminalDemand::Aggregate(
            ops.into_iter()
                .map(|op| op.import_into(arena, user_plan.arena()))
                .collect(),
        ),
        TerminalDemand::Rows(ProjectionShape::AllEntityColumns) => {
            if user_plan.projections().is_empty() {
                TerminalDemand::Rows(ProjectionShape::AllEntityColumns)
            } else {
                let p = user_plan
                    .projections()
                    .iter()
                    .map(|&e| arena.import_expr(user_plan.arena(), e))
                    .collect();
                TerminalDemand::Rows(ProjectionShape::Exprs(p))
            }
        }
        TerminalDemand::Rows(ProjectionShape::Exprs(exprs)) => {
            let p = exprs
                .into_iter()
                .map(|e| arena.import_expr(user_plan.arena(), e))
                .collect();
            TerminalDemand::Rows(ProjectionShape::Exprs(p))
        }
        TerminalDemand::First(ProjectionShape::AllEntityColumns) => {
            if user_plan.projections().is_empty() {
                TerminalDemand::First(ProjectionShape::AllEntityColumns)
            } else {
                let p = user_plan
                    .projections()
                    .iter()
                    .map(|&e| arena.import_expr(user_plan.arena(), e))
                    .collect();
                TerminalDemand::First(ProjectionShape::Exprs(p))
            }
        }
        TerminalDemand::First(ProjectionShape::Exprs(exprs)) => {
            let p = exprs
                .into_iter()
                .map(|e| arena.import_expr(user_plan.arena(), e))
                .collect();
            TerminalDemand::First(ProjectionShape::Exprs(p))
        }
        TerminalDemand::Count => TerminalDemand::Count,
        TerminalDemand::Exists => TerminalDemand::Exists,
    };
    (mapped, checks)
}

fn partition_and_fuse_stages(
    arena: &mut PlanArena,
    ordered_stages: Vec<LoweredStage>,
    unique_key: Option<FieldId>,
    final_order_sens: bool,
) -> Result<(Vec<GroupSegment>, Vec<QueryBlock>), EvalError> {
    let fuse = |arena: &mut PlanArena, stages, groups: &[GroupSegment], ordered| {
        let domain = groups.last().map_or(
            UniqueDomain::Entity(unique_key),
            |prev| UniqueDomain::Group(&prev.group),
        );
        let mut blocks = fuse_stage_slice(arena, stages, domain, ordered)?;
        // A later filter may reject everything, including when its predicate is
        // constant only after parameters are bound. Carry the obligation across
        // every block and group, independent of the provider's execution strategy.
        let mut required = groups.last().is_some_and(|g| g.must_evaluate);
        for block in &mut blocks {
            block.requires_input = required;
            required |= block.can_error(&arena.nodes);
        }
        Ok::<_, EvalError>((blocks, required))
    };
    let mut groups = Vec::new();
    let mut pending = Vec::new();
    for stage in ordered_stages {
        if let LoweredStage::Logical(LogicalStage::Group(spec)) = stage {
            let checked = spec.can_error(arena);
            let (seg_blocks, required) =
                fuse(arena, std::mem::take(&mut pending), &groups, checked)?;
            let must_evaluate = checked || required;
            groups.push(GroupSegment {
                must_evaluate,
                blocks: seg_blocks,
                group: spec,
            });
        } else {
            pending.push(stage);
        }
    }

    let (blocks, _) = fuse(arena, pending, &groups, final_order_sens)?;
    if let Some(error) = arena.capture_error() {
        return Err(EvalError::Capture(error));
    }
    Ok((groups, blocks))
}

/// Lowers `(optional mandatory row scope + ordered user LogicalPlan + Demand)` into `(PhysicalTemplate, Vec<Scalar>)`.
pub fn lower_to_physical<T: Queryable>(
    mandatory_scope: Option<&LogicalPlan<T>>,
    user_plan: &LogicalPlan<T>,
    demand: TerminalDemand,
) -> Result<(PhysicalTemplate, Vec<Scalar>), EvalError> {
    if let Some(scope) = mandatory_scope {
        scope.validate()?;
    }
    let prepared = user_plan.prepare()?;
    let mut arena = prepared.execution_arena();
    let mut ordered_stages: Vec<LoweredStage> = Vec::new();
    let unique_key = T::KEY;

    // 1. The mandatory row-authorization scope always runs before stage 0, so `take`/`skip` cannot leak tenant counts.
    if let Some(scope_plan) = mandatory_scope {
        for st in scope_plan.stages() {
            if let LogicalStage::Filter(fid) = st {
                let imported = arena.import_expr(scope_plan.arena(), *fid);
                ordered_stages.push(LoweredStage::Logical(LogicalStage::Filter(imported)));
            }
        }
    }

    // 2. Append user stages in exact call order.
    for st in user_plan.stages() {
        ordered_stages.push(LoweredStage::Logical(import_logical_stage(
            &mut arena,
            user_plan.arena(),
            st,
        )));
    }

    let (mapped_demand, projection_checks) = map_demand(&mut arena, prepared, demand);

    // If `First`, append a monotonic `Take(1)` stage at the very end of the pipeline.
    if matches!(mapped_demand, TerminalDemand::First(_)) {
        ordered_stages.push(LoweredStage::Logical(LogicalStage::Take(1)));
    }

    // 3. Partition at `Group` barriers and fuse each segment into `Vec<QueryBlock>`.
    let final_order_sens =
        !projection_checks.is_empty() || demand_is_order_sensitive(&arena, &mapped_demand);
    let (groups, blocks) =
        partition_and_fuse_stages(&mut arena, ordered_stages, unique_key, final_order_sens)?;
    let param_kinds = arena.params.iter().map(|s| s.kind()).collect();
    let params = arena.params;
    let template = PhysicalTemplate {
        schema: T::schema(),
        nodes: arena.nodes,
        param_kinds,
        join: None,
        groups,
        blocks,
        projection_checks,
        demand: mapped_demand,
    };
    Ok((template, params))
}

/// Caps the final physical window without widening an existing take or reviving an empty window.
/// Apply to a lowered count when a bounded cardinality decision permits early termination.
pub fn bound_template_window(
    template: &mut PhysicalTemplate,
    params: &mut Vec<Scalar>,
    bound: usize,
) -> Result<(), EvalError> {
    let last = template
        .blocks
        .last_mut()
        .expect("lowering produces at least one block");
    if bound == 0 {
        // Lowering adds the final window's independent bindings last.
        let first_window_param = match last.window {
            PhysicalWindow::Take(take) => Some(take),
            PhysicalWindow::Offset { skip, .. } => Some(skip),
            PhysicalWindow::Unbounded | PhysicalWindow::Empty => None,
        };
        if let Some(id) = first_window_param {
            let index = id.0 as usize;
            params.truncate(index);
            template.param_kinds.truncate(index);
        }
        last.window = PhysicalWindow::Empty;
        return Ok(());
    }
    let mut bind_bound = || {
        let slot = push_window_param(params, bound)?;
        template.param_kinds.push(ScalarKind::U64);
        Ok::<_, EvalError>(slot)
    };
    match &mut last.window {
        PhysicalWindow::Empty => {}
        PhysicalWindow::Unbounded => last.window = PhysicalWindow::Take(bind_bound()?),
        PhysicalWindow::Take(take) | PhysicalWindow::Offset { take: Some(take), .. } => {
            let limited = window_param(params, *take).min(bound as u64);
            params[take.0 as usize] = Scalar::U64(limited);
        }
        PhysicalWindow::Offset { take, .. } => *take = Some(bind_bound()?),
    }
    Ok(())
}

/// Counts up to `bound` rows after the scope and every user stage.
pub fn lower_bounded_count<T: Queryable>(
    scope: Option<&LogicalPlan<T>>,
    plan: &LogicalPlan<T>,
    bound: usize,
) -> Result<(PhysicalTemplate, Vec<Scalar>), EvalError> {
    let (mut template, mut params) = lower_to_physical(scope, plan, TerminalDemand::Count)?;
    bound_template_window(&mut template, &mut params, bound)?;
    Ok((template, params))
}

// ============================================================================
// Multi-relation lowering (`StorageRelation`, `.with`/`.without`, `.join`)
// ============================================================================

#[derive(Clone)]
enum RelationOp<Meta> {
    Logical {
        arena: PlanArena,
        stage: LogicalStage,
    },
    SemiJoin {
        presence: bool,
        right: Box<StorageRelation<Meta>>,
        on: Result<JoinExpression, EvalError>,
        left_width: usize,
    },
}

/// Engine-agnostic logical relation accumulator used by database adapters to lower `.with(..)`,
/// `.without(..)`, `.has(..)`, `.lacks(..)`, and joins into one cacheable [`PhysicalTemplate`]
/// with sealed mandatory scopes.
#[derive(Clone)]
pub struct StorageRelation<Meta> {
    schema: &'static Schema,
    unique_key: Option<FieldId>,
    leaves: usize,
    meta: Meta,
    mandatory_scope: Vec<(PlanArena, ExprId)>,
    capture_error: Option<CaptureError>,
    ops: Vec<RelationOp<Meta>>,
    leaf_guard: Option<LeafPermitChecker>,
    prior_touches: Vec<RecordedTouch>,
}

impl<Meta> StorageRelation<Meta> {
    /// Starts a relation over `T` with sealed mandatory security scope predicates (if any).
    pub fn from_table<T: Queryable>(
        meta: Meta,
        mandatory_scope: Option<&LogicalPlan<T>>,
    ) -> Self {
        let capture_error = mandatory_scope.and_then(|scope| scope.capture_error());
        let mut scope_preds = Vec::new();
        if let Some(scope_plan) = mandatory_scope {
            for st in scope_plan.stages() {
                if let LogicalStage::Filter(fid) = st {
                    scope_preds.push((scope_plan.arena().clone(), *fid));
                }
            }
        }
        Self {
            schema: T::schema(),
            unique_key: T::KEY,
            leaves: T::LEAVES,
            meta,
            mandatory_scope: scope_preds,
            capture_error,
            ops: Vec::new(),
            leaf_guard: None,
            prior_touches: Vec::new(),
        }
    }

    pub fn meta(&self) -> &Meta {
        &self.meta
    }

    pub fn schema(&self) -> &'static Schema {
        self.schema
    }

    pub fn leaves(&self) -> usize {
        self.leaves
    }

    /// Appends an additional sealed mandatory scope (never counted as user column touches).
    pub fn push_mandatory_scope<T: Queryable>(&mut self, scope: &LogicalPlan<T>) {
        debug_assert_eq!(self.schema, T::schema());
        self.capture_error = self.capture_error.or_else(|| scope.capture_error());
        for st in scope.stages() {
            if let LogicalStage::Filter(fid) = st {
                self.mandatory_scope.push((scope.arena().clone(), *fid));
            }
        }
    }

    /// Attaches a per-column [`Permit`](linqr::guard::Permit) checker and any prior user touches.
    pub fn with_leaf_guard(
        mut self,
        leaf_guard: Option<LeafPermitChecker>,
        prior_touches: Vec<RecordedTouch>,
    ) -> Self {
        self.leaf_guard = match (self.leaf_guard, leaf_guard) {
            (None, g) => g,
            (Some(a), None) => Some(a),
            (Some(a), Some(b)) => Some(std::sync::Arc::new(move |s, f, u| {
                a(s, f, u)?;
                b(s, f, u)
            })),
        };
        self.prior_touches.extend(prior_touches);
        self
    }

    /// Collects all user-authored column touches (excluding `mandatory_scope`), mapping this
    /// relation's own columns onto `RecordedTouch::Local(base + fid, usage)` when
    /// `local_offset == Some(base)` or `RecordedTouch::Schema(self.schema, fid, usage)` otherwise.
    pub fn collect_user_touches(
        &self,
        local_offset: Option<usize>,
        out: &mut Vec<RecordedTouch>,
    ) {
        let map_self = |fid: u16, usage: ColumnUsage| match local_offset {
            Some(base) => RecordedTouch::Local(base as u16 + fid, usage),
            None => RecordedTouch::Schema(self.schema, fid, usage),
        };
        for &touch in &self.prior_touches {
            match touch {
                RecordedTouch::Local(fid, u) => out.push(map_self(fid, u)),
                RecordedTouch::Schema(s, fid, u) if s == self.schema => out.push(map_self(fid, u)),
                other => out.push(other),
            }
        }
        let mut group_specs: Vec<&GroupSpec> = Vec::new();
        for op in &self.ops {
            match op {
                RelationOp::Logical { arena, stage } => {
                    let mut local = Vec::new();
                    collect_stage_expr_touches(arena, &group_specs, stage, true, &mut local);
                    if let LogicalStage::Group(ref spec) = stage {
                        group_specs.push(spec);
                    }
                    for (fid, u) in local {
                        out.push(map_self(fid, u));
                    }
                }
                RelationOp::SemiJoin {
                    right,
                    on,
                    left_width,
                    ..
                } => {
                    if let Ok(on_expr) = on {
                        let mut raw = Vec::new();
                        visit_resolved_touches(
                            &on_expr.arena,
                            &[],
                            on_expr.root,
                            ColumnUsage::Filter,
                            &mut raw,
                        );
                        for (fid, u) in raw {
                            if usize::from(fid) < *left_width {
                                out.push(map_self(fid, u));
                            } else {
                                out.push(RecordedTouch::Schema(
                                    right.schema,
                                    fid - *left_width as u16,
                                    u,
                                ));
                            }
                        }
                    }
                    right.collect_user_touches(None, out);
                }
            }
        }
    }

    fn collect_nested_guards(
        &self,
        include_self: bool,
        extra: &mut Vec<(&'static Schema, LeafPermitChecker)>,
    ) {
        if include_self {
            if let Some(ref g) = self.leaf_guard {
                extra.push((self.schema, g.clone()));
            }
        }
        for op in &self.ops {
            if let RelationOp::SemiJoin { right, .. } = op {
                right.collect_nested_guards(true, extra);
            }
        }
    }

    pub fn push_plan<T: Queryable>(&mut self, plan: &LogicalPlan<T>) {
        debug_assert_eq!(self.schema, T::schema());
        self.capture_error = self.capture_error.or_else(|| plan.capture_error());
        if self.capture_error.is_some() {
            return;
        }
        for st in plan.stages() {
            self.ops.push(RelationOp::Logical {
                arena: plan.arena().clone(),
                stage: st.clone(),
            });
        }
    }

    pub fn with_plan<T: Queryable>(mut self, plan: &LogicalPlan<T>) -> Self {
        self.push_plan(plan);
        self
    }

    pub fn push_semi_join(
        &mut self,
        right: StorageRelation<Meta>,
        on: Result<JoinExpression, EvalError>,
        presence: bool,
    ) {
        let left_width = self.leaves;
        self.ops.push(RelationOp::SemiJoin {
            presence,
            right: Box::new(right),
            on,
            left_width,
        });
    }

    pub fn with_semi_join(
        mut self,
        right: StorageRelation<Meta>,
        on: Result<JoinExpression, EvalError>,
        presence: bool,
    ) -> Self {
        self.push_semi_join(right, on, presence);
        self
    }
}

fn checked_join_keys(
    on: &JoinExpression,
    left_width: usize,
) -> Result<Vec<(FieldId, FieldId)>, EvalError> {
    if let Some(error) = on.arena.capture_error() {
        return Err(EvalError::Capture(error));
    }
    on.equality_key_pairs(left_width)
}

fn lower_subquery_relation<Meta: Clone>(
    rel: &StorageRelation<Meta>,
    shared_params: &mut Vec<Scalar>,
    relations: &mut Vec<Meta>,
    order_sensitive: bool,
) -> Result<PhysicalSubquery, EvalError> {
    if let Some(error) = rel.capture_error {
        return Err(EvalError::Capture(error));
    }
    let mut arena = PlanArena::for_execution(rel.schema);
    let mut ordered_stages: Vec<LoweredStage> = Vec::new();

    // 1. Sealed mandatory scope always runs ahead of stage 0.
    for (scope_arena, fid) in &rel.mandatory_scope {
        let imported = arena.import_expr(scope_arena, *fid);
        ordered_stages.push(LoweredStage::Logical(LogicalStage::Filter(imported)));
    }

    // 2. Interleaved logical stages and semi-joins in exact user call order.
    for op in &rel.ops {
        match op {
            RelationOp::Logical {
                arena: src_arena,
                stage,
            } => {
                ordered_stages.push(LoweredStage::Logical(import_logical_stage(
                    &mut arena, src_arena, stage,
                )));
            }
            RelationOp::SemiJoin {
                presence,
                right,
                on,
                left_width,
            } => {
                let on_expr = on.as_ref().map_err(Clone::clone)?;
                let key_pairs = checked_join_keys(on_expr, *left_width)?;
                let slot = RelationSlot(relations.len() as u16);
                relations.push(right.meta.clone());
                let right_sub = lower_subquery_relation(right, shared_params, relations, false)?;
                ordered_stages.push(LoweredStage::SemiJoin(PhysicalSemiJoin {
                    relation_slot: slot,
                    presence: *presence,
                    key_pairs,
                    right: right_sub,
                }));
            }
        }
    }

    let (mut groups, mut blocks) =
        partition_and_fuse_stages(&mut arena, ordered_stages, rel.unique_key, order_sensitive)?;
    let offset = next_slot(shared_params.len(), arena.params.len())?.0;
    shift_local_params(&mut arena.nodes, &mut groups, &mut blocks, offset);
    shared_params.extend(arena.params);

    Ok(PhysicalSubquery {
        schema: rel.schema,
        nodes: arena.nodes,
        groups,
        blocks,
    })
}

fn demand_projection_access(demand: &TerminalDemand) -> ProjectionAccess<'_> {
    match demand {
        TerminalDemand::Rows(_) | TerminalDemand::First(_) => ProjectionAccess::Rows,
        TerminalDemand::Count | TerminalDemand::Exists => ProjectionAccess::Cardinality,
        TerminalDemand::Aggregate(ops) => ProjectionAccess::Measures(ops),
    }
}

/// Lowers a [`StorageRelation`] (carrying any chained `.with(..)` / `.without(..)` semi-joins and
/// sealed mandatory scopes) plus a trailing `LogicalPlan<T>` and `TerminalDemand` into a value-free
/// [`PhysicalTemplate`], unified parameter vector, and ordered `Vec<Meta>` per [`RelationSlot`].
pub fn lower_relation_to_physical<T: Queryable, Meta: Clone>(
    relation: &StorageRelation<Meta>,
    trailing_plan: &LogicalPlan<T>,
    demand: TerminalDemand,
) -> Result<(PhysicalTemplate, Vec<Scalar>, Vec<Meta>), EvalError> {
    debug_assert_eq!(relation.schema, T::schema());
    if let Some(error) = relation.capture_error {
        return Err(EvalError::Capture(error));
    }
    let slot = LeafGuardSlot {
        schema: relation.schema,
        width: relation.leaves,
        check: relation.leaf_guard.clone(),
    };
    let mut extra_guards = Vec::new();
    relation.collect_nested_guards(false, &mut extra_guards);
    if slot.check.is_some() || !extra_guards.is_empty() {
        let mut touches = Vec::new();
        relation.collect_user_touches(Some(0), &mut touches);
        trailing_plan.collect_plan_touches(demand_projection_access(&demand), &mut touches);
        authorize_join_slots(&[slot], &extra_guards, &touches)?;
    }
    let prepared = trailing_plan.prepare()?;
    let mut shared_params: Vec<Scalar> = Vec::new();
    let mut relations: Vec<Meta> = vec![relation.meta.clone()];

    let mut arena = prepared.execution_arena();
    let mut ordered_stages: Vec<LoweredStage> = Vec::new();

    for (scope_arena, fid) in &relation.mandatory_scope {
        let imported = arena.import_expr(scope_arena, *fid);
        ordered_stages.push(LoweredStage::Logical(LogicalStage::Filter(imported)));
    }

    for op in &relation.ops {
        match op {
            RelationOp::Logical {
                arena: src_arena,
                stage,
            } => {
                ordered_stages.push(LoweredStage::Logical(import_logical_stage(
                    &mut arena, src_arena, stage,
                )));
            }
            RelationOp::SemiJoin {
                presence,
                right,
                on,
                left_width,
            } => {
                let on_expr = on.as_ref().map_err(Clone::clone)?;
                let key_pairs = checked_join_keys(on_expr, *left_width)?;
                let slot = RelationSlot(relations.len() as u16);
                relations.push(right.meta.clone());
                let right_sub =
                    lower_subquery_relation(right, &mut shared_params, &mut relations, false)?;
                ordered_stages.push(LoweredStage::SemiJoin(PhysicalSemiJoin {
                    relation_slot: slot,
                    presence: *presence,
                    key_pairs,
                    right: right_sub,
                }));
            }
        }
    }

    for st in trailing_plan.stages() {
        ordered_stages.push(LoweredStage::Logical(import_logical_stage(
            &mut arena,
            trailing_plan.arena(),
            st,
        )));
    }

    let (mapped_demand, projection_checks) = map_demand(&mut arena, prepared, demand);
    if matches!(mapped_demand, TerminalDemand::First(_)) {
        ordered_stages.push(LoweredStage::Logical(LogicalStage::Take(1)));
    }

    let final_order_sens =
        !projection_checks.is_empty() || demand_is_order_sensitive(&arena, &mapped_demand);
    let (mut groups, mut blocks) =
        partition_and_fuse_stages(&mut arena, ordered_stages, T::KEY, final_order_sens)?;
    let offset = next_slot(shared_params.len(), arena.params.len())?.0;
    shift_local_params(&mut arena.nodes, &mut groups, &mut blocks, offset);
    shared_params.extend(arena.params);
    let param_kinds = shared_params.iter().map(Scalar::kind).collect();

    Ok((
        PhysicalTemplate {
            schema: T::schema(),
            nodes: arena.nodes,
            param_kinds,
            join: None,
            groups,
            blocks,
            projection_checks,
            demand: mapped_demand,
        },
        shared_params,
        relations,
    ))
}

/// Bounded count counterpart to [`lower_relation_to_physical`].
pub fn lower_relation_bounded_count<T: Queryable, Meta: Clone>(
    relation: &StorageRelation<Meta>,
    trailing_plan: &LogicalPlan<T>,
    bound: usize,
) -> Result<(PhysicalTemplate, Vec<Scalar>, Vec<Meta>), EvalError> {
    let (mut tpl, mut params, relations) =
        lower_relation_to_physical(relation, trailing_plan, TerminalDemand::Count)?;
    bound_template_window(&mut tpl, &mut params, bound)?;
    Ok((tpl, params, relations))
}

fn lower_join_tree<'a, Leaf, Meta: Clone + 'a, E: From<EvalError>>(
    tree: &'a JoinTree<Leaf>,
    relation: &impl Fn(&'a Leaf) -> &'a StorageRelation<Meta>,
    check: &impl Fn(&'a Leaf, &'a Leaf) -> Result<(), E>,
    root_arena: &mut PlanArena,
    shared_params: &mut Vec<Scalar>,
    relations: &mut Vec<Meta>,
) -> Result<(&'a Leaf, PhysicalSubquery, Vec<PhysicalJoinStep>), E> {
    match tree {
        JoinTree::Invalid(err) => Err(err.clone().into()),
        JoinTree::Source(first) => {
            let base_rel = relation(first);
            relations.push(base_rel.meta.clone());
            // Base order matters if the join preserves deterministic scan order or windows inside base.
            let base = lower_subquery_relation(base_rel, shared_params, relations, true)?;
            Ok((first, base, Vec::new()))
        }
        JoinTree::Inner {
            left,
            right,
            on,
            left_width,
        } => {
            let (first, base, mut steps) =
                lower_join_tree(left, relation, check, root_arena, shared_params, relations)?;
            check(first, right)?;
            let right = relation(right);
            let key_pairs = checked_join_keys(on, *left_width)?;
            let slot = RelationSlot(relations.len() as u16);
            relations.push(right.meta.clone());
            let right_sub = lower_subquery_relation(right, shared_params, relations, true)?;
            let right_width = right_sub.schema.columns.len() as u16;
            steps.push(PhysicalJoinStep {
                kind: PhysicalJoinKind::Inner,
                relation_slot: slot,
                right: right_sub,
                key_pairs,
                left_width: *left_width as u16,
                right_width,
                filters: Vec::new(),
            });
            Ok((first, base, steps))
        }
        JoinTree::Left {
            left,
            right,
            on,
            left_width,
            right_width,
        } => {
            let (first, base, mut steps) =
                lower_join_tree(left, relation, check, root_arena, shared_params, relations)?;
            check(first, right)?;
            let right = relation(right);
            let key_pairs = checked_join_keys(on, *left_width)?;
            let slot = RelationSlot(relations.len() as u16);
            relations.push(right.meta.clone());
            let right_sub = lower_subquery_relation(right, shared_params, relations, true)?;
            steps.push(PhysicalJoinStep {
                kind: PhysicalJoinKind::Left,
                relation_slot: slot,
                right: right_sub,
                key_pairs,
                left_width: *left_width as u16,
                right_width: *right_width as u16,
                filters: Vec::new(),
            });
            Ok((first, base, steps))
        }
        JoinTree::Filter(inner, expr) => {
            if let Some(error) = expr.arena.capture_error() {
                return Err(EvalError::Capture(error).into());
            }
            let (first, base, mut steps) =
                lower_join_tree(inner, relation, check, root_arena, shared_params, relations)?;
            let fid = root_arena.import_expr(&expr.arena, expr.root);
            let step = steps
                .last_mut()
                .ok_or(EvalError::UnsupportedJoin("filter without join step"))?;
            step.filters.push(fid);
            Ok((first, base, steps))
        }
    }
}

/// Lowers a [`JoinTree`] of [`StorageRelation`]s plus post-join `LogicalPlan<Shape>` (projections,
/// `group_by`, `distinct`, `order_by`, `skip`/`take`, etc.) and `TerminalDemand` into one value-free
/// [`PhysicalTemplate`], unified parameter slice, and `Vec<Meta>` indexed by [`RelationSlot`].
pub fn lower_join_to_physical<Shape: Queryable, Meta: Clone>(
    tree: &JoinTree<StorageRelation<Meta>>,
    post_plan: &LogicalPlan<Shape>,
    demand: TerminalDemand,
) -> Result<(PhysicalTemplate, Vec<Scalar>, Vec<Meta>), EvalError> {
    let (_, template, params, slots) = lower_join(
        tree,
        post_plan,
        demand,
        |relation| relation,
        |_, _| Ok::<_, EvalError>(()),
    )?;
    Ok((template, params, slots))
}

/// Lower directly from adapter leaves, borrowing each relation in encounter order.
/// The first leaf supplies the execution handle. The adapter defines binding identity
/// and the error for mixing execution contexts. No mapped tree or cloned plans are needed.
pub fn lower_bound_join<'a, Shape: Queryable, Leaf, Meta: Clone + 'a>(
    tree: &'a JoinTree<Leaf>,
    post_plan: &LogicalPlan<Shape>,
    demand: TerminalDemand,
    relation: impl Fn(&'a Leaf) -> &'a StorageRelation<Meta>,
    compatible: impl Fn(&'a Leaf, &'a Leaf) -> bool,
    refusal: impl Fn() -> StorageError,
) -> Result<(&'a Leaf, PhysicalTemplate, Vec<Scalar>, Vec<Meta>), StorageError> {
    lower_join(tree, post_plan, demand, relation, |first, next| {
        compatible(first, next).then_some(()).ok_or_else(&refusal)
    })
}

fn collect_join_relation_guards<'a, Leaf, Meta: 'a>(
    tree: &'a JoinTree<Leaf>,
    relation: &impl Fn(&'a Leaf) -> &'a StorageRelation<Meta>,
    offset: &mut usize,
    slots: &mut Vec<LeafGuardSlot>,
    extra: &mut Vec<(&'static Schema, LeafPermitChecker)>,
    touches: &mut Vec<RecordedTouch>,
) {
    match tree {
        JoinTree::Invalid(_) => {}
        JoinTree::Source(leaf) => {
            let rel = relation(leaf);
            rel.collect_user_touches(Some(*offset), touches);
            slots.push(LeafGuardSlot {
                schema: rel.schema,
                width: rel.leaves,
                check: rel.leaf_guard.clone(),
            });
            rel.collect_nested_guards(false, extra);
            *offset += rel.leaves;
        }
        JoinTree::Filter(inner, _) => {
            collect_join_relation_guards(inner, relation, offset, slots, extra, touches);
        }
        JoinTree::Inner { left, right, .. } | JoinTree::Left { left, right, .. } => {
            collect_join_relation_guards(left, relation, offset, slots, extra, touches);
            let rel = relation(right);
            rel.collect_user_touches(Some(*offset), touches);
            slots.push(LeafGuardSlot {
                schema: rel.schema,
                width: rel.leaves,
                check: rel.leaf_guard.clone(),
            });
            rel.collect_nested_guards(false, extra);
            *offset += rel.leaves;
        }
    }
}

fn lower_join<'a, Shape: Queryable, Leaf, Meta: Clone + 'a, E: From<EvalError>>(
    tree: &'a JoinTree<Leaf>,
    post_plan: &LogicalPlan<Shape>,
    demand: TerminalDemand,
    relation: impl Fn(&'a Leaf) -> &'a StorageRelation<Meta>,
    check: impl Fn(&'a Leaf, &'a Leaf) -> Result<(), E>,
) -> Result<(&'a Leaf, PhysicalTemplate, Vec<Scalar>, Vec<Meta>), E> {
    let mut guard_offset = 0usize;
    let mut slots = Vec::new();
    let mut extra_guards = Vec::new();
    let mut touches = Vec::new();
    collect_join_relation_guards(
        tree,
        &relation,
        &mut guard_offset,
        &mut slots,
        &mut extra_guards,
        &mut touches,
    );
    if slots.iter().any(|s| s.check.is_some()) || !extra_guards.is_empty() {
        tree.collect_tree_condition_touches(&mut touches);
        post_plan.collect_plan_touches(demand_projection_access(&demand), &mut touches);
        authorize_join_slots(&slots, &extra_guards, &touches)?;
    }
    let mut shared_params: Vec<Scalar> = Vec::new();
    let mut relations: Vec<Meta> = Vec::new();
    let prepared = post_plan.prepare().map_err(EvalError::from)?;
    let mut root_arena = PlanArena::for_execution(Shape::schema());

    let (first, base, mut steps) = lower_join_tree(
        tree,
        &relation,
        &check,
        &mut root_arena,
        &mut shared_params,
        &mut relations,
    )?;
    if steps.is_empty() {
        return Err(EvalError::UnsupportedJoin("expected at least one join step").into());
    }

    // After the last match the pair is an ordinary row. Its predicates
    // share short-circuiting, window demand and checked evaluation with
    // all subsequent stages. Earlier steps stay on their own join inputs.
    let mut ordered_stages: Vec<_> = steps
        .last_mut()
        .unwrap()
        .filters
        .drain(..)
        .map(|f| LoweredStage::Logical(LogicalStage::Filter(f)))
        .collect();
    for st in post_plan.stages() {
        ordered_stages.push(LoweredStage::Logical(import_logical_stage(
            &mut root_arena,
            post_plan.arena(),
            st,
        )));
    }

    let (mapped_demand, projection_checks) = map_demand(&mut root_arena, prepared, demand);
    if matches!(mapped_demand, TerminalDemand::First(_)) {
        ordered_stages.push(LoweredStage::Logical(LogicalStage::Take(1)));
    }

    let final_order_sens =
        !projection_checks.is_empty() || demand_is_order_sensitive(&root_arena, &mapped_demand);
    let (mut groups, mut blocks) =
        partition_and_fuse_stages(&mut root_arena, ordered_stages, Shape::KEY, final_order_sens)?;
    let offset = next_slot(shared_params.len(), root_arena.params.len())?.0;
    shift_local_params(&mut root_arena.nodes, &mut groups, &mut blocks, offset);
    shared_params.extend(root_arena.params);
    let param_kinds = shared_params.iter().map(Scalar::kind).collect();

    Ok((
        first,
        PhysicalTemplate {
            schema: Shape::schema(),
            nodes: root_arena.nodes,
            param_kinds,
            join: Some(PhysicalJoinSpec { base, steps }),
            groups,
            blocks,
            projection_checks,
            demand: mapped_demand,
        },
        shared_params,
        relations,
    ))
}

/// Bounded count counterpart to [`lower_join_to_physical`].
pub fn lower_join_bounded_count<Shape: Queryable, Meta: Clone>(
    tree: &JoinTree<StorageRelation<Meta>>,
    post_plan: &LogicalPlan<Shape>,
    bound: usize,
) -> Result<(PhysicalTemplate, Vec<Scalar>, Vec<Meta>), EvalError> {
    let (mut tpl, mut params, relations) =
        lower_join_to_physical(tree, post_plan, TerminalDemand::Count)?;
    bound_template_window(&mut tpl, &mut params, bound)?;
    Ok((tpl, params, relations))
}

// ============================================================================
// Reference evaluators (single-relation & multi-relation)
// ============================================================================

/// Converts a slice of entities into leaf-scalar rows suitable for [`eval_fused_multi_projected`].
pub fn relation_rows<T: Queryable>(dataset: &[T]) -> Vec<Vec<Scalar>> {
    dataset.iter().map(Queryable::leaf_scalars).collect()
}

/// Select in row order until a block needs its whole input. Only an outer
/// existence request bounds the final segment. A subquery keeps its own demand.
fn eval_blocks<R>(
    blocks: &[QueryBlock],
    params: &[Scalar],
    mut rows: Vec<R>,
    exists: bool,
    mut predicate: impl FnMut(ExprId, &R) -> Result<Scalar, EvalError>,
    mut materialize: impl FnMut(&QueryBlock, Vec<R>) -> Result<Vec<R>, EvalError>,
) -> Result<Vec<R>, EvalError> {
    let mut selection = linqr::collections::prepared::RowSelection::default();
    let mut test = |id: &ExprId, row: &R| predicate(*id, row).map(|v| v == Scalar::Bool(true));
    for block in blocks {
        if let Some(id) = block.filter {
            selection.filter(id);
        }
        if !block.semi_joins.is_empty() || matches!(block.ordering, PhysicalOrdering::By(_)) {
            rows = materialize(block, std::mem::take(&mut selection).apply(rows, &mut test)?)?;
        }
        let WindowBounds { skip, take } = block.window.resolve(params);
        if skip > 0 {
            selection.skip(skip as usize);
        }
        if let Some(n) = take {
            selection.take(n as usize);
        }
    }
    if exists {
        selection.take(1);
    }
    selection.apply(rows, test)
}

fn eval_field_blocks_multi(
    nodes: &[TypedNode],
    params: &[Scalar],
    blocks: &[QueryBlock],
    relations: &[Vec<Vec<Scalar>>],
    rows: Vec<Vec<Scalar>>,
    exists: bool,
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    eval_blocks(
        blocks,
        params,
        rows,
        exists,
        |id, row| eval_fields(nodes, params, id, &|f| row[f.0 as usize].clone()),
        |block, mut rows| {
            for sj in &block.semi_joins {
                let right_rows =
                    eval_subquery_rows(&sj.right, sj.relation_slot, params, relations)?;
                let key_slots: Vec<(FieldId, usize)> = sj.key_slots().collect();
                let mut right_keys: HashSet<Vec<Scalar>> =
                    HashSet::with_capacity(right_rows.len());
                for rr in &right_rows {
                    let mut key = Vec::with_capacity(key_slots.len());
                    let mut has_null = false;
                    for &(_, rslot) in &key_slots {
                        let k = rr[rslot].clone().checked()?;
                        has_null |= k == Scalar::Null;
                        key.push(k);
                    }
                    if !has_null {
                        right_keys.insert(key);
                    }
                }
                let mut next = Vec::with_capacity(rows.len());
                for r in rows {
                    let mut key = Vec::with_capacity(key_slots.len());
                    let mut has_null = false;
                    for &(lk, _) in &key_slots {
                        let k = r[lk.0 as usize].clone().checked()?;
                        has_null |= k == Scalar::Null;
                        key.push(k);
                    }
                    let matched = !has_null && right_keys.contains(&key);
                    if matched == sj.presence {
                        next.push(r);
                    }
                }
                rows = next;
            }
            if let PhysicalOrdering::By(keys) = &block.ordering {
                sort_field_rows_by_keys(&mut rows, nodes, params, keys)?;
            }
            Ok(rows)
        },
    )
}

fn eval_group_blocks(
    nodes: &[TypedNode],
    params: &[Scalar],
    generation: u16,
    blocks: &[QueryBlock],
    rows: Vec<Vec<Scalar>>,
    exists: bool,
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    eval_blocks(
        blocks,
        params,
        rows,
        exists,
        |id, row| eval_group_row(nodes, params, id, generation, row),
        |block, mut rows| {
            assert!(block.semi_joins.is_empty(), "semi-join after grouping");
            if let PhysicalOrdering::By(keys) = &block.ordering {
                sort_scalar_rows_by_keys(&mut rows, nodes, params, generation, keys)?;
            }
            Ok(rows)
        },
    )
}

fn eval_subquery_rows(
    sub: &PhysicalSubquery,
    slot: RelationSlot,
    params: &[Scalar],
    relations: &[Vec<Vec<Scalar>>],
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    let base_rows = relations[slot.0 as usize].clone();
    if sub.groups.is_empty() {
        eval_field_blocks_multi(&sub.nodes, params, &sub.blocks, relations, base_rows, false)
    } else {
        let first_seg = sub.groups.first().expect("at least one group");
        let entities = eval_field_blocks_multi(
            &sub.nodes,
            params,
            &first_seg.blocks,
            relations,
            base_rows,
            false,
        )?;
        let mut fold = GroupFold::new(&sub.nodes, params, &first_seg.group);
        for row in &entities {
            fold.observe_field_row(row)?;
        }
        let mut cur_rows = fold.finish()?;
        let mut cur_gen = first_seg.group.generation;
        for seg in &sub.groups[1..] {
            cur_rows =
                eval_group_blocks(&sub.nodes, params, cur_gen, &seg.blocks, cur_rows, false)?;
            let mut next_fold = GroupFold::new(&sub.nodes, params, &seg.group);
            for row in &cur_rows {
                next_fold.observe_group_row(cur_gen, row)?;
            }
            cur_rows = next_fold.finish()?;
            cur_gen = seg.group.generation;
        }
        eval_group_blocks(&sub.nodes, params, cur_gen, &sub.blocks, cur_rows, false)
    }
}

fn eval_base_population_multi(
    template: &PhysicalTemplate,
    params: &[Scalar],
    relations: &[Vec<Vec<Scalar>>],
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    match &template.join {
        None => Ok(relations[0].clone()),
        Some(join) => {
            let mut acc = eval_subquery_rows(&join.base, RelationSlot(0), params, relations)?;
            for step in &join.steps {
                let right_rows =
                    eval_subquery_rows(&step.right, step.relation_slot, params, relations)?;
                let mut joined = Vec::new();
                // Validate right keys upfront (mirrors MemoryJoin non-finite float validation).
                for r in &right_rows {
                    for &(_, rk) in &step.key_pairs {
                        let _ = r[rk.0 as usize].clone().checked()?;
                    }
                }
                for l in &acc {
                    let mut lkey = Vec::with_capacity(step.key_pairs.len());
                    let mut left_has_null = false;
                    for &(lk, _) in &step.key_pairs {
                        let v = l[lk.0 as usize].clone().checked()?;
                        left_has_null |= v == Scalar::Null;
                        lkey.push(v);
                    }
                    let mut matched_any = false;
                    if !left_has_null {
                        for r in &right_rows {
                            let mut rkey = Vec::with_capacity(step.key_pairs.len());
                            let mut right_has_null = false;
                            for &(_, rk) in &step.key_pairs {
                                let v = r[rk.0 as usize].clone();
                                right_has_null |= v == Scalar::Null;
                                rkey.push(v);
                            }
                            if !right_has_null && lkey == rkey {
                                matched_any = true;
                                let mut combined = Vec::with_capacity(l.len() + r.len());
                                combined.extend_from_slice(l);
                                combined.extend_from_slice(r);
                                let mut keep = true;
                                for &fid in &step.filters {
                                    if eval_fields(&template.nodes, params, fid, &|f| {
                                        combined[f.0 as usize].clone()
                                    })? != Scalar::Bool(true)
                                    {
                                        keep = false;
                                        break;
                                    }
                                }
                                if keep {
                                    joined.push(combined);
                                }
                            }
                        }
                    }
                    if !matched_any && step.kind == PhysicalJoinKind::Left {
                        let mut combined =
                            Vec::with_capacity(l.len() + usize::from(step.right_width));
                        combined.extend_from_slice(l);
                        combined.resize(l.len() + usize::from(step.right_width), Scalar::Null);
                        let mut keep = true;
                        for &fid in &step.filters {
                            if eval_fields(&template.nodes, params, fid, &|f| {
                                combined[f.0 as usize].clone()
                            })? != Scalar::Bool(true)
                            {
                                keep = false;
                                break;
                            }
                        }
                        if keep {
                            joined.push(combined);
                        }
                    }
                }
                acc = joined;
            }
            Ok(acc)
        }
    }
}

fn eval_grouped_population_multi(
    template: &PhysicalTemplate,
    params: &[Scalar],
    relations: &[Vec<Vec<Scalar>>],
) -> Result<(u16, Vec<Vec<Scalar>>), EvalError> {
    let base_rows = eval_base_population_multi(template, params, relations)?;
    let first_seg = template
        .groups
        .first()
        .expect("template has at least one group");
    let entities = eval_field_blocks_multi(
        &template.nodes,
        params,
        &first_seg.blocks,
        relations,
        base_rows,
        false,
    )?;
    let mut fold = GroupFold::new(&template.nodes, params, &first_seg.group);
    for row in &entities {
        fold.observe_field_row(row)?;
    }
    let mut cur_rows = fold.finish()?;
    let mut cur_gen = first_seg.group.generation;
    for seg in &template.groups[1..] {
        cur_rows =
            eval_group_blocks(&template.nodes, params, cur_gen, &seg.blocks, cur_rows, false)?;
        let mut next_fold = GroupFold::new(&template.nodes, params, &seg.group);
        for row in &cur_rows {
            next_fold.observe_group_row(cur_gen, row)?;
        }
        cur_rows = next_fold.finish()?;
        cur_gen = seg.group.generation;
    }
    cur_rows = eval_group_blocks(
        &template.nodes,
        params,
        cur_gen,
        &template.blocks,
        cur_rows,
        template.demand == TerminalDemand::Exists,
    )?;
    Ok((cur_gen, cur_rows))
}

/// Multi-relation Oracle B (projected/grouped/entity scalar rows): evaluates `template` over
/// `relations` (indexed by [`RelationSlot`]) and returns one `Vec<Scalar>` per output row.
pub fn eval_fused_multi_projected(
    template: &PhysicalTemplate,
    params: &[Scalar],
    relations: &[Vec<Vec<Scalar>>],
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    let shape = match &template.demand {
        TerminalDemand::Rows(shape) | TerminalDemand::First(shape) => shape,
        _ => &ProjectionShape::AllEntityColumns,
    };
    if template.groups.is_empty() {
        let base_rows = eval_base_population_multi(template, params, relations)?;
        let rows = eval_field_blocks_multi(
            &template.nodes,
            params,
            &template.blocks,
            relations,
            base_rows,
            template.demand == TerminalDemand::Exists,
        )?;
        rows.into_iter()
            .map(|row| match shape {
                ProjectionShape::AllEntityColumns => row.into_iter().map(Scalar::checked).collect(),
                ProjectionShape::Exprs(exprs) => exprs
                    .iter()
                    .map(|&e| {
                        eval_fields(&template.nodes, params, e, &|fid| {
                            row[fid.0 as usize].clone()
                        })
                    })
                    .collect(),
            })
            .collect()
    } else {
        let (gen, rows) = eval_grouped_population_multi(template, params, relations)?;
        match shape {
            ProjectionShape::AllEntityColumns => Ok(rows),
            ProjectionShape::Exprs(exprs) => {
                project_group_rows(&template.nodes, params, gen, rows, exprs)
            }
        }
    }
}

/// Multi-relation Oracle B (count).
pub fn eval_fused_multi_count(
    template: &PhysicalTemplate,
    params: &[Scalar],
    relations: &[Vec<Vec<Scalar>>],
) -> Result<usize, EvalError> {
    let (generation, rows) = if template.groups.is_empty() {
        let base_rows = eval_base_population_multi(template, params, relations)?;
        (
            None,
            eval_field_blocks_multi(
                &template.nodes,
                params,
                &template.blocks,
                relations,
                base_rows,
                template.demand == TerminalDemand::Exists,
            )?,
        )
    } else {
        let (generation, rows) = eval_grouped_population_multi(template, params, relations)?;
        (Some(generation), rows)
    };
    if !template.projection_checks.is_empty() {
        let limit = if matches!(template.demand, TerminalDemand::Exists) {
            1
        } else {
            rows.len()
        };
        for row in rows.iter().take(limit) {
            for &id in &template.projection_checks {
                match generation {
                    Some(g) => eval_group_row(&template.nodes, params, id, g, row)?,
                    None => eval_fields(&template.nodes, params, id, &|f| {
                        row[f.0 as usize].clone()
                    })?,
                };
            }
        }
    }
    Ok(rows.len())
}

/// Multi-relation Oracle B (exists).
pub fn eval_fused_multi_exists(
    template: &PhysicalTemplate,
    params: &[Scalar],
    relations: &[Vec<Vec<Scalar>>],
) -> Result<bool, EvalError> {
    Ok(eval_fused_multi_count(template, params, relations)? > 0)
}

/// Multi-relation Oracle B (whole-query aggregates).
pub fn eval_fused_multi_aggregate(
    template: &PhysicalTemplate,
    params: &[Scalar],
    relations: &[Vec<Vec<Scalar>>],
) -> Result<Vec<Scalar>, StorageError> {
    let TerminalDemand::Aggregate(ops) = &template.demand else {
        return Err(StorageError::unsupported("expected an aggregate demand"));
    };
    let mut accs: Vec<AggregateAcc> = ops.iter().copied().map(AggregateAcc::from_op).collect();
    if template.groups.is_empty() {
        let base_rows = eval_base_population_multi(template, params, relations)?;
        let rows = eval_field_blocks_multi(
            &template.nodes,
            params,
            &template.blocks,
            relations,
            base_rows,
            template.demand == TerminalDemand::Exists,
        )?;
        for row in &rows {
            for (acc, &op) in accs.iter_mut().zip(ops) {
                match op.expr() {
                    None => acc.step_scalar(Scalar::Null)?,
                    Some(expr) => acc.step_scalar(eval_fields(
                        &template.nodes,
                        params,
                        expr,
                        &|fid| row[fid.0 as usize].clone(),
                    )?)?,
                }
            }
        }
    } else {
        let (gen, rows) = eval_grouped_population_multi(template, params, relations)?;
        for row in &rows {
            for (acc, &op) in accs.iter_mut().zip(ops) {
                match op.expr() {
                    None => acc.step_scalar(Scalar::Null)?,
                    Some(expr) => acc
                        .step_scalar(eval_group_row(&template.nodes, params, expr, gen, row)?)?,
                }
            }
        }
    }
    Ok(accs
        .into_iter()
        .map(AggregateAcc::finish)
        .collect::<Result<Vec<_>, _>>()?)
}

/// Oracle B (whole-entity): evaluates an ungrouped single-relation `PhysicalTemplate` + `&[Scalar]` block by block.
pub fn eval_fused_rows<T: Queryable>(
    template: &PhysicalTemplate,
    params: &[Scalar],
    dataset: &[T],
) -> Result<Vec<T>, EvalError> {
    assert!(
        template.groups.is_empty() && template.join.is_none(),
        "grouped or joined templates yield projected scalar rows; call eval_fused_projected or eval_fused_multi_projected"
    );
    eval_blocks(
        &template.blocks,
        params,
        dataset.iter().map(T::duplicate).collect(),
        template.demand == TerminalDemand::Exists,
        |id, row| eval_expr(&template.nodes, params, id, row),
        |block, mut rows| {
            assert!(
                block.semi_joins.is_empty(),
                "semi-joins require eval_fused_multi_projected"
            );
            if let PhysicalOrdering::By(keys) = &block.ordering {
                sort_rows_by_keys(&mut rows, &template.nodes, params, keys)?;
            }
            Ok(rows)
        },
    )
}

/// Oracle B (count): counts surviving rows of a single-relation `template` across ungrouped and grouped pipelines.
pub fn eval_fused_count<T: Queryable>(
    template: &PhysicalTemplate,
    params: &[Scalar],
    dataset: &[T],
) -> Result<usize, EvalError> {
    eval_fused_multi_count(template, params, &[relation_rows(dataset)])
}

/// Oracle B (projected/grouped rows): evaluates a single-relation `template` over `dataset` and returns one
/// `Vec<Scalar>` per output row according to the template's [`ProjectionShape`].
pub fn eval_fused_projected<T: Queryable>(
    template: &PhysicalTemplate,
    params: &[Scalar],
    dataset: &[T],
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    eval_fused_multi_projected(template, params, &[relation_rows(dataset)])
}

/// Oracle B (aggregates): evaluates `TerminalDemand::Aggregate(ops)` over the population left by
/// the fused blocks (ungrouped or grouped), in its resulting order.
pub fn eval_fused_aggregate<T: Queryable>(
    template: &PhysicalTemplate,
    params: &[Scalar],
    dataset: &[T],
) -> Result<Vec<Scalar>, StorageError> {
    eval_fused_multi_aggregate(template, params, &[relation_rows(dataset)])
}

// ============================================================================
// Driver contract: template -> artifact
// ============================================================================

/// Compiles a value-free template into an artifact in the adapter's own form.
pub trait PlanCompiler {
    type Artifact: Send + Sync + 'static;
    /// Why this adapter declines a template.
    type Refusal: std::error::Error + Send + Sync + 'static;
    /// Pure structural compilation: the template holds no parameter value.
    fn compile(template: &PhysicalTemplate) -> Result<Self::Artifact, Self::Refusal>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use linqr::exec::SyncAdapter;
    use linqr::prelude::*;
    use linqr::Decimal;
    use linqr_fixture::{LedgerLine, LedgerOrder, Product, Tier};

    #[test]
    fn lower_to_physical_prunes_dead_unwindowed_sort_for_count_and_exists() {
        let sorted = Product::plan()
            .query(|p| p.available)
            .order_by(|p| (p.price, p.name));

        for demand in [TerminalDemand::Count, TerminalDemand::Exists] {
            let (tpl, _) = lower_to_physical::<Product>(None, &sorted, demand).unwrap();
            assert_eq!(tpl.blocks.len(), 1);
            assert_eq!(tpl.blocks[0].ordering, PhysicalOrdering::Unordered);
        }

        // Rows demand preserves the sort:
        let (rows_tpl, _) = lower_to_physical::<Product>(
            None,
            &sorted,
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        )
        .unwrap();
        assert!(matches!(rows_tpl.blocks[0].ordering, PhysicalOrdering::By(_)));

        // Windowed sort before count is preserved because `Take(2)` depends on the sort order
        // when followed by another filter:
        let windowed = Product::plan()
            .order_by(|p| p.price)
            .take(2)
            .query(|p| p.available);
        let (win_tpl, _) =
            lower_to_physical::<Product>(None, &windowed, TerminalDemand::Count).unwrap();
        assert_eq!(win_tpl.blocks.len(), 2);
        assert!(matches!(win_tpl.blocks[0].ordering, PhysicalOrdering::By(_)));
        assert_eq!(win_tpl.blocks[1].ordering, PhysicalOrdering::Unordered);

        // Potentially erroring sort (`10 / price`) is never optimized away:
        let fallible_sort = Product::plan()
            .order_by(q!(|p| 10 / p.price))
            .query(q!(|p| p.price != 0));
        let (err_tpl, _) =
            lower_to_physical::<Product>(None, &fallible_sort, TerminalDemand::Count).unwrap();
        assert!(err_tpl
            .blocks
            .iter()
            .any(|b| matches!(b.ordering, PhysicalOrdering::By(_))));
    }

    #[test]
    fn lower_to_physical_splits_group_segments_and_matches_unfused_oracle() {
        let seed = vec![
            Product {
                id: 1,
                tenant_id: 7,
                name: "A".into(),
                category: "GPU".into(),
                available: true,
                featured: false,
                adult_only: false,
                tier: linqr_fixture::Tier::Vip,
                price: 400,
                discount: Some(10),
                tag: None,
            },
            Product {
                id: 2,
                tenant_id: 7,
                name: "B".into(),
                category: "GPU".into(),
                available: true,
                featured: true,
                adult_only: false,
                tier: linqr_fixture::Tier::Standard,
                price: 600,
                discount: None,
                tag: None,
            },
            Product {
                id: 3,
                tenant_id: 9,
                name: "C".into(),
                category: "CPU".into(),
                available: true,
                featured: false,
                adult_only: false,
                tier: linqr_fixture::Tier::Vip,
                price: 500,
                discount: Some(50),
                tag: None,
            },
        ];

        let scope = Product::plan().query(|p| p.tenant_id == 7);
        let grouped = Product::plan()
            .query(|p| p.available)
            .group_by(|p| p.category.clone())
            .select(|g| (g.key, g.count(), g.sum(|p| p.price), g.avg(|p| p.price)))
            .query(|r| r.1 >= 1)
            .order_by(|r| (r.0.clone(), r.2));

        let (tpl, params) = lower_to_physical(
            Some(&scope),
            &grouped,
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        )
        .unwrap();
        assert_eq!(tpl.groups.len(), 1);
        assert_eq!(tpl.blocks.len(), 1);
        // Post-group `r.0` covers the unique group key, so trailing tie-breaker `r.2` is normalized away!
        if let PhysicalOrdering::By(keys) = &tpl.blocks[0].ordering {
            assert_eq!(keys.len(), 1);
        } else {
            panic!("expected post-group ordering");
        }
        assert_eq!(
            eval_fused_projected(&tpl, &params, &seed),
            eval_unfused_projected(Some(&scope), &grouped, &seed),
        );
    }

    struct TestTable<T: Queryable> {
        name: &'static str,
        scope: Option<Plan<T>>,
    }

    impl<T: Queryable> Clone for TestTable<T> {
        fn clone(&self) -> Self {
            Self {
                name: self.name,
                scope: self.scope.clone(),
            }
        }
    }

    impl<T: Queryable> LinqSource for TestTable<T> {
        type Entity = T;
        type Family = SyncAdapter;
    }

    #[derive(Clone)]
    struct TestJoinBackend(StorageRelation<&'static str>);

    impl JoinBackend for TestJoinBackend {
        type Family = SyncAdapter;
        type Source<Shape: Queryable> = JoinedSource<Self, Shape>;
        fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape> {
            JoinedSource::new(tree)
        }
    }

    impl<T: Queryable> JoinSource for TestTable<T> {
        type Backend = TestJoinBackend;
        fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
            TestJoinBackend(
                StorageRelation::from_table::<T>(self.name, self.scope.as_deref()).with_plan(&plan),
            )
        }
    }

    impl<T: Queryable> JoinStart for TestTable<T> {}

    impl<S: JoinSource<Backend = Self>> RelationshipBackend<S> for TestJoinBackend {
        type Filtered = TestRelated<S::Entity>;
        fn related(
            left: S,
            plan: LogicalPlan<S::Entity>,
            right: Self,
            on: Result<JoinExpression, EvalError>,
            presence: bool,
        ) -> Self::Filtered {
            let left_rel = left.join_leaf(plan).0;
            TestRelated(
                left_rel.with_semi_join(right.0, on, presence),
                std::marker::PhantomData,
            )
        }
    }

    #[derive(Clone)]
    struct TestRelated<T>(
        StorageRelation<&'static str>,
        std::marker::PhantomData<fn() -> T>,
    );

    impl<T: Queryable> LinqSource for TestRelated<T> {
        type Entity = T;
        type Family = SyncAdapter;
    }

    impl<T: Queryable> JoinSource for TestRelated<T> {
        type Backend = TestJoinBackend;
        fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
            TestJoinBackend(self.0.with_plan(&plan))
        }
    }

    impl<T: Queryable> JoinStart for TestRelated<T> {}

    fn map_tree(tree: &JoinTree<TestJoinBackend>) -> JoinTree<StorageRelation<&'static str>> {
        match tree {
            JoinTree::Source(b) => JoinTree::Source(b.0.clone()),
            JoinTree::Invalid(e) => JoinTree::Invalid(e.clone()),
            JoinTree::Filter(inner, expr) => JoinTree::Filter(
                Box::new(map_tree(inner)),
                JoinExpression {
                    schema: expr.schema,
                    arena: expr.arena.clone(),
                    root: expr.root,
                },
            ),
            JoinTree::Inner {
                left,
                right,
                on,
                left_width,
            } => JoinTree::Inner {
                left: Box::new(map_tree(left)),
                right: right.0.clone(),
                on: JoinExpression {
                    schema: on.schema,
                    arena: on.arena.clone(),
                    root: on.root,
                },
                left_width: *left_width,
            },
            JoinTree::Left {
                left,
                right,
                on,
                left_width,
                right_width,
            } => JoinTree::Left {
                left: Box::new(map_tree(left)),
                right: right.0.clone(),
                on: JoinExpression {
                    schema: on.schema,
                    arena: on.arena.clone(),
                    root: on.root,
                },
                left_width: *left_width,
                right_width: *right_width,
            },
        }
    }

    #[test]
    fn joined_input_windows_and_final_window_have_independent_bindings() {
        let lower = |skip, right_take, final_take| {
            let orders = TestTable::<LedgerOrder> {
                name: "orders",
                scope: None,
            };
            let lines = TestTable::<LedgerLine> {
                name: "lines",
                scope: None,
            };
            let selection = orders
                .query(|o| o.tenant_id >= 2u64)
                .order_by(|o| o.id)
                .skip(skip)
                .join(
                    lines
                        .order_by(|l| l.id)
                        .take(right_take)
                        .on(|o, l| o.id == l.order_id),
                )
                .select(|o, l| (o.id, l.id))
                .take(final_take);
            let (src, plan) = selection.into_parts();
            lower_join_to_physical(&map_tree(src.tree()), &plan, TerminalDemand::Count).unwrap()
        };
        let (template, first_params, _) = lower(2, 2, 2);
        let (rebound, second_params, _) = lower(3, 4, 5);
        assert_eq!(template, rebound);

        let join = template.join.as_ref().unwrap();
        let base = join.base.blocks[0].window;
        let right = join.steps[0].right.blocks[0].window;
        let last = template.blocks[0].window;
        assert_eq!(base.resolve(&first_params).skip, 2);
        assert_eq!(right.resolve(&first_params).take, Some(2));
        assert_eq!(last.resolve(&first_params).take, Some(2));
        assert_eq!(base.resolve(&second_params).skip, 3);
        assert_eq!(right.resolve(&second_params).take, Some(4));
        assert_eq!(last.resolve(&second_params).take, Some(5));
    }

    #[test]
    fn multi_relation_join_and_semi_join_templates_are_value_free_and_match_memory_oracle() {
        let orders_seed = vec![
            LedgerOrder {
                id: 1,
                tenant_id: 7,
                region: "NA".into(),
                customer: "Acme".into(),
                tier: Tier::Vip,
                tax_rate: "0.08".parse().unwrap(),
                credit: None,
            },
            LedgerOrder {
                id: 2,
                tenant_id: 7,
                region: "NA".into(),
                customer: "Beta".into(),
                tier: Tier::Standard,
                tax_rate: "0.08".parse().unwrap(),
                credit: Some("5.00".parse().unwrap()),
            },
            LedgerOrder {
                id: 3,
                tenant_id: 9,
                region: "EU".into(),
                customer: "OtherTenant".into(),
                tier: Tier::Vip,
                tax_rate: "0.20".parse().unwrap(),
                credit: None,
            },
        ];
        let lines_seed = vec![
            LedgerLine {
                id: 10,
                order_id: 1,
                line_no: 1,
                sku: "GPU-1".into(),
                qty: Decimal::from(2),
                unit_price: "199.95".parse().unwrap(),
                rebate: None,
            },
            LedgerLine {
                id: 11,
                order_id: 1,
                line_no: 2,
                sku: "NIC-1".into(),
                qty: Decimal::from(1),
                unit_price: "50.10".parse().unwrap(),
                rebate: None,
            },
            LedgerLine {
                id: 12,
                order_id: 3,
                line_no: 1,
                sku: "GPU-1".into(),
                qty: Decimal::from(10),
                unit_price: "199.95".parse().unwrap(),
                rebate: None,
            },
        ];

        // 1. Build physical templates with DIFFERENT runtime parameters & table names -> templates MUST be equal!
        let build_join_query =
            |tenant: u64, min_line: i64, orders_name: &'static str, lines_name: &'static str| {
                let orders_tbl = TestTable::<LedgerOrder> {
                    name: orders_name,
                    scope: Some(LedgerOrder::plan().query(move |o| o.tenant_id == tenant)),
                };
                let lines_tbl = TestTable::<LedgerLine> {
                    name: lines_name,
                    scope: None,
                };
                let q = orders_tbl
                    .join(
                        lines_tbl
                            .query(move |l| l.line_no >= min_line)
                            .on(|o, l| o.id == l.order_id),
                    )
                    .select(|o, l| (o.region.clone(), l.unit_price * l.qty))
                    .group_by(|r| r.0.clone())
                    .select(|g| (g.key, g.count(), g.sum(|r| r.1)))
                    .order_by(|r| r.0.clone());
                let (src, plan) = q.into_parts();
                lower_join_to_physical(
                    &map_tree(src.tree()),
                    &plan,
                    TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
                )
                .unwrap()
            };

        let (tpl_a, params_a, rels_a) = build_join_query(7, 1, "orders_2025", "lines_2025");
        let (tpl_b, params_b, rels_b) = build_join_query(42, 5, "orders_2026", "lines_2026");
        assert_eq!(
            tpl_a, tpl_b,
            "PhysicalTemplate must be 100% value- and table-name-free"
        );
        assert_ne!(params_a, params_b);
        assert_eq!(rels_a, vec!["orders_2025", "lines_2025"]);
        assert_eq!(rels_b, vec!["orders_2026", "lines_2026"]);

        // 2. Compare multi-relation reference evaluator against core in-memory execution!
        let mem_orders = (&orders_seed).scoped(|o| o.tenant_id == 7);
        let mem_expected: Vec<(String, u64, Decimal)> = mem_orders
            .join(
                (&lines_seed)
                    .query(|l| l.line_no >= 1)
                    .on(|o, l| o.id == l.order_id),
            )
            .select(|o, l| (o.region.clone(), l.unit_price * l.qty))
            .group_by(|r| r.0.clone())
            .select(|g| (g.key, g.count(), g.sum(|r| r.1)))
            .order_by(|r| r.0.clone())
            .all()
            .run()
            .unwrap();

        let multi_rows = eval_fused_multi_projected(
            &tpl_a,
            &params_a,
            &[relation_rows(&orders_seed), relation_rows(&lines_seed)],
        )
        .unwrap();
        let multi_decoded: Vec<(String, u64, Decimal)> = multi_rows
            .into_iter()
            .map(|r| FromRow::try_from_row(&mut r.into_iter()).expect("valid fixture row"))
            .collect();
        assert_eq!(multi_decoded, mem_expected);
        assert_eq!(
            multi_decoded,
            vec![("NA".to_owned(), 2, "450".parse::<Decimal>().unwrap())]
        );

        // 3. Semi-join (`without`) with sealed mandatory scope also matches core in-memory execution.
        let orders_tbl = TestTable::<LedgerOrder> {
            name: "orders",
            scope: Some(LedgerOrder::plan().query(|o| o.tenant_id == 7)),
        };
        let lines_tbl = TestTable::<LedgerLine> {
            name: "lines",
            scope: None,
        };
        let without_q = orders_tbl
            .without(lines_tbl.on(|o, l| o.id == l.order_id))
            .order_by(|o| o.id);
        let (rel_src, rel_plan) = without_q.into_parts();
        let (semi_tpl, semi_params, semi_rels) = lower_relation_to_physical(
            &rel_src.0,
            &rel_plan,
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        )
        .unwrap();
        assert_eq!(semi_rels, vec!["orders", "lines"]);
        let semi_rows = eval_fused_multi_projected(
            &semi_tpl,
            &semi_params,
            &[relation_rows(&orders_seed), relation_rows(&lines_seed)],
        )
        .unwrap();
        assert_eq!(semi_rows.len(), 1);
        assert_eq!(semi_rows[0][0], Scalar::U64(2));
    }

    #[test]
    fn composite_key_left_join_lowers_and_matches_memory_oracle() {
        let orders_seed = vec![
            LedgerOrder {
                id: 1,
                tenant_id: 7,
                region: "NA".into(),
                customer: "GPU-1".into(),
                tier: Tier::Vip,
                tax_rate: "0.08".parse().unwrap(),
                credit: None,
            },
            LedgerOrder {
                id: 2,
                tenant_id: 7,
                region: "NA".into(),
                customer: "NIC-1".into(),
                tier: Tier::Standard,
                tax_rate: "0.08".parse().unwrap(),
                credit: None,
            },
            LedgerOrder {
                id: 3,
                tenant_id: 9,
                region: "EU".into(),
                customer: "OTHER".into(),
                tier: Tier::Vip,
                tax_rate: "0.20".parse().unwrap(),
                credit: None,
            },
        ];
        let lines_seed = vec![
            LedgerLine {
                id: 10,
                order_id: 1,
                line_no: 1,
                sku: "GPU-1".into(),
                qty: Decimal::from(2),
                unit_price: "199.95".parse().unwrap(),
                rebate: None,
            },
            LedgerLine {
                id: 11,
                order_id: 1,
                line_no: 2,
                sku: "NIC-1".into(),
                qty: Decimal::from(1),
                unit_price: "50.10".parse().unwrap(),
                rebate: None,
            },
            LedgerLine {
                id: 12,
                order_id: 3,
                line_no: 1,
                sku: "GPU-1".into(),
                qty: Decimal::from(10),
                unit_price: "199.95".parse().unwrap(),
                rebate: None,
            },
        ];

        let orders_tbl = TestTable::<LedgerOrder> {
            name: "orders",
            scope: None,
        };
        let lines_tbl = TestTable::<LedgerLine> {
            name: "lines",
            scope: None,
        };
        let q = orders_tbl
            .left_join(lines_tbl, |o, l| o.id == l.order_id && o.customer == l.sku)
            .select(|o, l| (o.id, l.id))
            .order_by(|r| r.0);
        let (src, plan) = q.into_parts();
        let (tpl, params, rels) = lower_join_to_physical(
            &map_tree(src.tree()),
            &plan,
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        )
        .unwrap();
        assert_eq!(rels, vec!["orders", "lines"]);
        let step = &tpl.join.as_ref().unwrap().steps[0];
        assert_eq!(step.kind, PhysicalJoinKind::Left);
        assert_eq!(step.key_pairs.len(), 2);
        assert_eq!(
            step.right_width as usize,
            <LedgerLine as linqr::Queryable>::LEAVES
        );

        let mem_expected: Vec<(u64, Option<u64>)> = (&orders_seed)
            .left_join(&lines_seed, |o, l| o.id == l.order_id && o.customer == l.sku)
            .select(|o, l| (o.id, l.id))
            .order_by(|r| r.0)
            .all()
            .run()
            .unwrap();

        let fused_rows = eval_fused_multi_projected(
            &tpl,
            &params,
            &[relation_rows(&orders_seed), relation_rows(&lines_seed)],
        )
        .unwrap();
        let fused_decoded: Vec<(u64, Option<u64>)> = fused_rows
            .into_iter()
            .map(|r| FromRow::try_from_row(&mut r.into_iter()).expect("valid left-join row"))
            .collect();

        assert_eq!(fused_decoded, mem_expected);
        assert_eq!(
            fused_decoded,
            vec![(1, Some(10)), (2, None), (3, None)]
        );
    }
}

#[test]
fn exhausted_physical_slots_refuse_without_rebinding_an_earlier_value() {
    let mut values = vec![Scalar::U64(17); usize::from(u16::MAX)];
    assert_eq!(push_window_param(&mut values, 12), Ok(ParamId(u16::MAX)));
    assert_eq!(
        push_window_param(&mut values, 34),
        Err(EvalError::Capture(CaptureError::ArenaParameters))
    );
    assert_eq!(values.len(), 65536);
    assert_eq!(values[0], Scalar::U64(17));
    assert_eq!(values.last(), Some(&Scalar::U64(12)));
    assert!(next_slot(65534, 3).is_err());
}
