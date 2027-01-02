//! Join different sources locally with one explicit limit on rows transferred.
//!
//! [`locally`] takes a tuple of sources or whole-row queries. Each keeps its
//! own scope, filters and windows. One asynchronous input makes the join
//! asynchronous. No work happens until a terminal or cursor pull.
//!
//! Each source evaluates its own branch.
//! - **Sealed mandatory scopes:** `Scoped` / `Permit` filters run ahead of
//!   stage 0 and ahead of any post-join expressions.
//! - **Backward column pruning:** Only columns referenced by join predicates and downstream filters,
//!   sorts, projections, or aggregates are fetched via `select_fields`.
//! - **Batched single- and composite-key filters:** For equijoins whose right branch has
//!   no pre-join `skip`/`take` window, distinct non-null left join keys are partitioned into
//!   disjoint batches of [`SEAM_IN_BATCH`] on the most selective equijoin column (accompanied by
//!   co-occurring filters on secondary composite key columns) and pushed into the right
//!   branch, including before grouping for per-parent counts and sums.
//! - **Cross-source membership:** `.with` and `.without` accept related rows from other
//!   local handles and compose with `.join` and `.left_join`.
//! - **Bounded-memory `Rows` / `Chunks` streaming:** When the post-join plan contains no `Sort` or
//!   `Group` barrier, `.stream()` and `.chunks(n)` stream the left branch in chunks of
//!   [`SEAM_IN_BATCH`] rows at most and probe right branches per chunk so
//!   early-stopping reads (`take(k)`, `stream().pull(n)`) can stop before reading the rest of the input.

use crate::collections::prepared::{RowSelection, try_retain};
use crate::entity::{FromRow, Queryable};
use crate::exec::{AsyncAdapter, SyncAdapter};
use crate::ir::{
    AggregateAcc, DecodeError, EvalError, ExprId, ExprNode, FieldId, LogicalPlan, LogicalStage,
    Plan, Projected, Scalar, ScalarRow, scalar_value, select_scalar_rows,
};
use crate::join::JoinInput;
use crate::join::{
    JoinBackend, JoinExpression, JoinSource, JoinStart, JoinTree, JoinedSource, RelationshipBackend,
};
use crate::monitor::RunFacts;
use crate::query::{AsyncExecutor, BoxFuture, Executor, Fetch, LinqSource};
use crate::question::{Measures, Question};
use crate::rows::RowFamily;
use crate::rows::{AsyncCursor, ReadyCursor, RowSource, SyncCursor, SyncRowSource};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::future::{Future, Ready, ready};
use std::marker::PhantomData;
use std::sync::Arc;
use std::task::{Context, Poll};

/// Maximum number of distinct primary equijoin keys sent per batch, and chunk size
/// used when streaming left rows through a federated [`RowSource`] cursor.
pub const SEAM_IN_BATCH: usize = 512;

/// Error returned when a local join fails in planning, decoding, or a source.
#[derive(Debug)]
#[non_exhaustive]
pub enum SeamError {
    /// Evaluating a join predicate or expression failed.
    Eval(EvalError),
    /// Decoding a row from a branch source failed.
    Decode(DecodeError),
    /// Admitting another source row would exceed the local join budget.
    RowLimit {
        /// Configured maximum number of admitted rows.
        limit: usize,
    },
    /// An underlying branch source returned a backend-specific error.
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

/// One disjoint key-pushdown batch of conjunctive membership filters for a right branch.
type PushdownBatch = Vec<(FieldId, Vec<Scalar>)>;

mod async_seam;
mod budget;
mod output;
mod step;
mod sync;

#[doc(hidden)]
pub use async_seam::AsyncSeamCursor;
#[doc(hidden)]
pub use budget::Budget;
#[doc(hidden)]
pub use sync::SyncSeamCursor;

use async_seam::open_async_seam_cursor;
use output::*;
use step::*;
use sync::open_sync_seam_cursor;

// ============================================================================
// Synchronous inputs
// ============================================================================

type SyncLeafFn<'a> = Arc<
    dyn Fn(&[FieldId], Option<Vec<PushdownBatch>>, Budget) -> Result<Vec<ScalarRow>, SeamError>
        + 'a,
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
        Self {
            width: self.width,
            limit: self.limit,
            has_skip_or_take: self.has_skip_or_take,
            fetch: self.fetch.clone(),
            stream: self.stream.clone(),
        }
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

impl<T: Queryable> crate::FirstRow for Seam<'_, T> {}

impl<T: Queryable> LinqSource for &Seam<'_, T> {
    type Entity = T;
    type Family = SyncAdapter;
}

impl<T: Queryable> crate::FirstRow for &Seam<'_, T> {}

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
    fn next_chunk<'c>(&'c mut self) -> BoxFuture<'c, Result<Option<Vec<ScalarRow>>, SeamError>>;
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

impl<T: Queryable> crate::FirstRow for AsyncSeam<'_, T> {}

impl<T: Queryable> LinqSource for &AsyncSeam<'_, T> {
    type Entity = T;
    type Family = AsyncAdapter;
}

impl<T: Queryable> crate::FirstRow for &AsyncSeam<'_, T> {}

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
/// inserts the filter immediately before the first `Group` stage to restrict group keys before aggregation.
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

fn branch_error<E: std::error::Error + Send + Sync + 'static>(
    error: crate::PageError<E>,
) -> SeamError {
    match error {
        crate::PageError::Source(source) => SeamError::Branch(Box::new(source)),
        other => SeamError::Branch(Box::new(other)),
    }
}

// Erase only after opening. The wait handle borrows the concrete cursor,
// independently of the lifetime of the source that opened it.
trait OpenBranch<'a, S: LinqSource> {
    fn open(
        source: S,
        projected: Plan<S::Entity, ScalarRow, Projected>,
        budget: Budget,
    ) -> BoxFuture<'a, Result<Box<dyn AsyncChunkStream + 'a>, SeamError>>;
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
                let Some(row) = std::future::poll_fn(|cx| self.0.poll_next_item(cx))
                    .await
                    .map_err(|e| SeamError::Branch(Box::new(e)))?
                else {
                    break;
                };
                rows.push(row);
            }
            if !rows.is_empty() {
                self.0
                    .check_delivery()
                    .map_err(|e| SeamError::Branch(Box::new(e)))?;
            }
            self.1.chunk((!rows.is_empty()).then_some(rows))
        })
    }
}

async fn open_chunks<'a, C>(
    opening: impl Future<Output = Result<(RunFacts, C), C::Error>>,
    budget: Budget,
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
            fn open(
                source: S,
                projected: Plan<S::Entity, ScalarRow, Projected>,
                budget: Budget,
            ) -> BoxFuture<'a, Result<Box<dyn AsyncChunkStream + 'a>, SeamError>> {
                let opening: S::OpenFuture<'a> = source.open_rows(projected, false);
                Box::pin(open_chunks(opening, budget))
            }
        }
    };
}
cursor_branch!(SyncAdapter);
cursor_branch!(AsyncAdapter);

impl<'a, S: crate::collections::SendPages + 'a> OpenBranch<'a, S> for crate::exec::InMemory {
    fn open(
        source: S,
        projected: Plan<S::Entity, ScalarRow, Projected>,
        budget: Budget,
    ) -> BoxFuture<'a, Result<Box<dyn AsyncChunkStream + 'a>, SeamError>> {
        Box::pin(ready(
            source
                .pages_for_join(projected.into())
                .map(|pull| {
                    Box::new(CursorChunks(ReadyCursor(pull), budget))
                        as Box<dyn AsyncChunkStream + 'a>
                })
                .map_err(SeamError::Eval),
        ))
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
    fn next_chunk<'c>(&'c mut self) -> BoxFuture<'c, Result<Option<Vec<ScalarRow>>, SeamError>> {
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

fn build_sync_leaf<'a, S>(
    source: S,
    base_plan: LogicalPlan<S::Entity>,
    limit: usize,
) -> SeamSyncBackend<'a>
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
    let fetch: SyncLeafFn<'a> = Arc::new(move |needed, pushdown, budget| {
        fetch_sync(&fetch_source, &fetch_plan, needed, pushdown, budget)
    });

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
        let mut rows =
            BranchRows::<S, SyncAdapter>::start(stream_source.clone(), projected, (), false, ());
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
                Box::new(VecChunkStream {
                    rows: grouped(needed, None, budget).await?.into(),
                })
            } else {
                let projected = select_branch_fields(budget.bounded(plan), &needed)?;
                S::Family::open(source, projected, budget).await?
            };
            Ok(stream)
        })
    });
    SeamAsyncBackend {
        limit,
        width: S::Entity::LEAVES,
        has_skip_or_take,
        fetch,
        stream,
    }
}

fn build_async_leaf<'a, S>(
    source: S,
    base_plan: LogicalPlan<S::Entity>,
    limit: usize,
) -> SeamAsyncBackend<'a>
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
    fn into_async_seam_leaf(
        self,
        base_plan: LogicalPlan<Self::Entity>,
        limit: usize,
    ) -> SeamAsyncBackend<'a>;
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
    fn into_async_seam_leaf(
        self,
        base_plan: LogicalPlan<Self::Entity>,
        limit: usize,
    ) -> SeamAsyncBackend<'a> {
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
    fn into_async_seam_leaf(
        self,
        base_plan: LogicalPlan<Self::Entity>,
        limit: usize,
    ) -> SeamAsyncBackend<'a> {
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
pub trait Together {
    type Timing;
}
impl Together for () {
    type Timing = SyncAdapter;
}
impl<T: Together> Together for (SyncAdapter, T) {
    type Timing = T::Timing;
}
impl<T> Together for (AsyncAdapter, T) {
    type Timing = AsyncAdapter;
}

#[doc(hidden)]
pub trait LocalInput<'a, Timing>: JoinInput {
    type Local;
    fn local(self, limit: usize) -> Self::Local;
}

impl<'a, I: JoinInput> LocalInput<'a, SyncAdapter> for I
where
    I::Source: Executor
        + SyncRowSource<
            ScalarRow,
            Projected,
            Item = ScalarRow,
            Error = <I::Source as Executor>::Error,
        > + Clone
        + 'a,
    <I::Source as Executor>::Error: std::error::Error + Send + Sync + 'static,
{
    type Local = Seam<'a, I::Row>;
    fn local(self, limit: usize) -> Self::Local {
        let (source, plan) = self.into_source_plan();
        Seam {
            build: Arc::new(move |extra| {
                build_sync_leaf(source.clone(), plan.clone().append_logical(&extra), limit)
            }),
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
            build: Arc::new(move |extra| {
                source
                    .clone()
                    .into_async_seam_leaf(plan.clone().append_logical(&extra), limit)
            }),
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
        local_rows!(
            $source,
            [],
            ReadyCursor<SyncSeamCursor<'a, T, Out>>,
            Ready<Result<(RunFacts, Self::Cursor<'a>), SeamError>>,
            |source, plan| ready(source.open_rows_sync(plan, false))
        );

        impl<'b, T: Queryable, Out: FromRow, Mode> SyncRowSource<Out, Mode> for $source {
            fn open_rows_sync<'a>(
                self,
                plan: Plan<T, Out, Mode>,
                _: bool,
            ) -> Result<(RunFacts, Self::Cursor<'a>), SeamError>
            where
                Self: 'a,
                Out: 'a,
                Mode: 'a,
            {
                let $this = self;
                open_sync_seam_cursor($tree, plan.into())
            }

            fn next_row_sync<'a>(cursor: &mut Self::Cursor<'a>) -> Result<Option<Out>, SeamError>
            where
                Self: 'a,
                Out: 'a,
                Mode: 'a,
            {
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
direct_rows!(Seam<'b, T>, |s| &JoinTree::Source(
    s.join_leaf(T::plan().into())
));
direct_rows!(&Seam<'b, T>, |s| &JoinTree::Source(
    s.join_leaf(T::plan().into())
));
deferred_rows!(JoinedSource<SeamAsyncBackend<'b>, T>, |s| s.into_tree());
deferred_rows!(AsyncSeam<'b, T>, |s| JoinTree::Source(
    s.join_leaf(T::plan().into())
));
deferred_rows!(&AsyncSeam<'b, T>, |s| JoinTree::Source(
    s.join_leaf(T::plan().into())
));

#[test]
fn a_branch_checks_each_nonempty_chunk_before_releasing_it() {
    use std::task::{Context, Poll, Waker};

    struct Branch(usize);
    impl AsyncCursor for Branch {
        type Item = ScalarRow;
        type Error = std::io::Error;

        fn poll_next_item(
            &mut self,
            _: &mut Context<'_>,
        ) -> Poll<Result<Option<ScalarRow>, Self::Error>> {
            Poll::Ready(Ok(self.0.checked_sub(1).map(|remaining| {
                self.0 = remaining;
                ScalarRow::new(vec![])
            })))
        }

        fn check_delivery(&self) -> Result<(), Self::Error> {
            Err(std::io::Error::other("delivery refused"))
        }
    }

    let mut cx = Context::from_waker(Waker::noop());
    let mut chunks = CursorChunks(Branch(2), Budget::new(10, 3));
    assert!(matches!(chunks.next_chunk().as_mut().poll(&mut cx),
        Poll::Ready(Err(SeamError::Branch(e))) if e.to_string() == "delivery refused"));
    let mut empty = CursorChunks(Branch(0), Budget::new(10, 3));
    assert!(matches!(
        empty.next_chunk().as_mut().poll(&mut cx),
        Poll::Ready(Ok(None))
    ));
}
