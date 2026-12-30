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
    ColType, ColumnDef, DecodeError, EncodeError, FromRow, Queryable, QueryableEnum, RowAccess,
    Schema, SymVal, decode_from_access,
};
pub use linqr::ir::*;

// Negating an ordinary comparison accepts null operands. Its complement
// would discard those rows. Nullable equality already treats null as a value.
#[cfg(any(feature = "columnar", feature = "vector"))]
pub(crate) fn filter_comparison(
    node: &ExprNode,
    nodes: &[TypedNode],
    negated: bool,
) -> Option<FieldComparison> {
    let mut cmp = node.field_comparison(nodes)?;
    if negated {
        if let ExprNode::Cmp(_, a, b) = node
            && (nodes[a.0 as usize].ty.nullable || nodes[b.0 as usize].ty.nullable)
        {
            return None;
        }
        cmp.op = cmp.op.complement_non_null();
    }
    Some(cmp)
}

pub use linqr::join::*;
pub use linqr::query::{AsyncExecutor, BoxFuture, Collect, Executor, Fetch, LinqSource, Query};
pub use linqr::value::{Date, Decimal, Duration, Timestamp, Uuid};

use std::collections::HashSet;
use std::sync::Arc;

mod error;
mod eval;
pub use error::*;
pub use eval::*;

/// Only the first block operating on input rows can restrict a source scan.
/// A post-group filter applies to group outputs, even when the input has no blocks.
pub(crate) fn input_filter(groups: &[GroupSegment], blocks: &[QueryBlock]) -> Option<ExprId> {
    groups.first().map_or(blocks, |g| &g.blocks).first()?.filter
}

/// Visit conjuncts in evaluation order. Return false on reaching a checked
/// expression. An OR is a single conjunct, even when some branches are safe.
#[cfg(any(
    feature = "kv",
    feature = "columnar",
    feature = "vector",
    feature = "doc"
))]
pub(crate) fn visit_infallible_prefix(
    nodes: &[TypedNode],
    id: ExprId,
    visit: &mut impl FnMut(ExprId),
) -> bool {
    if let ExprNode::And(items) = &nodes[id.0 as usize].op {
        return items
            .iter()
            .all(|&child| visit_infallible_prefix(nodes, child, visit));
    }
    if expression_is_fallible(nodes, id) {
        return false;
    }
    visit(id);
    true
}

// ============================================================================
// Physical template (holds no parameter or relation values) and stage fuser
// ============================================================================

/// Zero-based index into the sidecar `relations: Vec<Meta>` slice produced during multi-relation
/// lowering (`0` = base/leftmost relation, `1..` = semi-joined or joined foreign relations).
/// Carries no table or collection name so [`PhysicalTemplate`] remains value-free and cacheable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RelationSlot(pub u16);

/// Ordering requirement for a [`QueryBlock`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PhysicalOrdering {
    /// No specific output ordering is required.
    Unordered,
    /// Rows must be ordered by these sort keys (guaranteed non-empty).
    By(Vec<SortSpec>), // Guaranteed non-empty when `By`
}

/// The shape of a fused window. Each parameter points to an unsigned row count in the
/// execution bindings, including windows on joined inputs and before grouping.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PhysicalWindow {
    /// No offset or limit is applied.
    Unbounded,
    /// Window produces zero rows regardless of input.
    Empty,
    /// Keeps at most the first `N` rows, where `N` is bound at the parameter slot.
    Take(ParamId),
    /// Skips `skip` rows and optionally keeps at most `take` rows.
    Offset {
        /// Parameter slot holding the number of leading rows to skip.
        skip: ParamId,
        /// Optional parameter slot holding the maximum number of rows to yield.
        take: Option<ParamId>,
    },
}

impl PhysicalWindow {
    /// Resolve the current request's offset and limit.
    pub fn resolve(self, params: &[Scalar]) -> WindowBounds {
        match self {
            Self::Unbounded => WindowBounds {
                skip: 0,
                take: None,
            },
            Self::Empty => WindowBounds {
                skip: 0,
                take: Some(0),
            },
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
    /// Number of leading rows to skip.
    pub skip: u64,
    /// Maximum number of rows to return, or `None` if unbounded.
    pub take: Option<u64>,
}

fn window_param(params: &[Scalar], id: ParamId) -> u64 {
    let Scalar::U64(n) = params[id.0 as usize] else {
        unreachable!("a window parameter is an unsigned row count");
    };
    n
}

pub(crate) fn next_slot(existing: usize, additional: usize) -> Result<ParamId, EvalError> {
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

/// Value-free physical lowering of a join or semi-join input relation.
/// Every [`ParamId`] inside `nodes` indexes into the enclosing [`PhysicalTemplate`]'s `param_kinds`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PhysicalSubquery {
    /// Sealed filter roots in this input arena, before fusion with user predicates.
    pub mandatory_scope: Vec<ExprId>,
    /// Schema of the input relation.
    pub schema: &'static Schema,
    /// Interned typed expression nodes referenced by `groups` and `blocks`.
    pub nodes: Vec<TypedNode>,
    /// Grouped pipeline segments executed before `blocks`.
    pub groups: Vec<GroupSegment>,
    /// Ungrouped or post-group query blocks for this subquery.
    pub blocks: Vec<QueryBlock>,
}

/// Value-free correlated residual predicate over `(left, right)` semi-join columns.
/// Field IDs `0..left_width` reference the enclosing relation; `left_width..` reference the right subquery.
/// Parameter IDs point into the root [`PhysicalTemplate`]'s shared parameter list.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PhysicalResidual {
    /// Combined schema covering left and right columns.
    pub schema: &'static Schema,
    /// Number of leaf columns belonging to the enclosing (left) relation.
    pub left_width: u16,
    /// Interned typed expression nodes for the residual predicate.
    pub nodes: Vec<TypedNode>,
    /// Root boolean expression node in `nodes`.
    pub root: ExprId,
}

/// Correlated `EXISTS` (`presence == true`, `.with(..)`) or `NOT EXISTS`
/// (`presence == false`, `.without(..)`) semi-join predicate evaluated within a [`QueryBlock`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PhysicalSemiJoin {
    /// Sidecar relation slot identifying the right-hand input relation.
    pub relation_slot: RelationSlot,
    /// `true` for `EXISTS` (`.with`), `false` for `NOT EXISTS` (`.without`).
    pub presence: bool,
    /// Non-null equijoin key pairs `(left_key_in_enclosing_relation, right_key_in_right_schema)`.
    pub key_pairs: Vec<(FieldId, FieldId)>,
    /// Optional correlated residual predicate evaluated alongside `key_pairs`.
    pub residual: Option<PhysicalResidual>,
    /// Lowered physical subquery for the right-hand relation.
    pub right: PhysicalSubquery,
}

impl PhysicalSemiJoin {
    /// A qualified branch projects the original keys in its leading group slots.
    pub fn key_slots(&self) -> impl Iterator<Item = (FieldId, usize)> + '_ {
        let grouped = !self.right.groups.is_empty();
        self.key_pairs
            .iter()
            .enumerate()
            .map(move |(idx, &(lk, rk))| (lk, if grouped { idx } else { usize::from(rk.0) }))
    }
}

/// Join semantics for a [`PhysicalJoinStep`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PhysicalJoinKind {
    /// Emits rows only when matching rows exist on both sides.
    Inner,
    /// Preserves unmatched left rows with null-padded right columns.
    Left,
}

/// One `INNER JOIN` or `LEFT JOIN` step appending `right` onto the accumulated left relation.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PhysicalJoinStep {
    /// Whether this step is an inner or left outer join.
    pub kind: PhysicalJoinKind,
    /// Sidecar relation slot identifying the right-hand relation.
    pub relation_slot: RelationSlot,
    /// Lowered physical subquery for the right-hand relation.
    pub right: PhysicalSubquery,
    /// Non-null equijoin key pairs `(left_key_in_0..left_width, right_key_in_right_schema)`.
    pub key_pairs: Vec<(FieldId, FieldId)>,
    /// Optional non-equijoin residual `ON` predicate evaluated alongside `key_pairs` before
    /// `LEFT JOIN` null-padding.
    pub residual: Option<PhysicalResidual>,
    /// Leaf column count of the accumulated left shape prior to this join step.
    pub left_width: u16,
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

impl PhysicalJoinSpec {
    // Only visible branches contribute columns. A membership input has a
    // physical slot, but never shifts the positions of the joined rows.
    fn source_column(&self, field: FieldId) -> (usize, RelationSlot, FieldId) {
        let i = self.steps.partition_point(|s| s.left_width <= field.0);
        match self.steps[..i].last() {
            Some(step) => (i, step.relation_slot, FieldId(field.0 - step.left_width)),
            None => (0, RelationSlot(0), field),
        }
    }
}

/// Per-group partition, ordering, and slice specification (`group_by(..).top(..)`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PhysicalGroupWindow {
    /// Partition key expressions grouping input rows.
    pub keys: Vec<ExprId>,
    /// Intra-partition ordering keys.
    pub order: Vec<SortSpec>,
    /// Offset and limit applied independently within each partition.
    pub window: PhysicalWindow,
}

/// One fused pipeline block combining optional filtering, semi-joins, ordering,
/// windowing, and per-group slicing.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct QueryBlock {
    /// A preceding stage must finish even when this block produces no rows.
    pub requires_input: bool,
    /// Optional filter predicate applied before ordering and windowing.
    pub filter: Option<ExprId>,
    /// Correlated semi-join predicates evaluated within this block.
    pub semi_joins: Vec<PhysicalSemiJoin>,
    /// Expressions this stage must evaluate in order, even if the ordering is redundant.
    /// Inherited tie breakers belong to their original stage.
    pub order_checks: Vec<ExprId>,
    /// Prefix of the effective ordering introduced here. Stable executors
    /// already preserve the remaining keys through filters and windows.
    pub local_order_len: usize,
    /// Effective row ordering after this block.
    pub ordering: PhysicalOrdering,
    /// Offset and limit window applied to this block's output.
    pub window: PhysicalWindow,
    /// Optional per-group partition-order-slice window (`group_by(..).top(..)` / `.order_by(..).take(..)`).
    pub group_window: Option<PhysicalGroupWindow>,
}

/// Output column layout requested by a row-producing terminal.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ProjectionShape {
    /// Selects all columns of the active entity or last group output in schema order.
    AllEntityColumns,
    /// Selects the specified list of projected expressions.
    Exprs(Vec<ExprId>),
}

/// Terminal operation requested at the end of a [`PhysicalTemplate`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TerminalDemand {
    /// Return all matching rows with the given projection shape.
    Rows(ProjectionShape),
    /// Return at most the first matching row with the given projection shape.
    First(ProjectionShape),
    /// Compute one row of whole-query aggregate measures.
    Aggregate(Vec<AggregateOp>),
    /// Return the total count of matching rows.
    Count,
    /// Return whether at least one matching row exists.
    Exists,
}

impl QueryBlock {
    /// Returns `true` if this block's filter predicate contains a fallible expression.
    pub fn checked_filter(&self, nodes: &[TypedNode]) -> bool {
        self.filter
            .is_some_and(|id| expression_is_fallible(nodes, id))
    }

    /// Returns `true` if this block has fallible ordering expressions that must be evaluated.
    pub fn checked_order(&self) -> bool {
        !self.order_checks.is_empty()
    }

    fn can_error(&self, nodes: &[TypedNode]) -> bool {
        self.checked_filter(nodes)
            || self.checked_order()
            || self.semi_joins.iter().any(|sj| {
                subquery_can_error(&sj.right)
                    || sj
                        .residual
                        .as_ref()
                        .is_some_and(|r| expression_is_fallible(&r.nodes, r.root))
            })
            || self.group_window.as_ref().is_some_and(|gw| {
                gw.keys.iter().any(|&k| expression_is_fallible(nodes, k))
                    || gw
                        .order
                        .iter()
                        .any(|s| expression_is_fallible(nodes, s.expr))
            })
    }
}

/// Barrier operation applied at the end of a [`GroupSegment`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SegmentOp {
    /// Row-collapsing `GROUP BY` / `DISTINCT` barrier.
    Group(GroupSpec),
    /// Row-preserving analytic window (`OVER (...)` / `$setWindowFields`) barrier.
    Analytic(AnalyticSpec),
}

/// A pipeline of fused [`QueryBlock`]s feeding a [`GroupSpec`] or [`AnalyticSpec`] barrier.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GroupSegment {
    /// Query blocks executed before the barrier.
    pub blocks: Vec<QueryBlock>,
    /// Partition-and-fold or analytic window operation applied at the barrier.
    pub op: SegmentOp,
    /// Consume the entire barrier input before a later stage can discard results.
    pub must_evaluate: bool,
}

impl GroupSegment {
    /// Returns the monotonic generation number emitted by this barrier.
    pub fn generation(&self) -> u16 {
        match &self.op {
            SegmentOp::Group(g) => g.generation,
            SegmentOp::Analytic(a) => a.generation,
        }
    }

    /// Returns the number of output slots emitted by this barrier.
    pub fn slot_count(&self) -> usize {
        match &self.op {
            SegmentOp::Group(g) => g.slots.len(),
            SegmentOp::Analytic(a) => a.slots.len(),
        }
    }

    /// Returns the static output types of this barrier's emitted slots.
    pub fn output_types(&self, nodes: &[TypedNode]) -> Vec<ValueType> {
        match &self.op {
            SegmentOp::Group(g) => g
                .slots
                .iter()
                .map(|s| s.output_type_nodes(nodes, &g.keys))
                .collect(),
            SegmentOp::Analytic(a) => a.slots.iter().map(|s| s.output_type_nodes(nodes)).collect(),
        }
    }

    /// Returns the underlying [`GroupSpec`] if this segment is a row-collapsing group barrier.
    pub fn as_group(&self) -> Option<&GroupSpec> {
        match &self.op {
            SegmentOp::Group(g) => Some(g),
            SegmentOp::Analytic(_) => None,
        }
    }

    fn inputs(&self) -> Vec<ExprId> {
        match &self.op {
            SegmentOp::Group(g) => g
                .keys
                .iter()
                .copied()
                .chain(g.aggregates().filter_map(|op| op.expr()))
                .collect(),
            SegmentOp::Analytic(a) => a
                .partition_by
                .iter()
                .copied()
                .chain(a.order_by.iter().map(|s| s.expr))
                .chain(a.slots.iter().filter_map(|s| s.expr()))
                .collect(),
        }
    }
}

/// Pure structural compilation input: AST nodes, `ParamKind`s, and `RelationSlot`s, never runtime
/// `Scalar` values or table/collection names. An artifact compiled from a `PhysicalTemplate`
/// therefore cannot retain stale parameter values.
#[derive(Clone, Debug, PartialEq, Eq, Hash)] // comparable, so it can key the artifact cache
pub struct PhysicalTemplate {
    /// Sealed filter roots in this input arena, before fusion with user predicates.
    pub mandatory_scope: Vec<ExprId>,
    /// Root output relation schema (entity schema or synthetic joined schema).
    pub schema: &'static Schema,
    /// Interned typed expression arena referenced by `groups`, `blocks`, and `demand`.
    pub nodes: Vec<TypedNode>,
    /// Expected [`ScalarKind`] of each runtime parameter slot.
    pub param_kinds: Vec<ScalarKind>,
    /// Present when lowered from a join (`Joined` / `JoinedSource`).
    pub join: Option<PhysicalJoinSpec>,
    /// Zero or more `(blocks -> GroupSpec)` barriers executed inner-to-outer ahead of `blocks`.
    pub groups: Vec<GroupSegment>,
    /// Post-group (or ungrouped) pipeline blocks (len >= 1).
    pub blocks: Vec<QueryBlock>,
    /// Fallible outputs consumed by a reduction after all windows.
    pub projection_checks: Vec<ExprId>,
    /// Terminal result shape demanded by the caller.
    pub demand: TerminalDemand,
}

impl PhysicalTemplate {
    fn reduction_inputs(&self) -> impl Iterator<Item = ExprId> + '_ {
        let ops = match &self.demand {
            TerminalDemand::Aggregate(ops) => ops.as_slice(),
            _ => &[],
        };
        self.projection_checks
            .iter()
            .copied()
            .chain(ops.iter().filter_map(|op| op.expr()))
    }

    /// Returns the expression node at `id`.
    pub fn node(&self, id: ExprId) -> &ExprNode {
        &self.nodes[id.0 as usize].op
    }

    /// The type of an expression, as recorded when it was built.
    pub fn ty(&self, id: ExprId) -> ValueType {
        self.nodes[id.0 as usize].ty
    }

    /// True if this template references more than one relation (via joins or semi-joins).
    pub fn is_multi_relation(&self) -> bool {
        self.join.is_some() || blocks(&self.groups, &self.blocks).any(|b| !b.semi_joins.is_empty())
    }

    // Visit each nested arena exactly once. The root is either a scan of slot
    // zero or a synthetic joined row. Only the latter has a separate base.
    pub(crate) fn visit_subqueries(&self, mut visit: impl FnMut(RelationSlot, &PhysicalSubquery)) {
        fn descend(
            slot: RelationSlot,
            sub: &PhysicalSubquery,
            visit: &mut impl FnMut(RelationSlot, &PhysicalSubquery),
        ) {
            visit(slot, sub);
            for sj in blocks(&sub.groups, &sub.blocks).flat_map(|b| &b.semi_joins) {
                descend(sj.relation_slot, &sj.right, visit);
            }
        }

        if let Some(join) = &self.join {
            descend(RelationSlot(0), &join.base, &mut visit);
            for step in &join.steps {
                descend(step.relation_slot, &step.right, &mut visit);
            }
        }
        for sj in blocks(&self.groups, &self.blocks).flat_map(|b| &b.semi_joins) {
            descend(sj.relation_slot, &sj.right, &mut visit);
        }
    }

    /// Number of sidecar entries required to address the largest referenced slot.
    pub fn relation_slots(&self) -> usize {
        let mut last = 0;
        self.visit_subqueries(|slot, _| last = last.max(slot.0));
        usize::from(last) + 1
    }

    /// The type of each value in a row of the result, in order: the projection's expressions,
    /// the last group's output slots, whole-query aggregate outputs, or the entity's columns.
    /// Empty for a count or an existence check. An adapter decodes what its engine returns against these.
    pub fn output_types(&self) -> Vec<ValueType> {
        match &self.demand {
            TerminalDemand::Rows(shape) | TerminalDemand::First(shape) => match shape {
                ProjectionShape::AllEntityColumns => match self.groups.last() {
                    Some(seg) => seg.output_types(&self.nodes),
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

// Interning puts children before parents. Walk shared operands once, preserving
// inactive field nodes for adapters that also need their enum tables.
fn input_fields(
    nodes: &[TypedNode],
    mut live: Vec<bool>,
) -> impl Iterator<Item = (FieldId, ValueType, bool)> {
    nodes.iter().enumerate().rev().filter_map(move |(i, node)| {
        if let ExprNode::Field(f) = node.op {
            return Some((f, node.ty, live[i]));
        }
        if live[i] {
            node.op
                .visit_children(|child| live[usize::from(child.0)] = true);
        }
        None
    })
}

pub(crate) fn blocks<'a>(
    groups: &'a [GroupSegment],
    tail: &'a [QueryBlock],
) -> impl Iterator<Item = &'a QueryBlock> {
    groups.iter().flat_map(|g| &g.blocks).chain(tail)
}

mod inputs;
pub use inputs::RelationPlan;

mod lower;
use lower::subquery_can_error;
pub use lower::{
    lower_bound_join, lower_join_to_physical, lower_relation_to_physical, lower_to_physical,
};
pub(crate) use lower::{lower_dataset, lower_join};

// ============================================================================
// Multi-relation lowering (`StorageRelation`, `.with`/`.without`, `.join`)
// ============================================================================

#[derive(Clone)]
enum RelationOp<Meta> {
    Logical {
        arena: Arc<PlanArena>,
        stage: LogicalStage,
    },
    SemiJoin {
        presence: bool,
        right: Box<StorageRelation<Meta>>,
        on: Result<JoinExpression, EvalError>,
    },
}

/// Engine-agnostic logical relation accumulator used by database adapters to lower `.with(..)`,
/// `.without(..)`, and joins into one cacheable [`PhysicalTemplate`]
/// with sealed mandatory scopes.
#[derive(Clone)]
pub struct StorageRelation<Meta> {
    schema: &'static Schema,
    meta: Meta,
    unique_keys: bool,
    mandatory_scope: Vec<(Arc<PlanArena>, ExprId)>,
    capture_error: Option<CaptureError>,
    ops: Vec<RelationOp<Meta>>,
}

impl<Meta> StorageRelation<Meta> {
    /// Starts a relation over `T` with sealed mandatory security scope predicates (if any).
    pub fn from_table<T: Queryable>(meta: Meta, mandatory_scope: Option<&LogicalPlan<T>>) -> Self {
        let mut relation = Self {
            schema: T::schema(),
            meta,
            unique_keys: true,
            mandatory_scope: Vec::new(),
            capture_error: None,
            ops: Vec::new(),
        };
        if let Some(scope) = mandatory_scope {
            relation.push_mandatory_scope(scope);
        }
        relation
    }

    /// Declare that separate observations can share the entity key.
    pub fn without_unique_keys(mut self) -> Self {
        self.unique_keys = false;
        self
    }

    /// Whether this source guarantees uniqueness of the declared key.
    pub fn has_unique_keys(&self) -> bool {
        self.unique_keys
    }

    pub(crate) fn has_scope(&self) -> bool {
        !self.mandatory_scope.is_empty()
    }

    /// Returns the adapter-specific relation metadata (such as a table or collection name).
    pub fn meta(&self) -> &Meta {
        &self.meta
    }

    pub(crate) fn meta_mut(&mut self) -> &mut Meta {
        &mut self.meta
    }

    /// Returns the entity schema of this relation.
    pub fn schema(&self) -> &'static Schema {
        self.schema
    }

    /// Appends an additional sealed mandatory scope.
    pub fn push_mandatory_scope<T: Queryable>(&mut self, scope: &LogicalPlan<T>) {
        debug_assert_eq!(self.schema, T::schema());
        self.capture_error = self.capture_error.or_else(|| scope.capture_error());
        let shared_arena = Arc::new(scope.arena().clone());
        for st in scope.stages() {
            if let LogicalStage::Filter(fid) = st {
                self.mandatory_scope.push((Arc::clone(&shared_arena), *fid));
            }
        }
    }

    /// Appends all logical stages from `plan` to this relation.
    pub fn push_plan<T: Queryable>(&mut self, plan: &LogicalPlan<T>) {
        debug_assert_eq!(self.schema, T::schema());
        self.capture_error = self.capture_error.or_else(|| plan.capture_error());
        if self.capture_error.is_some() {
            return;
        }
        if plan.stages().is_empty() {
            return;
        }
        let shared_arena = Arc::new(plan.arena().clone());
        for st in plan.stages() {
            self.ops.push(RelationOp::Logical {
                arena: Arc::clone(&shared_arena),
                stage: st.clone(),
            });
        }
    }

    /// Appends all logical stages from `plan` and returns the updated relation.
    pub fn with_plan<T: Queryable>(mut self, plan: &LogicalPlan<T>) -> Self {
        self.push_plan(plan);
        self
    }

    /// Appends a correlated semi-join (`presence == true` for `.with`, `false` for `.without`).
    pub fn push_semi_join(
        &mut self,
        right: StorageRelation<Meta>,
        on: Result<JoinExpression, EvalError>,
        presence: bool,
    ) {
        self.ops.push(RelationOp::SemiJoin {
            presence,
            right: Box::new(right),
            on,
        });
    }

    /// Appends a correlated semi-join and returns the updated relation.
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

// ============================================================================
// Driver contract: template -> artifact
// ============================================================================

/// Compiles a value-free template into an artifact in the adapter's own form.
pub trait PlanCompiler {
    /// Compiled representation cached and reused across executions of the same template.
    type Artifact: Send + Sync + 'static;
    /// Why this adapter declines a template.
    type Refusal: std::error::Error + Send + Sync + 'static;
    /// Pure structural compilation: the template holds no parameter value.
    fn compile(template: &PhysicalTemplate) -> Result<Self::Artifact, Self::Refusal>;
}

#[cfg(test)]
mod tests;
