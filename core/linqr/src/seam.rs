//! Explicit cross-source federated joins, semi-joins, and streaming cursors (`.seam()` / `.seam_async()`).
//!
//! Calling `.seam()` (for synchronous sources implementing [`Executor`] and [`SyncRowSource`]) or
//! `.seam_async()` (for any synchronous or asynchronous source implementing [`AsyncExecutor`] and
//! [`RowSource`]) opts into explicit federated execution across heterogeneous backends (for example
//! `Postgres` + `MongoDB` + `Sqlite` + `Parquet` + `JsonDoc` + `Vec`).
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
//!   engine — including before `GROUP BY` on `.having(..)` qualified semi-joins.
//! - **Cross-source semi-joins & anti-joins:** `.has`, `.lacks`, `.with`, `.without`, and
//!   `.having(..)` work across heterogeneous `.seam()` / `.seam_async()` handles and compose with
//!   subsequent `.inner_join` / `.left_join` stages.
//! - **Bounded-memory `Rows` / `Pages` streaming:** When the post-join plan contains no `Sort` or
//!   `Group` barrier, `.rows()` and `.pages(n)` stream the left branch in chunks of
//!   [`SEAM_IN_BATCH`] rows from a live database cursor and batch-probe right branches per chunk so
//!   early-stopping reads (`take(k)`, `rows().pull(n)`) never materialize an entire left table.

use crate::collections::prepared::{RowSelection, try_retain};
use crate::entity::{FromRow, Queryable};
use crate::exec::{AsyncAdapter, InMemory, SyncAdapter};
use crate::ir::{
    scalar_value, select_scalar_rows, AggregateAcc, DecodeError,
    EvalError, ExprId, ExprNode, FieldId, LogicalPlan, LogicalStage, Plan, Projected,
    Scalar, ScalarRow,
};
use crate::join::{
    JoinBackend, JoinExpression, JoinSource, JoinStart, JoinTree, JoinedSource, RelationshipBackend,
};
use crate::monitor::RunFacts;
use crate::query::{AsyncExecutor, BoxFuture, Executor, Fetch, LinqSource, Query};
use crate::question::{Measures, Question};
use crate::rows::{AsyncCursor, ReadyCursor, RowSource, SyncCursor, SyncRowSource};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::future::{ready, Future, Ready};
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

/// Maximum number of distinct primary equijoin keys pushed per `IN (...)` batch, and chunk size
/// used when streaming left rows through a federated [`RowSource`] cursor.
pub const SEAM_IN_BATCH: usize = 512;

/// Error returned when a federated `.seam()` query fails in planning, decoding, or a branch engine.
#[derive(Debug)]
#[non_exhaustive]
pub enum SeamError {
    Eval(EvalError),
    Decode(DecodeError),
    Branch(Box<dyn std::error::Error + Send + Sync + 'static>),
}

impl fmt::Display for SeamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SeamError::Eval(e) => e.fmt(f),
            SeamError::Decode(e) => e.fmt(f),
            SeamError::Branch(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for SeamError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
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

type LocalBoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

// ============================================================================
// Sync Seam (`source.seam()`)
// ============================================================================

type SyncLeafFn<'a> = Arc<
    dyn Fn(&[FieldId], Option<Vec<PushdownBatch>>) -> Result<Vec<ScalarRow>, SeamError> + 'a,
>;

type SyncChunkPull<'a> = Box<dyn FnMut() -> Result<Option<Vec<ScalarRow>>, SeamError> + 'a>;
type SyncStreamFn<'a> =
    Arc<dyn Fn(&[FieldId]) -> Result<SyncChunkPull<'a>, SeamError> + 'a>;

/// Type-erased synchronous branch for [`SeamSyncBackend`].
#[derive(Clone)]
pub struct SeamSyncBackend<'a> {
    width: usize,
    has_skip_or_take: bool,
    fetch: SyncLeafFn<'a>,
    stream: SyncStreamFn<'a>,
}

impl<'a> JoinBackend for SeamSyncBackend<'a> {
    type Family = SyncAdapter;
    type Source<Shape: Queryable> = JoinedSource<Self, Shape>;

    fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape> {
        JoinedSource::new(tree)
    }
}

/// Explicit federated join handle over a synchronous [`Executor`] source.
///
/// Created via [`SeamExt::seam`]. Implements [`JoinStart`], [`Executor`], [`RowSource`], and
/// [`SyncRowSource`], so `.inner_join(...)`, `.left_join(...)`, `.has(...)`, `.lacks(...)`,
/// `.with(...)`, `.without(...)`, `.query(...)`, `.order_by(...)`, `.select(...)`, `.rows()`,
/// `.pages(...)`, `.count()`, `.exists()`, `.all()`, `.one()`, `.run()`, and `.await` all work
/// uniformly.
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
// Async Seam (`source.seam_async()`)
// ============================================================================

type AsyncLeafFn<'a> = Arc<
    dyn Fn(
            Vec<FieldId>,
            Option<Vec<PushdownBatch>>,
        ) -> BoxFuture<'a, Result<Vec<ScalarRow>, SeamError>>
        + Send
        + Sync
        + 'a,
>;

trait AsyncChunkStream {
    fn next_chunk<'c>(
        &'c mut self,
    ) -> LocalBoxFuture<'c, Result<Option<Vec<ScalarRow>>, SeamError>>;
}

type AsyncStreamFn<'a> = Arc<
    dyn Fn(Vec<FieldId>) -> LocalBoxFuture<'a, Result<Box<dyn AsyncChunkStream + 'a>, SeamError>>
        + Send
        + Sync
        + 'a,
>;

/// Type-erased asynchronous branch for [`SeamAsyncBackend`].
#[derive(Clone)]
pub struct SeamAsyncBackend<'a> {
    width: usize,
    has_skip_or_take: bool,
    fetch: AsyncLeafFn<'a>,
    stream: AsyncStreamFn<'a>,
}

impl<'a> JoinBackend for SeamAsyncBackend<'a> {
    type Family = AsyncAdapter;
    type Source<Shape: Queryable> = JoinedSource<Self, Shape>;

    fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape> {
        JoinedSource::new(tree)
    }
}

/// Explicit federated join handle over any [`AsyncExecutor`] source (including PostgreSQL,
/// MongoDB, SQLite, Parquet, JsonDoc, and `Vec`).
///
/// Created via [`AsyncSeamExt::seam_async`].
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
// Plan inspection, pushdown & `.having()` helpers
// ============================================================================

/// When a right branch was qualified via `.having(..)`, extracts the group key `FieldId`s in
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

/// Appends conjunctive `InSet` filters to `base`. When `base` contains a `Group` stage (from
/// `.having(..)`), inserts the filter immediately before the first `Group` stage so `WHERE key IN`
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

struct SyncCursorStream<'a, S: SyncRowSource<ScalarRow, Projected> + 'a> {
    cursor: S::Cursor<'a>,
    done: bool,
    _marker: PhantomData<fn() -> S>,
}

struct AsyncCursorStream<'a, S: RowSource<ScalarRow, Projected> + 'a> {
    cursor: S::Cursor<'a>,
    done: bool,
    _marker: PhantomData<fn() -> S>,
}

impl<'a, S> AsyncChunkStream for AsyncCursorStream<'a, S>
where
    S: RowSource<ScalarRow, Projected, Item = ScalarRow> + 'a,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    fn next_chunk<'c>(
        &'c mut self,
    ) -> LocalBoxFuture<'c, Result<Option<Vec<ScalarRow>>, SeamError>> {
        if self.done {
            return Box::pin(ready(Ok(None)));
        }
        Box::pin(async move {
            let mut chunk = Vec::with_capacity(SEAM_IN_BATCH);
            while chunk.len() < SEAM_IN_BATCH {
                match self
                    .cursor
                    .next_item()
                    .await
                    .map_err(|e| SeamError::Branch(Box::new(e)))?
                {
                    Some(row) => chunk.push(row),
                    None => {
                        self.done = true;
                        break;
                    }
                }
            }
            if chunk.is_empty() {
                Ok(None)
            } else {
                Ok(Some(chunk))
            }
        })
    }
}

struct VecChunkStream {
    rows: VecDeque<ScalarRow>,
}

impl AsyncChunkStream for VecChunkStream {
    fn next_chunk<'c>(
        &'c mut self,
    ) -> LocalBoxFuture<'c, Result<Option<Vec<ScalarRow>>, SeamError>> {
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
) -> Result<Vec<ScalarRow>, SeamError>
where
    S::Error: std::error::Error + Send + Sync + 'static,
{
    let keys = group_key_fields(base);
    let mut out = Vec::new();
    for request in branch_plans(base, pushdown, fields, keys.is_some()) {
        let rows = source
            .exec_fetch::<ScalarRow>(&request?, Fetch::All)
            .map_err(|e| SeamError::Branch(Box::new(e)))?;
        append_branch_rows(&mut out, rows, keys.as_deref(), fields);
    }
    Ok(out)
}

fn build_sync_leaf<'a, S>(source: S, base_plan: LogicalPlan<S::Entity>) -> SeamSyncBackend<'a>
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
        Arc::new(move |needed, pushdown| fetch_sync(&fetch_source, &fetch_plan, needed, pushdown));

    let stream_source = source;
    let stream_plan = base_plan;
    let stream_fetch = Arc::clone(&fetch);
    let stream: SyncStreamFn<'a> = Arc::new(move |needed| {
        if stream_plan.has_group() {
            let mut all: VecDeque<ScalarRow> = (stream_fetch)(needed, None)?.into();
            return Ok(Box::new(move || {
                if all.is_empty() {
                    return Ok(None);
                }
                let take = all.len().min(SEAM_IN_BATCH);
                Ok(Some(all.drain(..take).collect()))
            }));
        }
        let projected = select_branch_fields(stream_plan.clone(), needed)?;
        let (_, cursor) = stream_source
            .clone()
            .open_rows_sync_with_options(projected, false)
            .map_err(|e| SeamError::Branch(Box::new(e)))?;
        let mut state = SyncCursorStream::<S> {
            cursor,
            done: false,
            _marker: PhantomData,
        };
        Ok(Box::new(move || {
            if state.done {
                return Ok(None);
            }
            let mut chunk = Vec::with_capacity(SEAM_IN_BATCH);
            while chunk.len() < SEAM_IN_BATCH {
                match S::next_row_sync(&mut state.cursor)
                    .map_err(|e| SeamError::Branch(Box::new(e)))?
                {
                    Some(row) => chunk.push(row),
                    None => {
                        state.done = true;
                        break;
                    }
                }
            }
            if chunk.is_empty() {
                Ok(None)
            } else {
                Ok(Some(chunk))
            }
        }))
    });

    SeamSyncBackend {
        width: S::Entity::LEAVES,
        has_skip_or_take,
        fetch,
        stream,
    }
}

fn build_async_leaf<'a, S>(source: S, base_plan: LogicalPlan<S::Entity>) -> SeamAsyncBackend<'a>
where
    S: AsyncExecutor
        + RowSource<ScalarRow, Projected, Item = ScalarRow, Error = <S as AsyncExecutor>::Error>
        + Clone
        + Send
        + Sync
        + 'a,
    <S as AsyncExecutor>::Error: std::error::Error + Send + Sync + 'static,
    S::FetchFuture<ScalarRow>: Send,
{
    let has_skip_or_take = base_plan.has_window();
    let fetch_source = source.clone();
    let fetch_plan = base_plan.clone();
    let fetch: AsyncLeafFn<'a> = Arc::new(move |needed, pushdown| {
        let source = fetch_source.clone();
        let base_plan = fetch_plan.clone();
        Box::pin(async move {
            let keys = group_key_fields(&base_plan);
            let mut out = Vec::new();
            for request in branch_plans(&base_plan, pushdown, &needed, keys.is_some()) {
                let rows = source
                    .clone()
                    .fetch_async::<ScalarRow>(request?, Fetch::All)
                    .await
                    .map_err(|e| SeamError::Branch(Box::new(e)))?;
                append_branch_rows(&mut out, rows, keys.as_deref(), &needed);
            }
            Ok(out)
        })
    });

    let stream_source = source;
    let stream_plan = base_plan;
    let stream_fetch = Arc::clone(&fetch);
    let stream: AsyncStreamFn<'a> = Arc::new(move |needed| {
        let source = stream_source.clone();
        let base_plan = stream_plan.clone();
        let fetch = Arc::clone(&stream_fetch);
        Box::pin(async move {
            if base_plan.has_group() {
                let rows = (fetch)(needed, None).await?;
                let out: Box<dyn AsyncChunkStream + 'a> = Box::new(VecChunkStream {
                    rows: rows.into(),
                });
                return Ok(out);
            }
            let projected = select_branch_fields(base_plan, &needed)?;
            let (_, cursor) = source
                .open_rows_with_options(projected, false)
                .await
                .map_err(|e| SeamError::Branch(Box::new(e)))?;
            let out: Box<dyn AsyncChunkStream + 'a> = Box::new(AsyncCursorStream::<S> {
                cursor,
                done: false,
                _marker: PhantomData,
            });
            Ok(out)
        })
    });

    SeamAsyncBackend {
        width: S::Entity::LEAVES,
        has_skip_or_take,
        fetch,
        stream,
    }
}

// ============================================================================
// Ergonomic `.seam()` / `.seam_async()` extension traits & `Query` methods
// ============================================================================

/// Opts a synchronous [`Executor`] + [`SyncRowSource`] source into explicit cross-source federated
/// joins, semi-joins, and streaming cursors (`.seam()`).
pub trait SeamExt<'a>:
    Executor
    + SyncRowSource<ScalarRow, Projected, Item = ScalarRow, Error = <Self as Executor>::Error>
    + Clone
    + Sized
    + 'a
where
    <Self as Executor>::Error: std::error::Error + Send + Sync + 'static,
{
    fn seam(self) -> Seam<'a, Self::Entity> {
        Seam {
            build: Arc::new(move |base_plan| build_sync_leaf(self.clone(), base_plan)),
            _entity: PhantomData,
        }
    }
}

impl<'a, S> SeamExt<'a> for S
where
    S: Executor
        + SyncRowSource<ScalarRow, Projected, Item = ScalarRow, Error = <S as Executor>::Error>
        + Clone
        + 'a,
    <S as Executor>::Error: std::error::Error + Send + Sync + 'static,
{
}

struct SyncAsAsyncCursorStream<'a, S: SyncRowSource<ScalarRow, Projected> + 'a> {
    cursor: S::Cursor<'a>,
    done: bool,
    _marker: PhantomData<fn() -> S>,
}

impl<'a, S> AsyncChunkStream for SyncAsAsyncCursorStream<'a, S>
where
    S: SyncRowSource<ScalarRow, Projected, Item = ScalarRow> + 'a,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    fn next_chunk<'c>(
        &'c mut self,
    ) -> LocalBoxFuture<'c, Result<Option<Vec<ScalarRow>>, SeamError>> {
        if self.done {
            return Box::pin(ready(Ok(None)));
        }
        let mut chunk = Vec::with_capacity(SEAM_IN_BATCH);
        while chunk.len() < SEAM_IN_BATCH {
            match S::next_row_sync(&mut self.cursor).map_err(|e| SeamError::Branch(Box::new(e))) {
                Ok(Some(row)) => chunk.push(row),
                Ok(None) => {
                    self.done = true;
                    break;
                }
                Err(err) => {
                    self.done = true;
                    return Box::pin(ready(Err(err)));
                }
            }
        }
        if chunk.is_empty() {
            Box::pin(ready(Ok(None)))
        } else {
            Box::pin(ready(Ok(Some(chunk))))
        }
    }
}

fn build_async_leaf_from_sync<'a, S>(
    source: S,
    base_plan: LogicalPlan<S::Entity>,
) -> SeamAsyncBackend<'a>
where
    S: Executor
        + SyncRowSource<ScalarRow, Projected, Item = ScalarRow, Error = <S as Executor>::Error>
        + Clone
        + Send
        + Sync
        + 'a,
    <S as Executor>::Error: std::error::Error + Send + Sync + 'static,
{
    let has_skip_or_take = base_plan.has_window();
    let fetch_source = source.clone();
    let fetch_plan = base_plan.clone();
    let fetch: AsyncLeafFn<'a> = Arc::new(move |needed, pushdown| {
        Box::pin(ready(fetch_sync(
            &fetch_source,
            &fetch_plan,
            &needed,
            pushdown,
        )))
    });

    let stream_source = source;
    let stream_plan = base_plan;
    let stream_fetch = Arc::clone(&fetch);
    let stream: AsyncStreamFn<'a> = Arc::new(move |needed| {
        let source = stream_source.clone();
        let base_plan = stream_plan.clone();
        let fetch = Arc::clone(&stream_fetch);
        Box::pin(async move {
            if base_plan.has_group() {
                let rows = (fetch)(needed, None).await?;
                let out: Box<dyn AsyncChunkStream + 'a> = Box::new(VecChunkStream {
                    rows: rows.into(),
                });
                return Ok(out);
            }
            let projected = select_branch_fields(base_plan, &needed)?;
            let (_, cursor) = source
                .open_rows_sync_with_options(projected, false)
                .map_err(|e| SeamError::Branch(Box::new(e)))?;
            let out: Box<dyn AsyncChunkStream + 'a> = Box::new(SyncAsAsyncCursorStream::<S> {
                cursor,
                done: false,
                _marker: PhantomData,
            });
            Ok(out)
        })
    });

    SeamAsyncBackend {
        width: S::Entity::LEAVES,
        has_skip_or_take,
        fetch,
        stream,
    }
}

/// Family-dispatched conversion into a [`SeamAsyncBackend`] leaf so `.seam_async()` works
/// uniformly across async drivers (`Postgres`, `Mongo`, `Sqlite`), sync drivers (`JsonDoc`,
/// `Parquet`, `MongoSync`), and in-memory collections (`Vec`, slices, `Scoped`).
#[doc(hidden)]
pub trait ToAsyncSeam<'a, Family>: LinqSource + Clone + Send + Sync + Sized + 'a {
    fn into_async_seam_leaf(self, base_plan: LogicalPlan<Self::Entity>) -> SeamAsyncBackend<'a>;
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
    S::FetchFuture<ScalarRow>: Send,
{
    fn into_async_seam_leaf(self, base_plan: LogicalPlan<Self::Entity>) -> SeamAsyncBackend<'a> {
        build_async_leaf(self, base_plan)
    }
}

impl<'a, S> ToAsyncSeam<'a, SyncAdapter> for S
where
    S: LinqSource<Family = SyncAdapter>
        + Executor
        + SyncRowSource<ScalarRow, Projected, Item = ScalarRow, Error = <S as Executor>::Error>
        + Clone
        + Send
        + Sync
        + 'a,
    <S as Executor>::Error: std::error::Error + Send + Sync + 'static,
{
    fn into_async_seam_leaf(self, base_plan: LogicalPlan<Self::Entity>) -> SeamAsyncBackend<'a> {
        build_async_leaf_from_sync(self, base_plan)
    }
}

impl<'a, S> ToAsyncSeam<'a, InMemory> for S
where
    S: LinqSource<Family = InMemory>
        + Executor
        + SyncRowSource<ScalarRow, Projected, Item = ScalarRow, Error = <S as Executor>::Error>
        + Clone
        + Send
        + Sync
        + 'a,
    <S as Executor>::Error: std::error::Error + Send + Sync + 'static,
{
    fn into_async_seam_leaf(self, base_plan: LogicalPlan<Self::Entity>) -> SeamAsyncBackend<'a> {
        build_async_leaf_from_sync(self, base_plan)
    }
}

/// Opts any source (async drivers, sync drivers, or in-memory collections) into explicit
/// asynchronous cross-source federated joins, semi-joins, and streaming cursors (`.seam_async()`).
pub trait AsyncSeamExt<'a>: ToAsyncSeam<'a, <Self as LinqSource>::Family> {
    fn seam_async(self) -> AsyncSeam<'a, Self::Entity> {
        AsyncSeam {
            build: Arc::new(move |base_plan| self.clone().into_async_seam_leaf(base_plan)),
            _entity: PhantomData,
        }
    }
}

impl<'a, S> AsyncSeamExt<'a> for S where S: ToAsyncSeam<'a, <S as LinqSource>::Family> {}

/// Allows `.seam()` directly on a filtered or windowed `Query<S, S::Entity, WholeRow>`.
impl<'a, S> Query<S, S::Entity, crate::ir::WholeRow>
where
    S: Executor
        + SyncRowSource<ScalarRow, Projected, Item = ScalarRow, Error = <S as Executor>::Error>
        + Clone
        + 'a,
    <S as Executor>::Error: std::error::Error + Send + Sync + 'static,
{
    pub fn seam(self) -> Seam<'a, S::Entity> {
        let (source, pre_plan) = self.into_parts();
        Seam {
            build: Arc::new(move |extra_plan: LogicalPlan<S::Entity>| {
                let combined = pre_plan.clone().append_logical(&extra_plan);
                build_sync_leaf(source.clone(), combined)
            }),
            _entity: PhantomData,
        }
    }
}

/// Allows `.seam_async()` directly on a filtered or windowed `Query<S, S::Entity, WholeRow>`.
impl<'a, S> Query<S, S::Entity, crate::ir::WholeRow>
where
    S: ToAsyncSeam<'a, <S as LinqSource>::Family>,
{
    pub fn seam_async(self) -> AsyncSeam<'a, S::Entity> {
        let (source, pre_plan) = self.into_parts();
        AsyncSeam {
            build: Arc::new(move |extra_plan: LogicalPlan<S::Entity>| {
                let combined = pre_plan.clone().append_logical(&extra_plan);
                source.clone().into_async_seam_leaf(combined)
            }),
            _entity: PhantomData,
        }
    }
}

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

fn join_fields<B, T: Queryable>(
    tree: &JoinTree<B>,
    plan: &LogicalPlan<T>,
    whole: bool,
) -> BTreeSet<FieldId> {
    let mut fields = BTreeSet::new();
    plan.visit_columns(whole, |id, _| {
        fields.insert(id);
    });
    tree.visit_fields(&mut |id| {
        fields.insert(id);
    });
    fields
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
    ) -> Self {
        let test = match on.equality_key_pairs(left_width) {
            Ok(pairs) => JoinTest::Keys(pairs),
            Err(_) => JoinTest::Predicate(on.clone()),
        };
        Self {
            test,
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
            Self::new(on, left_width, right_width, &fields),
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
        let rows = (right.fetch)(&self.fields, batches)?;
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
        let rows = (right.fetch)(self.fields.clone(), batches).await?;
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
                let has_skip_or_take = left_leaf.has_skip_or_take || post_plan.has_window();

                let fetch_left = left_leaf.clone();
                let fetch_right = right_leaf.clone();
                let fetch_on = on_res.clone();
                let fetch_post = post_plan.clone();
                let fetch: SyncLeafFn<'a> = Arc::new(move |caller_needed, caller_pushdown| {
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
                    );
                    let left_pruned = (fetch_left.fetch)(&left_needed, caller_pushdown)?;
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
                let stream: SyncStreamFn<'a> = Arc::new(move |caller_needed| {
                    let needed_vec = caller_needed.to_vec();
                    if stream_post.stages().iter().any(LogicalStage::is_barrier) {
                        let mut rows: VecDeque<ScalarRow> =
                            (fallback_fetch)(&needed_vec, None)?.into();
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
                    );
                    let mut left_pull = (stream_left.stream)(&left_needed)?;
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
    ) -> LocalBoxFuture<'c, Result<Option<Vec<ScalarRow>>, SeamError>> {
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
                let has_skip_or_take = left_leaf.has_skip_or_take || post_plan.has_window();

                let fetch_left = left_leaf.clone();
                let fetch_right = right_leaf.clone();
                let fetch_on = on_res.clone();
                let fetch_post = post_plan.clone();
                let fetch: AsyncLeafFn<'a> = Arc::new(move |caller_needed, caller_pushdown| {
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
                        );
                        let left_pruned =
                            (left_leaf.fetch)(left_needed.clone(), caller_pushdown).await?;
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
                let stream: AsyncStreamFn<'a> = Arc::new(move |caller_needed| {
                    let left_leaf = stream_left.clone();
                    let right_leaf = stream_right.clone();
                    let on_res = stream_on.clone();
                    let post_plan = stream_post.clone();
                    let fallback = Arc::clone(&fallback_fetch);
                    Box::pin(async move {
                        if post_plan.stages().iter().any(LogicalStage::is_barrier) {
                            let rows = (fallback)(caller_needed, None).await?;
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
                        );
                        let left_stream = (left_leaf.stream)(left_needed.clone()).await?;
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
    root_needed: &BTreeSet<FieldId>,
) -> Result<Vec<Vec<Scalar>>, SeamError> {
    match tree {
        JoinTree::Invalid(err) => Err(SeamError::Eval(err.clone())),
        JoinTree::Source(leaf) => {
            let needed = branch_fields(root_needed, 0, leaf.width);
            let pruned = (leaf.fetch)(&needed, None)?;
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
            let step = JoinStep::new(on, *left_width, right.width, root_needed);
            let other = step.fetch(right, &rows)?;
            Ok(step.join(rows, &other, is_left_join)?)
        }
    }
}

fn eval_tree_async_checked<'a, 'b: 'a>(
    tree: JoinTree<SeamAsyncBackend<'b>>,
    root_needed: &'a BTreeSet<FieldId>,
) -> BoxFuture<'a, Result<Vec<Vec<Scalar>>, SeamError>> {
    Box::pin(async move {
        let is_left_join = matches!(tree, JoinTree::Left { .. });
        match tree {
            JoinTree::Invalid(err) => Err(SeamError::Eval(err)),
            JoinTree::Source(leaf) => {
                let needed = branch_fields(root_needed, 0, leaf.width);
                let pruned = (leaf.fetch)(needed.clone(), None).await?;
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
                let step = JoinStep::new(&on, left_width, right.width, root_needed);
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
    root_needed: &BTreeSet<FieldId>,
) -> Result<SyncExpandedChunkPull<'a>, SeamError> {
    match tree {
        JoinTree::Invalid(err) => Err(SeamError::Eval(err.clone())),
        JoinTree::Source(leaf) => {
            let needed = branch_fields(root_needed, 0, leaf.width);
            let width = leaf.width;
            let mut pull = (leaf.stream)(&needed)?;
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
            let step = JoinStep::new(on, *left_width, right.width, root_needed);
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

trait AsyncExpandedChunkStream {
    fn next_expanded<'c>(
        &'c mut self,
    ) -> LocalBoxFuture<'c, Result<Option<Vec<Vec<Scalar>>>, SeamError>>;
}

struct LeafExpandedAsyncStream<'a> {
    inner: Box<dyn AsyncChunkStream + 'a>,
    needed: Vec<FieldId>,
    width: usize,
}

impl<'a> AsyncExpandedChunkStream for LeafExpandedAsyncStream<'a> {
    fn next_expanded<'c>(
        &'c mut self,
    ) -> LocalBoxFuture<'c, Result<Option<Vec<Vec<Scalar>>>, SeamError>> {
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
    ) -> LocalBoxFuture<'c, Result<Option<Vec<Vec<Scalar>>>, SeamError>> {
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
    ) -> LocalBoxFuture<'c, Result<Option<Vec<Vec<Scalar>>>, SeamError>> {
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
    root_needed: &'a BTreeSet<FieldId>,
) -> LocalBoxFuture<'a, Result<Box<dyn AsyncExpandedChunkStream + 'b>, SeamError>> {
    Box::pin(async move {
        let is_left_join = matches!(tree, JoinTree::Left { .. });
        match tree {
            JoinTree::Invalid(err) => Err(SeamError::Eval(err)),
            JoinTree::Source(leaf) => {
                let needed = branch_fields(root_needed, 0, leaf.width);
                let inner = (leaf.stream)(needed.clone()).await?;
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
                let step = JoinStep::new(&on, left_width, right.width, root_needed);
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
    let checks: Vec<_> = plan.projection_checks().collect();
    if !checks.is_empty() {
        for row in &selected {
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
        LocalBoxFuture<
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

#[doc(hidden)]
pub struct AsyncSeamNextFuture<'c, 'a, Shape: Queryable, Out>(
    &'c mut AsyncSeamCursor<'a, Shape, Out>,
);

impl<'c, 'a, Shape: Queryable + 'a, Out: FromRow + 'a> Future
    for AsyncSeamNextFuture<'c, 'a, Shape, Out>
{
    type Output = Result<Option<Out>, SeamError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let cursor = &mut *self.0;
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
                    let fut: LocalBoxFuture<'a, _> = Box::pin(async move {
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

impl<'a, Shape: Queryable + 'a, Out: FromRow + 'a> AsyncCursor for AsyncSeamCursor<'a, Shape, Out> {
    type Item = Out;
    type Error = SeamError;
    type NextFuture<'c>
        = AsyncSeamNextFuture<'c, 'a, Shape, Out>
    where
        Self: 'c;

    fn output_total(&self) -> Option<u64> {
        match &self.inner {
            AsyncSeamInner::Materialized { output_total, .. } => Some(*output_total),
            _ => None,
        }
    }

    fn take_seen_input(&mut self) -> u64 {
        std::mem::take(&mut self.seen_delta)
    }

    fn next_item(&mut self) -> Self::NextFuture<'_> {
        AsyncSeamNextFuture(self)
    }
}

fn open_async_seam_cursor<'b, 'a, Shape: Queryable + 'a, Out: FromRow + 'a>(
    tree: JoinTree<SeamAsyncBackend<'b>>,
    plan: LogicalPlan<Shape>,
) -> LocalBoxFuture<'a, Result<(RunFacts, AsyncSeamCursor<'a, Shape, Out>), SeamError>>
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

impl<'a, Shape: Queryable> Executor for JoinedSource<SeamSyncBackend<'a>, Shape> {
    type Error = SeamError;

    fn exec_fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<Shape>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, Self::Error> {
        // Stream a bounded result when no sort or group needs the complete input.
        if !plan.stages().iter().any(LogicalStage::is_barrier)
            && (fetch == Fetch::First
                || plan
                    .stages()
                    .iter()
                    .any(|s| matches!(s, LogicalStage::Take(_))))
        {
            let mut effective = plan.clone();
            if fetch == Fetch::First {
                effective.data_mut().stages.push(LogicalStage::Take(1));
            }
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
        let needed = join_fields(self.tree(), plan, false);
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

impl<'b, Shape: Queryable, Out: FromRow, Mode> RowSource<Out, Mode>
    for JoinedSource<SeamSyncBackend<'b>, Shape>
{
    type Item = Out;
    type Error = SeamError;
    type Cursor<'a>
        = ReadyCursor<SyncSeamCursor<'a, Shape, Out>>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;
    type OpenFuture<'a>
        = Ready<Result<(RunFacts, Self::Cursor<'a>), SeamError>>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;

    fn open_rows<'a>(self, plan: Plan<Shape, Out, Mode>) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        ready(self.open_rows_sync(plan))
    }
}

impl<'b, Shape: Queryable, Out: FromRow, Mode> SyncRowSource<Out, Mode>
    for JoinedSource<SeamSyncBackend<'b>, Shape>
{
    fn open_rows_sync<'a>(
        self,
        plan: Plan<Shape, Out, Mode>,
    ) -> Result<(RunFacts, Self::Cursor<'a>), SeamError>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        open_sync_seam_cursor(self.tree(), plan.into())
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

impl<'b, T: Queryable, Out: FromRow, Mode> RowSource<Out, Mode> for Seam<'b, T> {
    type Item = Out;
    type Error = SeamError;
    type Cursor<'a>
        = ReadyCursor<SyncSeamCursor<'a, T, Out>>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;
    type OpenFuture<'a>
        = Ready<Result<(RunFacts, Self::Cursor<'a>), SeamError>>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;

    fn open_rows<'a>(self, plan: Plan<T, Out, Mode>) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        ready(self.open_rows_sync(plan))
    }
}

impl<'b, T: Queryable, Out: FromRow, Mode> SyncRowSource<Out, Mode> for Seam<'b, T> {
    fn open_rows_sync<'a>(
        self,
        plan: Plan<T, Out, Mode>,
    ) -> Result<(RunFacts, Self::Cursor<'a>), SeamError>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        let tree = JoinTree::Source(self.join_leaf(T::plan().into()));
        open_sync_seam_cursor(&tree, plan.into())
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

impl<'b, T: Queryable, Out: FromRow, Mode> RowSource<Out, Mode> for &Seam<'b, T> {
    type Item = Out;
    type Error = SeamError;
    type Cursor<'a>
        = ReadyCursor<SyncSeamCursor<'a, T, Out>>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;
    type OpenFuture<'a>
        = Ready<Result<(RunFacts, Self::Cursor<'a>), SeamError>>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;

    fn open_rows<'a>(self, plan: Plan<T, Out, Mode>) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        self.clone().open_rows(plan)
    }
}

impl<'b, T: Queryable, Out: FromRow, Mode> SyncRowSource<Out, Mode> for &Seam<'b, T> {
    fn open_rows_sync<'a>(
        self,
        plan: Plan<T, Out, Mode>,
    ) -> Result<(RunFacts, Self::Cursor<'a>), SeamError>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        self.clone().open_rows_sync(plan)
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

impl<'a, Shape: Queryable> AsyncExecutor for JoinedSource<SeamAsyncBackend<'a>, Shape> {
    type Error = SeamError;
    type FetchFuture<Out: FromRow> = BoxFuture<'a, Result<Vec<Out>, SeamError>>;
    type CountFuture = BoxFuture<'a, Result<usize, SeamError>>;
    type AggregateFuture<Out: FromRow> = BoxFuture<'a, Result<Out, SeamError>>;

    fn fetch_async<Out: FromRow>(
        self,
        plan: LogicalPlan<Shape>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        Box::pin(async move {
            let needed = join_fields(self.tree(), &plan, true);
            let rows = eval_tree_async_checked(self.into_tree(), &needed).await?;
            let (active_gen, final_rows) = eval_scalar_stages(&plan, rows, fetch)?;
            decode_rows(&plan, active_gen, final_rows)
        })
    }

    fn count_async(self, plan: LogicalPlan<Shape>) -> Self::CountFuture {
        Box::pin(async move {
            let needed = join_fields(self.tree(), &plan, false);
            let rows = eval_tree_async_checked(self.into_tree(), &needed).await?;
            count_joined(&plan, rows)
        })
    }

    fn aggregate_async<Out: FromRow>(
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

    fn fetch_async<Out: FromRow>(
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

    fn aggregate_async<Out: FromRow>(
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

    fn fetch_async<Out: FromRow>(
        self,
        plan: LogicalPlan<T>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        self.clone().fetch_async(plan, fetch)
    }

    fn count_async(self, plan: LogicalPlan<T>) -> Self::CountFuture {
        self.clone().count_async(plan)
    }

    fn aggregate_async<Out: FromRow>(
        self,
        question: Question<T, Measures<Out>>,
    ) -> Self::AggregateFuture<Out> {
        self.clone().aggregate_async(question)
    }
}

impl<'b, Shape: Queryable, Out: FromRow, Mode> RowSource<Out, Mode>
    for JoinedSource<SeamAsyncBackend<'b>, Shape>
{
    type Item = Out;
    type Error = SeamError;
    type Cursor<'a>
        = AsyncSeamCursor<'a, Shape, Out>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;
    type OpenFuture<'a>
        = LocalBoxFuture<'a, Result<(RunFacts, Self::Cursor<'a>), SeamError>>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;

    fn open_rows<'a>(self, plan: Plan<Shape, Out, Mode>) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        open_async_seam_cursor(self.into_tree(), plan.into())
    }
}

impl<'b, T: Queryable, Out: FromRow, Mode> RowSource<Out, Mode> for AsyncSeam<'b, T> {
    type Item = Out;
    type Error = SeamError;
    type Cursor<'a>
        = AsyncSeamCursor<'a, T, Out>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;
    type OpenFuture<'a>
        = LocalBoxFuture<'a, Result<(RunFacts, Self::Cursor<'a>), SeamError>>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;

    fn open_rows<'a>(self, plan: Plan<T, Out, Mode>) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        let tree = JoinTree::Source(self.join_leaf(T::plan().into()));
        open_async_seam_cursor(tree, plan.into())
    }
}

impl<'b, T: Queryable, Out: FromRow, Mode> RowSource<Out, Mode> for &AsyncSeam<'b, T> {
    type Item = Out;
    type Error = SeamError;
    type Cursor<'a>
        = AsyncSeamCursor<'a, T, Out>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;
    type OpenFuture<'a>
        = LocalBoxFuture<'a, Result<(RunFacts, Self::Cursor<'a>), SeamError>>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;

    fn open_rows<'a>(self, plan: Plan<T, Out, Mode>) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        self.clone().open_rows(plan)
    }
}
