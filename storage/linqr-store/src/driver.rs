//! Universal database driver shell (`Db`, `Dataset`, `Table`, `Collection`) over
//! [`SyncDriver`] and [`AsyncDriver`].
//!
//! Concrete database adapters implement [`DriverBase`] plus [`SyncDriver`] and/or
//! [`AsyncDriver`] and automatically inherit the full LinqR query surface, sealed
//! mandatory row scopes, server-pushed [`Permit`](linqr::guard::Permit) scopes,
//! multi-relation joins, semi-joins, pull-first [`Rows`](linqr::Rows) cursors,
//! [`ExplainSource`], and [`Monitor`](linqr::Monitor) instrumentation.

use crate::plan::{
    bound_template_window, decode_row, decode_rows, lower_bound_join,
    lower_relation_to_physical, Inspection, PhysicalTemplate,
    StorageError, StorageRelation, TerminalDemand,
};
use linqr::guard::{Permit, Permitted, PermittedJoinSource};
use linqr::inspect::ExplainSource;
use linqr::ir::{
    AggregateOp, EvalError, Filter, LogicalPlan, Plan, RecordedTouch, Scalar, Schema,
};
use linqr::join::{
    JoinBackend, JoinExpression, JoinSource, JoinStart, JoinTree, JoinedTreeSource,
    RelationshipBackend,
};
use linqr::ScopeExt;
use linqr::{
    AsyncAdapter, AsyncCursor, AsyncExecutor, BoxFuture, Cardinality, Executor, Fetch, FromRow,
    LinqSource, Queryable, ReadyCursor, RowSource, RunFacts, SyncAdapter, SyncCursor,
    SyncRowSource,
};
use std::fmt;
use std::future::{ready, Future, Ready};
use std::marker::PhantomData;
use std::ops::Deref;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

// ============================================================================
// Driver contracts
// ============================================================================

/// Value-free physical template paired with runtime parameter values and relation bindings.
#[derive(Clone, Debug)]
pub struct PhysicalRequest<'a> {
    pub template: PhysicalTemplate,
    pub params: Vec<Scalar>,
    pub relations: &'a [String],
    pub exact_output_total: bool,
}

/// Base contract implemented by every storage driver plugged into [`Db`].
pub trait DriverBase: Clone {
    /// Execution family marker (`SyncAdapter` or `AsyncAdapter`).
    type Family: linqr::guard::PlainFamily;
    /// Native explanation returned by [`ExplainSource`].
    type Explanation;

    /// Default table/collection name for `schema` when not overridden via `.named(..)`.
    fn default_relation_name(&self, schema: &'static Schema) -> String;

    /// True when `self` and `other` target the same underlying database instance
    /// (so multi-relation joins between their datasets are valid).
    fn same_database(&self, other: &Self) -> bool;

    /// Error returned when a join combines handles from two different database instances.
    fn cross_database_error() -> StorageError {
        StorageError::unsupported("cannot join datasets across different database instances")
    }

    /// Renders or executes the driver's native explanation for `req`.
    fn explain_request(&self, req: PhysicalRequest<'_>, description: String) -> Self::Explanation;

    /// Converts a pre-execution lowering or cross-database error into `Self::Explanation`.
    fn explain_error(error: StorageError) -> Self::Explanation;
}

/// Synchronous physical execution contract.
pub trait SyncDriver: DriverBase {
    type Cursor<'a>: SyncCursor<Item = Vec<Scalar>, Error = StorageError>
    where
        Self: 'a;

    fn query_rows_sync(&self, req: PhysicalRequest<'_>) -> Result<Vec<Vec<Scalar>>, StorageError>;
    fn query_count_sync(&self, req: PhysicalRequest<'_>) -> Result<usize, StorageError>;
    fn query_exists_sync(&self, req: PhysicalRequest<'_>) -> Result<bool, StorageError>;
    fn open_cursor_sync<'a>(
        self,
        req: PhysicalRequest<'_>,
    ) -> Result<(RunFacts, Self::Cursor<'a>), StorageError>
    where
        Self: 'a;
}

/// Asynchronous physical execution contract for `AsyncAdapter` drivers.
pub trait AsyncDriver<'a>: DriverBase + Send + Sync {
    type Cursor<'c>: AsyncCursor<Item = Vec<Scalar>, Error = StorageError> + Send
    where
        Self: 'c;

    fn query_rows_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        exact_output_total: bool,
    ) -> BoxFuture<'a, Result<Vec<Vec<Scalar>>, StorageError>>;

    fn query_count_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
    ) -> BoxFuture<'a, Result<usize, StorageError>>;

    fn query_exists_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
    ) -> BoxFuture<'a, Result<bool, StorageError>>;

    fn open_cursor_async<'c>(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        exact_output_total: bool,
    ) -> BoxFuture<'c, Result<(RunFacts, Self::Cursor<'c>), StorageError>>
    where
        Self: 'c;
}

// ============================================================================
// Row cursor dispatch for synchronous and native async drivers
// ============================================================================

/// Internal bridge unifying cursor opening across ready and native async drivers
/// without overlapping trait implementations.
#[doc(hidden)]
pub trait FamilyRowDriver<'d, F>: DriverBase {
    type RowCursor<'c>: AsyncCursor<Item = Vec<Scalar>, Error = StorageError>
    where
        Self: 'c;
    type OpenRowFuture<'c>: Future<Output = Result<(RunFacts, Self::RowCursor<'c>), StorageError>>
        + Unpin
    where
        Self: 'c;

    fn open_row_cursor_async<'c>(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        exact_output_total: bool,
    ) -> Self::OpenRowFuture<'c>
    where
        Self: 'c;
}

/// Synchronous operations on the same cursor used by the async interface.
#[doc(hidden)]
pub trait FamilySyncRowDriver<'d, F>: FamilyRowDriver<'d, F> {
    fn open_row_cursor_sync<'c>(
        self,
        req: PhysicalRequest<'_>,
    ) -> Result<(RunFacts, Self::RowCursor<'c>), StorageError>
    where
        Self: 'c;

    fn next_row_cursor_sync<'c>(
        cursor: &mut Self::RowCursor<'c>,
    ) -> Result<Option<Vec<Scalar>>, StorageError>
    where
        Self: 'c;
}

impl<'d, D> FamilyRowDriver<'d, SyncAdapter> for D
where
    D: SyncDriver<Family = SyncAdapter>,
{
    type RowCursor<'c>
        = ReadyCursor<D::Cursor<'c>>
    where
        Self: 'c;
    type OpenRowFuture<'c>
        = Ready<Result<(RunFacts, Self::RowCursor<'c>), StorageError>>
    where
        Self: 'c;

    fn open_row_cursor_async<'c>(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        exact_output_total: bool,
    ) -> Self::OpenRowFuture<'c>
    where
        Self: 'c,
    {
        let req = PhysicalRequest {
            template,
            params,
            relations: &relations,
            exact_output_total,
        };
        ready(
            self.open_cursor_sync(req)
                .map(|(facts, cursor)| (facts, ReadyCursor(cursor))),
        )
    }
}

impl<'d, D> FamilySyncRowDriver<'d, SyncAdapter> for D
where
    D: SyncDriver<Family = SyncAdapter>,
{
    fn open_row_cursor_sync<'c>(
        self,
        req: PhysicalRequest<'_>,
    ) -> Result<(RunFacts, Self::RowCursor<'c>), StorageError>
    where
        Self: 'c,
    {
        self.open_cursor_sync(req)
            .map(|(facts, cursor)| (facts, ReadyCursor(cursor)))
    }

    fn next_row_cursor_sync<'c>(
        cursor: &mut Self::RowCursor<'c>,
    ) -> Result<Option<Vec<Scalar>>, StorageError>
    where
        Self: 'c,
    {
        SyncCursor::next_item(cursor)
    }
}

impl<'d, D> FamilyRowDriver<'d, AsyncAdapter> for D
where
    D: AsyncDriver<'d, Family = AsyncAdapter>,
{
    type RowCursor<'c>
        = <D as AsyncDriver<'d>>::Cursor<'c>
    where
        Self: 'c;
    type OpenRowFuture<'c>
        = BoxFuture<'c, Result<(RunFacts, Self::RowCursor<'c>), StorageError>>
    where
        Self: 'c;

    fn open_row_cursor_async<'c>(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        exact_output_total: bool,
    ) -> Self::OpenRowFuture<'c>
    where
        Self: 'c,
    {
        self.open_cursor_async(template, params, relations, exact_output_total)
    }
}

// A native async source gains synchronous pulls when its cursor supports
// them too. Mixing sync and async pulls does not change the cursor type.
impl<'d, D> FamilySyncRowDriver<'d, AsyncAdapter> for D
where
    D: SyncDriver<Family = AsyncAdapter> + AsyncDriver<'d> + 'static,
    for<'c> D: AsyncDriver<'d, Cursor<'c> = <D as SyncDriver>::Cursor<'c>>,
{
    fn open_row_cursor_sync<'c>(
        self,
        req: PhysicalRequest<'_>,
    ) -> Result<(RunFacts, Self::RowCursor<'c>), StorageError>
    where
        Self: 'c,
    {
        self.open_cursor_sync(req)
    }

    fn next_row_cursor_sync<'c>(
        cursor: &mut Self::RowCursor<'c>,
    ) -> Result<Option<Vec<Scalar>>, StorageError>
    where
        Self: 'c,
    {
        SyncCursor::next_item(cursor)
    }
}

// ============================================================================
// Decoded cursor & async adapter futures (avoiding `Out: 'd` on `AsyncExecutor`)
// ============================================================================

/// Cursor adapter decoding `Vec<Scalar>` rows into `Out: FromRow`.
#[doc(hidden)]
pub struct DecodedCursor<C, Out> {
    inner: C,
    _out: PhantomData<fn() -> Out>,
}

/// Future returned by [`DecodedCursor::next_item`].
#[doc(hidden)]
pub struct DecodeNextFuture<Fut, Out> {
    fut: Fut,
    _out: PhantomData<fn() -> Out>,
}

impl<Fut, Out> Future for DecodeNextFuture<Fut, Out>
where
    Fut: Future<Output = Result<Option<Vec<Scalar>>, StorageError>>,
    Out: FromRow,
{
    type Output = Result<Option<Out>, StorageError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let fut = unsafe { self.map_unchecked_mut(|s| &mut s.fut) };
        match fut.poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(Some(row))) => Poll::Ready(decode_row::<Out>(row).map(Some)),
            Poll::Ready(Ok(None)) => Poll::Ready(Ok(None)),
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
        }
    }
}

impl<C, Out> AsyncCursor for DecodedCursor<C, Out>
where
    C: AsyncCursor<Item = Vec<Scalar>, Error = StorageError>,
    Out: FromRow,
{
    type Item = Out;
    type Error = StorageError;
    type NextFuture<'c>
        = DecodeNextFuture<C::NextFuture<'c>, Out>
    where
        Self: 'c;

    fn output_total(&self) -> Option<u64> {
        self.inner.output_total()
    }

    fn take_seen_input(&mut self) -> u64 {
        self.inner.take_seen_input()
    }

    fn next_item(&mut self) -> Self::NextFuture<'_> {
        DecodeNextFuture {
            fut: self.inner.next_item(),
            _out: PhantomData,
        }
    }
}

/// Future returned by [`RowSource::open_rows`] on [`Dataset`], [`RelatedDataset`], and [`JoinedSource`].
#[doc(hidden)]
pub enum OpenDecodedFuture<Fut, Out> {
    Failed(Option<StorageError>),
    Opening {
        fut: Fut,
        _out: PhantomData<fn() -> Out>,
    },
}

impl<Fut, C, Out> Future for OpenDecodedFuture<Fut, Out>
where
    Fut: Future<Output = Result<(RunFacts, C), StorageError>> + Unpin,
{
    type Output = Result<(RunFacts, DecodedCursor<C, Out>), StorageError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match this {
            Self::Failed(slot) => Poll::Ready(Err(slot
                .take()
                .expect("OpenDecodedFuture polled after completion"))),
            Self::Opening { fut, .. } => Pin::new(fut).poll(cx).map(|res| {
                res.map(|(facts, cursor)| {
                    (
                        facts,
                        DecodedCursor {
                            inner: cursor,
                            _out: PhantomData,
                        },
                    )
                })
            }),
        }
    }
}

/// Future decoding `Vec<Vec<Scalar>>` into `Vec<Out>` without imposing `Out: 'a` on [`AsyncExecutor`].
#[doc(hidden)]
pub struct DecodeRowsFuture<Fut, Out> {
    fut: Fut,
    _out: PhantomData<fn() -> Out>,
}

impl<Fut, Out> Future for DecodeRowsFuture<Fut, Out>
where
    Fut: Future<Output = Result<Vec<Vec<Scalar>>, StorageError>>,
    Out: FromRow,
{
    type Output = Result<Vec<Out>, StorageError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let fut = unsafe { self.map_unchecked_mut(|s| &mut s.fut) };
        match fut.poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(res) => Poll::Ready(res.and_then(decode_rows::<Out>)),
        }
    }
}

/// Future decoding a single aggregate row into `Out` without imposing `Out: 'a` on [`AsyncExecutor`].
#[doc(hidden)]
pub struct DecodeAggregateFuture<Fut, Out> {
    fut: Fut,
    _out: PhantomData<fn() -> Out>,
}

impl<Fut, Out> Future for DecodeAggregateFuture<Fut, Out>
where
    Fut: Future<Output = Result<Vec<Vec<Scalar>>, StorageError>>,
    Out: FromRow,
{
    type Output = Result<Out, StorageError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let fut = unsafe { self.map_unchecked_mut(|s| &mut s.fut) };
        match fut.poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(res) => Poll::Ready(res.and_then(decode_aggregate_row::<Out>)),
        }
    }
}

fn decode_aggregate_row<Out: FromRow>(rows: Vec<Vec<Scalar>>) -> Result<Out, StorageError> {
    let row = rows
        .into_iter()
        .next()
        .ok_or_else(|| StorageError::engine("driver returned empty aggregate row"))?;
    decode_row::<Out>(row)
}

// ============================================================================
// `Db<'a, D>`
// ============================================================================

/// Database handle shell wrapping a concrete driver `D` and dispensing [`Dataset`] / [`Table`] /
/// [`Collection`] handles.
pub struct Db<'a, D> {
    driver: D,
    _lt: PhantomData<&'a ()>,
}

impl<D: Clone> Clone for Db<'_, D> {
    fn clone(&self) -> Self {
        Self {
            driver: self.driver.clone(),
            _lt: PhantomData,
        }
    }
}

impl<D: fmt::Debug> fmt::Debug for Db<'_, D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Db").field("driver", &self.driver).finish()
    }
}

impl<D> Deref for Db<'_, D> {
    type Target = D;

    fn deref(&self) -> &Self::Target {
        &self.driver
    }
}

impl<D> Db<'_, D> {
    pub fn new(driver: D) -> Self {
        Self {
            driver,
            _lt: PhantomData,
        }
    }

    pub fn driver(&self) -> &D {
        &self.driver
    }

    pub fn into_driver(self) -> D {
        self.driver
    }
}

impl<'a, D: DriverBase> Db<'a, D> {
    pub fn dataset<T: Queryable>(&self) -> Dataset<'a, D, T> {
        Dataset::new(self.driver.clone())
    }

    pub fn dataset_named<T: Queryable>(&self, name: impl Into<String>) -> Dataset<'a, D, T> {
        Dataset::named(self.driver.clone(), name)
    }

    pub fn table<T: Queryable>(&self) -> Table<'a, D, T> {
        self.dataset()
    }

    pub fn table_named<T: Queryable>(&self, name: impl Into<String>) -> Table<'a, D, T> {
        self.dataset_named(name)
    }

    pub fn collection<T: Queryable>(&self) -> Collection<'a, D, T> {
        self.dataset()
    }

    pub fn collection_named<T: Queryable>(&self, name: impl Into<String>) -> Collection<'a, D, T> {
        self.dataset_named(name)
    }
}

// ============================================================================
// `Dataset<'a, D, T, Access>`, `Table`, `Collection`, `ScopedTable`, `ScopedCollection`
// ============================================================================

/// Access-state marker for an unrestricted [`Dataset`] handle (exposes `.driver()` and `.with_name(..)`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Open;

/// Access-state marker for a scoped [`Dataset`] handle. Irreversibly hides `.driver()` and `.with_name(..)`
/// so a mandatory row scope cannot be bypassed through the underlying driver or by retargeting the relation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sealed;

/// Universal table or collection handle. The input selects how to lower the
/// relation, while the access marker determines whether it can be retargeted.
/// Only open tables expose their driver. Scoped predicates precede all user stages.
pub struct Dataset<'a, D, T, Access = Open, I = StoreJoin<'a, D>> {
    input: I,
    _entity: PhantomData<fn() -> (&'a (), D, T, Access)>,
}

impl<'a, D, T, A, I> Dataset<'a, D, T, A, I> {
    fn bind(input: I) -> Self {
        Self {
            input,
            _entity: PhantomData,
        }
    }
}

impl<D, T, A, I: Clone> Clone for Dataset<'_, D, T, A, I> {
    fn clone(&self) -> Self {
        Self::bind(self.input.clone())
    }
}

/// Alias of [`Dataset`] for relational adapters.
pub type Table<'a, D, T, Access = Open> = Dataset<'a, D, T, Access>;
/// Alias of [`Dataset`] for document adapters.
pub type Collection<'a, D, T, Access = Open> = Dataset<'a, D, T, Access>;
/// Alias of a capability-sealed [`Dataset`].
pub type ScopedDataset<'a, D, T> = Dataset<'a, D, T, Sealed>;
/// Alias of a capability-sealed relational [`Table`].
pub type ScopedTable<'a, D, T> = Dataset<'a, D, T, Sealed>;
/// Alias of a capability-sealed document [`Collection`].
pub type ScopedCollection<'a, D, T> = Dataset<'a, D, T, Sealed>;

impl<D: fmt::Debug, T: Queryable, Access> fmt::Debug for Dataset<'_, D, T, Access> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Dataset")
            .field("driver", &self.input.driver)
            .field("name", self.input.relation.meta())
            .field("scoped", &self.input.relation.has_scope())
            .finish()
    }
}

impl<D, T: Queryable> Dataset<'_, D, T, Open> {
    pub fn new(driver: D) -> Self
    where
        D: DriverBase,
        T: Queryable,
    {
        let name = driver.default_relation_name(T::schema());
        Self::named(driver, name)
    }

    pub fn named(driver: D, name: impl Into<String>) -> Self {
        Self::bind(StoreJoin {
            driver,
            relation: Arc::new(StorageRelation::from_table::<T>(name.into(), None)),
            cross_database: false,
            _lt: PhantomData,
        })
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.input.relation = Arc::new(StorageRelation::from_table::<T>(name.into(), None));
        self
    }

    pub fn driver(&self) -> &D {
        &self.input.driver
    }
}

impl<'a, D, T: Queryable, Access> Dataset<'a, D, T, Access> {
    pub fn name(&self) -> &str {
        self.input.relation.meta()
    }
}

impl<'a, D: DriverBase, T: Queryable, A> ScopeExt for Dataset<'a, D, T, A> {
    type Scoped = ScopedDataset<'a, D, T>;
    fn scoped_filter(mut self, filter: &Filter<T>) -> Self::Scoped {
        Arc::make_mut(&mut self.input.relation).push_mandatory_scope(filter);
        Dataset::bind(self.input)
    }
}

impl<'a, D: DriverBase, T: Queryable, A> ScopeExt for &Dataset<'a, D, T, A> {
    type Scoped = ScopedDataset<'a, D, T>;
    fn scoped_filter(self, filter: &Filter<T>) -> Self::Scoped {
        self.clone().scoped_filter(filter)
    }
}

impl<'a, D: DriverBase, T: Queryable, A> Dataset<'a, D, T, A> {
    /// Restrict this dataset before user stages.
    pub fn scoped<R: linqr::query::IntoFilter<T>>(
        self,
        f: impl Fn(&T::Proxy) -> R,
    ) -> ScopedDataset<'a, D, T> {
        ScopeExt::scoped(self, f)
    }

    pub fn scoped_permit(&self, permit: &Permit<T>) -> ScopedDataset<'a, D, T> {
        self.scoped_filter(permit.__sealed_row_scope())
    }

    /// Seal the mandatory predicates on the relation once, before any questions.
    pub fn permit(&self, permit: &Permit<T>) -> Permitted<ScopedDataset<'a, D, T>> {
        Permitted::scoped(self, permit)
    }
}

impl<'a, D: DriverBase, T: Queryable> StoreJoinedSource<'a, D, T> {
    /// A filter on a joined row belongs to the combined shape.
    pub fn permit(&self, permit: &Permit<T>) -> Permitted<Self> {
        Permitted::new(self.clone(), permit.clone())
    }
}

// ============================================================================
// Multi-relation joins (`StoreJoin`, `RelatedDataset`, `JoinedSource`)
// ============================================================================

/// Join and semi-join leaf carrying the driver handle and lowered [`StorageRelation`].
pub struct StoreJoin<'a, D> {
    driver: D,
    relation: Arc<StorageRelation<String>>,
    cross_database: bool,
    _lt: PhantomData<&'a ()>,
}

impl<D: Clone> Clone for StoreJoin<'_, D> {
    fn clone(&self) -> Self {
        Self {
            driver: self.driver.clone(),
            relation: self.relation.clone(),
            cross_database: self.cross_database,
            _lt: PhantomData,
        }
    }
}

/// Multi-relation joined source returned by [`StoreJoin`].
pub type StoreJoinedSource<'a, D, Shape> =
    Dataset<'a, D, Shape, Sealed, JoinTree<StoreJoin<'a, D>>>;

impl<'a, D, Shape> StoreJoinedSource<'a, D, Shape> {
    pub fn tree(&self) -> &JoinTree<StoreJoin<'a, D>> {
        &self.input
    }
}

impl<'a, D: DriverBase, Shape: Queryable> JoinedTreeSource for StoreJoinedSource<'a, D, Shape> {
    type Backend = StoreJoin<'a, D>;
    fn join_tree(&self) -> Option<&JoinTree<Self::Backend>> {
        Some(self.tree())
    }
}

impl<'a, D: DriverBase> JoinBackend for StoreJoin<'a, D> {
    type Family = D::Family;
    type Source<Shape: Queryable> = StoreJoinedSource<'a, D, Shape>;

    fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape> {
        StoreJoinedSource::bind(tree)
    }

    fn leaf_touches(&self, base_offset: usize, out: &mut Vec<RecordedTouch>) -> usize {
        self.relation.collect_user_touches(Some(base_offset), out);
        self.relation.leaves()
    }
}

/// Semi-joined (`.has(..)` / `.lacks(..)` / `.with(..)` / `.without(..)`) query source preserving
/// the left entity `T`.
pub type RelatedDataset<'a, D, T> = Dataset<'a, D, T, Sealed, StoreJoin<'a, D>>;

impl<'a, D: DriverBase, S> RelationshipBackend<S> for StoreJoin<'a, D>
where
    S: JoinSource<Backend = Self>,
{
    type Filtered = RelatedDataset<'a, D, S::Entity>;

    fn related(
        left: S,
        plan: LogicalPlan<S::Entity>,
        right: Self,
        on: Result<JoinExpression, EvalError>,
        presence: bool,
    ) -> Self::Filtered {
        let left_leaf = left.join_leaf(plan);
        let cross_database = left_leaf.cross_database
            || right.cross_database
            || !left_leaf.driver.same_database(&right.driver);
        RelatedDataset::bind(StoreJoin {
            driver: left_leaf.driver,
            relation: Arc::new(Arc::unwrap_or_clone(left_leaf.relation).with_semi_join(
                Arc::unwrap_or_clone(right.relation),
                on,
                presence,
            )),
            cross_database,
            _lt: PhantomData,
        })
    }
}

// ============================================================================
// Shared lowering & execution kernel
// ============================================================================

struct PreparedRequest<D> {
    driver: D,
    template: PhysicalTemplate,
    params: Vec<Scalar>,
    relations: Vec<String>,
    exact_output_total: bool,
}

impl<D> PreparedRequest<D> {
    fn dispatch<R>(self, run: impl FnOnce(D, PhysicalRequest<'_>) -> R) -> R {
        run(self.driver, PhysicalRequest {
            template: self.template,
            params: self.params,
            relations: &self.relations,
            exact_output_total: self.exact_output_total,
        })
    }

    fn fetch_sync<Out: FromRow>(self) -> Result<Vec<Out>, StorageError>
    where
        D: SyncDriver,
    {
        let rows = self.dispatch(|d, req| d.query_rows_sync(req))?;
        decode_rows::<Out>(rows)
    }

    fn count_sync(self) -> Result<usize, StorageError>
    where
        D: SyncDriver,
    {
        self.dispatch(|d, req| d.query_count_sync(req))
    }

    fn exists_sync(self) -> Result<bool, StorageError>
    where
        D: SyncDriver,
    {
        self.dispatch(|d, req| d.query_exists_sync(req))
    }

    fn cardinality_sync(self, question: Cardinality) -> Result<bool, StorageError>
    where
        D: SyncDriver,
    {
        let count = self.count_sync()?;
        Ok(question.finish(count))
    }

    fn aggregate_sync<Out: FromRow>(self) -> Result<Out, StorageError>
    where
        D: SyncDriver,
    {
        let rows = self.dispatch(|d, req| d.query_rows_sync(req))?;
        decode_aggregate_row::<Out>(rows)
    }

    fn open_sync<'d, 'c, F, Out: FromRow>(
        self,
    ) -> Result<(RunFacts, DecodedCursor<D::RowCursor<'c>, Out>), StorageError>
    where
        D: DriverBase<Family = F> + FamilySyncRowDriver<'d, F> + 'c,
    {
        let (facts, cursor) = self.dispatch(|driver, req| driver.open_row_cursor_sync(req))?;
        Ok((
            facts,
            DecodedCursor {
                inner: cursor,
                _out: PhantomData,
            },
        ))
    }

    fn fetch_async<'d, Out: FromRow>(
        res: Result<Self, StorageError>,
    ) -> DecodeRowsFuture<BoxFuture<'d, Result<Vec<Vec<Scalar>>, StorageError>>, Out>
    where
        D: AsyncDriver<'d>,
    {
        let fut = match res {
            Ok(req) => req.driver.query_rows_async(
                req.template,
                req.params,
                req.relations,
                req.exact_output_total,
            ),
            Err(err) => Box::pin(ready(Err(err))),
        };
        DecodeRowsFuture {
            fut,
            _out: PhantomData,
        }
    }

    fn count_async<'d>(
        res: Result<Self, StorageError>,
    ) -> BoxFuture<'d, Result<usize, StorageError>>
    where
        D: AsyncDriver<'d>,
    {
        match res {
            Ok(req) => req
                .driver
                .query_count_async(req.template, req.params, req.relations),
            Err(err) => Box::pin(ready(Err(err))),
        }
    }

    fn exists_async<'d>(
        res: Result<Self, StorageError>,
    ) -> BoxFuture<'d, Result<bool, StorageError>>
    where
        D: AsyncDriver<'d>,
    {
        match res {
            Ok(req) => req
                .driver
                .query_exists_async(req.template, req.params, req.relations),
            Err(err) => Box::pin(ready(Err(err))),
        }
    }

    fn cardinality_async<'d>(
        res: Result<Self, StorageError>,
        question: Cardinality,
    ) -> BoxFuture<'d, Result<bool, StorageError>>
    where
        D: AsyncDriver<'d>,
    {
        match res {
            Ok(req) => {
                let fut = req
                    .driver
                    .query_count_async(req.template, req.params, req.relations);
                Box::pin(async move { Ok(question.finish(fut.await?)) })
            }
            Err(err) => Box::pin(ready(Err(err))),
        }
    }

    fn aggregate_async<'d, Out: FromRow>(
        res: Result<Self, StorageError>,
    ) -> DecodeAggregateFuture<BoxFuture<'d, Result<Vec<Vec<Scalar>>, StorageError>>, Out>
    where
        D: AsyncDriver<'d>,
    {
        let fut = match res {
            Ok(req) => req.driver.query_rows_async(
                req.template,
                req.params,
                req.relations,
                req.exact_output_total,
            ),
            Err(err) => Box::pin(ready(Err(err))),
        };
        DecodeAggregateFuture {
            fut,
            _out: PhantomData,
        }
    }

    fn open_async<'d, 'c, F, Out: FromRow>(
        res: Result<Self, StorageError>,
    ) -> OpenDecodedFuture<D::OpenRowFuture<'c>, Out>
    where
        D: DriverBase<Family = F> + FamilyRowDriver<'d, F> + 'c,
    {
        match res {
            Ok(req) => OpenDecodedFuture::Opening {
                fut: req.driver.open_row_cursor_async(
                    req.template,
                    req.params,
                    req.relations,
                    req.exact_output_total,
                ),
                _out: PhantomData,
            },
            Err(err) => OpenDecodedFuture::Failed(Some(err)),
        }
    }

    fn explain_with(res: Result<Self, StorageError>, description: String) -> D::Explanation
    where
        D: DriverBase,
    {
        match res {
            Ok(req) => req.dispatch(|d, req| d.explain_request(req, description)),
            Err(err) => D::explain_error(err),
        }
    }
}

// Input types describe only the part of lowering that depends on topology.
// A bounded count and a request for progress mean the same thing for every input.
trait Input<D: DriverBase, T: Queryable>: Clone {
    fn prior_touches(&self, _out: &mut Vec<RecordedTouch>) {}

    fn lower(
        &self,
        plan: &LogicalPlan<T>,
        demand: TerminalDemand,
    ) -> Result<(D, PhysicalTemplate, Vec<Scalar>, Vec<String>), StorageError>;

    fn prepare_request(
        &self,
        plan: &LogicalPlan<T>,
        demand: TerminalDemand,
        bound: Option<usize>,
        exact_output_total: bool,
    ) -> Result<PreparedRequest<D>, StorageError> {
        let (driver, mut template, mut params, relations) = self.lower(plan, demand)?;
        if let Some(limit) = bound.filter(|&n| i64::try_from(n).is_ok()) {
            bound_template_window(&mut template, &mut params, limit)?;
        }
        Ok(PreparedRequest {
            driver,
            template,
            params,
            relations,
            exact_output_total,
        })
    }
}

impl<D: DriverBase, T: Queryable> Input<D, T> for StoreJoin<'_, D> {
    fn prior_touches(&self, out: &mut Vec<RecordedTouch>) {
        self.relation.collect_user_touches(Some(0), out);
    }

    fn lower(
        &self,
        plan: &LogicalPlan<T>,
        demand: TerminalDemand,
    ) -> Result<(D, PhysicalTemplate, Vec<Scalar>, Vec<String>), StorageError> {
        if self.cross_database {
            return Err(D::cross_database_error());
        }
        let (template, params, names) = lower_relation_to_physical(&self.relation, plan, demand)?;
        Ok((self.driver.clone(), template, params, names))
    }
}

impl<D: DriverBase, T: Queryable> Input<D, T> for JoinTree<StoreJoin<'_, D>> {
    fn prior_touches(&self, out: &mut Vec<RecordedTouch>) {
        self.collect_backend_touches(out);
    }

    fn lower(
        &self,
        plan: &LogicalPlan<T>,
        demand: TerminalDemand,
    ) -> Result<(D, PhysicalTemplate, Vec<Scalar>, Vec<String>), StorageError> {
        let (first, template, params, names) = lower_bound_join(
            self,
            plan,
            demand,
            |leaf| &leaf.relation,
            |a, b| !a.cross_database && !b.cross_database && a.driver.same_database(&b.driver),
            D::cross_database_error,
        )?;
        if first.cross_database {
            return Err(D::cross_database_error());
        }
        Ok((first.driver.clone(), template, params, names))
    }
}

impl<D: DriverBase, T: Queryable, A, I: Input<D, T>> LinqSource for Dataset<'_, D, T, A, I> {
    type Entity = T;
    type Family = D::Family;

    fn prior_touches(&self, out: &mut Vec<RecordedTouch>) {
        self.input.prior_touches(out);
    }
}

impl<D: DriverBase, T: Queryable, A, I: Input<D, T>> LinqSource for &Dataset<'_, D, T, A, I> {
    type Entity = T;
    type Family = D::Family;

    fn prior_touches(&self, out: &mut Vec<RecordedTouch>) {
        self.input.prior_touches(out);
    }
}

impl<'a, D: DriverBase, T: Queryable, A> JoinSource for Dataset<'a, D, T, A> {
    type Backend = StoreJoin<'a, D>;

    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        let mut leaf = self.input;
        leaf.relation = Arc::new(Arc::unwrap_or_clone(leaf.relation).with_plan(&plan));
        leaf
    }
}

impl<'a, D: DriverBase, T: Queryable, A> PermittedJoinSource for Dataset<'a, D, T, A> {
    fn permitted_join_leaf(
        self,
        permit: &Permit<T>,
        prior_touches: Vec<RecordedTouch>,
        user_plan: LogicalPlan<T>,
    ) -> Self::Backend {
        let mut leaf = self.input;
        let mut relation = Arc::unwrap_or_clone(leaf.relation);
        relation.push_mandatory_scope(permit.__sealed_row_scope());
        leaf.relation = Arc::new(
            relation
                .with_leaf_guard(permit.__leaf_column_checker(), prior_touches)
                .with_plan(&user_plan),
        );
        leaf
    }
}

impl<'a, D: DriverBase, T: Queryable, A> JoinSource for &Dataset<'a, D, T, A> {
    type Backend = StoreJoin<'a, D>;

    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        self.clone().join_leaf(plan)
    }
}

impl<'a, D: DriverBase, T: Queryable, A> PermittedJoinSource for &Dataset<'a, D, T, A> {
    fn permitted_join_leaf(
        self,
        permit: &Permit<T>,
        prior_touches: Vec<RecordedTouch>,
        user_plan: LogicalPlan<T>,
    ) -> Self::Backend {
        self.clone()
            .permitted_join_leaf(permit, prior_touches, user_plan)
    }
}

impl<'a, D: DriverBase, T: Queryable, A> JoinStart for Dataset<'a, D, T, A> {}
impl<'a, D: DriverBase, T: Queryable, A> JoinStart for &Dataset<'a, D, T, A> {}

impl<D: SyncDriver, T: Queryable, A, I: Input<D, T>> Executor for Dataset<'_, D, T, A, I> {
    type Error = StorageError;

    fn exec_fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<Self::Entity>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, Self::Error> {
        self.input
            .prepare_request(plan, fetch.into(), None, false)?
            .fetch_sync()
    }

    fn exec_count(&self, plan: &LogicalPlan<Self::Entity>) -> Result<usize, Self::Error> {
        self.input
            .prepare_request(plan, TerminalDemand::Count, None, false)?
            .count_sync()
    }

    fn exec_exists(&self, plan: &LogicalPlan<Self::Entity>) -> Result<bool, Self::Error> {
        self.input
            .prepare_request(plan, TerminalDemand::Exists, None, false)?
            .exists_sync()
    }

    fn exec_cardinality(
        &self,
        plan: &LogicalPlan<Self::Entity>,
        question: Cardinality,
    ) -> Result<bool, Self::Error> {
        self.input
            .prepare_request(plan, TerminalDemand::Count, Some(question.bound()), false)?
            .cardinality_sync(question)
    }

    fn exec_aggregate<Out: FromRow>(
        &self,
        plan: &LogicalPlan<Self::Entity>,
        ops: &[AggregateOp],
    ) -> Result<Out, Self::Error> {
        self.input
            .prepare_request(plan, TerminalDemand::Aggregate(ops.to_vec()), None, false)?
            .aggregate_sync()
    }
}

impl<D: SyncDriver, T: Queryable, A, I: Input<D, T>> Executor for &Dataset<'_, D, T, A, I> {
    type Error = StorageError;

    fn exec_fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<Self::Entity>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, Self::Error> {
        (*self).exec_fetch(plan, fetch)
    }

    fn exec_count(&self, plan: &LogicalPlan<Self::Entity>) -> Result<usize, Self::Error> {
        (*self).exec_count(plan)
    }

    fn exec_exists(&self, plan: &LogicalPlan<Self::Entity>) -> Result<bool, Self::Error> {
        (*self).exec_exists(plan)
    }

    fn exec_cardinality(
        &self,
        plan: &LogicalPlan<Self::Entity>,
        question: Cardinality,
    ) -> Result<bool, Self::Error> {
        (*self).exec_cardinality(plan, question)
    }

    fn exec_aggregate<Out: FromRow>(
        &self,
        plan: &LogicalPlan<Self::Entity>,
        ops: &[AggregateOp],
    ) -> Result<Out, Self::Error> {
        (*self).exec_aggregate(plan, ops)
    }
}

impl<'d, D: AsyncDriver<'d>, T: Queryable, A, I: Input<D, T>> AsyncExecutor
    for Dataset<'d, D, T, A, I>
{
    type Error = StorageError;
    type FetchFuture<Out: FromRow> =
        DecodeRowsFuture<BoxFuture<'d, Result<Vec<Vec<Scalar>>, StorageError>>, Out>;
    type CountFuture = BoxFuture<'d, Result<usize, StorageError>>;
    type BoolFuture = BoxFuture<'d, Result<bool, StorageError>>;
    type AggregateFuture<Out: FromRow> =
        DecodeAggregateFuture<BoxFuture<'d, Result<Vec<Vec<Scalar>>, StorageError>>, Out>;

    fn fetch_async<Out: FromRow>(
        self,
        plan: LogicalPlan<T>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        (&self).fetch_async(plan, fetch)
    }

    fn count_async(self, plan: LogicalPlan<T>) -> Self::CountFuture {
        (&self).count_async(plan)
    }

    fn exists_async(self, plan: LogicalPlan<T>) -> Self::BoolFuture {
        (&self).exists_async(plan)
    }

    fn cardinality_async(self, plan: LogicalPlan<T>, question: Cardinality) -> Self::BoolFuture {
        (&self).cardinality_async(plan, question)
    }

    fn aggregate_async<Out: FromRow>(
        self,
        plan: LogicalPlan<T>,
        ops: Vec<AggregateOp>,
    ) -> Self::AggregateFuture<Out> {
        (&self).aggregate_async(plan, ops)
    }
}

impl<'d, D: AsyncDriver<'d>, T: Queryable, A, I: Input<D, T>> AsyncExecutor
    for &Dataset<'d, D, T, A, I>
{
    type Error = StorageError;
    type FetchFuture<Out: FromRow> =
        DecodeRowsFuture<BoxFuture<'d, Result<Vec<Vec<Scalar>>, StorageError>>, Out>;
    type CountFuture = BoxFuture<'d, Result<usize, StorageError>>;
    type BoolFuture = BoxFuture<'d, Result<bool, StorageError>>;
    type AggregateFuture<Out: FromRow> =
        DecodeAggregateFuture<BoxFuture<'d, Result<Vec<Vec<Scalar>>, StorageError>>, Out>;

    fn fetch_async<Out: FromRow>(
        self,
        plan: LogicalPlan<Self::Entity>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        PreparedRequest::fetch_async(self.input.prepare_request(&plan, fetch.into(), None, false))
    }

    fn count_async(self, plan: LogicalPlan<Self::Entity>) -> Self::CountFuture {
        PreparedRequest::count_async(self.input.prepare_request(
            &plan,
            TerminalDemand::Count,
            None,
            false,
        ))
    }

    fn exists_async(self, plan: LogicalPlan<Self::Entity>) -> Self::BoolFuture {
        PreparedRequest::exists_async(self.input.prepare_request(
            &plan,
            TerminalDemand::Exists,
            None,
            false,
        ))
    }

    fn cardinality_async(
        self,
        plan: LogicalPlan<Self::Entity>,
        question: Cardinality,
    ) -> Self::BoolFuture {
        PreparedRequest::cardinality_async(
            self.input
                .prepare_request(&plan, TerminalDemand::Count, Some(question.bound()), false),
            question,
        )
    }

    fn aggregate_async<Out: FromRow>(
        self,
        plan: LogicalPlan<Self::Entity>,
        ops: Vec<AggregateOp>,
    ) -> Self::AggregateFuture<Out> {
        PreparedRequest::aggregate_async(self.input.prepare_request(
            &plan,
            TerminalDemand::Aggregate(ops),
            None,
            false,
        ))
    }
}

// Both receiver forms prepare directly from a borrow. A cursor on &dataset
// must not clone the input tree just to dispatch an owned physical request.
macro_rules! dataset_readers {
    ($($borrow:tt)*) => {
        impl<'d, D, F, T, Out, Mode, A, I: Input<D, T>> RowSource<Out, Mode> for $($borrow)* Dataset<'d, D, T, A, I>
        where
            D: DriverBase<Family = F> + FamilyRowDriver<'d, F>,
            T: Queryable,
            Out: FromRow,
        {
            type Item = Out;
            type Error = StorageError;
            type Cursor<'c>
                = DecodedCursor<D::RowCursor<'c>, Out>
            where
                Self: 'c,
                Out: 'c,
                Mode: 'c;
            type OpenFuture<'c>
                = OpenDecodedFuture<D::OpenRowFuture<'c>, Out>
            where
                Self: 'c,
                Out: 'c,
                Mode: 'c;

            fn open_rows<'c>(self, plan: Plan<Self::Entity, Out, Mode>) -> Self::OpenFuture<'c>
            where
                Self: 'c,
                Out: 'c,
                Mode: 'c,
            {
                self.open_rows_with_options(plan, true)
            }

            fn open_rows_with_options<'c>(
                self,
                plan: Plan<Self::Entity, Out, Mode>,
                exact_output_total: bool,
            ) -> Self::OpenFuture<'c>
            where
                Self: 'c,
                Out: 'c,
                Mode: 'c,
            {
                PreparedRequest::open_async(self.input.prepare_request(
                    &plan,
                    TerminalDemand::ROWS,
                    None,
                    exact_output_total,
                ))
            }
        }

        impl<'d, D, F, T, Out, Mode, A, I: Input<D, T>> SyncRowSource<Out, Mode> for $($borrow)* Dataset<'d, D, T, A, I>
        where
            D: DriverBase<Family = F> + FamilySyncRowDriver<'d, F>,
            T: Queryable,
            Out: FromRow,
        {
            fn open_rows_sync<'c>(
                self,
                plan: Plan<Self::Entity, Out, Mode>,
            ) -> Result<(RunFacts, Self::Cursor<'c>), Self::Error>
            where
                Self: 'c,
                Out: 'c,
                Mode: 'c,
            {
                self.open_rows_sync_with_options(plan, true)
            }

            fn open_rows_sync_with_options<'c>(
                self,
                plan: Plan<Self::Entity, Out, Mode>,
                exact_output_total: bool,
            ) -> Result<(RunFacts, Self::Cursor<'c>), Self::Error>
            where
                Self: 'c,
                Out: 'c,
                Mode: 'c,
            {
                self.input.prepare_request(
                    &plan,
                    TerminalDemand::ROWS,
                    None,
                    exact_output_total,
                )?
                .open_sync()
            }

            fn next_row_sync<'c>(
                cursor: &mut Self::Cursor<'c>,
            ) -> Result<Option<Self::Item>, Self::Error>
            where
                Self: 'c,
                Out: 'c,
                Mode: 'c,
            {
                D::next_row_cursor_sync(&mut cursor.inner)?
                    .map(decode_row::<Out>)
                    .transpose()
            }
        }

        impl<D: DriverBase, T: Queryable, A, I: Input<D, T>> ExplainSource for $($borrow)* Dataset<'_, D, T, A, I> {
            type Explanation = D::Explanation;
            type Demand = Inspection;

            fn explain_error(error: linqr::question::PreparationError) -> Self::Explanation {
                D::explain_error(StorageError::unsupported(error))
            }

            fn explain_plan(
                self,
                plan: LogicalPlan<Self::Entity>,
                demand: Self::Demand,
                description: String,
            ) -> Self::Explanation {
                PreparedRequest::explain_with(
                    self.input.prepare_request(&plan, demand.demand, demand.bound, false),
                    description,
                )
            }
        }
    };
}
dataset_readers!();
dataset_readers!(&);

// ============================================================================
// Unit tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, GuardedError};
    use linqr::ir::ColumnDef;
    use linqr::prelude::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::task::{RawWaker, RawWakerVTable, Waker};

    fn noop_waker() -> Waker {
        fn clone(_: *const ()) -> RawWaker {
            RawWaker::new(std::ptr::null(), &VTABLE)
        }
        fn noop(_: *const ()) {}
        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
        unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
    }

    fn block_on_ready<F: std::future::IntoFuture>(fut: F) -> F::Output {
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        let mut pinned = Box::pin(fut.into_future());
        match pinned.as_mut().poll(&mut cx) {
            Poll::Ready(out) => out,
            Poll::Pending => panic!("mock test future did not resolve immediately"),
        }
    }

    #[guard]
    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct Order {
        id: i64,
        tenant: i64,
        #[guard(class = "pii.secret", veil = "zero")]
        secret: String,
    }

    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct LineItem {
        id: i64,
        order_id: i64,
        sku: String,
    }

    #[derive(Clone, Debug)]
    struct RecordedCall {
        kind: &'static str,
        relations: Vec<String>,
        params: Vec<Scalar>,
        has_filter: bool,
        has_semi_join: bool,
        has_join: bool,
        exact_output_total: bool,
    }

    #[derive(Clone)]
    struct MockSyncDriver {
        db_id: u64,
        calls: Arc<Mutex<Vec<RecordedCall>>>,
        next_rows: Arc<Mutex<Vec<Vec<Scalar>>>>,
    }

    impl MockSyncDriver {
        fn new(db_id: u64, rows: Vec<Vec<Scalar>>) -> Self {
            Self {
                db_id,
                calls: Arc::new(Mutex::new(Vec::new())),
                next_rows: Arc::new(Mutex::new(rows)),
            }
        }

        fn record(&self, kind: &'static str, req: &PhysicalRequest<'_>) {
            let has_filter = req.template.blocks.iter().any(|b| b.filter.is_some());
            let has_semi_join = req
                .template
                .blocks
                .iter()
                .any(|b| !b.semi_joins.is_empty());
            let has_join = req.template.join.is_some();
            self.calls.lock().unwrap().push(RecordedCall {
                kind,
                relations: req.relations.to_vec(),
                params: req.params.clone(),
                has_filter,
                has_semi_join,
                has_join,
                exact_output_total: req.exact_output_total,
            });
        }

        fn calls(&self) -> Vec<RecordedCall> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl DriverBase for MockSyncDriver {
        type Family = SyncAdapter;
        type Explanation = Result<String, StorageError>;

        fn default_relation_name(&self, schema: &'static Schema) -> String {
            schema.entity.to_owned()
        }

        fn same_database(&self, other: &Self) -> bool {
            self.db_id == other.db_id
        }

        fn explain_request(
            &self,
            req: PhysicalRequest<'_>,
            description: String,
        ) -> Self::Explanation {
            self.record("explain", &req);
            Ok(format!("MockSync: {description}"))
        }

        fn explain_error(error: StorageError) -> Self::Explanation {
            Err(error)
        }
    }

    struct MockSyncCursor {
        rows: VecDeque<Vec<Scalar>>,
        total: Option<u64>,
    }

    impl SyncCursor for MockSyncCursor {
        type Item = Vec<Scalar>;
        type Error = StorageError;

        fn output_total(&self) -> Option<u64> {
            self.total
        }

        fn next_item(&mut self) -> Result<Option<Self::Item>, Self::Error> {
            Ok(self.rows.pop_front())
        }
    }

    impl SyncDriver for MockSyncDriver {
        type Cursor<'a> = MockSyncCursor;

        fn query_rows_sync(&self, req: PhysicalRequest<'_>) -> Result<Vec<Vec<Scalar>>, StorageError> {
            self.record("rows", &req);
            Ok(self.next_rows.lock().unwrap().clone())
        }

        fn query_count_sync(&self, req: PhysicalRequest<'_>) -> Result<usize, StorageError> {
            self.record("count", &req);
            Ok(self.next_rows.lock().unwrap().len())
        }

        fn query_exists_sync(&self, req: PhysicalRequest<'_>) -> Result<bool, StorageError> {
            self.record("exists", &req);
            Ok(!self.next_rows.lock().unwrap().is_empty())
        }

        fn open_cursor_sync<'a>(
            self,
            req: PhysicalRequest<'_>,
        ) -> Result<(RunFacts, Self::Cursor<'a>), StorageError>
        where
            Self: 'a,
        {
            self.record("cursor", &req);
            let rows = self.next_rows.lock().unwrap().clone();
            let len = rows.len() as u64;
            let facts = if req.exact_output_total {
                RunFacts::output(len)
            } else {
                RunFacts::unknown()
            };
            Ok((
                facts,
                MockSyncCursor {
                    rows: rows.into(),
                    total: req.exact_output_total.then_some(len),
                },
            ))
        }
    }

    #[derive(Clone)]
    struct MockAsyncDriver<'a> {
        db_id: u64,
        rows: Vec<Vec<Scalar>>,
        calls: Arc<Mutex<Vec<RecordedCall>>>,
        tag: &'a str,
    }

    impl<'a> MockAsyncDriver<'a> {
        fn new(db_id: u64, tag: &'a str, rows: Vec<Vec<Scalar>>) -> Self {
            Self {
                db_id,
                rows,
                calls: Arc::new(Mutex::new(Vec::new())),
                tag,
            }
        }

        fn calls(&self) -> Vec<RecordedCall> {
            self.calls.lock().unwrap().clone()
        }

        fn record(
            &self,
            kind: &'static str,
            template: &PhysicalTemplate,
            params: &[Scalar],
            relations: &[String],
            exact_output_total: bool,
        ) {
            self.calls.lock().unwrap().push(RecordedCall {
                kind,
                relations: relations.to_vec(),
                params: params.to_vec(),
                has_filter: template.blocks.iter().any(|b| b.filter.is_some()),
                has_semi_join: template.blocks.iter().any(|b| !b.semi_joins.is_empty()),
                has_join: template.join.is_some(),
                exact_output_total,
            });
        }
    }

    impl DriverBase for MockAsyncDriver<'_> {
        type Family = AsyncAdapter;
        type Explanation = BoxFuture<'static, Result<String, StorageError>>;

        fn default_relation_name(&self, schema: &'static Schema) -> String {
            schema.entity.to_owned()
        }

        fn same_database(&self, other: &Self) -> bool {
            self.db_id == other.db_id
        }

        fn explain_request(
            &self,
            req: PhysicalRequest<'_>,
            description: String,
        ) -> Self::Explanation {
            self.record(
                "explain",
                &req.template,
                &req.params,
                req.relations,
                req.exact_output_total,
            );
            Box::pin(ready(Ok(format!("MockAsync: {description}"))))
        }

        fn explain_error(error: StorageError) -> Self::Explanation {
            Box::pin(ready(Err(error)))
        }
    }

    struct MockAsyncCursor {
        rows: VecDeque<Vec<Scalar>>,
    }

    impl AsyncCursor for MockAsyncCursor {
        type Item = Vec<Scalar>;
        type Error = StorageError;
        type NextFuture<'c>
            = Ready<Result<Option<Self::Item>, Self::Error>>
        where
            Self: 'c;

        fn next_item(&mut self) -> Self::NextFuture<'_> {
            ready(Ok(self.rows.pop_front()))
        }
    }

    impl<'a> AsyncDriver<'a> for MockAsyncDriver<'a> {
        type Cursor<'c>
            = MockAsyncCursor
        where
            Self: 'c;

        fn query_rows_async(
            self,
            template: PhysicalTemplate,
            params: Vec<Scalar>,
            relations: Vec<String>,
            exact_output_total: bool,
        ) -> BoxFuture<'a, Result<Vec<Vec<Scalar>>, StorageError>> {
            self.record("rows", &template, &params, &relations, exact_output_total);
            Box::pin(ready(Ok(self.rows)))
        }

        fn query_count_async(
            self,
            template: PhysicalTemplate,
            params: Vec<Scalar>,
            relations: Vec<String>,
        ) -> BoxFuture<'a, Result<usize, StorageError>> {
            self.record("count", &template, &params, &relations, false);
            Box::pin(ready(Ok(self.rows.len())))
        }

        fn query_exists_async(
            self,
            template: PhysicalTemplate,
            params: Vec<Scalar>,
            relations: Vec<String>,
        ) -> BoxFuture<'a, Result<bool, StorageError>> {
            self.record("exists", &template, &params, &relations, false);
            Box::pin(ready(Ok(!self.rows.is_empty())))
        }

        fn open_cursor_async<'c>(
            self,
            template: PhysicalTemplate,
            params: Vec<Scalar>,
            relations: Vec<String>,
            exact_output_total: bool,
        ) -> BoxFuture<'c, Result<(RunFacts, Self::Cursor<'c>), StorageError>>
        where
            Self: 'c,
        {
            self.record("cursor", &template, &params, &relations, exact_output_total);
            let len = self.rows.len() as u64;
            let facts = if exact_output_total {
                RunFacts::output(len)
            } else {
                RunFacts::unknown()
            };
            Box::pin(ready(Ok((
                facts,
                MockAsyncCursor {
                    rows: self.rows.into(),
                },
            ))))
        }
    }

    struct DenySecret;
    impl GuardContributor<bool> for DenySecret {
        fn check_column(
            &self,
            column: &ColumnDef,
            _usage: ColumnUsage,
            allow_secret: &bool,
        ) -> AccessDecision {
            if column.note("guard", "class") == Some("pii.secret") && !*allow_secret {
                AccessDecision::Deny("secret denied".into())
            } else {
                AccessDecision::Abstain
            }
        }
    }

    #[test]
    fn db_table_scoped_permit_and_rows_work_sync_and_async() {
        let driver = MockSyncDriver::new(
            1,
            vec![
                vec![Scalar::I64(1), Scalar::I64(7), Scalar::Str("alpha".into())],
                vec![Scalar::I64(2), Scalar::I64(7), Scalar::Str("beta".into())],
            ],
        );
        let db = Db::new(driver.clone());
        let orders: Table<'_, _, Order> = db.table();
        let items: Collection<'_, _, LineItem> = db.collection_named("items");
        assert_eq!(orders.name(), "Order");
        assert_eq!(items.name(), "items");

        // `.all().run()` and `.all().await` on borrowed `&Table`
        let got = orders.clone().all().run().unwrap();
        assert_eq!(got.len(), 2);
        let got_async = block_on_ready((&orders).all()).unwrap();
        assert_eq!(got_async, got);

        // `.scoped(..)` pushes mandatory filter ahead of stage 0 even with `.take(1)`
        let scoped = (&orders).scoped(|o| o.tenant == 7);
        let scoped_got = scoped.take(1).all().run().unwrap();
        assert_eq!(scoped_got.len(), 2);
        let last = driver.calls().pop().unwrap();
        assert_eq!(last.kind, "rows");
        assert!(!last.exact_output_total);
        assert!(last.has_filter);
        assert!(last.params.contains(&Scalar::I64(7)));

        // `.permit(&permit)` checks column access before hitting the driver and pushes row scope
        let guard = Guard::new().with(DenySecret);
        let permit = Permit::new(Order::filter(|o| o.tenant == 9), guard, false);
        let denied = orders.permit(&permit).all().run();
        assert!(matches!(denied, Err(GuardedError::Denied(_))));

        let permitted = orders
            .permit(&permit)
            .query(|o| o.id > 0)
            .pluck(|o| (o.id, o.tenant))
            .run()
            .unwrap();
        assert_eq!(permitted.len(), 2);
        let permit_call = driver.calls().pop().unwrap();
        assert!(permit_call.has_filter);
        assert!(permit_call.params.contains(&Scalar::I64(9)));
        // `o.id > 0` canonicalizes to `o.id >= 1`
        assert!(permit_call.params.contains(&Scalar::I64(1)));

        // `.rows()` pull cursor works both synchronously (`next_sync`) and asynchronously (`next().await`)
        let mut sync_rows = orders.clone().rows();
        assert_eq!(sync_rows.next_sync().unwrap().unwrap().id, 1);
        assert_eq!(sync_rows.next_sync().unwrap().unwrap().id, 2);
        assert_eq!(sync_rows.next_sync().unwrap(), None);
        assert_eq!(sync_rows.total(), Some(2));
        assert!(driver.calls().pop().unwrap().exact_output_total);

        let mut async_rows = (&orders).rows();
        assert_eq!(block_on_ready(async_rows.next()).unwrap().unwrap().id, 1);
        assert_eq!(block_on_ready(async_rows.next()).unwrap().unwrap().id, 2);
        assert_eq!(block_on_ready(async_rows.next()).unwrap(), None);

        // `.explain()` works on `Query`
        let explained = (&orders).query(|o| o.tenant == 7).explain().unwrap();
        assert!(explained.starts_with("MockSync: "));
    }

    #[test]
    fn joins_and_semi_joins_lower_and_enforce_same_database() {
        let driver = MockSyncDriver::new(
            1,
            vec![vec![Scalar::I64(10), Scalar::Str("sku-1".into())]],
        );
        let db = Db::new(driver.clone());
        let orders: Table<'_, _, Order> = db.table();
        let items: Table<'_, _, LineItem> = db.table_named("line_items");

        // `.inner_join(..)`
        let joined = (&orders)
            .inner_join(&items, |o, i| o.id == i.order_id)
            .select(|o, i| (o.id, i.sku))
            .all()
            .run()
            .unwrap();
        assert_eq!(joined, vec![(10, "sku-1".to_owned())]);
        let join_call = driver.calls().pop().unwrap();
        assert!(join_call.has_join);
        assert_eq!(join_call.relations, vec!["Order", "line_items"]);

        // `.left_join(..)`
        let left_res = (&orders)
            .left_join(&items, |o, i| o.id == i.order_id)
            .select(|o, i| (o.id, i.sku))
            .all()
            .run();
        match left_res {
            Ok(rows) => assert_eq!(rows, vec![(10, Some("sku-1".to_owned()))]),
            Err(StorageError::Eval(EvalError::UnsupportedJoin(_))) => {}
            Err(other) => panic!("unexpected left_join error: {other}"),
        }

        // `.has(..)` semi-join
        let related_driver = MockSyncDriver::new(
            1,
            vec![vec![Scalar::I64(10), Scalar::I64(7), Scalar::Str("ok".into())]],
        );
        let rdb = Db::new(related_driver.clone());
        let r_orders: Table<'_, _, Order> = rdb.table();
        let r_items: Table<'_, _, LineItem> = rdb.table_named("line_items");
        let has_rows = r_orders
            .has(&r_items, |o, i| o.id == i.order_id)
            .all()
            .run()
            .unwrap();
        assert_eq!(has_rows.len(), 1);
        let has_call = related_driver.calls().pop().unwrap();
        assert!(has_call.has_semi_join);
        assert_eq!(has_call.relations, vec!["Order", "line_items"]);

        // Cross-database join & semi-join fail with `DriverBase::cross_database_error`
        let other_db = Db::new(MockSyncDriver::new(2, vec![]));
        let other_items: Table<'_, _, LineItem> = other_db.table();
        let cross_join_err = (&orders)
            .inner_join(&other_items, |o, i| o.id == i.order_id)
            .count()
            .run()
            .unwrap_err();
        assert!(cross_join_err.is_refusal());

        let cross_has_err = orders
            .has(&other_items, |o, i| o.id == i.order_id)
            .exists()
            .run()
            .unwrap_err();
        assert!(cross_has_err.is_refusal());
    }

    #[test]
    fn async_driver_works_across_borrowed_lifetime() {
        let marker = String::from("borrowed");
        let driver = MockAsyncDriver::new(
            1,
            marker.as_str(),
            vec![vec![Scalar::I64(42), Scalar::I64(1), Scalar::Str("secret".into())]],
        );
        let db = Db::new(driver.clone());
        assert_eq!(db.driver().tag, "borrowed");
        let orders: Table<'_, _, Order> = db.table();

        let all = block_on_ready((&orders).all()).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, 42);

        let mut rows = (&orders).rows();
        assert_eq!(block_on_ready(rows.next()).unwrap().unwrap().id, 42);
        assert_eq!(block_on_ready(rows.next()).unwrap(), None);
        assert_eq!(rows.total(), Some(1));

        let explained = block_on_ready((&orders).query(|o| o.id == 42).explain()).unwrap();
        assert!(explained.starts_with("MockAsync: "));

        let calls = driver.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].kind, "rows");
        assert_eq!(calls[1].kind, "cursor");
        assert!(calls[1].exact_output_total);
        assert_eq!(calls[2].kind, "explain");
    }

    #[test]
    fn guard_and_permitted_datasets_preserve_restrictions_across_joins_and_semi_joins() {
        #[guard]
        #[derive(Queryable, Clone, Debug, PartialEq)]
        struct CostLine {
            id: i64,
            order_id: i64,
            sku: String,
            #[guard(class = "fin.cost")]
            unit_cost: i64,
        }

        struct DenyClassified;
        impl GuardContributor<()> for DenyClassified {
            fn check_column(
                &self,
                column: &ColumnDef,
                _usage: ColumnUsage,
                _ctx: &(),
            ) -> AccessDecision {
                if column.note("guard", "class").is_some() {
                    AccessDecision::Deny("classified".into())
                } else {
                    AccessDecision::Abstain
                }
            }
        }

        let driver = MockSyncDriver::new(
            1,
            vec![vec![Scalar::I64(10), Scalar::Str("sku-1".into())]],
        );
        let db = Db::new(driver.clone());
        let orders: Table<'_, _, Order> = db.table();
        let lines: Table<'_, _, CostLine> = db.table();

        let guard = Guard::new().with(DenyClassified);
        let joined_guard = Guard::for_entity::<Order>()
            .with(DenyClassified)
            .join(&Guard::for_entity::<CostLine>().with(DenyClassified));

        // 1. Pre-join branch filter on `Order.secret` or `CostLine.unit_cost` is denied by `.guarded(..)`
        let pre_left = (&orders)
            .query(|o| o.secret == "vip")
            .inner_join(&lines, |o, l| o.id == l.order_id)
            .select(|o, l| (o.id, l.sku))
            .guarded(&joined_guard, &())
            .all()
            .run();
        assert!(matches!(
            pre_left,
            Err(GuardedError::Denied(ref d)) if d.field == "secret" && d.usage == ColumnUsage::Filter
        ));

        let pre_right = (&orders)
            .left_join(
                (&lines).query(|l| l.unit_cost > 0),
                |o, l| o.id == l.order_id,
            )
            .select(|o, l| (o.id, l.sku))
            .guarded(&joined_guard, &())
            .all()
            .run();
        assert!(matches!(
            pre_right,
            Err(GuardedError::Denied(ref d)) if d.field == "unit_cost" && d.usage == ColumnUsage::Filter
        ));

        // 2. Semi-join right-branch filter on `CostLine.unit_cost` is denied by `.guarded(..)`
        let semi_denied = (&orders)
            .has(
                (&lines).query(|l| l.unit_cost > 0),
                |o, l| o.id == l.order_id,
            )
            .select(|o| o.id)
            .guarded(&guard, &())
            .all()
            .run();
        assert!(matches!(
            semi_denied,
            Err(GuardedError::Denied(ref d)) if d.field == "unit_cost" && d.usage == ColumnUsage::Filter
        ));

        // 3. System `.scoped(..)` mandatory predicates NEVER trip user column guards!
        let scoped_orders: ScopedTable<'_, _, Order> =
            (&orders).scoped(|o| o.secret == "system_tag");
        let scoped_ok = (&scoped_orders)
            .inner_join(&lines, |o, l| o.id == l.order_id)
            .select(|o, l| (o.id, l.sku))
            .guarded(&guard, &())
            .all()
            .run()
            .unwrap();
        assert_eq!(scoped_ok, vec![(10, "sku-1".to_owned())]);

        // 4. `Permitted<Table>` participates directly in `.inner_join(..)` and `.has(..)`,
        //    prepending its mandatory row scope AND enforcing column rules!
        let order_permit = Permit::new(Order::filter(|o| o.tenant == 42), guard.clone(), ());
        let line_permit = Permit::new(CostLine::filter(|l| l.id > 0), guard.clone(), ());
        let p_orders = orders.permit(&order_permit);
        let p_lines = lines.permit(&line_permit);

        let p_denied = (&p_orders)
            .inner_join(&p_lines, |o, l| o.id == l.order_id)
            .select(|o, l| (o.secret, l.sku))
            .all()
            .run();
        assert!(matches!(
            p_denied,
            Err(StorageError::Eval(EvalError::AccessDenied { ref field, .. })) if field == "secret"
        ));

        let p_semi_denied = (&orders)
            .has(
                (&p_lines).query(|l| l.unit_cost > 100),
                |o, l| o.id == l.order_id,
            )
            .count()
            .run();
        assert!(matches!(
            p_semi_denied,
            Err(StorageError::Eval(EvalError::AccessDenied { ref field, .. })) if field == "unit_cost"
        ));

        let driver2 = MockSyncDriver::new(
            1,
            vec![vec![Scalar::I64(10), Scalar::Str("sku-1".into())]],
        );
        let db2 = Db::new(driver2.clone());
        let narrowed = order_permit.and_filter(&Order::filter(|o| o.id >= 5));
        let p_orders2 = db2.table::<Order>().permit(&order_permit).permit(&narrowed);
        let p_lines2 = db2.table::<CostLine>().permit(&line_permit);
        let p_ok = (&p_orders2)
            .inner_join(&p_lines2, |o, l| o.id == l.order_id)
            .select(|o, l| (o.id, l.sku))
            .all()
            .run()
            .unwrap();
        assert_eq!(p_ok, vec![(10, "sku-1".to_owned())]);
        let call = driver2.calls().pop().unwrap();
        assert!(call.has_join);
        assert_eq!(
            call.params
                .iter()
                .filter(|p| **p == Scalar::I64(42))
                .count(),
            1
        );
        assert!(call.params.contains(&Scalar::I64(5)));
    }
}
