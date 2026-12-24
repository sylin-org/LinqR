//! Join different sources locally with one explicit limit on rows transferred.
//!
//! [`locally`] takes a tuple of sources or whole-row queries. Each keeps its
//! own scope, filters and windows. One asynchronous input makes the join
//! asynchronous. No work happens until a terminal or cursor pull.
//!
//! Each branch executes inside its own native engine with:
//! - **Sealed mandatory scopes:** `Scoped` / `Permit` filters run on that branch's engine ahead of
//!   stage 0 and ahead of any post-join expressions.
//! - **Backward column pruning:** Only columns referenced by join predicates and downstream filters,
//!   sorts, projections, or aggregates are fetched via `select_fields`.
//! - **Batched single- and composite-key `IN (...)` pushdown:** For equijoins whose right branch has
//!   no pre-join `skip`/`take` window, distinct non-null left join keys are partitioned into
//!   disjoint batches of [`SEAM_IN_BATCH`] on the most selective equijoin column (accompanied by
//!   co-occurring `IN (...)` filters on secondary composite key columns) and pushed into the right
//!   engine, including before `GROUP BY` for per-parent counts and sums.
//! - **Cross-source membership:** `.with` and `.without` accept related rows from other
//!   local handles and compose with `.join` and `.left_join`.
//! - **Bounded-memory `Rows` / `Pages` streaming:** When the post-join plan contains no `Sort` or
//!   `Group` barrier, `.rows()` and `.pages(n)` stream the left branch in chunks of
//!   [`SEAM_IN_BATCH`] rows from a live database cursor and batch-probe right branches per chunk so
//!   early-stopping reads (`take(k)`, `rows().pull(n)`) never materialize an entire left table.

use crate::collections::prepared::{RowSelection, try_retain};
use crate::entity::{FromRow, Queryable};
use crate::exec::{AsyncAdapter, SyncAdapter};
use crate::ir::{
    scalar_value, select_scalar_rows, AggregateAcc, DecodeError,
    EvalError, ExprId, ExprNode, FieldId, LogicalPlan, LogicalStage, Plan, Projected,
    Scalar, ScalarRow,
};
use crate::join::{
    JoinBackend, JoinExpression, JoinSource, JoinStart, JoinTree, JoinedSource, RelationshipBackend,
};
use crate::monitor::RunFacts;
use crate::query::{AsyncExecutor, BoxFuture, Executor, Fetch, LinqSource};
use crate::join::JoinInput;
use crate::rows::RowFamily;
use crate::question::{Measures, Question};
use crate::rows::{AsyncCursor, ReadyCursor, RowSource, SyncCursor, SyncRowSource};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::future::{ready, Future, Ready};
use std::marker::PhantomData;
use std::sync::Arc;
use std::task::{Context, Poll};

/// Maximum number of distinct primary equijoin keys pushed per `IN (...)` batch, and chunk size
/// used when streaming left rows through a federated [`RowSource`] cursor.
pub const SEAM_IN_BATCH: usize = 512;

/// Error returned when a local join fails in planning, decoding, or a branch engine.
#[derive(Debug)]
#[non_exhaustive]
pub enum SeamError {
    Eval(EvalError),
    Decode(DecodeError),
    /// Admitting another source row would exceed the local join budget.
    RowLimit { limit: usize },
    Branch(Box<dyn std::error::Error + Send + Sync + 'static>),
}

impl fmt::Display for SeamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SeamError::RowLimit { limit } => write!(f, "local join exceeds {limit} input rows"),
            SeamError::Eval(e) => e.fmt(f),
            SeamError::Decode(e) => e.fmt(f),
            SeamError::Branch(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for SeamError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SeamError::RowLimit { .. } => None,
            SeamError::Eval(e) => Some(e),
            SeamError::Decode(e) => Some(e),
            SeamError::Branch(e) => Some(e.as_ref()),
        }
    }
}

impl From<EvalError> for SeamError {
    fn from(e: EvalError) -> Self {
        SeamError::Eval(e)
    }
}

impl From<DecodeError> for SeamError {
    fn from(e: DecodeError) -> Self {
        SeamError::Decode(e)
    }
}

/// One disjoint key-pushdown batch of conjunctive `col IN (...)` filters for a right branch.
type PushdownBatch = Vec<(FieldId, Vec<Scalar>)>;

// ============================================================================
// Synchronous inputs
// ============================================================================

/// One execution owns the count. Handles and saved questions never retain it.
/// Charge at native leaves only, including each disjoint right-side probe.
#[doc(hidden)]
#[derive(Clone)]
pub struct Budget {
    limit: usize,
    remaining: Arc<std::sync::atomic::AtomicUsize>,
    batch: usize,
}

impl Budget {
    fn pull_size(&self) -> usize {
        self.probe().min(self.batch)
    }

    fn probe(&self) -> usize {
        self.remaining.load(std::sync::atomic::Ordering::Relaxed).saturating_add(1)
    }

    fn bounded<T: Queryable>(&self, mut plan: LogicalPlan<T>) -> LogicalPlan<T> {
        plan.data_mut().stages.push(LogicalStage::Take(self.probe()));
        plan
    }

    fn admit(&self, count: usize) -> Result<(), SeamError> {
        use std::sync::atomic::Ordering::Relaxed;
        // The tree drives one branch at a time. A pending async pull owns
        // that turn until it completes or the entire cursor is dropped.
        let remaining = self.remaining.load(Relaxed).checked_sub(count)
            .ok_or(SeamError::RowLimit { limit: self.limit })?;
        self.remaining.store(remaining, Relaxed);
        Ok(())
    }

    fn chunk(&self, rows: Option<Vec<ScalarRow>>) -> Result<Option<Vec<ScalarRow>>, SeamError> {
        if let Some(rows) = &rows {
            self.admit(rows.len())?;
        }
        Ok(rows)
    }
}

type SyncLeafFn<'a> = Arc<
    dyn Fn(&[FieldId], Option<Vec<PushdownBatch>>, Budget) -> Result<Vec<ScalarRow>, SeamError> + 'a,
>;

type SyncChunkPull<'a> = Box<dyn FnMut() -> Result<Option<Vec<ScalarRow>>, SeamError> + 'a>;
type SyncStreamFn<'a> =
    Arc<dyn Fn(&[FieldId], Budget) -> Result<SyncChunkPull<'a>, SeamError> + 'a>;

#[doc(hidden)]
pub trait LocalTiming {
    type Fetch<'a>: Clone;
    type Stream<'a>: Clone;
}

impl LocalTiming for SyncAdapter {
    type Fetch<'a> = SyncLeafFn<'a>;
    type Stream<'a> = SyncStreamFn<'a>;
}

impl LocalTiming for AsyncAdapter {
    type Fetch<'a> = AsyncLeafFn<'a>;
    type Stream<'a> = AsyncStreamFn<'a>;
}

/// The two kinds of leaf differ only in the timing of their native calls.
#[doc(hidden)]
pub struct LocalBackend<'a, Timing: LocalTiming> {
    width: usize,
    limit: usize,
    has_skip_or_take: bool,
    fetch: Timing::Fetch<'a>,
    stream: Timing::Stream<'a>,
}

impl<Timing: LocalTiming> Clone for LocalBackend<'_, Timing> {
    fn clone(&self) -> Self {
        Self { width: self.width, limit: self.limit, has_skip_or_take: self.has_skip_or_take,
            fetch: self.fetch.clone(), stream: self.stream.clone() }
    }
}

type SeamSyncBackend<'a> = LocalBackend<'a, SyncAdapter>;

impl<Timing: LocalTiming> JoinBackend for LocalBackend<'_, Timing> {
    type Family = Timing;
    type Source<Shape: Queryable> = JoinedSource<Self, Shape>;

    fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape> {
        JoinedSource::new(tree)
    }
}

/// A synchronous input returned by [`locally`].
pub struct Seam<'a, T: Queryable> {
    build: Arc<dyn Fn(LogicalPlan<T>) -> SeamSyncBackend<'a> + 'a>,
    _entity: PhantomData<fn() -> T>,
}

impl<T: Queryable> Clone for Seam<'_, T> {
    fn clone(&self) -> Self {
        Self {
            build: Arc::clone(&self.build),
            _entity: PhantomData,
        }
    }
}

impl<T: Queryable> LinqSource for Seam<'_, T> {
    type Entity = T;
    type Family = SyncAdapter;
}

impl<T: Queryable> LinqSource for &Seam<'_, T> {
    type Entity = T;
    type Family = SyncAdapter;
}

impl<'a, T: Queryable> JoinSource for Seam<'a, T> {
    type Backend = SeamSyncBackend<'a>;

    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        (self.build)(plan)
    }
}

impl<'a, T: Queryable> JoinSource for &Seam<'a, T> {
    type Backend = SeamSyncBackend<'a>;

    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        (self.build)(plan)
    }
}

impl<'a, T: Queryable> JoinStart for Seam<'a, T> {}
impl<'a, T: Queryable> JoinStart for &Seam<'a, T> {}

// ============================================================================
// Asynchronous inputs
// ============================================================================

type AsyncLeafFn<'a> = Arc<
    dyn Fn(
            Vec<FieldId>,
            Option<Vec<PushdownBatch>>,
            Budget,
        ) -> BoxFuture<'a, Result<Vec<ScalarRow>, SeamError>>
        + Send
        + Sync
        + 'a,
>;

#[doc(hidden)]
pub trait AsyncChunkStream: Send {
    fn next_chunk<'c>(
        &'c mut self,
    ) -> BoxFuture<'c, Result<Option<Vec<ScalarRow>>, SeamError>>;
}

type AsyncStreamFn<'a> = Arc<
    dyn Fn(Vec<FieldId>, Budget) -> BoxFuture<'a, Result<Box<dyn AsyncChunkStream + 'a>, SeamError>>
        + Send
        + Sync
        + 'a,
>;

type SeamAsyncBackend<'a> = LocalBackend<'a, AsyncAdapter>;

/// An asynchronous input returned by [`locally`].
pub struct AsyncSeam<'a, T: Queryable> {
    build: Arc<dyn Fn(LogicalPlan<T>) -> SeamAsyncBackend<'a> + Send + Sync + 'a>,
    _entity: PhantomData<fn() -> T>,
}

impl<T: Queryable> Clone for AsyncSeam<'_, T> {
    fn clone(&self) -> Self {
        Self {
            build: Arc::clone(&self.build),
            _entity: PhantomData,
        }
    }
}

impl<T: Queryable> LinqSource for AsyncSeam<'_, T> {
    type Entity = T;
    type Family = AsyncAdapter;
}

impl<T: Queryable> LinqSource for &AsyncSeam<'_, T> {
    type Entity = T;
    type Family = AsyncAdapter;
}

impl<'a, T: Queryable> JoinSource for AsyncSeam<'a, T> {
    type Backend = SeamAsyncBackend<'a>;

    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        (self.build)(plan)
    }
}

impl<'a, T: Queryable> JoinSource for &AsyncSeam<'a, T> {
    type Backend = SeamAsyncBackend<'a>;

    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        (self.build)(plan)
    }
}

impl<'a, T: Queryable> JoinStart for AsyncSeam<'a, T> {}
impl<'a, T: Queryable> JoinStart for &AsyncSeam<'a, T> {}

// ============================================================================
// Plan inspection, pushdown & grouped relationships
// ============================================================================

/// For a grouped right branch, extracts the group key `FieldId`s in
/// projection order.
fn group_key_fields<T: Queryable>(plan: &LogicalPlan<T>) -> Option<Vec<FieldId>> {
    if !plan.has_group() {
        return None;
    }
    plan.stages().iter().rev().find_map(|stage| match stage {
        LogicalStage::Group(spec) => {
            let mut out = Vec::with_capacity(spec.keys.len());
            for &k in &spec.keys {
                match plan.arena().node(k) {
                    ExprNode::Field(f) => out.push(*f),
                    _ => return None,
                }
            }
            Some(out)
        }
        _ => None,
    })
}

fn append_branch_rows(
    out: &mut Vec<ScalarRow>,
    mut rows: Vec<ScalarRow>,
    group_keys: Option<&[FieldId]>,
    fields: &[FieldId],
) {
    if let Some(keys) = group_keys {
        // Qualified semi-joins return group keys in grouping order.
        for row in &mut rows {
            row.0 = fields
                .iter()
                .map(|want| {
                    keys.iter()
                        .position(|k| k == want)
                        .and_then(|pos| row.0.get_mut(pos))
                        .map(|value| std::mem::replace(value, Scalar::Null))
                        .unwrap_or(Scalar::Null)
                })
                .collect();
        }
    }
    if out.is_empty() {
        *out = rows;
    } else {
        out.extend(rows);
    }
}

/// Appends conjunctive `InSet` filters to `base`. When `base` contains a `Group` stage,
/// inserts the filter immediately before the first `Group` stage so `WHERE key IN`
/// filters groups server-side before aggregation.
fn apply_pushdown_filters<T: Queryable>(
    base: &LogicalPlan<T>,
    filters: PushdownBatch,
) -> LogicalPlan<T> {
    let mut plan = base.clone();
    let data = plan.data_mut();
    let mut conjuncts = Vec::with_capacity(filters.len());
    for (key_fid, values) in filters {
        let field = data.arena.intern(ExprNode::Field(key_fid));
        let pid = data.arena.alloc_param_id(Scalar::List(values));
        conjuncts.push(data.arena.intern(ExprNode::InSet(field, pid)));
    }
    let pred = if conjuncts.len() == 1 {
        conjuncts[0]
    } else {
        data.arena.intern(ExprNode::And(conjuncts))
    };
    if let Some(group_pos) = data
        .stages
        .iter()
        .position(|s| matches!(s, LogicalStage::Group(_)))
    {
        data.stages.insert(group_pos, LogicalStage::Filter(pred));
    } else {
        data.stages.push(LogicalStage::Filter(pred));
    }
    plan
}

// No probe means one complete read. An empty probe has no non-null keys
// and needs no read. Each batch transfers its values into one request.
fn branch_plans<'a, T: Queryable>(
    base: &'a LogicalPlan<T>,
    batches: Option<Vec<PushdownBatch>>,
    fields: &'a [FieldId],
    grouped: bool,
) -> impl Iterator<Item = Result<LogicalPlan<T>, DecodeError>> + 'a {
    let full = batches.is_none().then(|| base.clone());
    full.into_iter()
        .chain(
            batches
                .into_iter()
                .flatten()
                .map(|batch| apply_pushdown_filters(base, batch)),
        )
        .map(move |plan| {
            if grouped {
                Ok(plan)
            } else {
                select_branch_fields(plan, fields).map(Into::into)
            }
        })
}

fn select_branch_fields<T: Queryable>(
    plan: LogicalPlan<T>,
    needed: &[FieldId],
) -> Result<Plan<T, ScalarRow, Projected>, DecodeError> {
    Plan::<T, T, crate::ir::WholeRow>::from_logical(plan).select_fields(needed)
}

// A branch asks for one bounded pull at a time. Rows owns pending work,
// partial batches, end-of-stream and the source's first failure.
type BranchRows<'a, S, Timing> = crate::Rows<'a, S, ScalarRow, Projected, (), (), Timing>;

fn branch_error<E: std::error::Error + Send + Sync + 'static>(error: crate::PageError<E>) -> SeamError {
    match error {
        crate::PageError::Source(source) => SeamError::Branch(Box::new(source)),
        other => SeamError::Branch(Box::new(other)),
    }
}

// Erase only after opening. The wait handle borrows the concrete cursor,
// independently of the lifetime of the source that opened it.
trait OpenBranch<'a, S: LinqSource> {
    fn open(source: S, projected: Plan<S::Entity, ScalarRow, Projected>, budget: Budget)
        -> BoxFuture<'a, Result<Box<dyn AsyncChunkStream + 'a>, SeamError>>;
}

struct CursorChunks<C>(C, Budget);

impl<C> AsyncChunkStream for CursorChunks<C>
where
    C: AsyncCursor<Item = ScalarRow> + Send,
    C::Error: std::error::Error + Send + Sync + 'static,
{
    fn next_chunk<'c>(&'c mut self) -> BoxFuture<'c, Result<Option<Vec<ScalarRow>>, SeamError>> {
        Box::pin(async move {
            let mut rows = Vec::new();
            for _ in 0..self.1.pull_size() {
                let Some(row) = std::future::poll_fn(|cx| self.0.poll_next_item(cx)).await.map_err(|e| SeamError::Branch(Box::new(e)))?
                    else { break };
                rows.push(row);
            }
            self.1.chunk((!rows.is_empty()).then_some(rows))
        })
    }
}

async fn open_chunks<'a, C>(
    opening: impl Future<Output = Result<(RunFacts, C), C::Error>>, budget: Budget,
) -> Result<Box<dyn AsyncChunkStream + 'a>, SeamError>
where
    C: AsyncCursor<Item = ScalarRow> + Send + 'a,
    C::Error: std::error::Error + Send + Sync + 'static,
{
    let (_, cursor) = opening.await.map_err(|e| SeamError::Branch(Box::new(e)))?;
    Ok(Box::new(CursorChunks(cursor, budget)))
}

macro_rules! cursor_branch {
    ($family:ty) => {
        impl<'a, S> OpenBranch<'a, S> for $family
        where
            S: RowSource<ScalarRow, Projected, Item = ScalarRow> + 'a,
            S::Error: std::error::Error + Send + Sync + 'static,
            S::Cursor<'a>: Send,
            S::OpenFuture<'a>: Send,
        {
            fn open(source: S, projected: Plan<S::Entity, ScalarRow, Projected>, budget: Budget)
                -> BoxFuture<'a, Result<Box<dyn AsyncChunkStream + 'a>, SeamError>>
            {
                let opening: S::OpenFuture<'a> = source.open_rows(projected, false);
                Box::pin(open_chunks(opening, budget))
            }
        }
    }
}
cursor_branch!(SyncAdapter);
cursor_branch!(AsyncAdapter);

impl<'a, S: crate::collections::SendPages + 'a> OpenBranch<'a, S> for crate::exec::InMemory {
    fn open(source: S, projected: Plan<S::Entity, ScalarRow, Projected>, budget: Budget)
        -> BoxFuture<'a, Result<Box<dyn AsyncChunkStream + 'a>, SeamError>>
    {
        Box::pin(ready(source.pages_for_join(projected.into()).map(|pull| {
            Box::new(CursorChunks(ReadyCursor(pull), budget)) as Box<dyn AsyncChunkStream + 'a>
        }).map_err(SeamError::Eval)))
    }
}

impl SyncCursor for crate::collections::SendPull<'_> {
    type Item = ScalarRow;
    type Error = EvalError;

    fn next_item(&mut self) -> Result<Option<ScalarRow>, EvalError> {
        self(&mut 0)
    }
}

struct VecChunkStream {
    rows: VecDeque<ScalarRow>,
}

impl AsyncChunkStream for VecChunkStream {
    fn next_chunk<'c>(
        &'c mut self,
    ) -> BoxFuture<'c, Result<Option<Vec<ScalarRow>>, SeamError>> {
        if self.rows.is_empty() {
            return Box::pin(ready(Ok(None)));
        }
        let n = self.rows.len().min(SEAM_IN_BATCH);
        let chunk: Vec<ScalarRow> = self.rows.drain(..n).collect();
        Box::pin(ready(Ok(Some(chunk))))
    }
}

fn fetch_sync<S: Executor>(
    source: &S,
    base: &LogicalPlan<S::Entity>,
    fields: &[FieldId],
    pushdown: Option<Vec<PushdownBatch>>,
    budget: Budget,
) -> Result<Vec<ScalarRow>, SeamError>
where
    S::Error: std::error::Error + Send + Sync + 'static,
{
    let keys = group_key_fields(base);
    let mut out = Vec::new();
    for request in branch_plans(base, pushdown, fields, keys.is_some()) {
        let rows = source
            .exec_fetch::<ScalarRow>(&budget.bounded(request?), Fetch::All)
            .map_err(|e| SeamError::Branch(Box::new(e)))?;
        budget.admit(rows.len())?;
        append_branch_rows(&mut out, rows, keys.as_deref(), fields);
    }
    Ok(out)
}

fn build_sync_leaf<'a, S>(source: S, base_plan: LogicalPlan<S::Entity>, limit: usize) -> SeamSyncBackend<'a>
where
    S: Executor
        + SyncRowSource<ScalarRow, Projected, Item = ScalarRow, Error = <S as Executor>::Error>
        + Clone
        + 'a,
    <S as Executor>::Error: std::error::Error + Send + Sync + 'static,
{
    let has_skip_or_take = base_plan.has_window();
    let fetch_source = source.clone();
    let fetch_plan = base_plan.clone();
    let fetch: SyncLeafFn<'a> =
        Arc::new(move |needed, pushdown, budget| fetch_sync(&fetch_source, &fetch_plan, needed, pushdown, budget));

    let stream_source = source;
    let stream_plan = base_plan;
    let stream_fetch = Arc::clone(&fetch);
    let stream: SyncStreamFn<'a> = Arc::new(move |needed, budget| {
        if stream_plan.has_group() {
            let mut all: VecDeque<ScalarRow> = (stream_fetch)(needed, None, budget)?.into();
            return Ok(Box::new(move || {
                if all.is_empty() {
                    return Ok(None);
                }
                let take = all.len().min(SEAM_IN_BATCH);
                Ok(Some(all.drain(..take).collect()))
            }));
        }
        let projected = select_branch_fields(budget.bounded(stream_plan.clone()), needed)?;
        let mut rows = BranchRows::<S, SyncAdapter>::start(stream_source.clone(), projected, (), false, ());
        Ok(Box::new(move || {
            let chunk = rows.pull(budget.pull_size()).map_err(branch_error)?;
            budget.chunk(chunk)
        }))
    });

    SeamSyncBackend {
        limit,
        width: S::Entity::LEAVES,
        has_skip_or_take,
        fetch,
        stream,
    }
}

fn async_branch<'a, S>(
    source: S,
    plan: LogicalPlan<S::Entity>,
    fetch: AsyncLeafFn<'a>,
    limit: usize,
) -> SeamAsyncBackend<'a>
where
    S: RowSource<ScalarRow, Projected, Item = ScalarRow> + Clone + Send + Sync + 'a,
    S::Family: OpenBranch<'a, S>,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    let has_skip_or_take = plan.has_window();
    let grouped = Arc::clone(&fetch);
    let stream: AsyncStreamFn<'a> = Arc::new(move |needed, budget| {
        let source = source.clone();
        let plan = plan.clone();
        let grouped = Arc::clone(&grouped);
        Box::pin(async move {
            let stream: Box<dyn AsyncChunkStream + 'a> = if plan.has_group() {
                Box::new(VecChunkStream { rows: grouped(needed, None, budget).await?.into() })
            } else {
                let projected = select_branch_fields(budget.bounded(plan), &needed)?;
                S::Family::open(source, projected, budget).await?
            };
            Ok(stream)
        })
    });
    SeamAsyncBackend { limit, width: S::Entity::LEAVES, has_skip_or_take, fetch, stream }
}

fn build_async_leaf<'a, S>(source: S, base_plan: LogicalPlan<S::Entity>, limit: usize) -> SeamAsyncBackend<'a>
where
    S: AsyncExecutor
        + RowSource<ScalarRow, Projected, Item = ScalarRow, Error = <S as AsyncExecutor>::Error>
        + Clone
        + Send
        + Sync
        + 'a,
    <S as AsyncExecutor>::Error: std::error::Error + Send + Sync + 'static,
    S::Family: OpenBranch<'a, S>,
    S::FetchFuture<ScalarRow>: Send,
{
    let fetch_source = source.clone();
    let fetch_plan = base_plan.clone();
    let fetch: AsyncLeafFn<'a> = Arc::new(move |needed, pushdown, budget| {
        let source = fetch_source.clone();
        let base_plan = fetch_plan.clone();
        Box::pin(async move {
            let keys = group_key_fields(&base_plan);
            let mut out = Vec::new();
            for request in branch_plans(&base_plan, pushdown, &needed, keys.is_some()) {
                let rows = source
                    .clone()
                    .fetch_async::<ScalarRow>(budget.bounded(request?), Fetch::All)
                    .await
                    .map_err(|e| SeamError::Branch(Box::new(e)))?;
                budget.admit(rows.len())?;
                append_branch_rows(&mut out, rows, keys.as_deref(), &needed);
            }
            Ok(out)
        })
    });

    async_branch(source, base_plan, fetch, limit)
}

// ============================================================================
// Local inputs
// ============================================================================

fn build_async_leaf_from_sync<'a, S>(
    source: S,
    base_plan: LogicalPlan<S::Entity>,
    limit: usize,
) -> SeamAsyncBackend<'a>
where
    S: Executor
        + SyncRowSource<ScalarRow, Projected, Item = ScalarRow, Error = <S as Executor>::Error>
        + Clone
        + Send
        + Sync
        + 'a,
    <S as Executor>::Error: std::error::Error + Send + Sync + 'static,
    S::Family: OpenBranch<'a, S>,
{
    let fetch_source = source.clone();
    let fetch_plan = base_plan.clone();
    let fetch: AsyncLeafFn<'a> = Arc::new(move |needed, pushdown, budget| {
        Box::pin(ready(fetch_sync(
            &fetch_source,
            &fetch_plan,
            &needed,
            pushdown,
            budget,
        )))
    });

    async_branch(source, base_plan, fetch, limit)
}

#[doc(hidden)]
pub trait ToAsyncSeam<'a, Family>: LinqSource + Clone + Send + Sync + Sized + 'a {
    fn into_async_seam_leaf(self, base_plan: LogicalPlan<Self::Entity>, limit: usize) -> SeamAsyncBackend<'a>;
}

impl<'a, S> ToAsyncSeam<'a, AsyncAdapter> for S
where
    S: LinqSource<Family = AsyncAdapter>
        + AsyncExecutor
        + RowSource<ScalarRow, Projected, Item = ScalarRow, Error = <S as AsyncExecutor>::Error>
        + Clone
        + Send
        + Sync
        + 'a,
    <S as AsyncExecutor>::Error: std::error::Error + Send + Sync + 'static,
    S::Family: OpenBranch<'a, S>,
    S::FetchFuture<ScalarRow>: Send,
{
    fn into_async_seam_leaf(self, base_plan: LogicalPlan<Self::Entity>, limit: usize) -> SeamAsyncBackend<'a> {
        build_async_leaf(self, base_plan, limit)
    }
}

impl<'a, S> ToAsyncSeam<'a, SyncAdapter> for S
where
    S: Executor
        + SyncRowSource<ScalarRow, Projected, Item = ScalarRow, Error = <S as Executor>::Error>
        + Clone
        + Send
        + Sync
        + 'a,
    <S as Executor>::Error: std::error::Error + Send + Sync + 'static,
    S::Family: OpenBranch<'a, S>,
{
    fn into_async_seam_leaf(self, base_plan: LogicalPlan<Self::Entity>, limit: usize) -> SeamAsyncBackend<'a> {
        build_async_leaf_from_sync(self, base_plan, limit)
    }
}

/// Bring the named inputs together for a local join, allowing at most
/// `max_rows` native rows across all inputs per execution. Repeated probes
/// count again. One extra row detects overflow, which fails the read.
/// Already delivered cursor batches remain delivered. This is neither a
/// byte limit nor a limit on pair multiplicity.
///
/// ```
/// use linqr::prelude::*;
/// # fn main() -> Result<(), SeamError> {
/// let ids = vec![1_i64, 2];
/// let allowed = vec![2_i64];
/// let (orders, tiers) = locally((&ids, &allowed), 3);
/// let matched = orders.join(tiers.on(|id, key| *id == *key)).select(|id, _| *id).all()?;
/// assert_eq!(matched, [2]);
/// # Ok(()) }
/// ```
pub fn locally<'a, I: LocalInputs<'a>>(inputs: I, max_rows: usize) -> I::Sources {
    inputs.bind(max_rows)
}

#[doc(hidden)]
pub trait LocalInputs<'a> {
    type Sources;
    fn bind(self, limit: usize) -> Self::Sources;
}

#[doc(hidden)]
pub trait Together { type Timing; }
impl Together for () { type Timing = SyncAdapter; }
impl<T: Together> Together for (SyncAdapter, T) { type Timing = T::Timing; }
impl<T> Together for (AsyncAdapter, T) { type Timing = AsyncAdapter; }

#[doc(hidden)]
pub trait LocalInput<'a, Timing>: JoinInput {
    type Local;
    fn local(self, limit: usize) -> Self::Local;
}

impl<'a, I: JoinInput> LocalInput<'a, SyncAdapter> for I
where
    I::Source: Executor + SyncRowSource<ScalarRow, Projected, Item = ScalarRow,
        Error = <I::Source as Executor>::Error> + Clone + 'a,
    <I::Source as Executor>::Error: std::error::Error + Send + Sync + 'static,
{
    type Local = Seam<'a, I::Row>;
    fn local(self, limit: usize) -> Self::Local {
        let (source, plan) = self.into_source_plan();
        Seam {
            build: Arc::new(move |extra| build_sync_leaf(source.clone(), plan.clone().append_logical(&extra), limit)),
            _entity: PhantomData,
        }
    }
}

impl<'a, I: JoinInput> LocalInput<'a, AsyncAdapter> for I
where
    <I::Source as LinqSource>::Family: RowFamily,
    I::Source: ToAsyncSeam<'a, TimingOf<I>>,
{
    type Local = AsyncSeam<'a, I::Row>;
    fn local(self, limit: usize) -> Self::Local {
        let (source, plan) = self.into_source_plan();
        AsyncSeam {
            build: Arc::new(move |extra| source.clone().into_async_seam_leaf(plan.clone().append_logical(&extra), limit)),
            _entity: PhantomData,
        }
    }
}

type TimingOf<I> = <<<I as JoinInput>::Source as LinqSource>::Family as RowFamily>::Timing;

macro_rules! local_inputs {
    (@timing) => { () };
    (@timing $head:ident $($tail:ident)*) => { (TimingOf<$head>, local_inputs!(@timing $($tail)*)) };
    ($($i:tt $input:ident),+) => {
        impl<'a, Timing, $($input: JoinInput),+> LocalInputs<'a> for ($($input,)+)
        where
            $(<$input::Source as LinqSource>::Family: RowFamily,)+
            local_inputs!(@timing $($input)+): Together<Timing = Timing>,
            $($input: LocalInput<'a, Timing>,)+
        {
            type Sources = ($($input::Local,)+);
            fn bind(self, limit: usize) -> Self::Sources {
                ($(self.$i.local(limit),)+)
            }
        }
    }
}
local_inputs!(0 A, 1 B);
local_inputs!(0 A, 1 B, 2 C);
local_inputs!(0 A, 1 B, 2 C, 3 D);
local_inputs!(0 A, 1 B, 2 C, 3 D, 4 E);
local_inputs!(0 A, 1 B, 2 C, 3 D, 4 E, 5 F);

// ============================================================================
// Column pruning, composite pushdown, hash join & semi-join kernels
// ============================================================================

// Branch fields are strictly increasing. Scatter backwards and gather
// forwards so an unread cell is never overwritten.
fn expand_pruned_row(pruned: ScalarRow, needed: &[FieldId], width: usize) -> Vec<Scalar> {
    let mut row = pruned.into_vec();
    row.resize(width, Scalar::Null);
    for (i, field) in needed.iter().enumerate().rev() {
        row.swap(i, usize::from(field.0));
    }
    row
}

fn shrink_expanded_row(mut row: Vec<Scalar>, needed: &[FieldId]) -> ScalarRow {
    for (i, field) in needed.iter().enumerate() {
        row.swap(i, usize::from(field.0));
    }
    row.truncate(needed.len());
    ScalarRow(row)
}

#[test]
fn branch_slots_and_the_last_match_reuse_owned_values() {
    let fields = [FieldId(1), FieldId(3)];
    let mut cells = Vec::with_capacity(4);
    let text = String::from("payload");
    let string = text.as_ptr();
    cells.extend([Scalar::U64(2), Scalar::Str(text)]);
    let buffer = cells.as_ptr();
    let expanded = expand_pruned_row(ScalarRow(cells), &fields, 4);
    assert_eq!(expanded.as_ptr(), buffer);
    assert_eq!(expanded[0], Scalar::Null);
    assert_eq!(expanded[2], Scalar::Null);
    let left = shrink_expanded_row(expanded, &fields).into_vec();
    assert_eq!(left.as_ptr(), buffer);
    let step = JoinStep {
        budget: Budget { limit: 1, batch: 1, remaining: Arc::new(1.into()) },
        fields: vec![FieldId(0)],
        test: JoinTest::Keys(vec![(FieldId(0), FieldId(0))]),
        width: 1,
    };
    let right = vec![vec![Scalar::U64(2)]; 2];
    let rows = step.join(vec![left], &right, false).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0], rows[1]);
    assert_eq!(rows[1].as_ptr(), buffer);
    assert!(matches!(&rows[1][1], Scalar::Str(s) if s.as_ptr() == string));
    assert!(matches!(&rows[0][1], Scalar::Str(s) if s.as_ptr() != string));
}

// Push down only non-null keys. Partition on the most selective column,
// retaining first-seen order for each disjoint batch. Only bound lists need
// owned values.
fn build_pushdown_batches(
    rows: &[Vec<Scalar>],
    pairs: &[(FieldId, FieldId)],
) -> Vec<PushdownBatch> {
    let valid: Vec<_> = rows
        .iter()
        .filter(|row| {
            pairs
                .iter()
                .all(|(l, _)| row[usize::from(l.0)] != Scalar::Null)
        })
        .collect();
    let mut primary = 0;
    let mut values = Vec::new();
    for (i, (l, _)) in pairs.iter().enumerate() {
        let mut seen = HashSet::new();
        let distinct: Vec<_> = valid
            .iter()
            .map(|r| &r[usize::from(l.0)])
            .filter(|v| seen.insert(*v))
            .collect();
        if distinct.len() > values.len() {
            primary = i;
            values = distinct;
        }
    }
    let (l, r) = pairs[primary];
    let mut batches = Vec::with_capacity(values.len().div_ceil(SEAM_IN_BATCH));
    for chunk in values.chunks(SEAM_IN_BATCH) {
        let mut filters = vec![(r, chunk.iter().copied().cloned().collect())];
        if pairs.len() > 1 {
            let included: HashSet<_> = chunk.iter().copied().collect();
            for (i, (other, target)) in pairs.iter().enumerate() {
                if i == primary {
                    continue;
                }
                let mut seen = HashSet::new();
                let secondary: Vec<_> = valid
                    .iter()
                    .filter(|row| included.contains(&row[usize::from(l.0)]))
                    .map(|row| &row[usize::from(other.0)])
                    .filter(|v| seen.insert(*v))
                    .take(SEAM_IN_BATCH + 1)
                    .collect();
                if secondary.len() <= SEAM_IN_BATCH {
                    filters.push((*target, secondary.into_iter().cloned().collect()));
                }
            }
        }
        batches.push(filters);
    }
    batches
}

struct Demand {
    fields: BTreeSet<FieldId>,
    budget: Budget,
}

fn join_fields<M: LocalTiming, T: Queryable>(
    tree: &JoinTree<LocalBackend<'_, M>>,
    plan: &LogicalPlan<T>,
    whole: bool,
) -> Demand {
    // Recombining handles from different tuples cannot relax either limit.
    fn limit<M: LocalTiming>(tree: &JoinTree<LocalBackend<'_, M>>) -> usize {
        match tree {
            JoinTree::Invalid(_) => 0,
            JoinTree::Source(leaf) => leaf.limit,
            JoinTree::Filter(inner, _) => limit(inner),
            JoinTree::Inner { left, right, .. } | JoinTree::Left { left, right, .. } =>
                limit(left).min(right.limit),
        }
    }
    let limit = limit(tree);
    let mut fields = BTreeSet::new();
    plan.visit_columns(whole, |id, _| {
        fields.insert(id);
    });
    tree.visit_fields(&mut |id| {
        fields.insert(id);
    });
    // Cap the left pull, never the source. Rejected rows can require more pulls.
    let batch = plan.stages().iter().filter_map(|stage| match stage {
        LogicalStage::Take(n) => Some(*n),
        _ => None,
    }).chain(plan.count_limit()).min().unwrap_or(SEAM_IN_BATCH).clamp(1, SEAM_IN_BATCH);
    Demand { fields, budget: Budget { limit, batch, remaining: Arc::new(limit.into()) } }
}

fn branch_fields(fields: &BTreeSet<FieldId>, offset: usize, width: usize) -> Vec<FieldId> {
    let mut needed = crate::join::local_fields(fields, offset, width);
    // A scalar projection must still preserve the branch's multiplicity.
    if needed.is_empty() && width > 0 {
        needed.push(FieldId(0));
    }
    needed
}

fn expand_rows(rows: Vec<ScalarRow>, fields: &[FieldId], width: usize) -> Vec<Vec<Scalar>> {
    rows.into_iter()
        .map(|row| expand_pruned_row(row, fields, width))
        .collect()
}

fn filter_rows(
    mut rows: Vec<Vec<Scalar>>,
    expr: &JoinExpression,
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    try_retain(&mut rows, |row| {
        expr.matches(&|fid| crate::ir::FieldValue::borrowed(&row[usize::from(fid.0)]))
    })?;
    Ok(rows)
}

enum JoinTest {
    Keys(Vec<(FieldId, FieldId)>),
    Predicate(JoinExpression),
}

// The same key pairs determine both what can be requested from the right
// branch and what constitutes an exact match after the rows arrive.
struct JoinStep {
    budget: Budget,
    test: JoinTest,
    fields: Vec<FieldId>,
    width: usize,
}

impl JoinStep {
    fn new(
        on: &JoinExpression,
        left_width: usize,
        width: usize,
        fields: &BTreeSet<FieldId>,
        budget: Budget,
    ) -> Self {
        let test = match on.equality_key_pairs(left_width) {
            Ok(pairs) => JoinTest::Keys(pairs),
            Err(_) => JoinTest::Predicate(on.clone()),
        };
        Self {
            test,
            budget,
            fields: branch_fields(fields, left_width, width),
            width,
        }
    }

    fn semi<T: Queryable>(
        on: &JoinExpression,
        left_width: usize,
        right_width: usize,
        caller: &[FieldId],
        post: &LogicalPlan<T>,
        budget: Budget,
    ) -> (Vec<FieldId>, Self) {
        let mut fields: BTreeSet<_> = caller.iter().copied().collect();
        post.visit_columns(false, |id, _| {
            fields.insert(id);
        });
        on.arena.visit_fields(on.root, &mut |id| {
            fields.insert(id);
        });
        (
            branch_fields(&fields, 0, left_width),
            Self::new(on, left_width, right_width, &fields, budget),
        )
    }

    // The branch reports windows across its whole semi-join chain. Decide
    // here before forwarding a probe through any of those joins.
    fn probe_keys(&self, windowed: bool) -> Option<&[(FieldId, FieldId)]> {
        match &self.test {
            JoinTest::Keys(pairs) if !windowed => Some(pairs),
            _ => None,
        }
    }

    // A probe belongs to one chunk. A windowed branch or general predicate
    // reads the same right rows for the whole cursor.
    fn right_slot<'a>(
        &self,
        windowed: bool,
        fixed: &'a mut Option<Vec<Vec<Scalar>>>,
        batch: &'a mut Option<Vec<Vec<Scalar>>>,
    ) -> &'a mut Option<Vec<Vec<Scalar>>> {
        if self.probe_keys(windowed).is_some() {
            batch
        } else {
            fixed
        }
    }

    fn fetch(
        &self,
        right: &SeamSyncBackend<'_>,
        left: &[Vec<Scalar>],
    ) -> Result<Vec<Vec<Scalar>>, SeamError> {
        let batches = self
            .probe_keys(right.has_skip_or_take)
            .map(|pairs| build_pushdown_batches(left, pairs));
        let rows = (right.fetch)(&self.fields, batches, self.budget.clone())?;
        Ok(expand_rows(rows, &self.fields, self.width))
    }

    async fn fetch_async(
        &self,
        right: &SeamAsyncBackend<'_>,
        left: &[Vec<Scalar>],
    ) -> Result<Vec<Vec<Scalar>>, SeamError> {
        let batches = self
            .probe_keys(right.has_skip_or_take)
            .map(|pairs| build_pushdown_batches(left, pairs));
        let rows = (right.fetch)(self.fields.clone(), batches, self.budget.clone()).await?;
        Ok(expand_rows(rows, &self.fields, self.width))
    }

    fn join(
        &self,
        left: Vec<Vec<Scalar>>,
        right: &[Vec<Scalar>],
        outer: bool,
    ) -> Result<Vec<Vec<Scalar>>, EvalError> {
        let mut out = Vec::new();
        let mut index = HashMap::<_, Vec<_>>::new();
        if let JoinTest::Keys(pairs) = &self.test {
            index.reserve(right.len());
            for row in right {
                if let Some(key) = join_key(row, pairs.iter().map(|p| p.1))? {
                    index.entry(key).or_default().push(row.as_slice());
                }
            }
        }
        for mut row in left {
            // The last match owns the left row. Only an additional match
            // needs another copy, including for a general predicate.
            let mut last = None;
            let mut matched = |other| {
                if let Some(previous) = last.replace(other) {
                    out.push([row.as_slice(), previous].concat());
                }
            };
            match &self.test {
                JoinTest::Keys(pairs) => {
                    let key = join_key(&row, pairs.iter().map(|p| p.0))?;
                    if let Some(matches) = key.and_then(|k| index.get(&k)) {
                        matches.iter().copied().for_each(matched);
                    }
                }
                JoinTest::Predicate(on) => {
                    for other in right {
                        if matches_pair(on, &row, other)? {
                            matched(other.as_slice());
                        }
                    }
                }
            }
            match last {
                Some(other) => row.extend_from_slice(other),
                None if outer => row.resize(row.len() + self.width, Scalar::Null),
                None => continue,
            }
            out.push(row);
        }
        Ok(out)
    }

    fn retain(
        &self,
        mut left: Vec<Vec<Scalar>>,
        right: &[Vec<Scalar>],
        presence: bool,
    ) -> Result<Vec<Vec<Scalar>>, EvalError> {
        match &self.test {
            JoinTest::Keys(pairs) => {
                let mut keys = HashSet::with_capacity(right.len());
                for row in right {
                    if let Some(key) = join_key(row, pairs.iter().map(|p| p.1))? {
                        keys.insert(key);
                    }
                }
                try_retain(&mut left, |row| {
                    let key = join_key(row, pairs.iter().map(|p| p.0))?;
                    Ok::<_, EvalError>(key.is_some_and(|k| keys.contains(&k)) == presence)
                })?;
            }
            JoinTest::Predicate(on) => try_retain(&mut left, |row| {
                for other in right {
                    if matches_pair(on, row, other)? {
                        return Ok::<_, EvalError>(presence);
                    }
                }
                Ok(!presence)
            })?,
        }
        Ok(left)
    }
}

fn join_key(
    row: &[Scalar],
    fields: impl ExactSizeIterator<Item = FieldId>,
) -> Result<Option<Vec<&Scalar>>, EvalError> {
    let mut key = Vec::with_capacity(fields.len());
    for field in fields {
        let value = &row[usize::from(field.0)];
        value.validate()?;
        if *value == Scalar::Null {
            return Ok(None);
        }
        key.push(value);
    }
    Ok(Some(key))
}

fn matches_pair(on: &JoinExpression, left: &[Scalar], right: &[Scalar]) -> Result<bool, EvalError> {
    on.matches(&|field| {
        let i = usize::from(field.0);
        crate::ir::FieldValue::borrowed(if i < left.len() {
            &left[i]
        } else {
            &right[i - left.len()]
        })
    })
}

impl<'a, S> RelationshipBackend<S> for SeamSyncBackend<'a>
where
    S: JoinSource<Backend = Self>,
{
    type Filtered = Seam<'a, S::Entity>;

    fn related(
        left: S,
        plan: LogicalPlan<S::Entity>,
        right: Self,
        on: Result<JoinExpression, EvalError>,
        presence: bool,
    ) -> Self::Filtered {
        let left_leaf = left.join_leaf(plan);
        Seam {
            build: Arc::new(move |post_plan: LogicalPlan<S::Entity>| {
                let left_leaf = left_leaf.clone();
                let right_leaf = right.clone();
                let on_res = on.clone();
                let limit = left_leaf.limit.min(right_leaf.limit);
                let has_skip_or_take = left_leaf.has_skip_or_take || post_plan.has_window();

                let fetch_left = left_leaf.clone();
                let fetch_right = right_leaf.clone();
                let fetch_on = on_res.clone();
                let fetch_post = post_plan.clone();
                let fetch: SyncLeafFn<'a> = Arc::new(move |caller_needed, caller_pushdown, budget| {
                    let on_expr = match &fetch_on {
                        Ok(expr) => expr,
                        Err(err) => return Err(SeamError::Eval(err.clone())),
                    };
                    fetch_post.validate()?;
                    let (left_needed, step) = JoinStep::semi(
                        on_expr,
                        fetch_left.width,
                        fetch_right.width,
                        caller_needed,
                        &fetch_post,
                        budget.clone(),
                    );
                    let left_pruned = (fetch_left.fetch)(&left_needed, caller_pushdown, budget)?;
                    if left_pruned.is_empty() {
                        return Ok(Vec::new());
                    }
                    let left_rows = expand_rows(left_pruned, &left_needed, fetch_left.width);
                    let right_rows = step.fetch(&fetch_right, &left_rows)?;
                    let filtered_left = step.retain(left_rows, &right_rows, presence)?;
                    let (_, post_rows) =
                        eval_scalar_stages(&fetch_post, filtered_left, Fetch::All)?;
                    Ok(post_rows
                        .into_iter()
                        .map(|r| shrink_expanded_row(r, caller_needed))
                        .collect())
                });

                let stream_left = left_leaf;
                let stream_right = right_leaf;
                let stream_on = on_res;
                let stream_post = post_plan;
                let fallback_fetch = Arc::clone(&fetch);
                let stream: SyncStreamFn<'a> = Arc::new(move |caller_needed, budget| {
                    let needed_vec = caller_needed.to_vec();
                    if stream_post.stages().iter().any(LogicalStage::is_barrier) {
                        let mut rows: VecDeque<ScalarRow> =
                            (fallback_fetch)(&needed_vec, None, budget)?.into();
                        return Ok(Box::new(move || {
                            if rows.is_empty() {
                                return Ok(None);
                            }
                            let n = rows.len().min(SEAM_IN_BATCH);
                            Ok(Some(rows.drain(..n).collect()))
                        }));
                    }
                    let on_expr = match &stream_on {
                        Ok(expr) => expr,
                        Err(err) => return Err(SeamError::Eval(err.clone())),
                    };
                    stream_post.validate()?;
                    let (left_needed, step) = JoinStep::semi(
                        on_expr,
                        stream_left.width,
                        stream_right.width,
                        &needed_vec,
                        &stream_post,
                        budget.clone(),
                    );
                    let mut left_pull = (stream_left.stream)(&left_needed, budget)?;
                    let right_leaf = stream_right.clone();
                    let left_width = stream_left.width;
                    let mut selection = RowSelection::for_stages(stream_post.stages());
                    let post_for_chunk = stream_post.clone();

                    Ok(Box::new(move || {
                        if selection.exhausted() {
                            return Ok(None);
                        }
                        loop {
                            let Some(left_chunk) = left_pull()? else {
                                return Ok(None);
                            };
                            let left_rows = expand_rows(left_chunk, &left_needed, left_width);
                            let right_rows = step.fetch(&right_leaf, &left_rows)?;
                            let kept = step.retain(left_rows, &right_rows, presence)?;
                            let selected = selection.apply_joined(&post_for_chunk, kept)?;
                            if !selected.is_empty() {
                                return Ok(Some(
                                    selected
                                        .into_iter()
                                        .map(|r| shrink_expanded_row(r, &needed_vec))
                                        .collect(),
                                ));
                            }
                            if selection.exhausted() {
                                return Ok(None);
                            }
                        }
                    }))
                });

                SeamSyncBackend {
                    width: S::Entity::LEAVES,
                    limit,
                    has_skip_or_take,
                    fetch,
                    stream,
                }
            }),
            _entity: PhantomData,
        }
    }
}

struct SemiAsyncChunkStream<'a, T: Queryable> {
    left_stream: Box<dyn AsyncChunkStream + 'a>,
    right_leaf: SeamAsyncBackend<'a>,
    left_width: usize,
    left_needed: Vec<FieldId>,
    caller_needed: Vec<FieldId>,
    step: JoinStep,
    presence: bool,
    post_plan: LogicalPlan<T>,
    selection: RowSelection<ExprId>,
}

impl<'a, T: Queryable + 'a> AsyncChunkStream for SemiAsyncChunkStream<'a, T> {
    fn next_chunk<'c>(
        &'c mut self,
    ) -> BoxFuture<'c, Result<Option<Vec<ScalarRow>>, SeamError>> {
        if self.selection.exhausted() {
            return Box::pin(ready(Ok(None)));
        }
        Box::pin(async move {
            loop {
                let Some(left_chunk) = self.left_stream.next_chunk().await? else {
                    return Ok(None);
                };
                let left_rows = expand_rows(left_chunk, &self.left_needed, self.left_width);
                let right_rows = self.step.fetch_async(&self.right_leaf, &left_rows).await?;
                let kept = self.step.retain(left_rows, &right_rows, self.presence)?;
                let selected = self.selection.apply_joined(&self.post_plan, kept)?;
                if !selected.is_empty() {
                    return Ok(Some(
                        selected
                            .into_iter()
                            .map(|r| shrink_expanded_row(r, &self.caller_needed))
                            .collect(),
                    ));
                }
                if self.selection.exhausted() {
                    return Ok(None);
                }
            }
        })
    }
}

impl<'a, S> RelationshipBackend<S> for SeamAsyncBackend<'a>
where
    S: JoinSource<Backend = Self>,
    S::Entity: 'a,
{
    type Filtered = AsyncSeam<'a, S::Entity>;

    fn related(
        left: S,
        plan: LogicalPlan<S::Entity>,
        right: Self,
        on: Result<JoinExpression, EvalError>,
        presence: bool,
    ) -> Self::Filtered {
        let left_leaf = left.join_leaf(plan);
        AsyncSeam {
            build: Arc::new(move |post_plan: LogicalPlan<S::Entity>| {
                let left_leaf = left_leaf.clone();
                let right_leaf = right.clone();
                let on_res = on.clone();
                let limit = left_leaf.limit.min(right_leaf.limit);
                let has_skip_or_take = left_leaf.has_skip_or_take || post_plan.has_window();

                let fetch_left = left_leaf.clone();
                let fetch_right = right_leaf.clone();
                let fetch_on = on_res.clone();
                let fetch_post = post_plan.clone();
                let fetch: AsyncLeafFn<'a> = Arc::new(move |caller_needed, caller_pushdown, budget| {
                    let left_leaf = fetch_left.clone();
                    let right_leaf = fetch_right.clone();
                    let on_res = fetch_on.clone();
                    let post_plan = fetch_post.clone();
                    Box::pin(async move {
                        let on_expr = match &on_res {
                            Ok(expr) => expr,
                            Err(err) => return Err(SeamError::Eval(err.clone())),
                        };
                        post_plan.validate()?;
                        let (left_needed, step) = JoinStep::semi(
                            on_expr,
                            left_leaf.width,
                            right_leaf.width,
                            &caller_needed,
                            &post_plan,
                            budget.clone(),
                        );
                        let left_pruned =
                            (left_leaf.fetch)(left_needed.clone(), caller_pushdown, budget).await?;
                        if left_pruned.is_empty() {
                            return Ok(Vec::new());
                        }
                        let left_rows = expand_rows(left_pruned, &left_needed, left_leaf.width);
                        let right_rows = step.fetch_async(&right_leaf, &left_rows).await?;
                        let filtered_left = step.retain(left_rows, &right_rows, presence)?;
                        let (_, post_rows) =
                            eval_scalar_stages(&post_plan, filtered_left, Fetch::All)?;
                        Ok(post_rows
                            .into_iter()
                            .map(|r| shrink_expanded_row(r, &caller_needed))
                            .collect())
                    })
                });

                let stream_left = left_leaf;
                let stream_right = right_leaf;
                let stream_on = on_res;
                let stream_post = post_plan;
                let fallback_fetch = Arc::clone(&fetch);
                let stream: AsyncStreamFn<'a> = Arc::new(move |caller_needed, budget| {
                    let left_leaf = stream_left.clone();
                    let right_leaf = stream_right.clone();
                    let on_res = stream_on.clone();
                    let post_plan = stream_post.clone();
                    let fallback = Arc::clone(&fallback_fetch);
                    Box::pin(async move {
                        if post_plan.stages().iter().any(LogicalStage::is_barrier) {
                            let rows = (fallback)(caller_needed, None, budget).await?;
                            let out: Box<dyn AsyncChunkStream + 'a> =
                                Box::new(VecChunkStream { rows: rows.into() });
                            return Ok(out);
                        }
                        let on_expr = match on_res {
                            Ok(expr) => expr,
                            Err(err) => return Err(SeamError::Eval(err)),
                        };
                        post_plan.validate()?;
                        let (left_needed, step) = JoinStep::semi(
                            &on_expr,
                            left_leaf.width,
                            right_leaf.width,
                            &caller_needed,
                            &post_plan,
                            budget.clone(),
                        );
                        let left_stream = (left_leaf.stream)(left_needed.clone(), budget).await?;
                        let selection = RowSelection::for_stages(post_plan.stages());
                        let out: Box<dyn AsyncChunkStream + 'a> = Box::new(SemiAsyncChunkStream {
                            left_stream,
                            left_width: left_leaf.width,
                            right_leaf,
                            left_needed,
                            caller_needed,
                            step,
                            presence,
                            post_plan,
                            selection,
                        });
                        Ok(out)
                    })
                });

                SeamAsyncBackend {
                    width: S::Entity::LEAVES,
                    limit,
                    has_skip_or_take,
                    fetch,
                    stream,
                }
            }),
            _entity: PhantomData,
        }
    }
}

// ============================================================================
// JoinTree evaluation (eager & chunk-streamed)
// ============================================================================

fn eval_tree_sync(
    tree: &JoinTree<SeamSyncBackend<'_>>,
    root_needed: &Demand,
) -> Result<Vec<Vec<Scalar>>, SeamError> {
    match tree {
        JoinTree::Invalid(err) => Err(SeamError::Eval(err.clone())),
        JoinTree::Source(leaf) => {
            let needed = branch_fields(&root_needed.fields, 0, leaf.width);
            let pruned = (leaf.fetch)(&needed, None, root_needed.budget.clone())?;
            Ok(expand_rows(pruned, &needed, leaf.width))
        }
        JoinTree::Filter(inner, expr) => {
            Ok(filter_rows(eval_tree_sync(inner, root_needed)?, expr)?)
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
            let is_left_join = matches!(tree, JoinTree::Left { .. });
            let rows = eval_tree_sync(left, root_needed)?;
            if rows.is_empty() && !is_left_join {
                return Ok(rows);
            }
            let step = JoinStep::new(on, *left_width, right.width, &root_needed.fields, root_needed.budget.clone());
            let other = step.fetch(right, &rows)?;
            Ok(step.join(rows, &other, is_left_join)?)
        }
    }
}

fn eval_tree_async_checked<'a, 'b: 'a>(
    tree: JoinTree<SeamAsyncBackend<'b>>,
    root_needed: &'a Demand,
) -> BoxFuture<'a, Result<Vec<Vec<Scalar>>, SeamError>> {
    Box::pin(async move {
        let is_left_join = matches!(tree, JoinTree::Left { .. });
        match tree {
            JoinTree::Invalid(err) => Err(SeamError::Eval(err)),
            JoinTree::Source(leaf) => {
                let needed = branch_fields(&root_needed.fields, 0, leaf.width);
                let pruned = (leaf.fetch)(needed.clone(), None, root_needed.budget.clone()).await?;
                Ok(expand_rows(pruned, &needed, leaf.width))
            }
            JoinTree::Filter(inner, expr) => {
                let rows = eval_tree_async_checked(*inner, root_needed).await?;
                Ok(filter_rows(rows, &expr)?)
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
                let rows = eval_tree_async_checked(*left, root_needed).await?;
                if rows.is_empty() && !is_left_join {
                    return Ok(rows);
                }
                let step = JoinStep::new(&on, left_width, right.width, &root_needed.fields, root_needed.budget.clone());
                let other = step.fetch_async(&right, &rows).await?;
                Ok(step.join(rows, &other, is_left_join)?)
            }
        }
    })
}

// ============================================================================
// Chunk-streamed JoinTree execution (`Rows` / `Pages` bounded-memory cursors)
// ============================================================================

type SyncExpandedChunkPull<'a> =
    Box<dyn FnMut() -> Result<Option<Vec<Vec<Scalar>>>, SeamError> + 'a>;

fn open_tree_stream_sync<'a>(
    tree: &JoinTree<SeamSyncBackend<'a>>,
    root_needed: &Demand,
) -> Result<SyncExpandedChunkPull<'a>, SeamError> {
    match tree {
        JoinTree::Invalid(err) => Err(SeamError::Eval(err.clone())),
        JoinTree::Source(leaf) => {
            let needed = branch_fields(&root_needed.fields, 0, leaf.width);
            let width = leaf.width;
            let mut pull = (leaf.stream)(&needed, root_needed.budget.clone())?;
            Ok(Box::new(move || {
                let Some(chunk) = pull()? else {
                    return Ok(None);
                };
                Ok(Some(expand_rows(chunk, &needed, width)))
            }))
        }
        JoinTree::Filter(inner, expr) => {
            let mut inner_pull = open_tree_stream_sync(inner, root_needed)?;
            let expr = expr.clone();
            Ok(Box::new(move || {
                loop {
                    let Some(chunk) = inner_pull()? else {
                        return Ok(None);
                    };
                    let kept = filter_rows(chunk, &expr)?;
                    if !kept.is_empty() {
                        return Ok(Some(kept));
                    }
                }
            }))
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
            let is_left_join = matches!(tree, JoinTree::Left { .. });
            let mut left_pull = open_tree_stream_sync(left, root_needed)?;
            let right = right.clone();
            let step = JoinStep::new(on, *left_width, right.width, &root_needed.fields, root_needed.budget.clone());
            let mut fixed = None;
            Ok(Box::new(move || {
                loop {
                    let Some(left_chunk) = left_pull()? else {
                        return Ok(None);
                    };
                    if left_chunk.is_empty() {
                        continue;
                    }
                    let mut batch = None;
                    let slot = step.right_slot(right.has_skip_or_take, &mut fixed, &mut batch);
                    let rows = match slot {
                        Some(rows) => rows,
                        None => slot.insert(step.fetch(&right, &left_chunk)?),
                    };
                    let joined = step.join(left_chunk, rows, is_left_join)?;
                    if !joined.is_empty() {
                        return Ok(Some(joined));
                    }
                }
            }))
        }
    }
}

trait AsyncExpandedChunkStream: Send {
    fn next_expanded<'c>(
        &'c mut self,
    ) -> BoxFuture<'c, Result<Option<Vec<Vec<Scalar>>>, SeamError>>;
}

struct LeafExpandedAsyncStream<'a> {
    inner: Box<dyn AsyncChunkStream + 'a>,
    needed: Vec<FieldId>,
    width: usize,
}

impl<'a> AsyncExpandedChunkStream for LeafExpandedAsyncStream<'a> {
    fn next_expanded<'c>(
        &'c mut self,
    ) -> BoxFuture<'c, Result<Option<Vec<Vec<Scalar>>>, SeamError>> {
        Box::pin(async move {
            let Some(chunk) = self.inner.next_chunk().await? else {
                return Ok(None);
            };
            Ok(Some(expand_rows(chunk, &self.needed, self.width)))
        })
    }
}

struct FilterExpandedAsyncStream<'a> {
    inner: Box<dyn AsyncExpandedChunkStream + 'a>,
    expr: JoinExpression,
}

impl<'a> AsyncExpandedChunkStream for FilterExpandedAsyncStream<'a> {
    fn next_expanded<'c>(
        &'c mut self,
    ) -> BoxFuture<'c, Result<Option<Vec<Vec<Scalar>>>, SeamError>> {
        Box::pin(async move {
            loop {
                let Some(chunk) = self.inner.next_expanded().await? else {
                    return Ok(None);
                };
                let kept = filter_rows(chunk, &self.expr)?;
                if !kept.is_empty() {
                    return Ok(Some(kept));
                }
            }
        })
    }
}

struct JoinExpandedAsyncStream<'a> {
    left: Box<dyn AsyncExpandedChunkStream + 'a>,
    right: SeamAsyncBackend<'a>,
    step: JoinStep,
    is_left_join: bool,
    fixed: Option<Vec<Vec<Scalar>>>,
}

impl<'a> AsyncExpandedChunkStream for JoinExpandedAsyncStream<'a> {
    fn next_expanded<'c>(
        &'c mut self,
    ) -> BoxFuture<'c, Result<Option<Vec<Vec<Scalar>>>, SeamError>> {
        Box::pin(async move {
            loop {
                let Some(left_chunk) = self.left.next_expanded().await? else {
                    return Ok(None);
                };
                if left_chunk.is_empty() {
                    continue;
                }
                let mut batch = None;
                let slot =
                    self.step
                        .right_slot(self.right.has_skip_or_take, &mut self.fixed, &mut batch);
                let rows = match slot {
                    Some(rows) => rows,
                    None => slot.insert(self.step.fetch_async(&self.right, &left_chunk).await?),
                };
                let joined = self.step.join(left_chunk, rows, self.is_left_join)?;
                if !joined.is_empty() {
                    return Ok(Some(joined));
                }
            }
        })
    }
}

fn open_tree_stream_async<'a, 'b: 'a>(
    tree: JoinTree<SeamAsyncBackend<'b>>,
    root_needed: &'a Demand,
) -> BoxFuture<'a, Result<Box<dyn AsyncExpandedChunkStream + 'b>, SeamError>> {
    Box::pin(async move {
        let is_left_join = matches!(tree, JoinTree::Left { .. });
        match tree {
            JoinTree::Invalid(err) => Err(SeamError::Eval(err)),
            JoinTree::Source(leaf) => {
                let needed = branch_fields(&root_needed.fields, 0, leaf.width);
                let inner = (leaf.stream)(needed.clone(), root_needed.budget.clone()).await?;
                let out: Box<dyn AsyncExpandedChunkStream + 'b> =
                    Box::new(LeafExpandedAsyncStream {
                        inner,
                        needed,
                        width: leaf.width,
                    });
                Ok(out)
            }
            JoinTree::Filter(inner, expr) => {
                let inner_stream = open_tree_stream_async(*inner, root_needed).await?;
                let out: Box<dyn AsyncExpandedChunkStream + 'b> =
                    Box::new(FilterExpandedAsyncStream {
                        inner: inner_stream,
                        expr,
                    });
                Ok(out)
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
                let left_stream = open_tree_stream_async(*left, root_needed).await?;
                let step = JoinStep::new(&on, left_width, right.width, &root_needed.fields, root_needed.budget.clone());
                let out: Box<dyn AsyncExpandedChunkStream + 'b> =
                    Box::new(JoinExpandedAsyncStream {
                        left: left_stream,
                        right,
                        step,
                        is_left_join,
                        fixed: None,
                    });
                Ok(out)
            }
        }
    })
}

// A cursor keeps one selection across chunks. A materialized join starts a new
// selection after each sort. Both use the same field expressions and windows.
impl RowSelection<ExprId> {
    fn apply_joined<T: Queryable>(
        &mut self,
        plan: &LogicalPlan<T>,
        mut rows: Vec<Vec<Scalar>>,
    ) -> Result<Vec<Vec<Scalar>>, EvalError> {
        self.retain(&mut rows, |id, row| {
            scalar_value(plan.arena(), None, row, *id).map(|v| v == Scalar::Bool(true))
        })?;
        Ok(rows)
    }

    fn decode_chunk<T: Queryable, Out: FromRow>(
        &mut self,
        plan: &LogicalPlan<T>,
        rows: Vec<Vec<Scalar>>,
        buffer: &mut VecDeque<Out>,
    ) -> Result<(), SeamError> {
        let kept = self.apply_joined(plan, rows)?;
        project_and_decode(plan, None, kept, |v| buffer.push_back(v))
    }
}

fn eval_scalar_stages<T: Queryable>(
    plan: &LogicalPlan<T>,
    rows: Vec<Vec<Scalar>>,
    fetch: Fetch,
) -> Result<(Option<u16>, Vec<Vec<Scalar>>), EvalError> {
    plan.validate()?;
    let limit = match fetch {
        Fetch::First => 1,
        Fetch::All => plan.count_limit().unwrap_or(usize::MAX),
    };
    select_scalar_rows(plan.arena(), plan.stages(), None, rows, limit)
}

fn project_and_decode<T: Queryable, Out: FromRow>(
    plan: &LogicalPlan<T>,
    active_gen: Option<u16>,
    rows: Vec<Vec<Scalar>>,
    mut deliver: impl FnMut(Out),
) -> Result<(), SeamError> {
    let arena = plan.arena();
    let mut project =
        crate::ir::projector(&arena.nodes, &arena.params, active_gen, plan.projections());
    for mut row in rows {
        if !plan.projections().is_empty() {
            project(&mut row)?;
        }
        deliver(Out::take_row(&mut row)?);
    }
    Ok(())
}

fn decode_rows<T: Queryable, Out: FromRow>(
    plan: &LogicalPlan<T>,
    active_gen: Option<u16>,
    rows: Vec<Vec<Scalar>>,
) -> Result<Vec<Out>, SeamError> {
    let mut out = Vec::with_capacity(rows.len());
    project_and_decode(plan, active_gen, rows, |v| out.push(v))?;
    Ok(out)
}

fn count_joined<T: Queryable>(
    plan: &LogicalPlan<T>,
    rows: Vec<Vec<Scalar>>,
) -> Result<usize, SeamError> {
    let (generation, selected) = eval_scalar_stages(plan, rows, Fetch::All)?;
    checked_count(plan, generation, &selected)
}

fn checked_count<T: Queryable>(
    plan: &LogicalPlan<T>, generation: Option<u16>, selected: &[Vec<Scalar>],
) -> Result<usize, SeamError> {
    let checks: Vec<_> = plan.projection_checks().collect();
    if !checks.is_empty() {
        for row in selected {
            for &id in &checks {
                scalar_value(plan.arena(), generation, row, id)?;
            }
        }
    }
    Ok(selected.len())
}

fn eval_aggregates_and_decode<T: Queryable, Out: FromRow>(
    plan: &LogicalPlan<T>,
    active_gen: Option<u16>,
    rows: Vec<Vec<Scalar>>,
) -> Result<Out, SeamError> {
    let ops = plan.measures();
    let mut accs: Vec<_> = ops.iter().copied().map(AggregateAcc::from_op).collect();
    for row in &rows {
        AggregateAcc::step_row(&mut accs, ops, plan.projection_checks(), |id| {
            scalar_value(plan.arena(), active_gen, row, id)
        })?;
    }
    let mut vals = accs
        .into_iter()
        .map(AggregateAcc::finish)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Out::take_row(&mut vals)?)
}

// ============================================================================
// Sync & Async Cursors (`RowSource` / `SyncRowSource`)
// ============================================================================

enum SyncSeamMode<'a, Shape: Queryable, Out> {
    Materialized {
        output_total: u64,
        items: VecDeque<Out>,
    },
    Stream {
        pull: SyncExpandedChunkPull<'a>,
        plan: LogicalPlan<Shape>,
        selection: RowSelection<ExprId>,
        buffer: VecDeque<Out>,
        seen_delta: u64,
    },
    Closed,
}

#[doc(hidden)]
pub struct SyncSeamCursor<'a, Shape: Queryable, Out> {
    mode: SyncSeamMode<'a, Shape, Out>,
}

impl<'a, Shape: Queryable, Out: FromRow> SyncCursor for SyncSeamCursor<'a, Shape, Out> {
    type Item = Out;
    type Error = SeamError;

    fn output_total(&self) -> Option<u64> {
        match &self.mode {
            SyncSeamMode::Materialized { output_total, .. } => Some(*output_total),
            SyncSeamMode::Stream { .. } | SyncSeamMode::Closed => None,
        }
    }

    fn take_seen_input(&mut self) -> u64 {
        match &mut self.mode {
            SyncSeamMode::Stream { seen_delta, .. } => std::mem::take(seen_delta),
            SyncSeamMode::Materialized { .. } | SyncSeamMode::Closed => 0,
        }
    }

    fn next_item(&mut self) -> Result<Option<Out>, SeamError> {
        loop {
            match &mut self.mode {
                SyncSeamMode::Closed => return Ok(None),
                SyncSeamMode::Materialized { items, .. } => {
                    let next = items.pop_front();
                    if next.is_none() {
                        self.mode = SyncSeamMode::Closed;
                    }
                    return Ok(next);
                }
                SyncSeamMode::Stream {
                    pull,
                    plan,
                    selection,
                    buffer,
                    seen_delta,
                } => {
                    if let Some(item) = buffer.pop_front() {
                        return Ok(Some(item));
                    }
                    if selection.exhausted() {
                        self.mode = SyncSeamMode::Closed;
                        return Ok(None);
                    }
                    match pull() {
                        Ok(Some(chunk)) => {
                            *seen_delta += chunk.len() as u64;
                            if let Err(err) = selection.decode_chunk(plan, chunk, buffer) {
                                self.mode = SyncSeamMode::Closed;
                                return Err(err);
                            }
                        }
                        Ok(None) => {
                            self.mode = SyncSeamMode::Closed;
                            return Ok(None);
                        }
                        Err(err) => {
                            self.mode = SyncSeamMode::Closed;
                            return Err(err);
                        }
                    }
                }
            }
        }
    }
}

fn open_sync_seam_cursor<'a, Shape: Queryable, Out: FromRow>(
    tree: &JoinTree<SeamSyncBackend<'a>>,
    plan: LogicalPlan<Shape>,
) -> Result<(RunFacts, ReadyCursor<SyncSeamCursor<'a, Shape, Out>>), SeamError> {
    plan.validate()?;
    let needed = join_fields(tree, &plan, true);

    // A streaming join has no exact total until the input is drained.
    if !plan.stages().iter().any(LogicalStage::is_barrier) {
        let selection = RowSelection::for_stages(plan.stages());
        if selection.exhausted() {
            return Ok((
                RunFacts::output(0),
                ReadyCursor(SyncSeamCursor {
                    mode: SyncSeamMode::Materialized {
                        output_total: 0,
                        items: VecDeque::new(),
                    },
                }),
            ));
        }
        let pull = open_tree_stream_sync(tree, &needed)?;
        return Ok((
            RunFacts::unknown(),
            ReadyCursor(SyncSeamCursor {
                mode: SyncSeamMode::Stream {
                    pull,
                    plan,
                    selection,
                    buffer: VecDeque::new(),
                    seen_delta: 0,
                },
            }),
        ));
    }

    let rows = eval_tree_sync(tree, &needed)?;
    let (active_gen, final_rows) = eval_scalar_stages(&plan, rows, Fetch::All)?;
    let decoded: Vec<Out> = decode_rows(&plan, active_gen, final_rows)?;
    let total = decoded.len() as u64;
    Ok((
        RunFacts::output(total),
        ReadyCursor(SyncSeamCursor {
            mode: SyncSeamMode::Materialized {
                output_total: total,
                items: decoded.into(),
            },
        }),
    ))
}

struct AsyncSeamStreamDriver<'a, Shape: Queryable, Out> {
    stream: Box<dyn AsyncExpandedChunkStream + 'a>,
    plan: LogicalPlan<Shape>,
    selection: RowSelection<ExprId>,
    buffer: VecDeque<Out>,
}

enum AsyncSeamInner<'a, Shape: Queryable, Out> {
    Materialized {
        output_total: u64,
        items: VecDeque<Out>,
    },
    Idle(Box<AsyncSeamStreamDriver<'a, Shape, Out>>),
    Refilling(
        BoxFuture<
            'a,
            (
                Box<AsyncSeamStreamDriver<'a, Shape, Out>>,
                u64,
                Result<Option<Out>, SeamError>,
            ),
        >,
    ),
    Closed,
}

#[doc(hidden)]
pub struct AsyncSeamCursor<'a, Shape: Queryable, Out> {
    inner: AsyncSeamInner<'a, Shape, Out>,
    seen_delta: u64,
}

impl<'a, Shape: Queryable + 'a, Out: FromRow + Send + 'a> AsyncCursor for AsyncSeamCursor<'a, Shape, Out> {
    type Item = Out;
    type Error = SeamError;

    fn output_total(&self) -> Option<u64> {
        match &self.inner {
            AsyncSeamInner::Materialized { output_total, .. } => Some(*output_total),
            _ => None,
        }
    }

    fn take_seen_input(&mut self) -> u64 {
        std::mem::take(&mut self.seen_delta)
    }

    fn poll_next_item(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Self::Item>, Self::Error>> {
        let cursor = self;
        loop {
            match std::mem::replace(&mut cursor.inner, AsyncSeamInner::Closed) {
                AsyncSeamInner::Closed => return Poll::Ready(Ok(None)),
                AsyncSeamInner::Materialized {
                    output_total,
                    mut items,
                } => {
                    let next = items.pop_front();
                    if next.is_some() {
                        cursor.inner = AsyncSeamInner::Materialized {
                            output_total,
                            items,
                        };
                    }
                    return Poll::Ready(Ok(next));
                }
                AsyncSeamInner::Idle(mut driver) => {
                    if let Some(item) = driver.buffer.pop_front() {
                        cursor.inner = AsyncSeamInner::Idle(driver);
                        return Poll::Ready(Ok(Some(item)));
                    }
                    if driver.selection.exhausted() {
                        return Poll::Ready(Ok(None));
                    }
                    let fut: BoxFuture<'a, _> = Box::pin(async move {
                        let mut seen = 0u64;
                        loop {
                            if driver.selection.exhausted() {
                                return (driver, seen, Ok(None));
                            }
                            match driver.stream.next_expanded().await {
                                Ok(Some(chunk)) => {
                                    seen += chunk.len() as u64;
                                    if let Err(err) = driver.selection.decode_chunk(
                                        &driver.plan, chunk, &mut driver.buffer,
                                    ) {
                                        return (driver, seen, Err(err));
                                    }
                                    if let Some(first) = driver.buffer.pop_front() {
                                        return (driver, seen, Ok(Some(first)));
                                    }
                                }
                                Ok(None) => return (driver, seen, Ok(None)),
                                Err(err) => return (driver, seen, Err(err)),
                            }
                        }
                    });
                    cursor.inner = AsyncSeamInner::Refilling(fut);
                }
                AsyncSeamInner::Refilling(mut fut) => match fut.as_mut().poll(cx) {
                    Poll::Pending => {
                        cursor.inner = AsyncSeamInner::Refilling(fut);
                        return Poll::Pending;
                    }
                    Poll::Ready((driver, seen, res)) => {
                        cursor.seen_delta += seen;
                        match res {
                            Ok(Some(item)) => {
                                cursor.inner = AsyncSeamInner::Idle(driver);
                                return Poll::Ready(Ok(Some(item)));
                            }
                            Ok(None) => return Poll::Ready(Ok(None)),
                            Err(err) => return Poll::Ready(Err(err)),
                        }
                    }
                },
            }
        }
    }
}

fn open_async_seam_cursor<'b, 'a, Shape: Queryable + 'a, Out: FromRow + Send + 'a>(
    tree: JoinTree<SeamAsyncBackend<'b>>,
    plan: LogicalPlan<Shape>,
) -> BoxFuture<'a, Result<(RunFacts, AsyncSeamCursor<'a, Shape, Out>), SeamError>>
where
    'b: 'a,
{
    Box::pin(async move {
        plan.validate()?;
        let needed = join_fields(&tree, &plan, true);

        if !plan.stages().iter().any(LogicalStage::is_barrier) {
            let selection = RowSelection::for_stages(plan.stages());
            if selection.exhausted() {
                return Ok((
                    RunFacts::output(0),
                    AsyncSeamCursor {
                        inner: AsyncSeamInner::Materialized {
                            output_total: 0,
                            items: VecDeque::new(),
                        },
                        seen_delta: 0,
                    },
                ));
            }
            let stream: Box<dyn AsyncExpandedChunkStream + 'b> =
                open_tree_stream_async(tree, &needed).await?;
            let stream: Box<dyn AsyncExpandedChunkStream + 'a> = stream;
            return Ok((
                RunFacts::unknown(),
                AsyncSeamCursor {
                    inner: AsyncSeamInner::Idle(Box::new(AsyncSeamStreamDriver {
                        stream,
                        plan,
                        selection,
                        buffer: VecDeque::new(),
                    })),
                    seen_delta: 0,
                },
            ));
        }

        let rows = eval_tree_async_checked(tree, &needed).await?;
        let (active_gen, final_rows) = eval_scalar_stages(&plan, rows, Fetch::All)?;
        let decoded: Vec<Out> = decode_rows(&plan, active_gen, final_rows)?;
        let total = decoded.len() as u64;
        Ok((
            RunFacts::output(total),
            AsyncSeamCursor {
                inner: AsyncSeamInner::Materialized {
                    output_total: total,
                    items: decoded.into(),
                },
                seen_delta: 0,
            },
        ))
    })
}

// ============================================================================
// Executor, AsyncExecutor, RowSource & SyncRowSource implementations
// ============================================================================

fn bounded_fetch<T: Queryable>(plan: &LogicalPlan<T>, fetch: Fetch) -> Option<LogicalPlan<T>> {
    if plan.stages().iter().any(LogicalStage::is_barrier) {
        return None;
    }
    match fetch {
        Fetch::First => {
            let mut effective = plan.clone();
            crate::collections::limit_to_first(&mut effective);
            Some(effective)
        }
        Fetch::All => plan.stages().iter().any(|s| matches!(s, LogicalStage::Take(_)))
            .then(|| plan.clone()),
    }
}

fn bounded_count<T: Queryable>(plan: &LogicalPlan<T>) -> Option<RowSelection<ExprId>> {
    let limit = plan.count_limit()?;
    if plan.stages().iter().any(LogicalStage::is_barrier) {
        return None;
    }
    let mut selection = RowSelection::for_stages(plan.stages());
    selection.take(limit);
    Some(selection)
}

impl<'a, Shape: Queryable> Executor for JoinedSource<SeamSyncBackend<'a>, Shape> {
    type Error = SeamError;

    fn exec_fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<Shape>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, Self::Error> {
        if let Some(effective) = bounded_fetch(plan, fetch) {
            let (_, mut cursor) = open_sync_seam_cursor::<Shape, Out>(self.tree(), effective)?;
            let mut out = Vec::new();
            while let Some(item) = SyncCursor::next_item(&mut cursor)? {
                out.push(item);
            }
            return Ok(out);
        }
        let needed = join_fields(self.tree(), plan, true);
        let rows = eval_tree_sync(self.tree(), &needed)?;
        let (active_gen, final_rows) = eval_scalar_stages(plan, rows, fetch)?;
        decode_rows(plan, active_gen, final_rows)
    }

    fn exec_count(&self, plan: &LogicalPlan<Shape>) -> Result<usize, Self::Error> {
        plan.validate()?;
        let needed = join_fields(self.tree(), plan, false);
        if let Some(mut selection) = bounded_count(plan) {
            if selection.exhausted() { return Ok(0); }
            let mut stream = open_tree_stream_sync(self.tree(), &needed)?;
            let mut count = 0;
            while !selection.exhausted() {
                let Some(chunk) = stream()? else { break };
                let rows = selection.apply_joined(plan, chunk)?;
                count += checked_count(plan, None, &rows)?;
            }
            return Ok(count);
        }
        let rows = eval_tree_sync(self.tree(), &needed)?;
        count_joined(plan, rows)
    }

    fn exec_aggregate<Out: FromRow>(
        &self,
        question: &Question<Shape, Measures<Out>>,
    ) -> Result<Out, Self::Error> {
        let plan = question.plan();
        let needed = join_fields(self.tree(), plan, false);
        let rows = eval_tree_sync(self.tree(), &needed)?;
        let (active_gen, final_rows) = eval_scalar_stages(plan, rows, Fetch::All)?;
        eval_aggregates_and_decode(plan, active_gen, final_rows)
    }
}

impl<'a, T: Queryable> Executor for Seam<'a, T> {
    type Error = SeamError;

    fn exec_fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<T>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, Self::Error> {
        JoinedSource::<SeamSyncBackend<'a>, T>::new(JoinTree::Source(
            self.clone().join_leaf(T::plan().into()),
        ))
        .exec_fetch(plan, fetch)
    }

    fn exec_count(&self, plan: &LogicalPlan<T>) -> Result<usize, Self::Error> {
        JoinedSource::<SeamSyncBackend<'a>, T>::new(JoinTree::Source(
            self.clone().join_leaf(T::plan().into()),
        ))
        .exec_count(plan)
    }

    fn exec_aggregate<Out: FromRow>(
        &self,
        question: &Question<T, Measures<Out>>,
    ) -> Result<Out, Self::Error> {
        JoinedSource::<SeamSyncBackend<'a>, T>::new(JoinTree::Source(
            self.clone().join_leaf(T::plan().into()),
        ))
        .exec_aggregate(question)
    }
}

impl<'a, T: Queryable> Executor for &Seam<'a, T> {
    type Error = SeamError;

    fn exec_fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<T>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, Self::Error> {
        (*self).exec_fetch(plan, fetch)
    }

    fn exec_count(&self, plan: &LogicalPlan<T>) -> Result<usize, Self::Error> {
        (*self).exec_count(plan)
    }

    fn exec_aggregate<Out: FromRow>(
        &self,
        question: &Question<T, Measures<Out>>,
    ) -> Result<Out, Self::Error> {
        (*self).exec_aggregate(question)
    }
}

impl<'a, Shape: Queryable> AsyncExecutor for JoinedSource<SeamAsyncBackend<'a>, Shape> {
    type Error = SeamError;
    type FetchFuture<Out: FromRow> = BoxFuture<'a, Result<Vec<Out>, SeamError>>;
    type CountFuture = BoxFuture<'a, Result<usize, SeamError>>;
    type AggregateFuture<Out: FromRow> = BoxFuture<'a, Result<Out, SeamError>>;

    fn fetch_async<Out: FromRow + Send>(
        self,
        plan: LogicalPlan<Shape>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        Box::pin(async move {
            if let Some(effective) = bounded_fetch(&plan, fetch) {
                let (_, mut cursor) = open_async_seam_cursor::<Shape, Out>(self.into_tree(), effective).await?;
                let mut out = Vec::new();
                while let Some(item) = cursor.next_item().await? {
                    out.push(item);
                }
                return Ok(out);
            }
            let needed = join_fields(self.tree(), &plan, true);
            let rows = eval_tree_async_checked(self.into_tree(), &needed).await?;
            let (active_gen, final_rows) = eval_scalar_stages(&plan, rows, fetch)?;
            decode_rows(&plan, active_gen, final_rows)
        })
    }

    fn count_async(self, plan: LogicalPlan<Shape>) -> Self::CountFuture {
        Box::pin(async move {
            plan.validate()?;
            let needed = join_fields(self.tree(), &plan, false);
            if let Some(mut selection) = bounded_count(&plan) {
                if selection.exhausted() { return Ok(0); }
                let mut stream = open_tree_stream_async(self.into_tree(), &needed).await?;
                let mut count = 0;
                while !selection.exhausted() {
                    let Some(chunk) = stream.next_expanded().await? else { break };
                    let rows = selection.apply_joined(&plan, chunk)?;
                    count += checked_count(&plan, None, &rows)?;
                }
                return Ok(count);
            }
            let rows = eval_tree_async_checked(self.into_tree(), &needed).await?;
            count_joined(&plan, rows)
        })
    }

    fn aggregate_async<Out: FromRow + Send>(
        self,
        question: Question<Shape, Measures<Out>>,
    ) -> Self::AggregateFuture<Out> {
        Box::pin(async move {
            let plan = question.plan();
            let needed = join_fields(self.tree(), plan, false);
            let rows = eval_tree_async_checked(self.into_tree(), &needed).await?;
            let (active_gen, final_rows) = eval_scalar_stages(plan, rows, Fetch::All)?;
            eval_aggregates_and_decode(plan, active_gen, final_rows)
        })
    }
}

impl<'a, T: Queryable + 'a> AsyncExecutor for AsyncSeam<'a, T> {
    type Error = SeamError;
    type FetchFuture<Out: FromRow> = BoxFuture<'a, Result<Vec<Out>, SeamError>>;
    type CountFuture = BoxFuture<'a, Result<usize, SeamError>>;
    type AggregateFuture<Out: FromRow> = BoxFuture<'a, Result<Out, SeamError>>;

    fn fetch_async<Out: FromRow + Send>(
        self,
        plan: LogicalPlan<T>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        JoinedSource::<SeamAsyncBackend<'a>, T>::new(JoinTree::Source(
            self.join_leaf(T::plan().into()),
        ))
        .fetch_async(plan, fetch)
    }

    fn count_async(self, plan: LogicalPlan<T>) -> Self::CountFuture {
        JoinedSource::<SeamAsyncBackend<'a>, T>::new(JoinTree::Source(
            self.join_leaf(T::plan().into()),
        ))
        .count_async(plan)
    }

    fn aggregate_async<Out: FromRow + Send>(
        self,
        question: Question<T, Measures<Out>>,
    ) -> Self::AggregateFuture<Out> {
        JoinedSource::<SeamAsyncBackend<'a>, T>::new(JoinTree::Source(
            self.join_leaf(T::plan().into()),
        ))
        .aggregate_async(question)
    }
}

impl<'a, T: Queryable + 'a> AsyncExecutor for &AsyncSeam<'a, T> {
    type Error = SeamError;
    type FetchFuture<Out: FromRow> = BoxFuture<'a, Result<Vec<Out>, SeamError>>;
    type CountFuture = BoxFuture<'a, Result<usize, SeamError>>;
    type AggregateFuture<Out: FromRow> = BoxFuture<'a, Result<Out, SeamError>>;

    fn fetch_async<Out: FromRow + Send>(
        self,
        plan: LogicalPlan<T>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        self.clone().fetch_async(plan, fetch)
    }

    fn count_async(self, plan: LogicalPlan<T>) -> Self::CountFuture {
        self.clone().count_async(plan)
    }

    fn aggregate_async<Out: FromRow + Send>(
        self,
        question: Question<T, Measures<Out>>,
    ) -> Self::AggregateFuture<Out> {
        self.clone().aggregate_async(question)
    }
}

// Once a relationship is bound, a single branch and a multi-way join
// have the same tree cursor. Borrowed inputs keep their own handle.
macro_rules! local_rows {
    ($source:ty, [$($bound:tt)*], $cursor:ty, $future:ty, |$this:ident, $plan:ident| $open:expr) => {
        impl<'b, T: Queryable, Out: FromRow $($bound)*, Mode> RowSource<Out, Mode> for $source {
            type Item = Out;
            type Error = SeamError;
            type Cursor<'a> = $cursor where Self: 'a, Out: 'a, Mode: 'a;
            type OpenFuture<'a> = $future where Self: 'a, Out: 'a, Mode: 'a;

            fn open_rows<'a>(self, $plan: Plan<T, Out, Mode>, _: bool) -> Self::OpenFuture<'a>
            where Self: 'a, Out: 'a, Mode: 'a {
                let $this = self;
                $open
            }
        }
    };
}

macro_rules! direct_rows {
    ($source:ty, |$this:ident| $tree:expr) => {
        local_rows!($source, [], ReadyCursor<SyncSeamCursor<'a, T, Out>>,
            Ready<Result<(RunFacts, Self::Cursor<'a>), SeamError>>,
            |source, plan| ready(source.open_rows_sync(plan, false)));

        impl<'b, T: Queryable, Out: FromRow, Mode> SyncRowSource<Out, Mode> for $source {
            fn open_rows_sync<'a>(self, plan: Plan<T, Out, Mode>, _: bool)
                -> Result<(RunFacts, Self::Cursor<'a>), SeamError>
            where Self: 'a, Out: 'a, Mode: 'a {
                let $this = self;
                open_sync_seam_cursor($tree, plan.into())
            }

            fn next_row_sync<'a>(cursor: &mut Self::Cursor<'a>) -> Result<Option<Out>, SeamError>
            where Self: 'a, Out: 'a, Mode: 'a {
                SyncCursor::next_item(cursor)
            }
        }
    };
}

macro_rules! deferred_rows {
    ($source:ty, |$this:ident| $tree:expr) => {
        local_rows!($source, [+ Send], AsyncSeamCursor<'a, T, Out>,
            BoxFuture<'a, Result<(RunFacts, Self::Cursor<'a>), SeamError>>,
            |$this, plan| open_async_seam_cursor($tree, plan.into()));
    };
}

direct_rows!(JoinedSource<SeamSyncBackend<'b>, T>, |s| s.tree());
direct_rows!(Seam<'b, T>, |s| &JoinTree::Source(s.join_leaf(T::plan().into())));
direct_rows!(&Seam<'b, T>, |s| &JoinTree::Source(s.join_leaf(T::plan().into())));
deferred_rows!(JoinedSource<SeamAsyncBackend<'b>, T>, |s| s.into_tree());
deferred_rows!(AsyncSeam<'b, T>, |s| JoinTree::Source(s.join_leaf(T::plan().into())));
deferred_rows!(&AsyncSeam<'b, T>, |s| JoinTree::Source(s.join_leaf(T::plan().into())));
