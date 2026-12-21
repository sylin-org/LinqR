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
pub use linqr::join::*;
pub use linqr::query::{AsyncExecutor, BoxFuture, Collect, Executor, Fetch, LinqSource, Query};
pub use linqr::value::{Date, Decimal, Timestamp, Uuid};

use std::collections::HashSet;
use std::sync::Arc;

mod error;
mod eval;
pub use error::*;
pub use eval::*;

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
    /// Fallible outputs consumed by a reduction after all windows.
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

    fn build(self, arena: &mut PlanArena) -> Result<QueryBlock, EvalError> {
        // Offset and limit are independent bindings even when equal.
        let mut bind = |n: usize| arena.push_binding(Scalar::U64(n as u64));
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
        left_width: usize,
    },
}

/// Engine-agnostic logical relation accumulator used by database adapters to lower `.with(..)`,
/// `.without(..)`, `.has(..)`, `.lacks(..)`, and joins into one cacheable [`PhysicalTemplate`]
/// with sealed mandatory scopes.
#[derive(Clone)]
pub struct StorageRelation<Meta> {
    schema: &'static Schema,
    unique_key: &'static [FieldId],
    leaves: usize,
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
        let capture_error = mandatory_scope.and_then(|scope| scope.capture_error());
        let mut scope_preds = Vec::new();
        if let Some(scope_plan) = mandatory_scope {
            let shared_arena = Arc::new(scope_plan.arena().clone());
            for st in scope_plan.stages() {
                if let LogicalStage::Filter(fid) = st {
                    scope_preds.push((Arc::clone(&shared_arena), *fid));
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
        }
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

    pub fn leaves(&self) -> usize {
        self.leaves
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
                ordered_stages.push(LoweredStage::Logical(stage.import_into(&mut arena, src_arena)));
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
    let (mut nodes, params) = arena.into_parts();
    let offset = next_slot(shared_params.len(), params.len())?.0;
    shift_local_params(&mut nodes, &mut groups, &mut blocks, offset);
    shared_params.extend(params);

    Ok(PhysicalSubquery {
        schema: rel.schema,
        nodes,
        groups,
        blocks,
    })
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
                ordered_stages.push(LoweredStage::Logical(stage.import_into(&mut arena, src_arena)));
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

    let (template, params) =
        finish_relation(prepared, fetch, arena, ordered_stages, shared_params, None)?;
    Ok((template, params, relations))
}

// Every input topology becomes a stream of rows before applying the
// caller's stages. Keep fetch, grouping, ordering and parameter offsets here.
fn finish_relation<T: Queryable>(
    prepared: PreparedPlan<'_, T>,
    fetch: Fetch,
    mut arena: PlanArena,
    mut ordered_stages: Vec<LoweredStage>,
    mut shared_params: Vec<Scalar>,
    join: Option<PhysicalJoinSpec>,
) -> Result<(PhysicalTemplate, Vec<Scalar>), EvalError> {
    for st in prepared.plan().stages() {
        ordered_stages.push(LoweredStage::Logical(st.import_into(&mut arena, prepared.plan().arena())));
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
        ordered_stages.push(LoweredStage::Logical(LogicalStage::Take(n)));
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
    fetch: Fetch,
) -> Result<(PhysicalTemplate, Vec<Scalar>, Vec<Meta>), EvalError> {
    let (_, template, params, slots) = lower_join(
        tree,
        post_plan,
        fetch,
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
    fn lower_to_physical_prunes_dead_unwindowed_sort_for_count_and_exists() {
        let sorted = Product::plan()
            .query(|p| p.available)
            .order_by(|p| (p.price, p.name));

        for limit in [None, Some(1)] {
            let (tpl, _) = lower_to_physical::<Product>(None, &(*sorted).clone().counting(limit), Fetch::All).unwrap();
            assert_eq!(tpl.blocks.len(), 1);
            assert_eq!(tpl.blocks[0].ordering, PhysicalOrdering::Unordered);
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
            lower_to_physical::<Product>(None, windowed.clone().count().plan(), Fetch::All).unwrap();
        assert_eq!(win_tpl.blocks.len(), 2);
        assert!(matches!(win_tpl.blocks[0].ordering, PhysicalOrdering::By(_)));
        assert_eq!(win_tpl.blocks[1].ordering, PhysicalOrdering::Unordered);

        // Potentially erroring sort (`10 / price`) is never optimized away:
        let fallible_sort = Product::plan()
            .order_by(q!(|p| 10 / p.price))
            .query(q!(|p| p.price != 0));
        let (err_tpl, _) =
            lower_to_physical::<Product>(None, fallible_sort.clone().count().plan(), Fetch::All).unwrap();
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
            lower_join_to_physical(&map_tree(src.tree()), plan.clone().count().plan(), Fetch::All).unwrap()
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
                    Fetch::All,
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
            .left_join(lines_tbl, |o, l| o.id == l.order_id && o.customer == l.sku)
            .select(|o, l| (o.id, l.id))
            .order_by(|r| r.0);
        let (src, plan) = q.into_parts();
        let (tpl, params, rels) = lower_join_to_physical(
            &map_tree(src.tree()),
            &plan,
            Fetch::All,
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
