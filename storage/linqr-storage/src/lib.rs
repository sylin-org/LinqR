//! The storage layer of LinqR: what turns a pure plan into something an engine can run.
//!
//! `linqr` describes intent and runs it over Rust collections. This crate holds everything that
//! exists because a plan is to be executed somewhere else:
//!
//! * [`lower_to_physical`] fuses a plan's stages into a value-free [`PhysicalTemplate`] of
//!   blocks, with every inherited sort order made explicit;
//! * [`PlanCompiler`] and [`ArtifactCache`] turn a template into an adapter's own artifact;
//! * [`StorageError`] is the one error type of every adapter. It says what *kind* of failure
//!   happened and carries the adapter's own reason inside, as its source;
//! * [`eval_fused_rows`] is the reference meaning of a template, to test lowering and adapters.
//!
//! The intermediate representation is re-exported, so an adapter needs this crate and `linqr`.

pub use linqr::group::{AggregateSource, Aggregates, Summarize};
pub use linqr::ir::*;
pub use linqr::query::{
    AsyncExecutor, BoxFuture, Collect, CollectFuture, Executor, Fetch, SyncFetchFuture, Terminals,
    TryMapFuture,
};

use std::collections::HashMap;
use std::fmt;
use std::num::NonZeroUsize;

/// An adapter's own account of what went wrong: any error type it defines.
pub type Reason = Box<dyn std::error::Error + Send + Sync + 'static>;

/// The outcome of an adapter operation that did not succeed. It is one type for every adapter.
///
/// The variants are all that the storage layer, and code written against several adapters, need
/// to know: what *kind* of failure this is. Why it happened is the adapter's to say, and travels
/// inside as the error's [`source`](std::error::Error::source). Code that knows its engine asks
/// for it with [`reason`](StorageError::reason):
///
/// ```ignore
/// if let Some(SqliteRefusal::EmbeddedNul { .. }) = error.reason::<SqliteRefusal>() { .. }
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
impl From<EvalError> for StorageError {
    fn from(e: EvalError) -> Self { StorageError::Eval(e) }
}
impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StorageError::Unsupported(reason) => write!(f, "the adapter cannot express this query: {reason}"),
            StorageError::Value(reason) => write!(f, "the adapter cannot hold this value: {reason}"),
            StorageError::Eval(error) => write!(f, "the query failed: {error}"),
            StorageError::Engine(reason) => write!(f, "the engine failed: {reason}"),
        }
    }
}
impl std::error::Error for StorageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StorageError::Unsupported(reason) | StorageError::Value(reason) | StorageError::Engine(reason) => Some(reason.as_ref()),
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
    meta.rank(name).map(|ord| Scalar::Sym(SymVal { ord: ord as u16, variants: meta.variants }))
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
// Physical template (holds no parameter values) and stage fuser
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PhysicalOrdering {
    Unordered,
    By(Vec<SortSpec>), // Guaranteed non-empty when `By`
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PhysicalWindow {
    Unbounded,
    Empty, // `take(0)` or `take(a).skip(b)` where `b >= a`
    Take(NonZeroUsize),
    Offset {
        skip: NonZeroUsize,
        take: Option<NonZeroUsize>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct QueryBlock {
    pub filter: Option<ExprId>,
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

/// A pipeline of fused [`QueryBlock`]s feeding a [`GroupSpec`] partition-and-fold barrier.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GroupSegment {
    pub blocks: Vec<QueryBlock>,
    pub group: GroupSpec,
}

/// Pure structural compilation input: AST nodes and `ParamKind`s, never runtime `Scalar` values.
/// An artifact compiled from a `PhysicalTemplate` therefore cannot retain stale parameter values.
#[derive(Clone, PartialEq, Eq, Hash)] // comparable, so it can key the artifact cache
pub struct PhysicalTemplate {
    pub schema: &'static Schema,
    pub nodes: Vec<TypedNode>,
    pub param_kinds: Vec<ScalarKind>,
    /// Zero or more `(blocks -> GroupSpec)` barriers executed inner-to-outer ahead of `blocks`.
    pub groups: Vec<GroupSegment>,
    /// Post-group (or ungrouped) pipeline blocks (len >= 1).
    pub blocks: Vec<QueryBlock>,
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
                    None => self.schema.columns.iter().map(ColumnDef::value_type).collect(),
                },
                ProjectionShape::Exprs(exprs) => exprs.iter().map(|e| self.ty(*e)).collect(),
            },
            TerminalDemand::Aggregate(ops) => {
                ops.iter().map(|op| op.output_type_nodes(&self.nodes)).collect()
            }
            TerminalDemand::Count | TerminalDemand::Exists => Vec::new(),
        }
    }
}

#[derive(Default)]
struct BlockBuilder {
    filter: Option<ExprId>,
    sorts: Vec<SortSpec>,
    skip: usize,
    take: Option<usize>,
}

impl BlockBuilder {
    fn has_window(&self) -> bool {
        self.skip > 0 || self.take.is_some()
    }

    fn is_noop(&self) -> bool {
        self.filter.is_none() && self.sorts.is_empty() && !self.has_window()
    }

    fn build(self) -> QueryBlock {
        let ordering = if self.sorts.is_empty() {
            PhysicalOrdering::Unordered
        } else {
            PhysicalOrdering::By(self.sorts)
        };

        let window = match (self.skip, self.take) {
            (_, Some(0)) => PhysicalWindow::Empty,
            (0, None) => PhysicalWindow::Unbounded,
            (0, Some(t)) => PhysicalWindow::Take(NonZeroUsize::new(t).unwrap()),
            (s, None) => PhysicalWindow::Offset {
                skip: NonZeroUsize::new(s).unwrap(),
                take: None,
            },
            (s, Some(t)) => PhysicalWindow::Offset {
                skip: NonZeroUsize::new(s).unwrap(),
                take: NonZeroUsize::new(t),
            },
        };

        QueryBlock {
            filter: self.filter,
            ordering,
            window,
        }
    }
}

enum UniqueDomain<'a> {
    Entity(Option<FieldId>),
    Group(&'a GroupSpec),
}

/// Drops sort keys that cannot change the order: a repeated expression (rows tied on its first
/// occurrence are tied on every later one), and everything after the domain's unique key (the
/// entity's unique key before grouping, or all projected group keys after a `Group` barrier).
/// Fallible keys are kept, so an evaluation error is never optimized away.
fn normalize_sort_keys(
    arena: &PlanArena,
    keys: Vec<SortSpec>,
    domain: &UniqueDomain<'_>,
) -> Vec<SortSpec> {
    let mut out: Vec<SortSpec> = Vec::with_capacity(keys.len());
    let mut total = matches!(domain, UniqueDomain::Group(spec) if spec.keys.is_empty());
    let mut covered_group_keys = match domain {
        UniqueDomain::Entity(_) => Vec::new(),
        UniqueDomain::Group(spec) => vec![false; spec.keys.len()],
    };
    for k in keys {
        let fallible = arena.is_fallible(k.expr);
        if (total || out.iter().any(|o| o.expr == k.expr)) && !fallible {
            continue;
        }
        match domain {
            UniqueDomain::Entity(unique_key) => {
                if matches!(arena.node(k.expr), ExprNode::Field(f) if Some(*f) == *unique_key) {
                    total = true;
                }
            }
            UniqueDomain::Group(spec) => {
                if let ExprNode::GroupSlot { generation, slot, .. } = arena.node(k.expr) {
                    if *generation == spec.generation {
                        if let Some(GroupSlot::Key(idx)) = spec.slots.get(*slot as usize) {
                            covered_group_keys[*idx] = true;
                            if covered_group_keys.iter().all(|&c| c) {
                                total = true;
                            }
                        }
                    }
                }
            }
        }
        out.push(k);
    }
    out
}

fn fuse_stage_slice(
    arena: &mut PlanArena,
    stages: Vec<LogicalStage>,
    domain: UniqueDomain<'_>,
    order_sensitive: bool,
) -> Vec<QueryBlock> {
    let mut blocks: Vec<QueryBlock> = Vec::new();
    let mut cur = BlockBuilder::default();

    for stage in stages {
        match stage {
            LogicalStage::Filter(f) => {
                let sort_is_fallible = cur.sorts.iter().any(|s| arena.is_fallible(s.expr));
                if cur.has_window() || sort_is_fallible {
                    blocks.push(cur.build());
                    cur = BlockBuilder::default();
                }
                cur.filter = Some(match cur.filter {
                    Some(prev) => arena.mk_and(prev, f),
                    None => f,
                });
            }
            LogicalStage::Sort(new_keys) => {
                if new_keys.is_empty() {
                    continue;
                }
                if cur.has_window() {
                    blocks.push(cur.build());
                    cur = BlockBuilder::default();
                }
                let mut merged = new_keys;
                merged.extend(cur.sorts.drain(..));
                cur.sorts = normalize_sort_keys(arena, merged, &domain);
            }
            LogicalStage::Skip(n) => {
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
            LogicalStage::Take(n) => {
                cur.take = Some(cur.take.map_or(n, |rem| rem.min(n)));
            }
            LogicalStage::Group(_) => unreachable!("Group barriers split stage slices beforehand"),
        }
    }

    if !cur.is_noop() || blocks.is_empty() {
        blocks.push(cur.build());
    }

    // Make inherited order explicit across inner-to-outer blocks within this segment.
    let mut inherited: Vec<SortSpec> = Vec::new();
    let last = blocks.len() - 1;
    for (i, b) in blocks.iter_mut().enumerate() {
        let own_can_error = match &b.ordering {
            PhysicalOrdering::By(keys) => keys.iter().any(|k| arena.can_error(k.expr)),
            PhysicalOrdering::Unordered => false,
        };
        let mut effective: Vec<SortSpec> = match &b.ordering {
            PhysicalOrdering::By(keys) => keys.clone(),
            PhysicalOrdering::Unordered => Vec::new(),
        };
        effective.extend(inherited.iter().copied());
        let effective = normalize_sort_keys(arena, effective, &domain);
        let needs_order = b.window != PhysicalWindow::Unbounded
            || own_can_error
            || (i == last && order_sensitive);
        if !effective.is_empty() && needs_order {
            b.ordering = PhysicalOrdering::By(effective.clone());
        } else {
            b.ordering = PhysicalOrdering::Unordered;
        }
        inherited = effective;
    }

    blocks
}

fn group_is_order_sensitive(arena: &PlanArena, spec: &GroupSpec) -> bool {
    spec.keys.iter().any(|&k| arena.can_error(k))
        || spec.slots.iter().any(|s| match s {
            GroupSlot::Key(_) | GroupSlot::Aggregate(AggregateOp::Count) => false,
            GroupSlot::Aggregate(AggregateOp::Sum { .. } | AggregateOp::Avg { .. }) => true,
            GroupSlot::Aggregate(AggregateOp::Min { expr } | AggregateOp::Max { expr }) => {
                arena.can_error(*expr)
            }
        })
}

fn demand_is_order_sensitive(arena: &PlanArena, demand: &TerminalDemand) -> bool {
    match demand {
        TerminalDemand::Count | TerminalDemand::Exists => false,
        TerminalDemand::Rows(_) | TerminalDemand::First(_) => true,
        TerminalDemand::Aggregate(ops) => ops.iter().any(|op| match op {
            AggregateOp::Count => false,
            AggregateOp::Sum { .. } | AggregateOp::Avg { .. } => true,
            AggregateOp::Min { expr } | AggregateOp::Max { expr } => arena.can_error(*expr),
        }),
    }
}

/// Lowers `(optional mandatory row scope + ordered user Plan + Demand)` into `(PhysicalTemplate, Vec<Scalar>)`.
pub fn lower_to_physical<T: Queryable>(
    mandatory_scope: Option<&Plan<T>>,
    user_plan: &LogicalPlan<T>,
    demand: TerminalDemand,
) -> (PhysicalTemplate, Vec<Scalar>) {
    let mut arena = PlanArena::for_schema(T::schema());
    let mut ordered_stages: Vec<LogicalStage> = Vec::new();
    let unique_key = T::KEY;

    // 1. The mandatory row-authorization scope always runs before stage 0, so `take`/`skip` cannot leak tenant counts.
    if let Some(scope_plan) = mandatory_scope {
        for st in scope_plan.stages() {
            if let LogicalStage::Filter(fid) = st {
                let imported = arena.import_expr(scope_plan.arena(), *fid);
                ordered_stages.push(LogicalStage::Filter(imported));
            }
        }
    }

    // 2. Append user stages in exact call order.
    for st in user_plan.stages() {
        match st {
            LogicalStage::Filter(e) => {
                ordered_stages.push(LogicalStage::Filter(arena.import_expr(user_plan.arena(), *e)));
            }
            LogicalStage::Sort(keys) => {
                let mapped = keys
                    .iter()
                    .map(|k| SortSpec {
                        expr: arena.import_expr(user_plan.arena(), k.expr),
                        dir: k.dir,
                    })
                    .collect();
                ordered_stages.push(LogicalStage::Sort(mapped));
            }
            LogicalStage::Skip(n) => ordered_stages.push(LogicalStage::Skip(*n)),
            LogicalStage::Take(n) => ordered_stages.push(LogicalStage::Take(*n)),
            LogicalStage::Group(spec) => {
                ordered_stages.push(LogicalStage::Group(
                    spec.import_into(&mut arena, user_plan.arena()),
                ));
            }
        }
    }

    let mapped_demand = match demand {
        TerminalDemand::Aggregate(ops) => TerminalDemand::Aggregate(
            ops.into_iter()
                .map(|op| op.import_into(&mut arena, user_plan.arena()))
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

    // If `First`, append a monotonic `Take(1)` stage at the very end of the pipeline.
    if matches!(mapped_demand, TerminalDemand::First(_)) {
        ordered_stages.push(LogicalStage::Take(1));
    }

    // 3. Partition at `Group` barriers and fuse each segment into `Vec<QueryBlock>`.
    let mut groups: Vec<GroupSegment> = Vec::new();
    let mut pending: Vec<LogicalStage> = Vec::new();
    for stage in ordered_stages {
        if let LogicalStage::Group(spec) = stage {
            let segment_stages = std::mem::take(&mut pending);
            let order_sens = group_is_order_sensitive(&arena, &spec);
            let seg_blocks = match groups.last() {
                None => fuse_stage_slice(
                    &mut arena,
                    segment_stages,
                    UniqueDomain::Entity(unique_key),
                    order_sens,
                ),
                Some(prev) => fuse_stage_slice(
                    &mut arena,
                    segment_stages,
                    UniqueDomain::Group(&prev.group),
                    order_sens,
                ),
            };
            groups.push(GroupSegment {
                blocks: seg_blocks,
                group: spec,
            });
        } else {
            pending.push(stage);
        }
    }

    let final_order_sens = demand_is_order_sensitive(&arena, &mapped_demand);
    let blocks = match groups.last() {
        None => fuse_stage_slice(
            &mut arena,
            pending,
            UniqueDomain::Entity(unique_key),
            final_order_sens,
        ),
        Some(prev) => fuse_stage_slice(
            &mut arena,
            pending,
            UniqueDomain::Group(&prev.group),
            final_order_sens,
        ),
    };

    let param_kinds = arena.params.iter().map(|s| s.kind()).collect();
    let params = arena.params;
    let template = PhysicalTemplate {
        schema: T::schema(),
        nodes: arena.nodes,
        param_kinds,
        groups,
        blocks,
        demand: mapped_demand,
    };
    (template, params)
}

/// Counts up to `bound` rows after the scope and every user stage.
pub fn lower_bounded_count<T: Queryable>(
    scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    bound: usize,
) -> (PhysicalTemplate, Vec<Scalar>) {
    let (mut template, params) = lower_to_physical(scope, plan, TerminalDemand::Count);
    let last = template.blocks.last_mut().expect("lowering produces at least one block");
    last.window = match (last.window, NonZeroUsize::new(bound)) {
        (_, None) | (PhysicalWindow::Empty, _) => PhysicalWindow::Empty,
        (PhysicalWindow::Unbounded, Some(bound)) => PhysicalWindow::Take(bound),
        (PhysicalWindow::Take(take), Some(bound)) => PhysicalWindow::Take(take.min(bound)),
        (PhysicalWindow::Offset { skip, take }, Some(bound)) => PhysicalWindow::Offset {
            skip,
            take: Some(take.map_or(bound, |take| take.min(bound))),
        },
    };
    (template, params)
}

fn apply_window<R>(rows: Vec<R>, window: PhysicalWindow) -> Vec<R> {
    match window {
        PhysicalWindow::Unbounded => rows,
        PhysicalWindow::Empty => Vec::new(),
        PhysicalWindow::Take(n) => rows.into_iter().take(n.get()).collect(),
        PhysicalWindow::Offset { skip, take: None } => rows.into_iter().skip(skip.get()).collect(),
        PhysicalWindow::Offset {
            skip,
            take: Some(t),
        } => rows.into_iter().skip(skip.get()).take(t.get()).collect(),
    }
}

fn eval_entity_blocks<T: Queryable>(
    nodes: &[TypedNode],
    params: &[Scalar],
    blocks: &[QueryBlock],
    dataset: &[T],
) -> Result<Vec<T>, EvalError> {
    let mut rows: Vec<T> = dataset.iter().map(T::duplicate).collect();
    for block in blocks {
        if let Some(fid) = block.filter {
            let mut next = Vec::new();
            for r in rows {
                if eval_expr(nodes, params, fid, &r)? == Scalar::Bool(true) {
                    next.push(r);
                }
            }
            rows = next;
        }
        if let PhysicalOrdering::By(keys) = &block.ordering {
            sort_rows_by_keys(&mut rows, nodes, params, keys)?;
        }
        rows = apply_window(rows, block.window);
    }
    Ok(rows)
}

fn eval_group_blocks(
    nodes: &[TypedNode],
    params: &[Scalar],
    generation: u16,
    blocks: &[QueryBlock],
    mut rows: Vec<Vec<Scalar>>,
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    for block in blocks {
        if let Some(fid) = block.filter {
            let mut next = Vec::new();
            for r in rows {
                if eval_group_row(nodes, params, fid, generation, &r)? == Scalar::Bool(true) {
                    next.push(r);
                }
            }
            rows = next;
        }
        if let PhysicalOrdering::By(keys) = &block.ordering {
            sort_scalar_rows_by_keys(&mut rows, nodes, params, generation, keys)?;
        }
        rows = apply_window(rows, block.window);
    }
    Ok(rows)
}

fn eval_grouped_population<T: Queryable>(
    template: &PhysicalTemplate,
    params: &[Scalar],
    dataset: &[T],
) -> Result<(u16, Vec<Vec<Scalar>>), EvalError> {
    let first_seg = template.groups.first().expect("template has at least one group");
    let entities = eval_entity_blocks(&template.nodes, params, &first_seg.blocks, dataset)?;
    let mut fold = GroupFold::new(&template.nodes, params, &first_seg.group);
    for entity in &entities {
        fold.observe_entity(entity)?;
    }
    let mut cur_rows = fold.finish();
    let mut cur_gen = first_seg.group.generation;
    for seg in &template.groups[1..] {
        cur_rows = eval_group_blocks(&template.nodes, params, cur_gen, &seg.blocks, cur_rows)?;
        let mut next_fold = GroupFold::new(&template.nodes, params, &seg.group);
        for row in &cur_rows {
            next_fold.observe_group_row(cur_gen, row)?;
        }
        cur_rows = next_fold.finish();
        cur_gen = seg.group.generation;
    }
    cur_rows = eval_group_blocks(&template.nodes, params, cur_gen, &template.blocks, cur_rows)?;
    Ok((cur_gen, cur_rows))
}

/// Oracle B (whole-entity): evaluates an ungrouped `PhysicalTemplate` + `&[Scalar]` block by block.
pub fn eval_fused_rows<T: Queryable>(
    template: &PhysicalTemplate,
    params: &[Scalar],
    dataset: &[T],
) -> Result<Vec<T>, EvalError> {
    assert!(
        template.groups.is_empty(),
        "grouped templates yield projected scalar rows; call eval_fused_projected"
    );
    eval_entity_blocks(&template.nodes, params, &template.blocks, dataset)
}

/// Oracle B (count): counts surviving rows of `template` across ungrouped and grouped pipelines.
pub fn eval_fused_count<T: Queryable>(
    template: &PhysicalTemplate,
    params: &[Scalar],
    dataset: &[T],
) -> Result<usize, EvalError> {
    if template.groups.is_empty() {
        Ok(eval_entity_blocks(&template.nodes, params, &template.blocks, dataset)?.len())
    } else {
        Ok(eval_grouped_population(template, params, dataset)?.1.len())
    }
}

/// Oracle B (projected/grouped rows): evaluates `template` over `dataset` and returns one
/// `Vec<Scalar>` per output row according to the template's [`ProjectionShape`].
pub fn eval_fused_projected<T: Queryable>(
    template: &PhysicalTemplate,
    params: &[Scalar],
    dataset: &[T],
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    let shape = match &template.demand {
        TerminalDemand::Rows(shape) | TerminalDemand::First(shape) => shape,
        _ => &ProjectionShape::AllEntityColumns,
    };
    if template.groups.is_empty() {
        let rows = eval_entity_blocks(&template.nodes, params, &template.blocks, dataset)?;
        rows.into_iter()
            .map(|row| match shape {
                ProjectionShape::AllEntityColumns => row
                    .leaf_scalars()
                    .into_iter()
                    .map(Scalar::checked)
                    .collect(),
                ProjectionShape::Exprs(exprs) => exprs
                    .iter()
                    .map(|&e| eval_expr(&template.nodes, params, e, &row))
                    .collect(),
            })
            .collect()
    } else {
        let (gen, rows) = eval_grouped_population(template, params, dataset)?;
        match shape {
            ProjectionShape::AllEntityColumns => Ok(rows),
            ProjectionShape::Exprs(exprs) => {
                project_group_rows(&template.nodes, params, gen, rows, exprs)
            }
        }
    }
}

/// Oracle B (aggregates): evaluates `TerminalDemand::Aggregate(ops)` over the population left by
/// the fused blocks (ungrouped or grouped), in its resulting order.
pub fn eval_fused_aggregate<T: Queryable>(
    template: &PhysicalTemplate,
    params: &[Scalar],
    dataset: &[T],
) -> Result<Vec<Scalar>, StorageError> {
    let TerminalDemand::Aggregate(ops) = &template.demand else {
        return Err(StorageError::unsupported("expected an aggregate demand"));
    };
    let mut accs: Vec<AggregateAcc> = ops.iter().copied().map(AggregateAcc::from_op).collect();
    if template.groups.is_empty() {
        let rows = eval_entity_blocks(&template.nodes, params, &template.blocks, dataset)?;
        for row in &rows {
            for (acc, &op) in accs.iter_mut().zip(ops) {
                match op.expr() {
                    None => acc.step_scalar(Scalar::Null)?,
                    Some(expr) => acc.step_scalar(eval_expr(&template.nodes, params, expr, row)?)?,
                }
            }
        }
    } else {
        let (gen, rows) = eval_grouped_population(template, params, dataset)?;
        for row in &rows {
            for (acc, &op) in accs.iter_mut().zip(ops) {
                match op.expr() {
                    None => acc.step_scalar(Scalar::Null)?,
                    Some(expr) => {
                        acc.step_scalar(eval_group_row(&template.nodes, params, expr, gen, row)?)?
                    }
                }
            }
        }
    }
    Ok(accs.into_iter().map(AggregateAcc::finish).collect())
}

// ============================================================================
// Driver contract: template -> artifact, and the artifact cache
// ============================================================================

/// Compiles a value-free template into an artifact in the adapter's own form.
pub trait PlanCompiler {
    type Artifact: Send + Sync + 'static;
    /// Why this adapter declines a template.
    type Refusal: std::error::Error + Send + Sync + 'static;
    /// Pure structural compilation: the template holds no parameter value.
    fn compile(template: &PhysicalTemplate) -> Result<Self::Artifact, Self::Refusal>;
}

/// Compiled artifacts keyed on the template itself. The template is `Eq + Hash` and holds the
/// schema, expression nodes, parameter kinds, blocks and demand, and no parameter value, so a hit
/// is correct by construction and a cached artifact cannot retain a binding.
pub struct ArtifactCache<A>(std::sync::OnceLock<std::sync::Mutex<HashMap<PhysicalTemplate, std::sync::Arc<A>>>>);

impl<A> ArtifactCache<A> {
    pub const fn new() -> Self {
        Self(std::sync::OnceLock::new())
    }

    /// Returns the artifact and whether it was a cache hit.
    pub fn get_or_compile<C: PlanCompiler<Artifact = A>>(
        &self,
        tpl: &PhysicalTemplate,
    ) -> Result<(std::sync::Arc<A>, bool), C::Refusal> {
        let cache = self.0.get_or_init(Default::default);
        if let Some(hit) = cache.lock().unwrap().get(tpl) {
            return Ok((hit.clone(), true));
        }
        let compiled = std::sync::Arc::new(C::compile(tpl)?);
        cache.lock().unwrap().insert(tpl.clone(), compiled.clone());
        Ok((compiled, false))
    }
}

impl<A> Default for ArtifactCache<A> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use linqr::prelude::*;
    use linqr_fixture::Product;

    #[test]
    fn lower_to_physical_prunes_dead_unwindowed_sort_for_count_and_exists() {
        let sorted = Product::plan()
            .query(|p| p.available)
            .order_by(|p| (p.price, p.name));

        for demand in [TerminalDemand::Count, TerminalDemand::Exists] {
            let (tpl, _) = lower_to_physical::<Product>(None, &sorted, demand);
            assert_eq!(tpl.blocks.len(), 1);
            assert_eq!(tpl.blocks[0].ordering, PhysicalOrdering::Unordered);
        }

        // Rows demand preserves the sort:
        let (rows_tpl, _) = lower_to_physical::<Product>(
            None,
            &sorted,
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        );
        assert!(matches!(rows_tpl.blocks[0].ordering, PhysicalOrdering::By(_)));

        // Windowed sort before count is preserved because `Take(2)` depends on the sort order
        // when followed by another filter:
        let windowed = Product::plan()
            .order_by(|p| p.price)
            .take(2)
            .query(|p| p.available);
        let (win_tpl, _) =
            lower_to_physical::<Product>(None, &windowed, TerminalDemand::Count);
        assert_eq!(win_tpl.blocks.len(), 2);
        assert!(matches!(win_tpl.blocks[0].ordering, PhysicalOrdering::By(_)));
        assert_eq!(win_tpl.blocks[1].ordering, PhysicalOrdering::Unordered);

        // Potentially erroring sort (`10 / price`) is never optimized away:
        let fallible_sort = Product::plan()
            .order_by(q!(|p| 10 / p.price))
            .query(q!(|p| p.price != 0));
        let (err_tpl, _) =
            lower_to_physical::<Product>(None, &fallible_sort, TerminalDemand::Count);
        assert!(
            err_tpl
                .blocks
                .iter()
                .any(|b| matches!(b.ordering, PhysicalOrdering::By(_)))
        );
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
        );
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
}
