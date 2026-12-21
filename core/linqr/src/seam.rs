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

use crate::entity::{FromRow, Queryable};
use crate::exec::{AsyncAdapter, InMemory, SyncAdapter};
use crate::ir::{
    eval_fields, eval_post_group_stages, AggregateAcc, DecodeError, EvalError, ExprId, ExprNode,
    FieldId, GroupFold, LogicalPlan, LogicalStage, Plan, Projected, Scalar, ScalarRow, SortSpec,
    TypedNode,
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
use std::hash::{Hash, Hasher};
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
#[derive(Clone, Debug)]
struct PushdownBatch {
    filters: Vec<(FieldId, Vec<Scalar>)>,
}

type LocalBoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

// ============================================================================
// Sync Seam (`source.seam()`)
// ============================================================================

type SyncLeafFn<'a> = Arc<
    dyn Fn(&[FieldId], Option<&[PushdownBatch]>) -> Result<Vec<ScalarRow>, SeamError> + 'a,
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

fn plan_has_skip_or_take<T: Queryable>(plan: &LogicalPlan<T>) -> bool {
    plan.stages()
        .iter()
        .any(|s| matches!(s, LogicalStage::Skip(_) | LogicalStage::Take(_)))
}

fn plan_needs_barrier<T: Queryable>(plan: &LogicalPlan<T>) -> bool {
    plan.stages()
        .iter()
        .any(|s| matches!(s, LogicalStage::Sort(_) | LogicalStage::Group(_)))
}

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

fn remap_grouped_rows(
    rows: Vec<ScalarRow>,
    group_keys: &[FieldId],
    needed: &[FieldId],
) -> Vec<ScalarRow> {
    rows.into_iter()
        .map(|row| {
            let mut mapped = Vec::with_capacity(needed.len());
            for &want in needed {
                if let Some(pos) = group_keys.iter().position(|&k| k == want) {
                    mapped.push(row.0.get(pos).cloned().unwrap_or(Scalar::Null));
                } else {
                    mapped.push(Scalar::Null);
                }
            }
            ScalarRow(mapped)
        })
        .collect()
}

/// Appends conjunctive `InSet` filters to `base`. When `base` contains a `Group` stage (from
/// `.having(..)`), inserts the filter immediately before the first `Group` stage so `WHERE key IN`
/// filters groups server-side before aggregation.
fn apply_pushdown_filters<T: Queryable>(
    base: &LogicalPlan<T>,
    filters: &[(FieldId, Vec<Scalar>)],
) -> LogicalPlan<T> {
    let mut plan = base.clone();
    if filters.is_empty() {
        return plan;
    }
    let data = plan.data_mut();
    let mut conjuncts = Vec::with_capacity(filters.len());
    for (key_fid, values) in filters {
        let field = data.arena.intern(ExprNode::Field(*key_fid));
        let pid = data.arena.alloc_param_id(Scalar::List(values.clone()));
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

fn build_sync_leaf<'a, S>(source: S, base_plan: LogicalPlan<S::Entity>) -> SeamSyncBackend<'a>
where
    S: Executor + SyncRowSource<ScalarRow, Projected, Item = ScalarRow, Error = <S as Executor>::Error> + Clone + 'a,
    <S as Executor>::Error: std::error::Error + Send + Sync + 'static,
{
    let has_skip_or_take = plan_has_skip_or_take(&base_plan);
    let fetch_source = source.clone();
    let fetch_plan = base_plan.clone();
    let fetch: SyncLeafFn<'a> = Arc::new(move |needed, pushdown| {
        let needed_slice = if needed.is_empty() {
            vec![FieldId(0)]
        } else {
            needed.to_vec()
        };
        let grouped_keys = group_key_fields(&fetch_plan);
        let exec_one = |plan: LogicalPlan<S::Entity>| -> Result<Vec<ScalarRow>, SeamError> {
            if let Some(ref gk) = grouped_keys {
                let raw = fetch_source
                    .exec_fetch::<ScalarRow>(&plan, Fetch::All)
                    .map_err(|e| SeamError::Branch(Box::new(e)))?;
                Ok(remap_grouped_rows(raw, gk, &needed_slice))
            } else {
                let projected = select_branch_fields(plan, &needed_slice)?;
                fetch_source
                    .exec_fetch::<ScalarRow>(&projected, Fetch::All)
                    .map_err(|e| SeamError::Branch(Box::new(e)))
            }
        };

        if let Some(batches) = pushdown {
            if !has_skip_or_take {
                if batches.is_empty() {
                    return Ok(Vec::new());
                }
                let mut all = Vec::new();
                for batch in batches {
                    if batch.filters.iter().any(|(_, vals)| vals.is_empty()) {
                        continue;
                    }
                    let filtered = apply_pushdown_filters(&fetch_plan, &batch.filters);
                    all.extend(exec_one(filtered)?);
                }
                return Ok(all);
            }
        }
        exec_one(fetch_plan.clone())
    });

    let stream_source = source;
    let stream_plan = base_plan;
    let stream_fetch = Arc::clone(&fetch);
    let stream: SyncStreamFn<'a> = Arc::new(move |needed| {
        let needed_slice = if needed.is_empty() {
            vec![FieldId(0)]
        } else {
            needed.to_vec()
        };
        if stream_plan.has_group() {
            let mut all: VecDeque<ScalarRow> = (stream_fetch)(&needed_slice, None)?.into();
            return Ok(Box::new(move || {
                if all.is_empty() {
                    return Ok(None);
                }
                let take = all.len().min(SEAM_IN_BATCH);
                Ok(Some(all.drain(..take).collect()))
            }));
        }
        let projected = select_branch_fields(stream_plan.clone(), &needed_slice)?;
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
    let has_skip_or_take = plan_has_skip_or_take(&base_plan);
    let fetch_source = source.clone();
    let fetch_plan = base_plan.clone();
    let fetch: AsyncLeafFn<'a> = Arc::new(move |needed, pushdown| {
        let source = fetch_source.clone();
        let base_plan = fetch_plan.clone();
        Box::pin(async move {
            let needed_slice = if needed.is_empty() {
                vec![FieldId(0)]
            } else {
                needed
            };
            let grouped_keys = group_key_fields(&base_plan);

            if let Some(batches) = pushdown {
                if !has_skip_or_take {
                    if batches.is_empty() {
                        return Ok(Vec::new());
                    }
                    let mut all = Vec::new();
                    for batch in batches {
                        if batch.filters.iter().any(|(_, vals)| vals.is_empty()) {
                            continue;
                        }
                        let filtered = apply_pushdown_filters(&base_plan, &batch.filters);
                        if let Some(ref gk) = grouped_keys {
                            let raw = source
                                .clone()
                                .fetch_async::<ScalarRow>(filtered, Fetch::All)
                                .await
                                .map_err(|e| SeamError::Branch(Box::new(e)))?;
                            all.extend(remap_grouped_rows(raw, gk, &needed_slice));
                        } else {
                            let projected = select_branch_fields(filtered, &needed_slice)?;
                            let raw = source
                                .clone()
                                .fetch_async::<ScalarRow>(projected.into(), Fetch::All)
                                .await
                                .map_err(|e| SeamError::Branch(Box::new(e)))?;
                            all.extend(raw);
                        }
                    }
                    return Ok(all);
                }
            }

            if let Some(ref gk) = grouped_keys {
                let raw = source
                    .fetch_async::<ScalarRow>(base_plan, Fetch::All)
                    .await
                    .map_err(|e| SeamError::Branch(Box::new(e)))?;
                Ok(remap_grouped_rows(raw, gk, &needed_slice))
            } else {
                let projected = select_branch_fields(base_plan, &needed_slice)?;
                source
                    .fetch_async::<ScalarRow>(projected.into(), Fetch::All)
                    .await
                    .map_err(|e| SeamError::Branch(Box::new(e)))
            }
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
            let needed_slice = if needed.is_empty() {
                vec![FieldId(0)]
            } else {
                needed
            };
            if base_plan.has_group() {
                let rows = (fetch)(needed_slice, None).await?;
                let out: Box<dyn AsyncChunkStream + 'a> = Box::new(VecChunkStream {
                    rows: rows.into(),
                });
                return Ok(out);
            }
            let projected = select_branch_fields(base_plan, &needed_slice)?;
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
    let has_skip_or_take = plan_has_skip_or_take(&base_plan);
    let fetch_source = source.clone();
    let fetch_plan = base_plan.clone();
    let fetch: AsyncLeafFn<'a> = Arc::new(move |needed, pushdown| {
        let sync_leaf = build_sync_leaf(fetch_source.clone(), fetch_plan.clone());
        let res = (sync_leaf.fetch)(&needed, pushdown.as_deref());
        Box::pin(ready(res))
    });

    let stream_source = source;
    let stream_plan = base_plan;
    let stream_fetch = Arc::clone(&fetch);
    let stream: AsyncStreamFn<'a> = Arc::new(move |needed| {
        let source = stream_source.clone();
        let base_plan = stream_plan.clone();
        let fetch = Arc::clone(&stream_fetch);
        Box::pin(async move {
            let needed_slice = if needed.is_empty() {
                vec![FieldId(0)]
            } else {
                needed
            };
            if base_plan.has_group() {
                let rows = (fetch)(needed_slice, None).await?;
                let out: Box<dyn AsyncChunkStream + 'a> = Box::new(VecChunkStream {
                    rows: rows.into(),
                });
                return Ok(out);
            }
            let projected = select_branch_fields(base_plan, &needed_slice)?;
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

/// Canonical hash/equality key for join equijoin tuples.
#[derive(Clone, Debug)]
struct JoinKey(Scalar);

impl PartialEq for JoinKey {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for JoinKey {}

impl Hash for JoinKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::mem::discriminant(&self.0).hash(state);
        match &self.0 {
            Scalar::Null => {}
            Scalar::Bool(b) => b.hash(state),
            Scalar::I64(n) => n.hash(state),
            Scalar::U64(n) => n.hash(state),
            Scalar::F64(r) => {
                let f = if r.0 == 0.0 { 0.0f64 } else { r.0 };
                f.to_bits().hash(state);
            }
            Scalar::Str(s) => s.hash(state),
            Scalar::Sym(s) => s.ord.hash(state),
            Scalar::Bytes(b) => b.hash(state),
            Scalar::Date(d) => d.hash(state),
            Scalar::Timestamp(t) => t.hash(state),
            Scalar::Uuid(u) => u.hash(state),
            Scalar::Decimal(d) => d.to_ordered_bytes().hash(state),
            Scalar::Vector(v) => v.hash(state),
            Scalar::List(_) | Scalar::Invalid(_) => {}
        }
    }
}

/// Builds disjoint `PushdownBatch` partitions across single or composite equijoin `key_pairs`.
///
/// Returns:
/// - `None` when `key_pairs` is empty (non-equijoin predicate).
/// - `Some(vec![])` when zero left rows have all non-null equijoin keys (zero right queries needed!).
/// - `Some(batches)` partitioning the highest-cardinality equijoin column into mutually disjoint
///   chunks of [`SEAM_IN_BATCH`] and attaching co-occurring `IN (...)` filters on every secondary
///   composite key column.
fn build_pushdown_batches(
    left_rows: &[Vec<Scalar>],
    key_pairs: &[(FieldId, FieldId)],
) -> Option<Vec<PushdownBatch>> {
    if key_pairs.is_empty() {
        return None;
    }
    let valid_rows: Vec<&Vec<Scalar>> = left_rows
        .iter()
        .filter(|row| {
            key_pairs
                .iter()
                .all(|&(l_fid, _)| !matches!(row[usize::from(l_fid.0)], Scalar::Null))
        })
        .collect();
    if valid_rows.is_empty() {
        return Some(Vec::new());
    }

    // Pick the equijoin column with the most distinct values to partition disjointly.
    let mut primary_idx = 0usize;
    let mut best_distinct = 0usize;
    let mut primary_values_by_col: Vec<Vec<Scalar>> = Vec::with_capacity(key_pairs.len());
    for &(l_fid, _) in key_pairs {
        let mut seen = HashSet::<JoinKey>::new();
        let mut vals = Vec::new();
        for row in &valid_rows {
            let v = &row[usize::from(l_fid.0)];
            if seen.insert(JoinKey(v.clone())) {
                vals.push(v.clone());
            }
        }
        if vals.len() > best_distinct {
            best_distinct = vals.len();
            primary_idx = primary_values_by_col.len();
        }
        primary_values_by_col.push(vals);
    }

    let primary_distinct = &primary_values_by_col[primary_idx];
    let (l_primary, r_primary) = key_pairs[primary_idx];
    let mut batches = Vec::with_capacity(primary_distinct.len().div_ceil(SEAM_IN_BATCH));

    for chunk in primary_distinct.chunks(SEAM_IN_BATCH) {
        let mut filters = Vec::with_capacity(key_pairs.len());
        filters.push((r_primary, chunk.to_vec()));

        if key_pairs.len() > 1 {
            let chunk_set: HashSet<JoinKey> =
                chunk.iter().cloned().map(JoinKey).collect();
            for (idx, &(l_sec, r_sec)) in key_pairs.iter().enumerate() {
                if idx == primary_idx {
                    continue;
                }
                let mut sec_seen = HashSet::<JoinKey>::new();
                let mut sec_vals = Vec::new();
                for row in &valid_rows {
                    if chunk_set.contains(&JoinKey(row[usize::from(l_primary.0)].clone())) {
                        let sv = &row[usize::from(l_sec.0)];
                        if sec_seen.insert(JoinKey(sv.clone())) {
                            sec_vals.push(sv.clone());
                        }
                    }
                }
                if !sec_vals.is_empty() && sec_vals.len() <= SEAM_IN_BATCH {
                    filters.push((r_sec, sec_vals));
                }
            }
        }
        batches.push(PushdownBatch { filters });
    }
    Some(batches)
}

fn collect_fields_from_expr(nodes: &[TypedNode], id: ExprId, out: &mut BTreeSet<u16>) {
    match &nodes[id.0 as usize].op {
        ExprNode::Field(fid) => {
            out.insert(fid.0);
        }
        other => {
            other.visit_children(|child| collect_fields_from_expr(nodes, child, out));
        }
    }
}

fn collect_needed_root_fields<T: Queryable>(
    plan: &LogicalPlan<T>,
    all_columns_if_unprojected: bool,
) -> BTreeSet<u16> {
    let mut fields = BTreeSet::new();
    let nodes = &plan.arena().nodes;
    for stage in plan.stages() {
        match stage {
            LogicalStage::Filter(id) => collect_fields_from_expr(nodes, *id, &mut fields),
            LogicalStage::Sort(keys) => {
                for k in keys {
                    collect_fields_from_expr(nodes, k.expr, &mut fields);
                }
            }
            LogicalStage::Group(spec) => {
                for &k in &spec.keys {
                    collect_fields_from_expr(nodes, k, &mut fields);
                }
                for slot in &spec.slots {
                    if let crate::ir::GroupSlot::Aggregate(op) = slot {
                        if let Some(expr) = op.expr() {
                            collect_fields_from_expr(nodes, expr, &mut fields);
                        }
                    }
                }
            }
            LogicalStage::Skip(_) | LogicalStage::Take(_) => {}
        }
    }
    for &p in plan.projections() {
        collect_fields_from_expr(nodes, p, &mut fields);
    }
    for op in plan.measures() {
        if let Some(expr) = op.expr() {
            collect_fields_from_expr(nodes, expr, &mut fields);
        }
    }
    if all_columns_if_unprojected && plan.projections().is_empty() && plan.measures().is_empty() {
        for i in 0..T::LEAVES {
            fields.insert(i as u16);
        }
    }
    fields
}

fn expand_pruned_row(pruned: ScalarRow, needed: &[FieldId], width: usize) -> Vec<Scalar> {
    let mut full = vec![Scalar::Null; width];
    for (&fid, val) in needed.iter().zip(pruned.0) {
        if let Some(slot) = full.get_mut(usize::from(fid.0)) {
            *slot = val;
        }
    }
    full
}

fn shrink_expanded_row(full: &[Scalar], needed: &[FieldId]) -> ScalarRow {
    ScalarRow(
        needed
            .iter()
            .map(|fid| full.get(usize::from(fid.0)).cloned().unwrap_or(Scalar::Null))
            .collect(),
    )
}

fn branch_needed_fields(
    root_needed: &BTreeSet<u16>,
    offset: usize,
    width: usize,
    extra_keys: &[FieldId],
) -> Vec<FieldId> {
    let mut set = BTreeSet::new();
    for &fid in extra_keys {
        set.insert(fid.0);
    }
    for &global_idx in root_needed {
        let g = usize::from(global_idx);
        if g >= offset && g < offset + width {
            set.insert((g - offset) as u16);
        }
    }
    if set.is_empty() && width > 0 {
        set.insert(0);
    }
    set.into_iter().map(FieldId).collect()
}

fn hash_join_step(
    left_rows: Vec<Vec<Scalar>>,
    right_rows: Vec<Vec<Scalar>>,
    left_width: usize,
    right_width: usize,
    is_left_join: bool,
    on: &JoinExpression,
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    if let Ok(key_pairs) = on.equality_key_pairs(left_width) {
        let mut right_index: HashMap<Vec<JoinKey>, Vec<usize>> =
            HashMap::with_capacity(right_rows.len());
        for (r_idx, r_row) in right_rows.iter().enumerate() {
            let mut key = Vec::with_capacity(key_pairs.len());
            let mut valid = true;
            for &(_, r_fid) in &key_pairs {
                let v = r_row[usize::from(r_fid.0)].clone().checked()?;
                if matches!(v, Scalar::Null) {
                    valid = false;
                    break;
                }
                key.push(JoinKey(v));
            }
            if valid {
                right_index.entry(key).or_default().push(r_idx);
            }
        }

        let mut out = Vec::new();
        for l_row in left_rows {
            let mut key = Vec::with_capacity(key_pairs.len());
            let mut valid = true;
            for &(l_fid, _) in &key_pairs {
                let v = l_row[usize::from(l_fid.0)].clone().checked()?;
                if matches!(v, Scalar::Null) {
                    valid = false;
                    break;
                }
                key.push(JoinKey(v));
            }
            if valid {
                if let Some(matches) = right_index.get(&key) {
                    for &r_idx in matches {
                        let mut combined = Vec::with_capacity(left_width + right_width);
                        combined.extend_from_slice(&l_row);
                        combined.extend_from_slice(&right_rows[r_idx]);
                        out.push(combined);
                    }
                    continue;
                }
            }
            if is_left_join {
                let mut combined = Vec::with_capacity(left_width + right_width);
                combined.extend(l_row);
                combined.resize(left_width + right_width, Scalar::Null);
                out.push(combined);
            }
        }
        return Ok(out);
    }

    // Fallback: general predicate nested-loop join.
    let mut out = Vec::new();
    for l_row in left_rows {
        let mut matched = false;
        for r_row in &right_rows {
            let mut combined = Vec::with_capacity(left_width + right_width);
            combined.extend_from_slice(&l_row);
            combined.extend_from_slice(r_row);
            let keep = eval_fields(&on.arena.nodes, &on.arena.params, on.root, &|fid| {
                combined[usize::from(fid.0)].clone()
            })? == Scalar::Bool(true);
            if keep {
                matched = true;
                out.push(combined);
            }
        }
        if !matched && is_left_join {
            let mut combined = Vec::with_capacity(left_width + right_width);
            combined.extend(l_row);
            combined.resize(left_width + right_width, Scalar::Null);
            out.push(combined);
        }
    }
    Ok(out)
}

fn semi_join_step(
    left_rows: Vec<Vec<Scalar>>,
    right_rows: Vec<Vec<Scalar>>,
    left_width: usize,
    on: &JoinExpression,
    presence: bool,
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    if let Ok(key_pairs) = on.equality_key_pairs(left_width) {
        let mut right_keys: HashSet<Vec<JoinKey>> = HashSet::with_capacity(right_rows.len());
        for r_row in &right_rows {
            let mut key = Vec::with_capacity(key_pairs.len());
            let mut valid = true;
            for &(_, r_fid) in &key_pairs {
                let v = r_row[usize::from(r_fid.0)].clone().checked()?;
                if matches!(v, Scalar::Null) {
                    valid = false;
                    break;
                }
                key.push(JoinKey(v));
            }
            if valid {
                right_keys.insert(key);
            }
        }

        let mut out = Vec::with_capacity(left_rows.len());
        for l_row in left_rows {
            let mut key = Vec::with_capacity(key_pairs.len());
            let mut valid = true;
            for &(l_fid, _) in &key_pairs {
                let v = l_row[usize::from(l_fid.0)].clone().checked()?;
                if matches!(v, Scalar::Null) {
                    valid = false;
                    break;
                }
                key.push(JoinKey(v));
            }
            let matched = valid && right_keys.contains(&key);
            if matched == presence {
                out.push(l_row);
            }
        }
        return Ok(out);
    }

    let mut out = Vec::with_capacity(left_rows.len());
    for l_row in left_rows {
        let mut matched = false;
        for r_row in &right_rows {
            let keep = eval_fields(&on.arena.nodes, &on.arena.params, on.root, &|fid| {
                let idx = usize::from(fid.0);
                if idx < left_width {
                    l_row[idx].clone()
                } else {
                    r_row[idx - left_width].clone()
                }
            })? == Scalar::Bool(true);
            if keep {
                matched = true;
                break;
            }
        }
        if matched == presence {
            out.push(l_row);
        }
    }
    Ok(out)
}

// ============================================================================
// Cross-source RelationshipBackend (`.has`, `.lacks`, `.with`, `.without`, `.having`)
// ============================================================================

fn split_semi_needed_fields(
    left_width: usize,
    right_width: usize,
    on: &JoinExpression,
    caller_needed: &[FieldId],
    post_needed: &BTreeSet<u16>,
) -> (Vec<FieldId>, Vec<FieldId>) {
    let mut on_fields = BTreeSet::new();
    collect_fields_from_expr(&on.arena.nodes, on.root, &mut on_fields);

    let mut left_set = BTreeSet::new();
    for &fid in caller_needed {
        left_set.insert(fid.0);
    }
    for &fid in post_needed {
        left_set.insert(fid);
    }
    for &g in &on_fields {
        if usize::from(g) < left_width {
            left_set.insert(g);
        }
    }
    if left_set.is_empty() && left_width > 0 {
        left_set.insert(0);
    }

    let right_needed = branch_needed_fields(&on_fields, left_width, right_width, &[]);
    (
        left_set.into_iter().map(FieldId).collect(),
        right_needed,
    )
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
                let has_skip_or_take =
                    left_leaf.has_skip_or_take || plan_has_skip_or_take(&post_plan);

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
                    let post_needed = collect_needed_root_fields(&fetch_post, false);
                    let (left_needed, right_needed) = split_semi_needed_fields(
                        fetch_left.width,
                        fetch_right.width,
                        on_expr,
                        caller_needed,
                        &post_needed,
                    );

                    let forward_pushdown = if plan_has_skip_or_take(&fetch_post) {
                        None
                    } else {
                        caller_pushdown
                    };
                    let left_pruned = (fetch_left.fetch)(&left_needed, forward_pushdown)?;
                    if left_pruned.is_empty() {
                        return Ok(Vec::new());
                    }
                    let left_rows: Vec<Vec<Scalar>> = left_pruned
                        .into_iter()
                        .map(|r| expand_pruned_row(r, &left_needed, fetch_left.width))
                        .collect();

                    let key_pairs = on_expr.equality_key_pairs(fetch_left.width).ok();
                    let pushdown = if !fetch_right.has_skip_or_take {
                        key_pairs
                            .as_deref()
                            .and_then(|kp| build_pushdown_batches(&left_rows, kp))
                    } else {
                        None
                    };
                    let right_pruned =
                        (fetch_right.fetch)(&right_needed, pushdown.as_deref())?;
                    let right_rows: Vec<Vec<Scalar>> = right_pruned
                        .into_iter()
                        .map(|r| expand_pruned_row(r, &right_needed, fetch_right.width))
                        .collect();

                    let filtered_left = semi_join_step(
                        left_rows,
                        right_rows,
                        fetch_left.width,
                        on_expr,
                        presence,
                    )?;
                    let (_, post_rows) =
                        eval_scalar_stages(&fetch_post, filtered_left, Fetch::All)?;
                    Ok(post_rows
                        .into_iter()
                        .map(|r| shrink_expanded_row(&r, caller_needed))
                        .collect())
                });

                let stream_left = left_leaf;
                let stream_right = right_leaf;
                let stream_on = on_res;
                let stream_post = post_plan;
                let fallback_fetch = Arc::clone(&fetch);
                let stream: SyncStreamFn<'a> = Arc::new(move |caller_needed| {
                    let needed_vec = caller_needed.to_vec();
                    if plan_needs_barrier(&stream_post) {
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
                        Ok(expr) => expr.clone(),
                        Err(err) => return Err(SeamError::Eval(err.clone())),
                    };
                    stream_post.validate()?;
                    let post_needed = collect_needed_root_fields(&stream_post, false);
                    let (left_needed, right_needed) = split_semi_needed_fields(
                        stream_left.width,
                        stream_right.width,
                        &on_expr,
                        &needed_vec,
                        &post_needed,
                    );
                    let mut left_pull = (stream_left.stream)(&left_needed)?;
                    let right_leaf = stream_right.clone();
                    let left_width = stream_left.width;
                    let right_width = right_leaf.width;
                    let mut stage_stepper = StreamingPostStages::new(&stream_post);
                    let post_for_chunk = stream_post.clone();

                    Ok(Box::new(move || {
                        if stage_stepper.exhausted() {
                            return Ok(None);
                        }
                        loop {
                            let Some(left_chunk) = left_pull()? else {
                                return Ok(None);
                            };
                            let left_rows: Vec<Vec<Scalar>> = left_chunk
                                .into_iter()
                                .map(|r| expand_pruned_row(r, &left_needed, left_width))
                                .collect();
                            let key_pairs = on_expr.equality_key_pairs(left_width).ok();
                            let pushdown = if !right_leaf.has_skip_or_take {
                                key_pairs
                                    .as_deref()
                                    .and_then(|kp| build_pushdown_batches(&left_rows, kp))
                            } else {
                                None
                            };
                            let right_pruned =
                                (right_leaf.fetch)(&right_needed, pushdown.as_deref())?;
                            let right_rows: Vec<Vec<Scalar>> = right_pruned
                                .into_iter()
                                .map(|r| expand_pruned_row(r, &right_needed, right_width))
                                .collect();
                            let kept = semi_join_step(
                                left_rows,
                                right_rows,
                                left_width,
                                &on_expr,
                                presence,
                            )?;
                            let stepped = stage_stepper.step_batch(&post_for_chunk, kept)?;
                            if !stepped.is_empty() {
                                return Ok(Some(
                                    stepped
                                        .into_iter()
                                        .map(|r| shrink_expanded_row(&r, &needed_vec))
                                        .collect(),
                                ));
                            }
                            if stage_stepper.exhausted() {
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
    right_width: usize,
    left_needed: Vec<FieldId>,
    right_needed: Vec<FieldId>,
    caller_needed: Vec<FieldId>,
    on_expr: JoinExpression,
    presence: bool,
    post_plan: LogicalPlan<T>,
    stepper: StreamingPostStages,
}

impl<'a, T: Queryable + 'a> AsyncChunkStream for SemiAsyncChunkStream<'a, T> {
    fn next_chunk<'c>(
        &'c mut self,
    ) -> LocalBoxFuture<'c, Result<Option<Vec<ScalarRow>>, SeamError>> {
        if self.stepper.exhausted() {
            return Box::pin(ready(Ok(None)));
        }
        Box::pin(async move {
            loop {
                let Some(left_chunk) = self.left_stream.next_chunk().await? else {
                    return Ok(None);
                };
                let left_rows: Vec<Vec<Scalar>> = left_chunk
                    .into_iter()
                    .map(|r| expand_pruned_row(r, &self.left_needed, self.left_width))
                    .collect();
                let key_pairs = self.on_expr.equality_key_pairs(self.left_width).ok();
                let pushdown = if !self.right_leaf.has_skip_or_take {
                    key_pairs
                        .as_deref()
                        .and_then(|kp| build_pushdown_batches(&left_rows, kp))
                } else {
                    None
                };
                let right_pruned =
                    (self.right_leaf.fetch)(self.right_needed.clone(), pushdown).await?;
                let right_rows: Vec<Vec<Scalar>> = right_pruned
                    .into_iter()
                    .map(|r| expand_pruned_row(r, &self.right_needed, self.right_width))
                    .collect();
                let kept = semi_join_step(
                    left_rows,
                    right_rows,
                    self.left_width,
                    &self.on_expr,
                    self.presence,
                )?;
                let stepped = self.stepper.step_batch(&self.post_plan, kept)?;
                if !stepped.is_empty() {
                    return Ok(Some(
                        stepped
                            .into_iter()
                            .map(|r| shrink_expanded_row(&r, &self.caller_needed))
                            .collect(),
                    ));
                }
                if self.stepper.exhausted() {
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
                let has_skip_or_take =
                    left_leaf.has_skip_or_take || plan_has_skip_or_take(&post_plan);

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
                        let post_needed = collect_needed_root_fields(&post_plan, false);
                        let (left_needed, right_needed) = split_semi_needed_fields(
                            left_leaf.width,
                            right_leaf.width,
                            on_expr,
                            &caller_needed,
                            &post_needed,
                        );
                        let forward_pushdown = if plan_has_skip_or_take(&post_plan) {
                            None
                        } else {
                            caller_pushdown
                        };
                        let left_pruned =
                            (left_leaf.fetch)(left_needed.clone(), forward_pushdown).await?;
                        if left_pruned.is_empty() {
                            return Ok(Vec::new());
                        }
                        let left_rows: Vec<Vec<Scalar>> = left_pruned
                            .into_iter()
                            .map(|r| expand_pruned_row(r, &left_needed, left_leaf.width))
                            .collect();

                        let key_pairs = on_expr.equality_key_pairs(left_leaf.width).ok();
                        let pushdown = if !right_leaf.has_skip_or_take {
                            key_pairs
                                .as_deref()
                                .and_then(|kp| build_pushdown_batches(&left_rows, kp))
                        } else {
                            None
                        };
                        let right_pruned =
                            (right_leaf.fetch)(right_needed.clone(), pushdown).await?;
                        let right_rows: Vec<Vec<Scalar>> = right_pruned
                            .into_iter()
                            .map(|r| expand_pruned_row(r, &right_needed, right_leaf.width))
                            .collect();

                        let filtered_left = semi_join_step(
                            left_rows,
                            right_rows,
                            left_leaf.width,
                            on_expr,
                            presence,
                        )?;
                        let (_, post_rows) =
                            eval_scalar_stages(&post_plan, filtered_left, Fetch::All)?;
                        Ok(post_rows
                            .into_iter()
                            .map(|r| shrink_expanded_row(&r, &caller_needed))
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
                        if plan_needs_barrier(&post_plan) {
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
                        let post_needed = collect_needed_root_fields(&post_plan, false);
                        let (left_needed, right_needed) = split_semi_needed_fields(
                            left_leaf.width,
                            right_leaf.width,
                            &on_expr,
                            &caller_needed,
                            &post_needed,
                        );
                        let left_stream = (left_leaf.stream)(left_needed.clone()).await?;
                        let stepper = StreamingPostStages::new(&post_plan);
                        let out: Box<dyn AsyncChunkStream + 'a> =
                            Box::new(SemiAsyncChunkStream {
                                left_stream,
                                left_width: left_leaf.width,
                                right_width: right_leaf.width,
                                right_leaf,
                                left_needed,
                                right_needed,
                                caller_needed,
                                on_expr,
                                presence,
                                post_plan,
                                stepper,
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

fn collect_tree_needed_fields<B>(tree: &JoinTree<B>, root_needed: &mut BTreeSet<u16>) {
    match tree {
        JoinTree::Source(_) | JoinTree::Invalid(_) => {}
        JoinTree::Filter(inner, expr) => {
            collect_tree_needed_fields(inner, root_needed);
            collect_fields_from_expr(&expr.arena.nodes, expr.root, root_needed);
        }
        JoinTree::Inner { left, on, .. } | JoinTree::Left { left, on, .. } => {
            collect_tree_needed_fields(left, root_needed);
            collect_fields_from_expr(&on.arena.nodes, on.root, root_needed);
        }
    }
}

fn eval_tree_sync(
    tree: &JoinTree<SeamSyncBackend<'_>>,
    root_needed: &BTreeSet<u16>,
) -> Result<(Vec<Vec<Scalar>>, usize), SeamError> {
    match tree {
        JoinTree::Invalid(err) => Err(SeamError::Eval(err.clone())),
        JoinTree::Source(leaf) => {
            let needed = branch_needed_fields(root_needed, 0, leaf.width, &[]);
            let pruned = (leaf.fetch)(&needed, None)?;
            let rows = pruned
                .into_iter()
                .map(|r| expand_pruned_row(r, &needed, leaf.width))
                .collect();
            Ok((rows, leaf.width))
        }
        JoinTree::Filter(inner, expr) => {
            let (rows, width) = eval_tree_sync(inner, root_needed)?;
            let mut kept = Vec::with_capacity(rows.len());
            for row in rows {
                let ok = eval_fields(&expr.arena.nodes, &expr.arena.params, expr.root, &|fid| {
                    row[usize::from(fid.0)].clone()
                })? == Scalar::Bool(true);
                if ok {
                    kept.push(row);
                }
            }
            Ok((kept, width))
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
            let (left_rows, _) = eval_tree_sync(left, root_needed)?;
            let right_width = right.width;

            if left_rows.is_empty() && !is_left_join {
                return Ok((Vec::new(), left_width + right_width));
            }

            let key_pairs = on.equality_key_pairs(*left_width).ok();
            let extra_right_keys: Vec<FieldId> = key_pairs
                .as_ref()
                .map(|kp| kp.iter().map(|&(_, r)| r).collect())
                .unwrap_or_default();
            let needed_right =
                branch_needed_fields(root_needed, *left_width, right_width, &extra_right_keys);

            let pushdown = if !right.has_skip_or_take {
                key_pairs
                    .as_deref()
                    .and_then(|kp| build_pushdown_batches(&left_rows, kp))
            } else {
                None
            };

            let right_pruned = (right.fetch)(&needed_right, pushdown.as_deref())?;
            let right_rows: Vec<Vec<Scalar>> = right_pruned
                .into_iter()
                .map(|r| expand_pruned_row(r, &needed_right, right_width))
                .collect();

            let joined = hash_join_step(
                left_rows,
                right_rows,
                *left_width,
                right_width,
                is_left_join,
                on,
            )?;
            Ok((joined, left_width + right_width))
        }
    }
}

fn eval_tree_async_checked<'a>(
    tree: JoinTree<SeamAsyncBackend<'a>>,
    root_needed: Arc<BTreeSet<u16>>,
) -> BoxFuture<'a, Result<(Vec<Vec<Scalar>>, usize), SeamError>> {
    Box::pin(async move {
        let is_left_join = matches!(tree, JoinTree::Left { .. });
        match tree {
            JoinTree::Invalid(err) => Err(SeamError::Eval(err)),
            JoinTree::Source(leaf) => {
                let needed = branch_needed_fields(&root_needed, 0, leaf.width, &[]);
                let pruned = (leaf.fetch)(needed.clone(), None).await?;
                let rows = pruned
                    .into_iter()
                    .map(|r| expand_pruned_row(r, &needed, leaf.width))
                    .collect();
                Ok((rows, leaf.width))
            }
            JoinTree::Filter(inner, expr) => {
                let (rows, width) = eval_tree_async_checked(*inner, root_needed).await?;
                let mut kept = Vec::with_capacity(rows.len());
                for row in rows {
                    let ok =
                        eval_fields(&expr.arena.nodes, &expr.arena.params, expr.root, &|fid| {
                            row[usize::from(fid.0)].clone()
                        })? == Scalar::Bool(true);
                    if ok {
                        kept.push(row);
                    }
                }
                Ok((kept, width))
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
                let (left_rows, _) =
                    eval_tree_async_checked(*left, Arc::clone(&root_needed)).await?;
                let right_width = right.width;

                if left_rows.is_empty() && !is_left_join {
                    return Ok((Vec::new(), left_width + right_width));
                }

                let key_pairs = on.equality_key_pairs(left_width).ok();
                let extra_right_keys: Vec<FieldId> = key_pairs
                    .as_ref()
                    .map(|kp| kp.iter().map(|&(_, r)| r).collect())
                    .unwrap_or_default();
                let needed_right = branch_needed_fields(
                    &root_needed,
                    left_width,
                    right_width,
                    &extra_right_keys,
                );

                let pushdown = if !right.has_skip_or_take {
                    key_pairs
                        .as_deref()
                        .and_then(|kp| build_pushdown_batches(&left_rows, kp))
                } else {
                    None
                };

                let right_pruned = (right.fetch)(needed_right.clone(), pushdown).await?;
                let right_rows: Vec<Vec<Scalar>> = right_pruned
                    .into_iter()
                    .map(|r| expand_pruned_row(r, &needed_right, right_width))
                    .collect();

                let joined = hash_join_step(
                    left_rows,
                    right_rows,
                    left_width,
                    right_width,
                    is_left_join,
                    &on,
                )?;
                Ok((joined, left_width + right_width))
            }
        }
    })
}

// ============================================================================
// Chunk-streamed JoinTree execution (`Rows` / `Pages` bounded-memory cursors)
// ============================================================================

type SyncExpandedChunkPull<'a> = Box<dyn FnMut() -> Result<Option<Vec<Vec<Scalar>>>, SeamError> + 'a>;

fn open_tree_stream_sync<'a>(
    tree: &JoinTree<SeamSyncBackend<'a>>,
    root_needed: &BTreeSet<u16>,
) -> Result<SyncExpandedChunkPull<'a>, SeamError> {
    match tree {
        JoinTree::Invalid(err) => Err(SeamError::Eval(err.clone())),
        JoinTree::Source(leaf) => {
            let needed = branch_needed_fields(root_needed, 0, leaf.width, &[]);
            let width = leaf.width;
            let mut pull = (leaf.stream)(&needed)?;
            Ok(Box::new(move || {
                let Some(chunk) = pull()? else {
                    return Ok(None);
                };
                Ok(Some(
                    chunk
                        .into_iter()
                        .map(|r| expand_pruned_row(r, &needed, width))
                        .collect(),
                ))
            }))
        }
        JoinTree::Filter(inner, expr) => {
            let mut inner_pull = open_tree_stream_sync(inner, root_needed)?;
            let expr = expr.clone();
            Ok(Box::new(move || loop {
                let Some(chunk) = inner_pull()? else {
                    return Ok(None);
                };
                let mut kept = Vec::with_capacity(chunk.len());
                for row in chunk {
                    let ok = eval_fields(
                        &expr.arena.nodes,
                        &expr.arena.params,
                        expr.root,
                        &|fid| row[usize::from(fid.0)].clone(),
                    )? == Scalar::Bool(true);
                    if ok {
                        kept.push(row);
                    }
                }
                if !kept.is_empty() {
                    return Ok(Some(kept));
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
            let on = on.clone();
            let left_width = *left_width;
            let right_width = right.width;
            let key_pairs = on.equality_key_pairs(left_width).ok();
            let extra_right_keys: Vec<FieldId> = key_pairs
                .as_ref()
                .map(|kp| kp.iter().map(|&(_, r)| r).collect())
                .unwrap_or_default();
            let needed_right =
                branch_needed_fields(root_needed, left_width, right_width, &extra_right_keys);

            // If right has a pre-join Skip/Take window or non-equijoin predicate, cache right once
            // across chunks; otherwise batch-probe right per left chunk via `IN (...)`!
            let can_probe_per_chunk = !right.has_skip_or_take && key_pairs.is_some();
            let mut cached_right: Option<Vec<Vec<Scalar>>> = None;

            Ok(Box::new(move || loop {
                let Some(left_chunk) = left_pull()? else {
                    return Ok(None);
                };
                if left_chunk.is_empty() {
                    continue;
                }
                let joined = if can_probe_per_chunk {
                    let pushdown = key_pairs
                        .as_deref()
                        .and_then(|kp| build_pushdown_batches(&left_chunk, kp));
                    let right_pruned = (right.fetch)(&needed_right, pushdown.as_deref())?;
                    let right_rows: Vec<Vec<Scalar>> = right_pruned
                        .into_iter()
                        .map(|r| expand_pruned_row(r, &needed_right, right_width))
                        .collect();
                    hash_join_step(
                        left_chunk,
                        right_rows,
                        left_width,
                        right_width,
                        is_left_join,
                        &on,
                    )?
                } else {
                    let right_rows = match &cached_right {
                        Some(r) => r.clone(),
                        None => {
                            let pruned = (right.fetch)(&needed_right, None)?;
                            let rows: Vec<Vec<Scalar>> = pruned
                                .into_iter()
                                .map(|r| expand_pruned_row(r, &needed_right, right_width))
                                .collect();
                            cached_right = Some(rows.clone());
                            rows
                        }
                    };
                    hash_join_step(
                        left_chunk,
                        right_rows,
                        left_width,
                        right_width,
                        is_left_join,
                        &on,
                    )?
                };
                if !joined.is_empty() {
                    return Ok(Some(joined));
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
            Ok(Some(
                chunk
                    .into_iter()
                    .map(|r| expand_pruned_row(r, &self.needed, self.width))
                    .collect(),
            ))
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
                let mut kept = Vec::with_capacity(chunk.len());
                for row in chunk {
                    let ok = eval_fields(
                        &self.expr.arena.nodes,
                        &self.expr.arena.params,
                        self.expr.root,
                        &|fid| row[usize::from(fid.0)].clone(),
                    )? == Scalar::Bool(true);
                    if ok {
                        kept.push(row);
                    }
                }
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
    on: JoinExpression,
    left_width: usize,
    right_width: usize,
    is_left_join: bool,
    key_pairs: Option<Vec<(FieldId, FieldId)>>,
    needed_right: Vec<FieldId>,
    can_probe_per_chunk: bool,
    cached_right: Option<Vec<Vec<Scalar>>>,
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
                let joined = if self.can_probe_per_chunk {
                    let pushdown = self
                        .key_pairs
                        .as_deref()
                        .and_then(|kp| build_pushdown_batches(&left_chunk, kp));
                    let right_pruned =
                        (self.right.fetch)(self.needed_right.clone(), pushdown).await?;
                    let right_rows: Vec<Vec<Scalar>> = right_pruned
                        .into_iter()
                        .map(|r| expand_pruned_row(r, &self.needed_right, self.right_width))
                        .collect();
                    hash_join_step(
                        left_chunk,
                        right_rows,
                        self.left_width,
                        self.right_width,
                        self.is_left_join,
                        &self.on,
                    )?
                } else {
                    let right_rows = match &self.cached_right {
                        Some(r) => r.clone(),
                        None => {
                            let pruned =
                                (self.right.fetch)(self.needed_right.clone(), None).await?;
                            let rows: Vec<Vec<Scalar>> = pruned
                                .into_iter()
                                .map(|r| expand_pruned_row(r, &self.needed_right, self.right_width))
                                .collect();
                            self.cached_right = Some(rows.clone());
                            rows
                        }
                    };
                    hash_join_step(
                        left_chunk,
                        right_rows,
                        self.left_width,
                        self.right_width,
                        self.is_left_join,
                        &self.on,
                    )?
                };
                if !joined.is_empty() {
                    return Ok(Some(joined));
                }
            }
        })
    }
}

fn open_tree_stream_async<'a>(
    tree: JoinTree<SeamAsyncBackend<'a>>,
    root_needed: Arc<BTreeSet<u16>>,
) -> LocalBoxFuture<'a, Result<Box<dyn AsyncExpandedChunkStream + 'a>, SeamError>> {
    Box::pin(async move {
        let is_left_join = matches!(tree, JoinTree::Left { .. });
        match tree {
            JoinTree::Invalid(err) => Err(SeamError::Eval(err)),
            JoinTree::Source(leaf) => {
                let needed = branch_needed_fields(&root_needed, 0, leaf.width, &[]);
                let inner = (leaf.stream)(needed.clone()).await?;
                let out: Box<dyn AsyncExpandedChunkStream + 'a> =
                    Box::new(LeafExpandedAsyncStream {
                        inner,
                        needed,
                        width: leaf.width,
                    });
                Ok(out)
            }
            JoinTree::Filter(inner, expr) => {
                let inner_stream = open_tree_stream_async(*inner, root_needed).await?;
                let out: Box<dyn AsyncExpandedChunkStream + 'a> =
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
                let left_stream =
                    open_tree_stream_async(*left, Arc::clone(&root_needed)).await?;
                let right_width = right.width;
                let key_pairs = on.equality_key_pairs(left_width).ok();
                let extra_right_keys: Vec<FieldId> = key_pairs
                    .as_ref()
                    .map(|kp| kp.iter().map(|&(_, r)| r).collect())
                    .unwrap_or_default();
                let needed_right = branch_needed_fields(
                    &root_needed,
                    left_width,
                    right_width,
                    &extra_right_keys,
                );
                let can_probe_per_chunk = !right.has_skip_or_take && key_pairs.is_some();
                let out: Box<dyn AsyncExpandedChunkStream + 'a> =
                    Box::new(JoinExpandedAsyncStream {
                        left: left_stream,
                        right,
                        on,
                        left_width,
                        right_width,
                        is_left_join,
                        key_pairs,
                        needed_right,
                        can_probe_per_chunk,
                        cached_right: None,
                    });
                Ok(out)
            }
        }
    })
}

/// Stateful row-by-row evaluator for barrier-free post-join stages (`Filter`, `Skip`, `Take`).
enum StreamStepOp {
    Filter(ExprId),
    Skip(usize),
    Take(usize),
}

struct StreamingPostStages {
    ops: Vec<StreamStepOp>,
    done: bool,
}

impl StreamingPostStages {
    fn new<T: Queryable>(plan: &LogicalPlan<T>) -> Self {
        let mut ops = Vec::with_capacity(plan.stages().len());
        let mut done = false;
        for stage in plan.stages() {
            match stage {
                LogicalStage::Filter(id) => ops.push(StreamStepOp::Filter(*id)),
                LogicalStage::Skip(n) => ops.push(StreamStepOp::Skip(*n)),
                LogicalStage::Take(n) => {
                    if *n == 0 {
                        done = true;
                    }
                    ops.push(StreamStepOp::Take(*n));
                }
                LogicalStage::Sort(_) | LogicalStage::Group(_) => {
                    unreachable!("StreamingPostStages requires !plan_needs_barrier")
                }
            }
        }
        Self { ops, done }
    }

    fn exhausted(&self) -> bool {
        self.done
    }

    fn step_batch<T: Queryable>(
        &mut self,
        plan: &LogicalPlan<T>,
        rows: Vec<Vec<Scalar>>,
    ) -> Result<Vec<Vec<Scalar>>, EvalError> {
        if self.done {
            return Ok(Vec::new());
        }
        let nodes = &plan.arena().nodes;
        let params = &plan.arena().params;
        let mut out = Vec::new();

        'rows: for row in rows {
            for idx in 0..self.ops.len() {
                match &mut self.ops[idx] {
                    StreamStepOp::Filter(id) => {
                        let keep =
                            eval_fields(nodes, params, *id, &|fid| row[usize::from(fid.0)].clone())?
                                == Scalar::Bool(true);
                        if !keep {
                            continue 'rows;
                        }
                    }
                    StreamStepOp::Skip(rem) => {
                        if *rem > 0 {
                            *rem -= 1;
                            continue 'rows;
                        }
                    }
                    StreamStepOp::Take(rem) => {
                        if *rem == 0 {
                            self.done = true;
                            continue 'rows;
                        }
                        *rem -= 1;
                        if *rem == 0 {
                            // Check whether all earlier stages are purely Take(0) or whether this
                            // was the final row allowed through this Take stage.
                            let no_earlier_changeable = true;
                            if no_earlier_changeable && idx + 1 == self.ops.len() {
                                out.push(row);
                                self.done = true;
                                break 'rows;
                            }
                        }
                    }
                }
            }
            out.push(row);
            if self.ops.iter().any(|op| matches!(op, StreamStepOp::Take(0))) {
                self.done = true;
                break;
            }
        }
        Ok(out)
    }
}

// ============================================================================
// Post-join eager stage evaluation & projection decoding
// ============================================================================

fn eval_scalar_stages<T: Queryable>(
    plan: &LogicalPlan<T>,
    mut rows: Vec<Vec<Scalar>>,
    fetch: Fetch,
) -> Result<(Option<u16>, Vec<Vec<Scalar>>), EvalError> {
    plan.validate()?;
    let nodes = &plan.arena().nodes;
    let params = &plan.arena().params;
    let stages = plan.stages();
    let limit = match fetch {
        Fetch::First => 1,
        Fetch::All => usize::MAX,
    };

    if let Some(first_group_idx) = stages
        .iter()
        .position(|s| matches!(s, LogicalStage::Group(_)))
    {
        rows = eval_ungrouped_stages(nodes, params, &stages[..first_group_idx], rows, usize::MAX)?;
        let LogicalStage::Group(spec) = &stages[first_group_idx] else {
            unreachable!()
        };
        let mut fold = GroupFold::new(nodes, params, spec);
        for row in &rows {
            fold.observe_field_row(row)?;
        }
        let grouped = fold.finish()?;
        let (active_gen, out) = eval_post_group_stages(
            nodes,
            params,
            &stages[first_group_idx + 1..],
            spec.generation,
            grouped,
            limit,
        )?;
        Ok((Some(active_gen), out))
    } else {
        let out = eval_ungrouped_stages(nodes, params, stages, rows, limit)?;
        Ok((None, out))
    }
}

fn eval_ungrouped_stages(
    nodes: &[TypedNode],
    params: &[Scalar],
    stages: &[LogicalStage],
    mut rows: Vec<Vec<Scalar>>,
    limit: usize,
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    let mut selection = crate::collections::prepared::RowSelection::default();
    let check = |id: &ExprId, row: &Vec<Scalar>| {
        eval_fields(nodes, params, *id, &|fid| row[usize::from(fid.0)].clone())
            .map(|v| v == Scalar::Bool(true))
    };
    for stage in stages {
        match stage {
            LogicalStage::Filter(id) => selection.filter(*id),
            LogicalStage::Skip(n) => selection.skip(*n),
            LogicalStage::Take(n) => selection.take(*n),
            LogicalStage::Sort(keys) => {
                rows = std::mem::take(&mut selection).apply(rows, check)?;
                sort_ungrouped_rows(&mut rows, nodes, params, keys)?;
            }
            LogicalStage::Group(_) => unreachable!("handled by eval_scalar_stages"),
        }
    }
    if limit != usize::MAX {
        selection.take(limit);
    }
    selection.apply(rows, check)
}

fn sort_ungrouped_rows(
    rows: &mut Vec<Vec<Scalar>>,
    nodes: &[TypedNode],
    params: &[Scalar],
    keys: &[SortSpec],
) -> Result<(), EvalError> {
    let mut keyed: Vec<(Vec<Scalar>, Vec<Scalar>)> = Vec::with_capacity(rows.len());
    for row in rows.drain(..) {
        let mut ks = Vec::with_capacity(keys.len());
        for k in keys {
            ks.push(eval_fields(nodes, params, k.expr, &|fid| {
                row[usize::from(fid.0)].clone()
            })?);
        }
        keyed.push((ks, row));
    }
    keyed.sort_by(|(ka, _), (kb, _)| {
        for (idx, k) in keys.iter().enumerate() {
            let ord = crate::ir::cmp_for_sort(&ka[idx], &kb[idx]);
            if ord != std::cmp::Ordering::Equal {
                return match k.dir {
                    crate::ir::SortDir::Asc => ord,
                    crate::ir::SortDir::Desc => ord.reverse(),
                };
            }
        }
        std::cmp::Ordering::Equal
    });
    rows.extend(keyed.into_iter().map(|(_, r)| r));
    Ok(())
}

fn decode_one_projected<T: Queryable, Out: FromRow>(
    plan: &LogicalPlan<T>,
    active_gen: Option<u16>,
    row: Vec<Scalar>,
) -> Result<Out, SeamError> {
    let nodes = &plan.arena().nodes;
    let params = &plan.arena().params;
    let projections = plan.projections();
    let scalars = if projections.is_empty() {
        row
    } else {
        let mut vals = Vec::with_capacity(projections.len());
        for &expr in projections {
            let val = match active_gen {
                Some(g) => crate::ir::eval_group_row(nodes, params, expr, g, &row)?,
                None => eval_fields(nodes, params, expr, &|fid| row[usize::from(fid.0)].clone())?,
            };
            vals.push(val);
        }
        vals
    };
    Ok(Out::try_from_row(&mut scalars.into_iter())?)
}

fn project_and_decode<T: Queryable, Out: FromRow>(
    plan: &LogicalPlan<T>,
    active_gen: Option<u16>,
    rows: Vec<Vec<Scalar>>,
) -> Result<Vec<Out>, SeamError> {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(decode_one_projected(plan, active_gen, row)?);
    }
    Ok(out)
}

fn eval_aggregates_and_decode<T: Queryable, Out: FromRow>(
    plan: &LogicalPlan<T>,
    active_gen: Option<u16>,
    rows: Vec<Vec<Scalar>>,
) -> Result<Out, SeamError> {
    let nodes = &plan.arena().nodes;
    let params = &plan.arena().params;
    let ops = plan.measures();
    let mut accs: Vec<AggregateAcc> = ops.iter().copied().map(AggregateAcc::from_op).collect();
    for row in &rows {
        for (acc, op) in accs.iter_mut().zip(ops) {
            if let Some(expr) = op.expr() {
                let val = match active_gen {
                    Some(g) => crate::ir::eval_group_row(nodes, params, expr, g, row)?,
                    None => {
                        eval_fields(nodes, params, expr, &|fid| row[usize::from(fid.0)].clone())?
                    }
                };
                acc.step_scalar(val)?;
            } else {
                acc.step_scalar(Scalar::Null)?;
            }
        }
    }
    let mut vals = Vec::with_capacity(accs.len());
    for acc in accs {
        vals.push(acc.finish()?);
    }
    Ok(Out::try_from_row(&mut vals.into_iter())?)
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
        stepper: StreamingPostStages,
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
                    stepper,
                    buffer,
                    seen_delta,
                } => {
                    if let Some(item) = buffer.pop_front() {
                        return Ok(Some(item));
                    }
                    if stepper.exhausted() {
                        self.mode = SyncSeamMode::Closed;
                        return Ok(None);
                    }
                    match pull() {
                        Ok(Some(chunk)) => {
                            *seen_delta += chunk.len() as u64;
                            match stepper.step_batch(plan, chunk) {
                                Ok(kept) => {
                                    for row in kept {
                                        match decode_one_projected(plan, None, row) {
                                            Ok(decoded) => buffer.push_back(decoded),
                                            Err(err) => {
                                                self.mode = SyncSeamMode::Closed;
                                                return Err(err);
                                            }
                                        }
                                    }
                                }
                                Err(err) => {
                                    self.mode = SyncSeamMode::Closed;
                                    return Err(SeamError::Eval(err));
                                }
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
    exact_output_total: bool,
) -> Result<(RunFacts, ReadyCursor<SyncSeamCursor<'a, Shape, Out>>), SeamError> {
    plan.validate()?;
    let mut needed = collect_needed_root_fields(&plan, true);
    collect_tree_needed_fields(tree, &mut needed);

    // When the post-join plan has no Sort/Group barrier and the caller opted into uncounted
    // streaming (`!exact_output_total`) OR has a streaming pipeline, stream chunks lazily when
    // `!exact_output_total`; when `exact_output_total` is requested AND there is no Take(0),
    // note that `RunFacts::unknown()` is always sound for joins whose exact total is unknown
    // upfront without scanning! So we ALWAYS stream lazily whenever `!plan_needs_barrier(&plan)`!
    let _ = exact_output_total;
    if !plan_needs_barrier(&plan) {
        let stepper = StreamingPostStages::new(&plan);
        if stepper.exhausted() {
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
                    stepper,
                    buffer: VecDeque::new(),
                    seen_delta: 0,
                },
            }),
        ));
    }

    let (rows, _) = eval_tree_sync(tree, &needed)?;
    let (active_gen, final_rows) = eval_scalar_stages(&plan, rows, Fetch::All)?;
    let decoded: Vec<Out> = project_and_decode(&plan, active_gen, final_rows)?;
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
    stepper: StreamingPostStages,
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
                    if driver.stepper.exhausted() {
                        return Poll::Ready(Ok(None));
                    }
                    let fut: LocalBoxFuture<'a, _> = Box::pin(async move {
                        let mut seen = 0u64;
                        loop {
                            if driver.stepper.exhausted() {
                                return (driver, seen, Ok(None));
                            }
                            match driver.stream.next_expanded().await {
                                Ok(Some(chunk)) => {
                                    seen += chunk.len() as u64;
                                    match driver.stepper.step_batch(&driver.plan, chunk) {
                                        Ok(kept) => {
                                            for row in kept {
                                                match decode_one_projected(&driver.plan, None, row)
                                                {
                                                    Ok(decoded) => driver.buffer.push_back(decoded),
                                                    Err(err) => return (driver, seen, Err(err)),
                                                }
                                            }
                                            if let Some(first) = driver.buffer.pop_front() {
                                                return (driver, seen, Ok(Some(first)));
                                            }
                                        }
                                        Err(err) => {
                                            return (driver, seen, Err(SeamError::Eval(err)));
                                        }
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
        let mut needed = collect_needed_root_fields(&plan, true);
        collect_tree_needed_fields(&tree, &mut needed);

        if !plan_needs_barrier(&plan) {
            let stepper = StreamingPostStages::new(&plan);
            if stepper.exhausted() {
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
                open_tree_stream_async(tree, Arc::new(needed)).await?;
            let stream: Box<dyn AsyncExpandedChunkStream + 'a> = stream;
            return Ok((
                RunFacts::unknown(),
                AsyncSeamCursor {
                    inner: AsyncSeamInner::Idle(Box::new(AsyncSeamStreamDriver {
                        stream,
                        plan,
                        stepper,
                        buffer: VecDeque::new(),
                    })),
                    seen_delta: 0,
                },
            ));
        }

        let (rows, _) = eval_tree_async_checked(tree, Arc::new(needed)).await?;
        let (active_gen, final_rows) = eval_scalar_stages(&plan, rows, Fetch::All)?;
        let decoded: Vec<Out> = project_and_decode(&plan, active_gen, final_rows)?;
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
        // Use bounded-memory streaming when fetching the first row (`one()` / `exists()`) or
        // an unbarriered `Take(k)` plan!
        if !plan_needs_barrier(plan)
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
            let (_, mut cursor) = open_sync_seam_cursor::<Shape, Out>(self.tree(), effective, false)?;
            let mut out = Vec::new();
            while let Some(item) = SyncCursor::next_item(&mut cursor)? {
                out.push(item);
            }
            return Ok(out);
        }
        let mut needed = collect_needed_root_fields(plan, true);
        collect_tree_needed_fields(self.tree(), &mut needed);
        let (rows, _) = eval_tree_sync(self.tree(), &needed)?;
        let (active_gen, final_rows) = eval_scalar_stages(plan, rows, fetch)?;
        project_and_decode(plan, active_gen, final_rows)
    }

    fn exec_count(&self, plan: &LogicalPlan<Shape>) -> Result<usize, Self::Error> {
        let mut needed = collect_needed_root_fields(plan, false);
        collect_tree_needed_fields(self.tree(), &mut needed);
        let (rows, _) = eval_tree_sync(self.tree(), &needed)?;
        let (_, final_rows) = eval_scalar_stages(plan, rows, Fetch::All)?;
        Ok(final_rows.len())
    }

    fn exec_aggregate<Out: FromRow>(
        &self,
        question: &Question<Shape, Measures<Out>>,
    ) -> Result<Out, Self::Error> {
        let plan = question.plan();
        let mut needed = collect_needed_root_fields(plan, false);
        collect_tree_needed_fields(self.tree(), &mut needed);
        let (rows, _) = eval_tree_sync(self.tree(), &needed)?;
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
        ready(self.open_rows_sync_with_options(plan, true))
    }

    fn open_rows_with_options<'a>(
        self,
        plan: Plan<Shape, Out, Mode>,
        exact_output_total: bool,
    ) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        ready(self.open_rows_sync_with_options(plan, exact_output_total))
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
        self.open_rows_sync_with_options(plan, true)
    }

    fn open_rows_sync_with_options<'a>(
        self,
        plan: Plan<Shape, Out, Mode>,
        exact_output_total: bool,
    ) -> Result<(RunFacts, Self::Cursor<'a>), SeamError>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        open_sync_seam_cursor(self.tree(), plan.into(), exact_output_total)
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
        ready(self.open_rows_sync_with_options(plan, true))
    }

    fn open_rows_with_options<'a>(
        self,
        plan: Plan<T, Out, Mode>,
        exact_output_total: bool,
    ) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        ready(self.open_rows_sync_with_options(plan, exact_output_total))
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
        self.open_rows_sync_with_options(plan, true)
    }

    fn open_rows_sync_with_options<'a>(
        self,
        plan: Plan<T, Out, Mode>,
        exact_output_total: bool,
    ) -> Result<(RunFacts, Self::Cursor<'a>), SeamError>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        let tree = JoinTree::Source(self.join_leaf(T::plan().into()));
        open_sync_seam_cursor(&tree, plan.into(), exact_output_total)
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

    fn open_rows_with_options<'a>(
        self,
        plan: Plan<T, Out, Mode>,
        exact_output_total: bool,
    ) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        self.clone().open_rows_with_options(plan, exact_output_total)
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

    fn open_rows_sync_with_options<'a>(
        self,
        plan: Plan<T, Out, Mode>,
        exact_output_total: bool,
    ) -> Result<(RunFacts, Self::Cursor<'a>), SeamError>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        self.clone()
            .open_rows_sync_with_options(plan, exact_output_total)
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
            let mut needed = collect_needed_root_fields(&plan, true);
            collect_tree_needed_fields(self.tree(), &mut needed);
            let (rows, _) = eval_tree_async_checked(self.into_tree(), Arc::new(needed)).await?;
            let (active_gen, final_rows) = eval_scalar_stages(&plan, rows, fetch)?;
            project_and_decode(&plan, active_gen, final_rows)
        })
    }

    fn count_async(self, plan: LogicalPlan<Shape>) -> Self::CountFuture {
        Box::pin(async move {
            let mut needed = collect_needed_root_fields(&plan, false);
            collect_tree_needed_fields(self.tree(), &mut needed);
            let (rows, _) = eval_tree_async_checked(self.into_tree(), Arc::new(needed)).await?;
            let (_, final_rows) = eval_scalar_stages(&plan, rows, Fetch::All)?;
            Ok(final_rows.len())
        })
    }

    fn aggregate_async<Out: FromRow>(
        self,
        question: Question<Shape, Measures<Out>>,
    ) -> Self::AggregateFuture<Out> {
        Box::pin(async move {
            let plan = question.plan().clone();
            let mut needed = collect_needed_root_fields(&plan, false);
            collect_tree_needed_fields(self.tree(), &mut needed);
            let (rows, _) = eval_tree_async_checked(self.into_tree(), Arc::new(needed)).await?;
            let (active_gen, final_rows) = eval_scalar_stages(&plan, rows, Fetch::All)?;
            eval_aggregates_and_decode(&plan, active_gen, final_rows)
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

    fn open_rows_with_options<'a>(
        self,
        plan: Plan<Shape, Out, Mode>,
        _exact_output_total: bool,
    ) -> Self::OpenFuture<'a>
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

    fn open_rows_with_options<'a>(
        self,
        plan: Plan<T, Out, Mode>,
        _exact_output_total: bool,
    ) -> Self::OpenFuture<'a>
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

    fn open_rows_with_options<'a>(
        self,
        plan: Plan<T, Out, Mode>,
        exact_output_total: bool,
    ) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        self.clone().open_rows_with_options(plan, exact_output_total)
    }
}
