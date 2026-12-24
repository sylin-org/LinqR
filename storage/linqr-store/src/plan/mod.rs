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
    decode_from_access, ColType, ColumnDef, DecodeError, EncodeError, FromRow, Queryable,
    QueryableEnum, RowAccess, Schema, SymVal,
};
pub use linqr::ir::*;

// Negating an ordinary comparison accepts null operands. Its complement
// would discard those rows. Nullable equality already treats null as a value.
#[cfg(any(feature = "columnar", feature = "vector"))]
pub(crate) fn filter_comparison(
    node: &ExprNode, nodes: &[TypedNode], negated: bool,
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
pub use linqr::value::{Date, Decimal, Timestamp, Uuid};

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

/// Value-free physical lowering of a join or semi-join input relation.
/// Every [`ParamId`] inside `nodes` indexes into the enclosing [`PhysicalTemplate`]'s `param_kinds`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PhysicalSubquery {
    pub schema: &'static Schema,
    pub nodes: Vec<TypedNode>,
    pub groups: Vec<GroupSegment>,
    pub blocks: Vec<QueryBlock>,
}

/// Correlated `EXISTS` (`presence == true`, `.with(..)`) or `NOT EXISTS`
/// (`presence == false`, `.without(..)`) semi-join predicate evaluated within a [`QueryBlock`].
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

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct QueryBlock {
    /// A preceding stage must finish even when this block produces no rows.
    pub requires_input: bool,
    pub filter: Option<ExprId>,
    pub semi_joins: Vec<PhysicalSemiJoin>,
    /// Expressions this stage must evaluate in order, even if the ordering is redundant.
    /// Inherited tie breakers belong to their original stage.
    pub order_checks: Vec<ExprId>,
    /// Prefix of the effective ordering introduced here. Stable executors
    /// already preserve the remaining keys through filters and windows.
    pub local_order_len: usize,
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

impl GroupSegment {
    fn inputs(&self) -> impl Iterator<Item = ExprId> + '_ {
        self.group
            .keys
            .iter()
            .copied()
            .chain(self.group.aggregates().filter_map(|op| op.expr()))
    }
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
    /// Fallible outputs consumed by a reduction after all windows.
    pub projection_checks: Vec<ExprId>,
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

    fn build(self, arena: &mut PlanArena) -> Result<QueryBlock, EvalError> {
        // Offset and limit are independent bindings even when equal.
        let mut bind = |n: usize| arena.push_binding(Scalar::U64(n as u64));
        let local_order_len = self.sorts.len();
        let ordering = if self.sorts.is_empty() {
            PhysicalOrdering::Unordered
        } else {
            PhysicalOrdering::By(self.sorts)
        };

        let window = match (self.skip, self.take) {
            (_, Some(0)) => PhysicalWindow::Empty,
            (0, None) => PhysicalWindow::Unbounded,
            (0, Some(take)) => PhysicalWindow::Take(bind(take)?),
            (skip, take) => PhysicalWindow::Offset {
                skip: bind(skip)?,
                take: take.map(|n| bind(n)).transpose()?,
            },
        };

        Ok(QueryBlock {
            requires_input: false,
            filter: self.filter,
            semi_joins: self.semi_joins,
            order_checks: self.order_checks,
            local_order_len,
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
            blocks.push(std::mem::take(&mut cur).build(arena)?);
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
        blocks.push(cur.build(arena)?);
    }

    // Make inherited order explicit across inner-to-outer blocks within this segment.
    let mut inherited: Vec<SortSpec> = Vec::new();
    let last = blocks.len() - 1;
    let mut streaming_check = false;
    for (i, b) in blocks.iter_mut().enumerate() {
        let establishes_order = b.local_order_len != 0;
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
            !establishes_order && (streaming_check || b.checked_filter(arena.nodes()));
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

fn map_demand<T: Queryable>(
    arena: &mut PlanArena,
    plan: &LogicalPlan<T>,
    fetch: Fetch,
) -> (TerminalDemand, Vec<ExprId>) {
    use linqr::question::Reduction;
    let demand = match plan.reduction() {
        Reduction::Rows => {
            let shape = match plan.projections() {
                [] => ProjectionShape::AllEntityColumns,
                exprs => ProjectionShape::Exprs(
                    exprs.iter().map(|&id| arena.import_expr(plan.arena(), id)).collect(),
                ),
            };
            return (match fetch {
                Fetch::All => TerminalDemand::Rows(shape),
                Fetch::First => TerminalDemand::First(shape),
            }, Vec::new());
        }
        Reduction::Count(Some(1)) => TerminalDemand::Exists,
        Reduction::Count(_) => TerminalDemand::Count,
        Reduction::Measures(ops) => TerminalDemand::Aggregate(
            ops.as_slice().iter().map(|op| op.import_into(arena, plan.arena())).collect(),
        ),
    };
    let checks = plan.projection_checks()
        .map(|id| arena.import_expr(plan.arena(), id))
        .collect();
    (demand, checks)
}

fn partition_and_fuse_stages(
    arena: &mut PlanArena,
    ordered_stages: Vec<LoweredStage>,
    unique_key: &'static [FieldId],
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
            required |= block.can_error(arena.nodes());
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

/// Lowers `(optional mandatory row scope + ordered user LogicalPlan + Fetch)` into `(PhysicalTemplate, Vec<Scalar>)`.
pub fn lower_to_physical<T: Queryable>(
    mandatory_scope: Option<&LogicalPlan<T>>,
    user_plan: &LogicalPlan<T>,
    fetch: Fetch,
) -> Result<(PhysicalTemplate, Vec<Scalar>), EvalError> {
    if let Some(scope) = mandatory_scope {
        scope.validate()?;
    }
    let relation = StorageRelation::from_table::<T>((), mandatory_scope);
    let (template, values, _) = lower_relation_to_physical(&relation, user_plan, fetch)?;
    Ok((template, values))
}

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
    mandatory_scope: Vec<(Arc<PlanArena>, ExprId)>,
    capture_error: Option<CaptureError>,
    ops: Vec<RelationOp<Meta>>,
}

impl<Meta> StorageRelation<Meta> {
    /// Starts a relation over `T` with sealed mandatory security scope predicates (if any).
    pub fn from_table<T: Queryable>(
        meta: Meta,
        mandatory_scope: Option<&LogicalPlan<T>>,
    ) -> Self {
        let mut relation = Self {
            schema: T::schema(),
            meta,
            mandatory_scope: Vec::new(),
            capture_error: None,
            ops: Vec::new(),
        };
        if let Some(scope) = mandatory_scope {
            relation.push_mandatory_scope(scope);
        }
        relation
    }

    pub(crate) fn has_scope(&self) -> bool {
        !self.mandatory_scope.is_empty()
    }

    pub fn meta(&self) -> &Meta {
        &self.meta
    }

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
        self.ops.push(RelationOp::SemiJoin {
            presence,
            right: Box::new(right),
            on,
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

// Only a sort or a group can require earlier work before a zero take.
// Semi-joins reserve contiguous runs of slots in encounter order, including
// descendants. Drop the cancelled suffix before assigning the next slot.
fn push_logical<Meta>(
    stages: &mut Vec<LoweredStage>,
    stage: LogicalStage,
    relations: &mut Vec<Meta>,
) {
    if matches!(stage, LogicalStage::Take(0)) {
        while let Some(last) = stages.last() {
            if matches!(
                last,
                LoweredStage::Logical(LogicalStage::Sort(_) | LogicalStage::Group(_))
            ) {
                break;
            }
            if let Some(LoweredStage::SemiJoin(sj)) = stages.pop() {
                relations.truncate(usize::from(sj.relation_slot.0));
            }
        }
    }
    stages.push(LoweredStage::Logical(stage));
}

// Root and nested relations import the same sealed prefix and interleaved
// operations. The caller chooses the arena and the terminal order demand.
fn lower_stages<Meta: Clone>(
    rel: &StorageRelation<Meta>,
    arena: &mut PlanArena,
    shared_params: &mut Vec<Scalar>,
    relations: &mut Vec<Meta>,
) -> Result<Vec<LoweredStage>, EvalError> {
    let mut stages = Vec::new();
    for (source, id) in &rel.mandatory_scope {
        let filter = arena.import_expr(source, *id);
        stages.push(LoweredStage::Logical(LogicalStage::Filter(filter)));
    }
    for op in &rel.ops {
        match op {
            RelationOp::Logical {
                arena: source,
                stage,
            } => {
                push_logical(&mut stages, stage.import_into(arena, source), relations);
            }
            RelationOp::SemiJoin { presence, right, on } => {
                let key_pairs =
                    checked_join_keys(on.as_ref().map_err(Clone::clone)?, rel.schema.columns.len())?;
                let (relation_slot, right) =
                    lower_subquery_relation(right, shared_params, relations, false)?;
                stages.push(LoweredStage::SemiJoin(PhysicalSemiJoin {
                    relation_slot,
                    presence: *presence,
                    key_pairs,
                    right,
                }));
            }
        }
    }
    Ok(stages)
}

fn lower_subquery_relation<Meta: Clone>(
    rel: &StorageRelation<Meta>,
    shared_params: &mut Vec<Scalar>,
    relations: &mut Vec<Meta>,
    order_sensitive: bool,
) -> Result<(RelationSlot, PhysicalSubquery), EvalError> {
    if let Some(error) = rel.capture_error {
        return Err(EvalError::Capture(error));
    }
    let slot = RelationSlot(
        u16::try_from(relations.len())
            .map_err(|_| EvalError::UnsupportedJoin("too many input relations"))?,
    );
    relations.push(rel.meta.clone());
    let mut arena = PlanArena::for_execution(rel.schema);
    let ordered_stages = lower_stages(rel, &mut arena, shared_params, relations)?;
    let (mut groups, mut blocks) =
        partition_and_fuse_stages(&mut arena, ordered_stages, rel.schema.key, order_sensitive)?;
    let (mut nodes, params) = arena.into_parts();
    let offset = next_slot(shared_params.len(), params.len())?.0;
    shift_local_params(&mut nodes, &mut groups, &mut blocks, offset);
    shared_params.extend(params);

    Ok((
        slot,
        PhysicalSubquery {
            schema: rel.schema,
            nodes,
            groups,
            blocks,
        },
    ))
}

/// Lowers a [`StorageRelation`] (carrying any chained `.with(..)` / `.without(..)` semi-joins and
/// sealed mandatory scopes) plus a trailing `LogicalPlan<T>` and `TerminalDemand` into a value-free
/// [`PhysicalTemplate`], unified parameter vector, and ordered `Vec<Meta>` per [`RelationSlot`].
pub fn lower_relation_to_physical<T: Queryable, Meta: Clone>(
    relation: &StorageRelation<Meta>,
    trailing_plan: &LogicalPlan<T>,
    fetch: Fetch,
) -> Result<(PhysicalTemplate, Vec<Scalar>, Vec<Meta>), EvalError> {
    debug_assert_eq!(relation.schema, T::schema());
    if let Some(error) = relation.capture_error {
        return Err(EvalError::Capture(error));
    }
    let prepared = trailing_plan.prepare()?;
    let mut shared_params: Vec<Scalar> = Vec::new();
    let mut relations: Vec<Meta> = vec![relation.meta.clone()];

    let mut arena = prepared.execution_arena();
    let stages = lower_stages(relation, &mut arena, &mut shared_params, &mut relations)?;
    let (template, params) = finish_relation(
        prepared,
        fetch,
        arena,
        stages,
        shared_params,
        &mut relations,
        None,
    )?;
    Ok((template, params, relations))
}

// Every input topology becomes a stream of rows before applying the
// caller's stages. Keep fetch, grouping, ordering and parameter offsets here.
fn finish_relation<T: Queryable, Meta>(
    prepared: PreparedPlan<'_, T>,
    fetch: Fetch,
    mut arena: PlanArena,
    mut ordered_stages: Vec<LoweredStage>,
    mut shared_params: Vec<Scalar>,
    relations: &mut Vec<Meta>,
    join: Option<PhysicalJoinSpec>,
) -> Result<(PhysicalTemplate, Vec<Scalar>), EvalError> {
    for st in prepared.plan().stages() {
        push_logical(
            &mut ordered_stages,
            st.import_into(&mut arena, prepared.plan().arena()),
            relations,
        );
    }

    let (demand, projection_checks) = map_demand(&mut arena, prepared.plan(), fetch);
    // A bound is a logical take. Fusion needs it before splitting the pipeline
    // into blocks so a zero take can cancel streaming work up to the last barrier.
    let bound = match demand {
        TerminalDemand::First(_) => Some(1),
        TerminalDemand::Count => prepared.plan().count_limit(),
        _ => None,
    };
    if let Some(n) = bound.filter(|&n| i64::try_from(n).is_ok()) {
        push_logical(&mut ordered_stages, LogicalStage::Take(n), relations);
    }

    let final_order_sens =
        !projection_checks.is_empty() || demand_is_order_sensitive(&arena, &demand);
    let (mut groups, mut blocks) =
        partition_and_fuse_stages(&mut arena, ordered_stages, T::KEY, final_order_sens)?;
    let (mut nodes, params) = arena.into_parts();
    let offset = next_slot(shared_params.len(), params.len())?.0;
    shift_local_params(&mut nodes, &mut groups, &mut blocks, offset);
    shared_params.extend(params);
    let param_kinds = shared_params.iter().map(Scalar::kind).collect();

    Ok((
        PhysicalTemplate {
            schema: T::schema(),
            nodes,
            param_kinds,
            join,
            groups,
            blocks,
            projection_checks,
            demand,
        },
        shared_params,
    ))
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
            let (_, base) =
                lower_subquery_relation(relation(first), shared_params, relations, true)?;
            Ok((first, base, Vec::new()))
        }
        JoinTree::Inner {
            left,
            right,
            on,
            left_width,
        }
        | JoinTree::Left {
            left,
            right,
            on,
            left_width,
            ..
        } => {
            let (first, base, mut steps) =
                lower_join_tree(left, relation, check, root_arena, shared_params, relations)?;
            check(first, right)?;
            let key_pairs = checked_join_keys(on, *left_width)?;
            let (relation_slot, right) =
                lower_subquery_relation(relation(right), shared_params, relations, true)?;
            steps.push(PhysicalJoinStep {
                kind: if matches!(tree, JoinTree::Left { .. }) {
                    PhysicalJoinKind::Left
                } else {
                    PhysicalJoinKind::Inner
                },
                relation_slot,
                right,
                key_pairs,
                left_width: *left_width as u16,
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

/// Lowers an unbound join and its post-join plan. Leaves may be [`StorageRelation`]s
/// or wrappers that borrow one. The metadata vector is indexed by [`RelationSlot`].
/// Use [`lower_bound_join`] when leaves carry execution handles that must agree.
pub fn lower_join_to_physical<Shape: Queryable, Meta: Clone>(
    tree: &JoinTree<impl std::borrow::Borrow<StorageRelation<Meta>>>,
    post_plan: &LogicalPlan<Shape>,
    fetch: Fetch,
) -> Result<(PhysicalTemplate, Vec<Scalar>, Vec<Meta>), EvalError> {
    let (_, template, params, slots) = lower_join(
        tree,
        post_plan,
        fetch,
        std::borrow::Borrow::borrow,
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
    fetch: Fetch,
    relation: impl Fn(&'a Leaf) -> &'a StorageRelation<Meta>,
    compatible: impl Fn(&'a Leaf, &'a Leaf) -> bool,
    refusal: impl Fn() -> StorageError,
) -> Result<(&'a Leaf, PhysicalTemplate, Vec<Scalar>, Vec<Meta>), StorageError> {
    lower_join(tree, post_plan, fetch, relation, |first, next| {
        compatible(first, next).then_some(()).ok_or_else(&refusal)
    })
}

fn lower_join<'a, Shape: Queryable, Leaf, Meta: Clone + 'a, E: From<EvalError>>(
    tree: &'a JoinTree<Leaf>,
    post_plan: &LogicalPlan<Shape>,
    fetch: Fetch,
    relation: impl Fn(&'a Leaf) -> &'a StorageRelation<Meta>,
    check: impl Fn(&'a Leaf, &'a Leaf) -> Result<(), E>,
) -> Result<(&'a Leaf, PhysicalTemplate, Vec<Scalar>, Vec<Meta>), E> {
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
    let ordered_stages: Vec<_> = steps
        .last_mut()
        .unwrap()
        .filters
        .drain(..)
        .map(|f| LoweredStage::Logical(LogicalStage::Filter(f)))
        .collect();
    let (template, params) = finish_relation(
        prepared,
        fetch,
        root_arena,
        ordered_stages,
        shared_params,
        &mut relations,
        Some(PhysicalJoinSpec { base, steps }),
    )?;
    Ok((first, template, params, relations))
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
    fn source_filters_do_not_cross_a_group_boundary() {
        let plan = Product::plan()
            .group_by(|p| p.category)
            .select(|g| (g.key, g.count()))
            .query(|r| r.1 >= 2);
        let (tpl, _) = lower_to_physical(None, &plan, Fetch::All).unwrap();
        assert!(tpl.blocks[0].filter.is_some());
        assert!(tpl.groups[0].blocks.iter().all(|b| b.filter.is_none()));
        assert_eq!(input_filter(&tpl.groups, &tpl.blocks), None);
    }

    #[cfg(all(feature = "kv", feature = "columnar", feature = "vector"))]
    #[test]
    fn planners_stop_at_the_same_checked_conjunct_even_inside_a_nested_and() {
        use crate::columnar::{RowGroupFilter, plan_columnar};
        use crate::kv::{KvAccess, plan_kv};
        use crate::vector::{VectorFilter, compile_vector_plan};

        #[derive(Clone, Debug, Queryable)]
        struct Record {
            id: u64,
        }

        for guard_first in [true, false] {
            let filter = Rule::<Record>::try_from_expr(|b| {
                let id = b.intern(ExprNode::Field(FieldId(0)));
                let zero = b.bind_param(Scalar::U64(0));
                let guard = b.intern(ExprNode::Cmp(CmpOp::Lt, zero, id));
                let div = b.intern(ExprNode::Arith(ArithOp::Div, id, zero));
                let checked = b.intern(ExprNode::Cmp(CmpOp::Ge, div, zero));
                let pair = if guard_first {
                    vec![guard, checked]
                } else {
                    vec![checked, guard]
                };
                let inner = b.intern(ExprNode::And(pair));
                let later = b.intern(ExprNode::Cmp(CmpOp::Eq, id, zero));
                b.intern(ExprNode::And(vec![inner, later]))
            })
            .unwrap();
            let row = Record { id: 0 };
            let expected = if guard_first {
                Ok(false)
            } else {
                Err(EvalError::DivisionByZero)
            };
            assert_eq!(filter.matches(&row), expected);
            assert_eq!(filter.on(&vec![row.clone()]).exists(), expected);
            let mut router = Router::new();
            router.subscribe(filter.clone()).unwrap();
            assert_eq!(router.route(&row).map(|ids| !ids.is_empty()), expected);

            let (tpl, _) = lower_to_physical(None, &filter, Fetch::All).unwrap();
            let kv = plan_kv(&tpl);
            let cols = plan_columnar(&tpl);
            let vector = compile_vector_plan(&tpl);
            let access = &kv.relations[0].access;
            let prune = &cols.relations[0].access;
            let payload = &vector.relations[0].access.pre_filter;
            assert!(!vector.relations[0].access.fully_pushed_filter);
            if guard_first {
                assert!(matches!(
                    access,
                    KvAccess::KeyRange {
                        lower: Some((_, false)),
                        upper: None,
                        ..
                    }
                ));
                assert!(matches!(
                    prune,
                    Some(RowGroupFilter::Cmp { op: CmpOp::Gt, .. })
                ));
                assert!(matches!(payload, Some(VectorFilter::Gt(..))));
            } else {
                assert_eq!(*access, KvAccess::FullScan);
                assert_eq!(*prune, None);
                assert_eq!(*payload, None);
            }
        }
    }

    #[derive(Queryable)]
    struct CheckedLine {
        id: u64,
        amount: i64,
        units: i64,
    }

    const CHECKED_LINES: [CheckedLine; 2] = [
        CheckedLine { id: 1, amount: i64::MAX, units: 1 },
        CheckedLine { id: 2, amount: 7, units: 0 },
    ];

    #[test]
    fn terminal_errors_precede_later_filter_errors_until_a_sort() {
        let rows = CHECKED_LINES;
        let input = [relation_rows(&rows)];
        let filtered = CheckedLine::plan().query(|r| r.amount / r.units > 0);
        for sorted in [false, true] {
            let plan = if sorted {
                filtered.order_by(|r| r.id)
            } else {
                filtered.clone()
            };
            let projected = plan.select(|r| r.amount + 1);
            let expected = if sorted {
                EvalError::DivisionByZero
            } else {
                EvalError::ArithmeticOverflow
            };
            assert_eq!(
                eval_unfused_projected(None, &projected, &rows),
                Err(expected.clone())
            );
            let (tpl, params) = lower_to_physical(None, &projected, Fetch::All).unwrap();
            assert_eq!(
                eval_fused_multi_projected(&tpl, &params, &input),
                Err(expected.clone())
            );
            assert_eq!(
                eval_fused_projected(&tpl, &params, &rows),
                Err(expected.clone())
            );
            let count = projected.count();
            let (tpl, params) = lower_to_physical(None, count.plan(), Fetch::All).unwrap();
            assert_eq!(
                eval_fused_count(&tpl, &params, &rows),
                Err(expected.clone())
            );
            assert_eq!(
                eval_fused_multi_count(&tpl, &params, &input),
                Err(expected.clone())
            );
            let sum = plan.sum(|r| r.amount + 1);
            let (tpl, params) = lower_to_physical(None, sum.plan(), Fetch::All).unwrap();
            assert_eq!(
                eval_unfused_aggregate(None, sum.plan(), &rows),
                Err(expected.clone())
            );
            assert!(matches!(eval_fused_aggregate(&tpl, &params, &rows),
                Err(StorageError::Eval(err)) if err == expected));
            assert!(matches!(eval_fused_multi_aggregate(&tpl, &params, &input),
                Err(StorageError::Eval(err)) if err == expected));
        }
    }

    #[test]
    fn checked_group_filter_finishes_before_the_group_projection() {
        let rows = CHECKED_LINES;
        let plan = CheckedLine::plan()
            .group_by(|r| r.id)
            .select(|g| (g.sum(|r| r.amount), g.sum(|r| r.units)))
            .query(|g| g.0 / g.1 > 0)
            .select(|g| g.0 + 1);
        let (tpl, params) = lower_to_physical(None, &plan, Fetch::All).unwrap();
        let expected = eval_unfused_projected(None, &plan, &rows);
        assert_eq!(expected, Err(EvalError::DivisionByZero));
        assert_eq!(eval_fused_projected(&tpl, &params, &rows), expected);
        assert_eq!(eval_fused_multi_projected(&tpl, &params, &[relation_rows(&rows)]), expected);
    }

    #[cfg(any(feature = "kv", feature = "columnar", feature = "vector"))]
    #[test]
    fn only_live_field_references_trigger_decoding() {
        let plan = Product::plan()
            .order_by(|p| p.name)
            .select(|p| (p.price / p.discount.unwrap_or(1), p.category))
            .count();
        let (tpl, _) = lower_to_physical(None, plan.plan(), Fetch::All).unwrap();
        let inputs = tpl.map_inputs(|_, _, _| ());
        // Division can still fail, so its input order matters. The category
        // projection is gone, but the sort key and both operands are live.
        assert!(matches!(tpl.blocks[0].ordering, PhysicalOrdering::By(_)));
        assert_eq!(inputs[0].demanded_columns, [2, 8, 9]);
    }

    #[cfg(any(feature = "kv", feature = "columnar", feature = "vector"))]
    #[test]
    fn static_demand_keeps_wide_fields_distinct_and_marks_each_once() {
        #[derive(Queryable)]
        struct Wide {
            a: Product,
            b: Product,
            c: Product,
            d: Product,
            e: Product,
            f: Product,
            g: Product,
        }
        let plan = Wide::plan().select(|r| (r.g.id, r.a.id, r.g.id));
        let (tpl, params) = lower_to_physical(None, &plan, Fetch::All).unwrap();
        let inputs = tpl.map_inputs(|_, _, _| ());
        let last = 6 * <Product as Queryable>::LEAVES;
        assert!(last > 64);
        assert_eq!(inputs[0].demanded_columns, [0, last]);
        let row = (0..=last).map(|idx| Scalar::U64(idx as u64)).collect();
        let out = eval_fused_multi_projected(&tpl, &params, &[vec![row]]).unwrap();
        let far = Scalar::U64(last as u64);
        assert_eq!(out, [vec![far.clone(), Scalar::U64(0), far]]);
    }

    #[test]
    fn lower_to_physical_prunes_dead_unwindowed_sort_for_count_and_exists() {
        let sorted = Product::plan()
            .query(|p| p.available)
            .order_by(|p| (p.price, p.name));

        for limit in [None, Some(1)] {
            let (tpl, _) = lower_to_physical::<Product>(None, &(*sorted).clone().counting(limit), Fetch::All).unwrap();
            assert_eq!(tpl.blocks.len(), 1);
            assert_eq!(tpl.blocks[0].ordering, PhysicalOrdering::Unordered);
            #[cfg(any(feature = "kv", feature = "columnar", feature = "vector"))]
            assert_eq!(tpl.map_inputs(|_, _, _| ())[0].demanded_columns, [4]);
        }

        // Rows demand preserves the sort:
        let (rows_tpl, _) = lower_to_physical::<Product>(
            None,
            &sorted,
            Fetch::All,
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
            lower_to_physical::<Product>(None, windowed.count().plan(), Fetch::All).unwrap();
        assert_eq!(win_tpl.blocks.len(), 2);
        assert!(matches!(win_tpl.blocks[0].ordering, PhysicalOrdering::By(_)));
        assert_eq!(win_tpl.blocks[1].ordering, PhysicalOrdering::Unordered);

        // Potentially erroring sort (`10 / price`) is never optimized away:
        let fallible_sort = Product::plan()
            .order_by(q!(|p| 10 / p.price))
            .query(q!(|p| p.price != 0));
        let (err_tpl, _) =
            lower_to_physical::<Product>(None, fallible_sort.count().plan(), Fetch::All).unwrap();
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
            Fetch::All,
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

    impl std::borrow::Borrow<StorageRelation<&'static str>> for TestJoinBackend {
        fn borrow(&self) -> &StorageRelation<&'static str> {
            &self.0
        }
    }

    fn products(name: &'static str) -> TestTable<Product> {
        TestTable { name, scope: None }
    }

    // Each branch contains non-Clone candidates with a common join key.
    // Count key, projection and predicate reads independently.
    #[cfg(any(feature = "kv", feature = "columnar", feature = "vector"))]
    fn probe_join<Out: FromRow>(
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        n: usize,
        expected: &[[usize; 3]],
    ) -> Vec<Out> {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        struct Probe {
            id: usize,
            reads: Arc<[AtomicUsize; 3]>,
        }
        impl InputRow for Probe {
            fn read(&self, field: FieldId) -> Result<FieldValue<'_>, StorageError> {
                let (counter, value) = match field.0 {
                    0 => (1, Scalar::U64(self.id as u64)),
                    1 => (0, Scalar::U64(7)),
                    2 => (1, Scalar::Str(self.id.to_string())),
                    4 => (2, Scalar::Bool(self.id != 0)),
                    _ => panic!("unrequested field {field:?}"),
                };
                self.reads[counter].fetch_add(1, Relaxed);
                Ok(FieldValue::owned(value))
            }
        }
        let counts: Vec<_> = expected
            .iter()
            .map(|_| Arc::new(std::array::from_fn(|_| AtomicUsize::new(0))))
            .collect();
        let inputs = counts
            .iter()
            .map(|reads| {
                let reads = reads.clone();
                Box::new((0..n).map(move |id| {
                    Ok(Probe {
                        id,
                        reads: reads.clone(),
                    })
                })) as InputRows<Probe>
            })
            .collect();
        let req = crate::PhysicalRequest {
            template,
            params,
            relations: &[],
            exact_output_total: true,
        };
        let (_, cursor) = req.open_inputs(inputs, StorageError::Eval).unwrap();
        let rows = cursor.decode().unwrap();
        for (reads, expected) in counts.iter().zip(expected) {
            assert_eq!(&reads.each_ref().map(|n| n.load(Relaxed)), expected);
        }
        rows
    }

    #[cfg(any(feature = "kv", feature = "columnar", feature = "vector"))]
    #[test]
    fn join_reads_keys_once_and_projects_only_the_requested_pairs() {
        const N: usize = 2048;
        let q = products("left")
            .join(products("right").on(|a, b| a.tenant_id == b.tenant_id))
            .select(|a, b| (a.name, b.name))
            .skip(N - 1)
            .take(3);
        let (src, plan) = q.into_parts();
        let (tpl, params, _) = lower_join_to_physical(src.tree(), &plan, Fetch::All).unwrap();
        let rows = probe_join::<(String, String)>(tpl, params, N, &[[N, 3, 0]; 2]);
        assert_eq!(
            rows,
            [
                ("0".into(), "2047".into()),
                ("1".into(), "0".into()),
                ("1".into(), "1".into())
            ]
        );
    }

    #[cfg(any(feature = "kv", feature = "columnar", feature = "vector"))]
    #[test]
    fn later_join_keys_follow_their_source_branch() {
        const N: usize = 1024;
        let q = products("left")
            .join(products("middle").on(|a, b| a.tenant_id == b.tenant_id))
            .join(products("tail").on(|_, b, c| b.tenant_id == c.tenant_id))
            .select(|a, b, c| (a.name, b.name, c.name))
            .skip(N - 1)
            .take(3);
        let (src, plan) = q.into_parts();
        let (tpl, params, _) = lower_join_to_physical(src.tree(), &plan, Fetch::All).unwrap();
        let rows = probe_join::<(String, String, String)>(
            tpl,
            params,
            N,
            &[[N, 3, 0], [2 * N, 3, 0], [N, 3, 0]],
        );
        assert_eq!(
            rows,
            [
                ("0".into(), "0".into(), "1023".into()),
                ("0".into(), "1".into(), "0".into()),
                ("0".into(), "1".into(), "1".into())
            ]
        );
    }

    #[cfg(any(feature = "kv", feature = "columnar", feature = "vector"))]
    #[test]
    fn sibling_branches_share_their_parent_and_filter_in_place() {
        const N: usize = 1024;
        let q = products("left")
            .join(products("middle").on(|a, b| a.tenant_id == b.tenant_id))
            .query(|_, b| b.available)
            .join(products("sibling").on(|a, _, c| a.tenant_id == c.tenant_id))
            .join(products("tail").on(|_, b, _, d| b.tenant_id == d.tenant_id))
            .select(|a, b, c, d| (a.name, b.name, c.name, d.name))
            .skip(N - 1)
            .take(2);
        let (src, plan) = q.into_parts();
        let (tpl, params, _) = lower_join_to_physical(src.tree(), &plan, Fetch::All).unwrap();
        let rows = probe_join::<(String, String, String, String)>(
            tpl,
            params,
            N,
            &[[2 * N, 2, 0], [2 * N - 1, 2, N], [N, 2, 0], [N, 2, 0]],
        );
        assert_eq!(
            rows,
            [
                ("0".into(), "1".into(), "0".into(), "1023".into()),
                ("0".into(), "1".into(), "1".into(), "0".into())
            ]
        );
    }

    #[test]
    fn joined_summary_consumes_whole_and_partial_runs() {
        const N: usize = if usize::BITS >= 64 { 1024 } else { 64 };
        let copies = N.pow(3);
        let (src, plan) = products("a")
            .join(products("b").on(|a, b| a.tenant_id == b.tenant_id))
            .join(products("c").on(|a, _, c| a.tenant_id == c.tenant_id))
            .join(products("d").on(|_, b, _, d| b.tenant_id == d.tenant_id))
            .select(|a, _, _, _| a.id)
            .skip(copies - 2)
            .take((N - 2) * copies + 3)
            .into_parts();
        let summary = plan.summarize(|g| {
            (
                g.count(),
                g.sum(|x| *x),
                g.avg(|x| *x),
                g.min(|x| *x),
                g.max(|x| *x),
            )
        });
        let (tpl, params, _) =
            lower_join_to_physical(src.tree(), summary.plan(), Fetch::All).unwrap();
        let u = |i: usize| Scalar::U64(i as u64);
        let inputs = (0..4)
            .map(|_| (0..N).map(|i| vec![u(i), u(7)]).collect())
            .collect::<Vec<_>>();
        let n = (N - 2) * copies + 3;
        let sum = (N - 2) * (N - 1) / 2 * copies + N - 1;
        assert_eq!(
            eval_fused_multi_aggregate(&tpl, &params, &inputs).unwrap(),
            [
                u(n),
                u(sum),
                Scalar::F64(Real(sum as f64 / n as f64)),
                u(0),
                u(N - 1)
            ]
        );
        #[cfg(any(feature = "kv", feature = "columnar", feature = "vector"))]
        {
            let rows = probe_join::<(u64, u64, Option<f64>, Option<u64>, Option<u64>)>(
                tpl,
                params,
                N,
                &[[2 * N, 4 * N, 0], [2 * N, 0, 0], [N, 0, 0], [N, 0, 0]],
            );
            assert_eq!(
                rows,
                [(
                    n as u64,
                    sum as u64,
                    Some(sum as f64 / n as f64),
                    Some(0),
                    Some(N as u64 - 1)
                )]
            );
        }
    }

    #[test]
    fn joined_folds_keep_row_checks_and_windows_in_order() {
        let join = || products("a").join(products("b").on(|a, b| a.tenant_id == b.tenant_id));
        let u = Scalar::U64;
        let inputs = [
            vec![vec![u(6), u(1)]],
            vec![vec![u(2), u(1)], vec![u(0), u(1)]],
        ];
        // Only the checked projection uses B. Checking just the first B would miss the failure.
        let (src, plan) = join().select(|a, b| (a.id, a.id / b.id)).into_parts();
        let summary = plan.sum(|r| r.0);
        let (tpl, params, _) =
            lower_join_to_physical(src.tree(), summary.plan(), Fetch::All).unwrap();
        assert!(matches!(
            eval_fused_multi_aggregate(&tpl, &params, &inputs),
            Err(StorageError::Eval(EvalError::DivisionByZero))
        ));
        let (src, plan) = join()
            .query(|_, b| b.id > 0)
            .select(|a, _| a.id)
            .into_parts();
        let summary = plan.sum(|r| *r);
        let (tpl, params, _) =
            lower_join_to_physical(src.tree(), summary.plan(), Fetch::All).unwrap();
        assert_eq!(
            eval_fused_multi_aggregate(&tpl, &params, &inputs).unwrap(),
            [u(6)]
        );
        let (src, plan) = join()
            .select(|a, _| a.id)
            .group_by(|x| *x)
            .select(|g| (g.key, g.count()))
            .into_parts();
        let summary = plan.summarize(|g| (g.count(), g.sum(|r| r.1)));
        let (tpl, params, _) =
            lower_join_to_physical(src.tree(), summary.plan(), Fetch::All).unwrap();
        assert_eq!(
            eval_fused_multi_aggregate(&tpl, &params, &inputs).unwrap(),
            [u(1), u(2)]
        );
    }

    #[test]
    fn joined_count_and_tail_window_share_the_same_cardinality() {
        // More than a trillion combinations on a 64-bit target.
        const N: usize = if usize::BITS >= 64 { 1024 } else { 128 };
        let total = N.pow(4);
        let join = || {
            products("a")
                .join(products("b").on(|a, b| a.tenant_id == b.tenant_id))
                .join(products("c").on(|a, _, c| a.tenant_id == c.tenant_id))
                .join(products("d").on(|_, b, _, d| b.tenant_id == d.tenant_id))
                .select(|a, b, c, d| (a.id, b.id, c.id, d.id))
        };
        let u = |id: usize| Scalar::U64(id as u64);
        let inputs = (0..4)
            .map(|_| (0..N).map(|i| vec![u(i), u(7)]).collect())
            .collect::<Vec<_>>();
        let (src, plan) = join().into_parts();
        let (tpl, params, _) =
            lower_join_to_physical(src.tree(), plan.count().plan(), Fetch::All).unwrap();
        assert_eq!(eval_fused_multi_count(&tpl, &params, &inputs), Ok(total));
        for (skip, exists) in [(total - 1, true), (total, false)] {
            let (src, plan) = join().skip(skip).into_parts();
            let (tpl, params, _) =
                lower_join_to_physical(src.tree(), plan.exists().plan(), Fetch::All).unwrap();
            assert_eq!(eval_fused_multi_exists(&tpl, &params, &inputs), Ok(exists));
        }
        let (src, plan) = join().skip(total - N - 1).take(2).into_parts();
        let (tpl, params, _) = lower_join_to_physical(src.tree(), &plan, Fetch::All).unwrap();
        let last = u(N - 1);
        assert_eq!(
            eval_fused_multi_projected(&tpl, &params, &inputs).unwrap(),
            [
                vec![last.clone(), last.clone(), u(N - 2), last.clone()],
                vec![last.clone(), last.clone(), last, u(0)]
            ]
        );
    }

    #[test]
    fn joined_count_narrows_only_after_the_window() {
        // Exactly usize::MAX + 1 paths. The last path still has a valid offset.
        const N: usize = 1 << (usize::BITS / 4);
        let (src, plan) = products("a")
            .join(products("b").on(|a, b| a.tenant_id == b.tenant_id))
            .join(products("c").on(|_, b, c| b.tenant_id == c.tenant_id))
            .join(products("d").on(|_, _, c, d| c.tenant_id == d.tenant_id))
            .select(|a, _, _, _| a.id)
            .into_parts();
        let inputs = (0..4)
            .map(|_| vec![vec![Scalar::U64(1), Scalar::U64(7)]; N])
            .collect::<Vec<_>>();
        let count = |p: &LogicalPlan<_>| {
            let (tpl, params, _) = lower_join_to_physical(src.tree(), p, Fetch::All).unwrap();
            eval_fused_multi_count(&tpl, &params, &inputs)
        };
        assert_eq!(
            count(plan.count().plan()),
            Err(EvalError::ArithmeticOverflow)
        );
        assert_eq!(count(plan.at_least(3).plan()), Ok(3));
        assert_eq!(count(plan.exists().plan()), Ok(1));
        assert_eq!(count(plan.skip(usize::MAX).count().plan()), Ok(1));
    }

    #[test]
    fn joined_windows_stop_at_checks_and_resume_in_order() {
        let join = || products("a").join(products("b").on(|a, b| a.tenant_id == b.tenant_id));
        let u = Scalar::U64;
        let inputs = [
            vec![vec![u(8), u(7)]],
            vec![vec![u(0), u(7)], vec![u(2), u(7)], vec![u(1), u(7)]],
        ];
        let (src, plan) = join().select(|a, b| a.id / b.id).into_parts();
        let count = |p: &LogicalPlan<_>| {
            let (tpl, params, _) = lower_join_to_physical(src.tree(), p, Fetch::All).unwrap();
            eval_fused_multi_count(&tpl, &params, &inputs)
        };
        assert_eq!(
            count(plan.count().plan()),
            Err(EvalError::DivisionByZero)
        );
        assert_eq!(count(plan.skip(1).count().plan()), Ok(2));

        // One checked operand per run of three matches. A bounded question
        // can stop inside the first run, before the next operand fails.
        let (src, checked) = join().select(|a, _| a.tenant_id / a.id).into_parts();
        let mut runs = inputs.clone();
        runs[0].push(vec![u(0), u(7)]);
        let check = |p: &LogicalPlan<_>| {
            let (tpl, params, _) = lower_join_to_physical(src.tree(), p, Fetch::All).unwrap();
            eval_fused_multi_count(&tpl, &params, &runs)
        };
        assert_eq!(check(checked.exists().plan()), Ok(1));
        assert_eq!(check(checked.skip(1).take(2).count().plan()), Ok(2));
        assert_eq!(
            check(checked.count().plan()),
            Err(EvalError::DivisionByZero)
        );

        let (src, plan) = join()
            .query(|a, b| a.id / b.id > 1)
            .select(|a, _| a.id)
            .skip(1)
            .into_parts();
        let (tpl, params, _) =
            lower_join_to_physical(src.tree(), plan.count().plan(), Fetch::All).unwrap();
        assert_eq!(
            eval_fused_multi_count(&tpl, &params, &inputs),
            Err(EvalError::DivisionByZero)
        );
        let (src, plan) = join()
            .select(|a, b| (a.id, b.id))
            .skip(1)
            .query(|p| p.0 / p.1 > 4)
            .into_parts();
        let (tpl, params, _) =
            lower_join_to_physical(src.tree(), plan.count().plan(), Fetch::All).unwrap();
        assert_eq!(eval_fused_multi_count(&tpl, &params, &inputs), Ok(1));
        let (src, plan) = join()
            .select(|_, b| b.id)
            .order_by(|id| *id)
            .skip(1)
            .take(1)
            .into_parts();
        let (tpl, params, _) = lower_join_to_physical(src.tree(), &plan, Fetch::All).unwrap();
        assert_eq!(
            eval_fused_multi_projected(&tpl, &params, &inputs).unwrap(),
            [vec![u(1)]]
        );
    }

    #[test]
    fn branching_join_matches_nested_loops_on_every_input_subset() {
        let q = products("a")
            .join(products("b").on(|a, b| a.tenant_id == b.tenant_id))
            .left_join(products("c").on(|a, _, c| a.id == c.tenant_id))
            .query(|_, _, c| c.id != Some(6))
            .join(products("d").on(|_, b, _, d| b.id == d.tenant_id))
            .select(|a, b, c, d| (a.id, b.id, c.id, d.id));
        let (src, plan) = q.into_parts();
        let (tpl, params, _) = lower_join_to_physical(src.tree(), &plan, Fetch::All).unwrap();
        let (count, cp, _) =
            lower_join_to_physical(src.tree(), plan.count().plan(), Fetch::All).unwrap();
        let page_plan = plan.skip(2).take(3);
        let (page, pp, _) = lower_join_to_physical(src.tree(), &page_plan, Fetch::All).unwrap();
        let summary = page_plan
            .summarize(|g| (g.count(), g.sum(|r| r.0 + r.1), g.avg(|r| r.2)));
        let (measures, mp, _) =
            lower_join_to_physical(src.tree(), summary.plan(), Fetch::All).unwrap();
        let grouped = page_plan
            .group_by(|r| r.2)
            .select(|g| (g.key, g.count(), g.sum(|r| r.1)));
        let (groups, gp, _) = lower_join_to_physical(src.tree(), &grouped, Fetch::All).unwrap();
        let fixture = [
            [(1, 1), (3, 1), (2, 2)],
            [(1, 1), (2, 1), (3, 2)],
            [(4, 1), (5, 1), (6, 2)],
            [(7, 2), (8, 1), (9, 3)],
        ];
        let u = Scalar::U64;
        for mask in 0..1 << 12 {
            let mut bit = 1;
            let inputs = fixture.map(|rows| {
                rows.into_iter()
                    .filter_map(|(id, key)| {
                        let present = mask & bit != 0;
                        bit <<= 1;
                        present.then(|| vec![u(id), u(key)])
                    })
                    .collect::<Vec<_>>()
            });
            let [aa, bb, cc, dd] = &inputs;
            let mut expected = Vec::new();
            for a in aa {
                for b in bb.iter().filter(|b| b[1] == a[1]) {
                    let mut matches: Vec<_> = cc
                        .iter()
                        .filter(|c| c[1] == a[0])
                        .map(|c| c[0].clone())
                        .collect();
                    if matches.is_empty() {
                        matches.push(Scalar::Null);
                    }
                    for c in matches.into_iter().filter(|c| *c != u(6)) {
                        for d in dd.iter().filter(|d| d[1] == b[0]) {
                            expected.push(vec![
                                a[0].clone(),
                                b[0].clone(),
                                c.clone(),
                                d[0].clone(),
                            ]);
                        }
                    }
                }
            }
            let actual = eval_fused_multi_projected(&tpl, &params, &inputs).unwrap();
            assert_eq!(actual, expected, "inputs {inputs:?}");
            assert_eq!(
                eval_fused_multi_count(&count, &cp, &inputs),
                Ok(expected.len())
            );
            let slice = &expected[2.min(expected.len())..5.min(expected.len())];
            assert_eq!(
                eval_fused_multi_projected(&page, &pp, &inputs).unwrap(),
                slice
            );
            let mut total = 0;
            let mut present = Vec::new();
            let mut grouped: Vec<(Scalar, u64, u64)> = Vec::new();
            for r in slice {
                let (Scalar::U64(a), Scalar::U64(b)) = (&r[0], &r[1]) else {
                    unreachable!()
                };
                total += a + b;
                if let Scalar::U64(c) = r[2] {
                    present.push(c);
                }
                if let Some((_, n, sum)) = grouped.iter_mut().find(|g| g.0 == r[2]) {
                    *n += 1;
                    *sum += b;
                } else {
                    grouped.push((r[2].clone(), 1, *b));
                }
            }
            let mean = if present.is_empty() {
                Scalar::Null
            } else {
                Scalar::F64(Real(
                    present.iter().sum::<u64>() as f64 / present.len() as f64,
                ))
            };
            assert_eq!(
                eval_fused_multi_aggregate(&measures, &mp, &inputs).unwrap(),
                [u(slice.len() as u64), u(total), mean],
                "inputs {inputs:?}"
            );
            assert_eq!(
                eval_fused_multi_projected(&groups, &gp, &inputs).unwrap(),
                grouped
                    .into_iter()
                    .map(|(key, n, sum)| vec![key, u(n), u(sum)])
                    .collect::<Vec<_>>(),
                "inputs {inputs:?}"
            );
        }
    }

    #[test]
    fn later_probes_see_only_survivors_in_first_match_order() {
        let q = products("a")
            .join(products("b").on(|a, b| a.tenant_id == b.id))
            .join(products("c").on(|a, _, c| a.id == c.id))
            .join(products("d").on(|_, b, _, d| b.tenant_id == d.id))
            .select(|a, _, _, d| (a.id, d.id))
            .take(1);
        let (src, plan) = q.into_parts();
        let (tpl, params, _) = lower_join_to_physical(src.tree(), &plan, Fetch::All).unwrap();
        let u = Scalar::U64;
        let invalid = |msg: &str| Scalar::Invalid(EncodeError(msg.into()));
        let mut inputs = [
            vec![vec![u(1), u(7)], vec![u(2), u(8)], vec![u(3), u(7)]],
            vec![vec![u(7), invalid("seven")], vec![u(8), invalid("eight")]],
            vec![vec![u(2)], vec![u(3)]],
            vec![vec![u(9)]],
        ];
        // The first 7 was eliminated by the sibling. Its later occurrence
        // now follows 8, regardless of the original right input order.
        assert_eq!(
            eval_fused_multi_projected(&tpl, &params, &inputs),
            Err(EvalError::InvalidValue(EncodeError("eight".into())))
        );
        inputs[1][1][1] = u(9);
        assert_eq!(
            eval_fused_multi_projected(&tpl, &params, &inputs),
            Err(EvalError::InvalidValue(EncodeError("seven".into())))
        );
        inputs[2].truncate(1);
        assert_eq!(
            eval_fused_multi_projected(&tpl, &params, &inputs).unwrap(),
            [vec![u(2), u(9)]]
        );
    }

    #[test]
    fn composite_keys_spanning_two_sources_keep_correlated_rows_and_sort_order() {
        let q = products("a")
            .join(products("b").on(|a, b| a.tenant_id == b.tenant_id))
            .join(products("c").on(|a, b, c| a.id == c.id && b.id == c.tenant_id))
            .join(products("d").on(|a, _, _, d| a.id == d.id))
            .select(|a, b, _, _| (a.id, b.id))
            .order_by(|p| p.1);
        let (src, plan) = q.into_parts();
        let (tpl, params, _) = lower_join_to_physical(src.tree(), &plan, Fetch::All).unwrap();
        let u = Scalar::U64;
        let row = |x, y| vec![u(x), u(y)];
        let inputs = [
            vec![row(1, 7), row(2, 7)],
            vec![row(4, 7), row(3, 7)],
            vec![row(1, 4), row(2, 3)],
            vec![vec![u(2)], vec![u(1)]],
        ];
        assert_eq!(
            eval_fused_multi_projected(&tpl, &params, &inputs).unwrap(),
            [row(2, 3), row(1, 4)]
        );
    }

    #[test]
    fn repeated_correlations_preserve_missing_rows_and_counts() {
        let (src, plan) = products("a")
            .left_join(products("b").on(|a, b| a.id == b.tenant_id))
            .query(|a, b| a.id > 0 && b.id != Some(10))
            .join(products("c").on(|a, _, c| a.id == c.tenant_id))
            .join(products("d").on(|a, _, c, d| {
                a.id == d.tenant_id && c.id == d.id
            }))
            .select(|a, b, c, d| (a.id, b.id, c.id, d.id))
            .into_parts();
        let u = Scalar::U64;
        let row = |id, key| vec![u(id), u(key)];
        let inputs = [
            vec![vec![u(1)], vec![u(2)], vec![u(3)]],
            vec![row(10, 1), row(20, 2)],
            vec![row(8, 3), row(7, 2), row(9, 3)],
            vec![row(7, 2), row(8, 3), row(8, 3), row(9, 2)],
        ];
        let (tpl, params, _) = lower_join_to_physical(src.tree(), &plan, Fetch::All).unwrap();
        let missing = vec![u(3), Scalar::Null, u(8), u(8)];
        assert_eq!(
            eval_fused_multi_projected(&tpl, &params, &inputs).unwrap(),
            [vec![u(2), u(20), u(7), u(7)], missing.clone(), missing]
        );
        let count = plan.skip(1).count();
        let (tpl, params, _) =
            lower_join_to_physical(src.tree(), count.plan(), Fetch::All).unwrap();
        assert_eq!(eval_fused_multi_count(&tpl, &params, &inputs), Ok(2));
        let summary = plan.summarize(|g| (g.count(), g.sum(|r| r.1), g.sum(|r| r.2)));
        let (tpl, params, _) =
            lower_join_to_physical(src.tree(), summary.plan(), Fetch::All).unwrap();
        assert_eq!(
            eval_fused_multi_aggregate(&tpl, &params, &inputs).unwrap(),
            [u(3), u(20), u(23)]
        );
    }

    #[test]
    fn cross_branch_checks_finish_before_opening_the_next_branch() {
        let q = products("a")
            .join(products("b").on(|a, b| a.tenant_id == b.tenant_id))
            .query(|a, b| a.id / b.id > 0)
            .join(products("c").on(|a, _, c| a.id == c.id))
            .select(|a, _, _| a.id)
            .take(1);
        let (src, plan) = q.into_parts();
        let (tpl, params, _) = lower_join_to_physical(src.tree(), &plan, Fetch::All).unwrap();
        let row = |x| vec![Scalar::U64(x), Scalar::U64(7)];
        let mut inputs = [
            vec![row(1)],
            vec![row(1), row(0)],
            vec![vec![Scalar::Invalid(EncodeError("tail".into()))]],
        ];
        assert_eq!(
            eval_fused_multi_projected(&tpl, &params, &inputs),
            Err(EvalError::DivisionByZero)
        );
        inputs[1][1] = row(2);
        inputs[2][0] = row(1);
        assert_eq!(
            eval_fused_multi_projected(&tpl, &params, &inputs).unwrap(),
            [vec![Scalar::U64(1)]]
        );
    }

    #[test]
    fn membership_slots_and_null_extensions_do_not_shift_later_joins() {
        let gate = products("gate").without(products("blocked").on(|a, b| a.id == b.id));
        let q = products("base")
            .with(gate.on(|a, b| a.id == b.id))
            .left_join(products("middle").on(|a, b| a.id == b.tenant_id))
            .query(|_, b| b.id != Some(11))
            .left_join(products("tail").on(|a, _, c| a.id == c.tenant_id))
            .select(|a, b, c| (a.id, b.id, c.id));
        let (src, plan) = q.into_parts();
        let (tpl, params, names) = lower_join_to_physical(src.tree(), &plan, Fetch::All).unwrap();
        assert_eq!(names, ["base", "gate", "blocked", "middle", "tail"]);
        let ids = |ids: &[u64]| ids.iter().map(|&i| vec![Scalar::U64(i)]).collect();
        let row = |id, tenant| vec![Scalar::U64(id), Scalar::U64(tenant)];
        let inputs = [
            ids(&[1, 2, 3, 4]),
            ids(&[1, 2, 3, 4]),
            ids(&[4]),
            vec![row(11, 1), row(12, 2)],
            vec![row(21, 1), row(22, 2), row(23, 3), row(24, 4)],
        ];
        // The matched but filtered row 1 gets no synthetic replacement.
        // Row 3 retains its null middle as the tail is attached.
        assert_eq!(
            eval_fused_multi_projected(&tpl, &params, &inputs).unwrap(),
            [
                vec![Scalar::U64(2), Scalar::U64(12), Scalar::U64(22)],
                vec![Scalar::U64(3), Scalar::Null, Scalar::U64(23)],
            ]
        );
    }

    #[test]
    fn join_checks_right_then_left_keys_before_windowed_projection() {
        let q = products("left")
            .join(products("right").on(|a, b| a.id == b.id))
            .select(|a, _| a.name)
            .take(1);
        let (src, plan) = q.into_parts();
        let (tpl, params, _) = lower_join_to_physical(src.tree(), &plan, Fetch::All).unwrap();
        let invalid = |label: &str| Scalar::Invalid(EncodeError(label.to_owned()));
        let mut inputs = [
            vec![
                vec![Scalar::U64(1), Scalar::Null, invalid("output")],
                vec![invalid("left")],
            ],
            vec![vec![Scalar::U64(1)], vec![invalid("right")]],
        ];
        let (empty, bindings, _) =
            lower_join_to_physical(src.tree(), plan.take(0).count().plan(), Fetch::All).unwrap();
        for reason in ["right", "left", "output"] {
            // Even a zero count must finish the join key checks, but the
            // unread output field cannot fail a count.
            assert_eq!(
                eval_fused_multi_count(&empty, &bindings, &inputs),
                if reason == "output" {
                    Ok(0)
                } else {
                    Err(EvalError::InvalidValue(EncodeError(reason.to_owned())))
                }
            );
            assert_eq!(
                eval_fused_multi_projected(&tpl, &params, &inputs),
                Err(EvalError::InvalidValue(EncodeError(reason.to_owned())))
            );
            match reason {
                "right" => inputs[1].truncate(1),
                "left" => inputs[0].truncate(1),
                _ => {}
            }
        }
    }

    #[test]
    fn wrapped_and_plain_leaves_lower_identically() {
        for equality in [true, false] {
            let q = products("left")
                .query(|p| p.tenant_id == 7)
                .join(linqr::Rel::<Product, Product>::new(move |a, b| {
                    if equality { a.id == b.id } else { a.id > b.id }
                }).on(products("right")))
                .select(|a, b| (a.id, b.name));
            let (src, plan) = q.into_parts();
            let wrapped = lower_join_to_physical(src.tree(), &plan, Fetch::All);
            let JoinTree::Inner {
                left,
                right,
                on,
                left_width,
            } = src.into_tree()
            else {
                panic!("expected an inner join");
            };
            let JoinTree::Source(left) = *left else {
                panic!("expected a single left leaf")
            };
            let plain = JoinTree::Inner {
                left: Box::new(JoinTree::Source(left.0)),
                right: right.0,
                on,
                left_width,
            };
            assert_eq!(wrapped, lower_join_to_physical(&plain, &plan, Fetch::All));
            if equality {
                let (_, params, names) = wrapped.unwrap();
                assert_eq!(params, [Scalar::U64(7)]);
                assert_eq!(names, ["left", "right"]);
            } else {
                assert!(matches!(wrapped, Err(EvalError::UnsupportedJoin(_))));
            }
        }
    }

    #[test]
    fn cancelled_semi_join_does_not_leave_a_hole_before_the_next_input() {
        let discarded = products("discarded").without(products("nested").on(|a, b| a.id == b.id));
        let q = products("base")
            .with(products("kept").on(|a, b| a.id == b.id))
            .order_by(|p| p.id)
            .with(discarded.on(|a, b| a.id == b.id))
            .take(0)
            .join(products("right").on(|a, b| a.id == b.id))
            .select(|a, b| (a.id, b.name));
        let (src, plan) = q.into_parts();
        let (tpl, _, names) = lower_join_to_physical(src.tree(), &plan, Fetch::All).unwrap();
        assert_eq!(names, ["base", "kept", "right"]);
        assert_eq!(tpl.relation_slots(), names.len());
        assert_eq!(
            tpl.join.as_ref().unwrap().steps[0].relation_slot,
            RelationSlot(2)
        );
        #[cfg(feature = "columnar")]
        assert_eq!(
            crate::columnar::plan_columnar(&tpl).relations.len(),
            names.len()
        );
    }

    #[cfg(all(
        feature = "kv",
        feature = "columnar",
        feature = "vector",
        feature = "doc"
    ))]
    #[test]
    fn nested_slots_do_not_shift_joined_fields_or_mix_filter_scopes() {
        use crate::{columnar, doc::DocumentCompiler, kv, vector};
        let base = TestTable {
            name: "base",
            scope: Some(Product::plan().query(|p| p.id == 4)),
        };
        let gate = products("gate").without(
            products("blocked")
                .query(|p| p.available)
                .on(|a, b| a.tenant_id == b.id),
        );
        let tail = products("tail").with(products("extra").on(|a, b| a.id == b.tenant_id));
        let q = base
            .with(gate.on(|a, b| a.id == b.id))
            .join(products("middle").on(|a, b| a.id == b.tenant_id))
            .query(|_, b| b.price > 6)
            .left_join(tail.on(|_, b, c| b.id == c.id))
            .select(|a, b, c| (a.name, b.tier, c.category));
        let (src, plan) = q.into_parts();
        let (mut tpl, params, names) =
            lower_join_to_physical(src.tree(), &plan, Fetch::All).unwrap();
        assert_eq!(
            names,
            ["base", "gate", "blocked", "middle", "tail", "extra"]
        );
        assert_eq!(tpl.relation_slots(), 6);
        assert_eq!(DocumentCompiler::compile(&tpl).unwrap().relation_slots, 6);
        let join = tpl.join.as_ref().unwrap();
        assert_eq!(join.steps[0].relation_slot, RelationSlot(3));
        assert_eq!(join.steps[1].relation_slot, RelationSlot(4));
        assert_eq!(join.steps[0].filters.len(), 1);

        // Simulate a different rank table on just the middle self-join input.
        let variants = &["Vip", "Standard", "Clearance"];
        let tier = FieldId((<Product as Queryable>::LEAVES + 7) as u16);
        let node = tpl
            .nodes
            .iter_mut()
            .find(|n| n.op == ExprNode::Field(tier))
            .unwrap();
        node.ty.kind = ValueKind::Enum(EnumMeta { variants });
        let cols = columnar::plan_columnar(&tpl).relations;
        let keys = kv::plan_kv(&tpl).relations;
        let vectors = vector::compile_vector_plan(&tpl).relations;
        assert_eq!((cols.len(), keys.len(), vectors.len()), (6, 6, 6));
        let expected = [
            vec![0, 2],
            vec![0, 1],
            vec![0, 4],
            vec![0, 1, 7, 8],
            vec![0, 3],
            vec![1],
        ];
        for (i, columns) in expected.iter().enumerate() {
            assert_eq!(cols[i].slot, RelationSlot(i as u16));
            assert_eq!(keys[i].slot, cols[i].slot);
            assert_eq!(vectors[i].slot, cols[i].slot);
            for actual in [
                &cols[i].demanded_columns,
                &keys[i].demanded_columns,
                &vectors[i].demanded_columns,
            ] {
                assert_eq!(actual, columns, "{}", names[i]);
            }
            let ranks = if i == 3 {
                variants.as_slice()
            } else {
                <Tier as QueryableEnum>::VARIANTS
            };
            assert_eq!(cols[i].variants_for(7), ranks);
            assert_eq!(keys[i].variants_for(7), ranks);
            assert_eq!(vectors[i].variants_for(7), ranks);
        }
        let kv::KvAccess::PointGet { key_params } = &keys[0].access else {
            panic!()
        };
        assert_eq!(params[key_params[0].0 as usize], Scalar::U64(4));
        assert!(cols[0].access.is_some());
        assert!(vectors[0].access.pre_filter.is_some());
        assert!(cols[3].access.is_none());
        assert!(vectors[3].access.pre_filter.is_none());
    }

    #[test]
    fn sorted_membership_keeps_encounter_order_through_repeated_group_slots() {
        let q = products("base")
            .order_by(|p| p.id)
            .skip(1)
            .without(products("excluded").on(|a, b| a.id == b.tenant_id))
            .take(5)
            .group_by(|p| p.tenant_id)
            .select(|g| (g.count(), g.key, g.key))
            .order_by(|g| g.0)
            .query(|g| g.0 > 1)
            .select(|g| (g.2, g.0, g.1));
        let (src, plan) = q.into_parts();
        let (tpl, params, _) = lower_relation_to_physical(&src.0, &plan, Fetch::All).unwrap();
        let row = |id, tenant| vec![Scalar::U64(id), Scalar::U64(tenant)];
        let inputs = [
            vec![
                row(6, 2),
                row(5, 9),
                row(2, 9),
                row(3, 2),
                row(1, 5),
                row(4, 1),
                row(7, 8),
                row(8, 8),
            ],
            vec![row(10, 4), row(11, 4)],
        ];
        // IDs 2, 3, 5, 6 and 7 reach the fold. Tenants 9 and 2 tie.
        let expected = [9, 2].map(|k| vec![Scalar::U64(k), Scalar::U64(2), Scalar::U64(k)]);
        assert_eq!(
            eval_fused_multi_projected(&tpl, &params, &inputs).unwrap(),
            expected
        );
    }

    #[test]
    fn membership_before_grouping_stays_in_the_group_input() {
        let q = products("base")
            .with(products("allowed").on(|a, b| a.id == b.tenant_id))
            .group_by(|p| p.tenant_id)
            .select(|g| (g.key, g.count()));
        let (src, plan) = q.into_parts();
        let (tpl, params, names) = lower_relation_to_physical(&src.0, &plan, Fetch::All).unwrap();
        assert_eq!(names, ["base", "allowed"]);
        assert!(tpl.is_multi_relation());
        assert_eq!(tpl.relation_slots(), 2);
        assert_eq!(tpl.groups[0].blocks[0].semi_joins.len(), 1);
        #[cfg(feature = "columnar")]
        {
            let cols = crate::columnar::plan_columnar(&tpl).relations;
            assert_eq!(cols[0].demanded_columns, [0, 1]);
            assert_eq!(cols[1].demanded_columns, [1]);
        }
        let row = |id, tenant| vec![Scalar::U64(id), Scalar::U64(tenant)];
        let inputs = [
            vec![row(1, 7), row(2, 7), row(3, 7)],
            vec![row(8, 1), row(9, 3)],
        ];
        assert_eq!(
            eval_fused_multi_projected(&tpl, &params, &inputs).unwrap(),
            [vec![Scalar::U64(7), Scalar::U64(2)]]
        );
    }

    #[test]
    fn nested_enum_parameters_use_their_own_arena_and_global_slots() {
        let q = products("base")
            .with(
                products("branch")
                    .query(|p| p.tier == Tier::Vip && p.tier.is_in([Tier::Vip, Tier::Clearance]))
                    .on(|a, b| a.id == b.id),
            )
            .query(|p| p.tier == Tier::Standard);
        let (src, plan) = q.into_parts();
        let (mut tpl, params, _) = lower_relation_to_physical(&src.0, &plan, Fetch::All).unwrap();
        assert!(matches!(
            align_enum_params(&tpl, &params),
            (std::borrow::Cow::Borrowed(_), false)
        ));
        let right = &mut tpl.blocks[0].semi_joins[0].right;
        let variants = &["Vip", "Standard", "Clearance"];
        for node in &mut right.nodes {
            if node.ty.is_enum() {
                node.ty.kind = ValueKind::Enum(EnumMeta { variants });
            }
        }
        let (aligned, changed) = align_enum_params(&tpl, &params);
        assert!(changed);
        assert!(
            aligned
                .iter()
                .any(|p| matches!(p, Scalar::Sym(s) if s.name() == "Vip" && s.ord == 0))
        );
        assert!(
            aligned
                .iter()
                .any(|p| matches!(p, Scalar::List(xs) if xs.iter().all(|item|
            matches!(item, Scalar::Sym(s) if s.variants == variants))))
        );
        assert!(aligned.iter().any(
            |p| matches!(p, Scalar::Sym(s) if s.variants == <Tier as QueryableEnum>::VARIANTS)
        ));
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
            lower_join_to_physical(src.tree(), plan.count().plan(), Fetch::All).unwrap()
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
                lower_join_to_physical(src.tree(), &plan, Fetch::All).unwrap()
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
            Fetch::All,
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
            .left_join(lines_tbl.on(|o, l| o.id == l.order_id && o.customer == l.sku))
            .select(|o, l| (o.id, l.id))
            .order_by(|r| r.0);
        let (src, plan) = q.into_parts();
        let (tpl, params, rels) = lower_join_to_physical(src.tree(), &plan, Fetch::All).unwrap();
        assert_eq!(rels, vec!["orders", "lines"]);
        let step = &tpl.join.as_ref().unwrap().steps[0];
        assert_eq!(step.kind, PhysicalJoinKind::Left);
        assert_eq!(step.key_pairs.len(), 2);
        let mem_expected: Vec<(u64, Option<u64>)> = (&orders_seed)
            .left_join(lines_seed.on(|o, l| o.id == l.order_id && o.customer == l.sku))
            .select(|o, l| (o.id, l.id))
            .order_by(|r| r.0)
            .all()
            .unwrap();

        let full = [relation_rows(&orders_seed), relation_rows(&lines_seed)];
        let fused_rows = eval_fused_multi_projected(&tpl, &params, &full).unwrap();
        #[cfg(any(feature = "kv", feature = "columnar", feature = "vector"))]
        {
            let plans = tpl.map_inputs(|_, _, _| ());
            let mut shortened = full.clone();
            for (input, rows) in plans.iter().zip(&mut shortened) {
                let width = input.demanded_columns.last().unwrap() + 1;
                for row in rows {
                    assert!(width < row.len());
                    row.truncate(width);
                }
            }
            assert_eq!(eval_fused_multi_projected(&tpl, &params, &shortened).unwrap(), fused_rows);
        }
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
    let mut arena = PlanArena::default();
    for _ in 0..u16::MAX {
        arena.push_binding(Scalar::U64(17)).unwrap();
    }
    assert_eq!(arena.push_binding(Scalar::U64(12)), Ok(ParamId(u16::MAX)));
    assert_eq!(
        arena.push_binding(Scalar::U64(34)),
        Err(CaptureError::ArenaParameters)
    );
    let values = arena.params();
    assert_eq!(values.len(), 65536);
    assert_eq!(values[0], Scalar::U64(17));
    assert_eq!(values.last(), Some(&Scalar::U64(12)));
    assert!(next_slot(65534, 3).is_err());
}
