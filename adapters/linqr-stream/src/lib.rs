//! Query a stream of Rust rows and follow changes to a saved answer.
//!
//! [`Feed`] evaluates filters, projections, windows and aggregates in arrival
//! order. An open feed has no known total. It stops polling when its input
//! closes, a `take` window fills or the consumer drops the reader. Sorting,
//! grouping, distinct rows and joins are refused before the first poll.
//!
//! Use `feed.changes(&question)` to fold arrivals into a running answer.
//! [`watch_on`] / [`WatchOnExt`] lets any cloneable source refresh a saved
//! [`Question`] only when an explicit invalidation stream yields a signal.
//!
//! ```
//! use futures_core::Stream;
//! use linqr::prelude::*;
//! use linqr_stream::{Feed, FeedError};
//!
//! #[derive(Queryable)]
//! struct Event { id: u64, visible: bool }
//!
//! async fn print_visible(stream: impl Stream<Item = Event>) -> Result<(), FeedError> {
//!     let mut rows = Feed::new(stream)
//!         .query(|event| event.visible)
//!         .take(10)
//!         .select(q!(|event| event.id))
//!         .rows();
//!     while let Some(id) = rows.next().await? {
//!         println!("{id}");
//!     }
//!     Ok(())
//! }
//! ```

mod changes;
pub use changes::{transition, watch_on, ChangeKind, Changes, WatchOn, WatchOnExt};
use futures_core::Stream;
use linqr::cardinality::Cardinality;
use linqr::collections::MemItem;
use linqr::exec::AsyncAdapter;
use linqr::ir::{
    eval_expr, AggregateAcc, AggregateOp, Filter, LogicalPlan, LogicalStage, Scalar,
};
use linqr::join::{
    JoinBackend, JoinExpression, JoinSource, JoinStart, JoinTree, JoinedTreeSource,
    RelationshipBackend,
};
use linqr::monitor::RunFacts;
use linqr::query::{AsyncExecutor, Fetch, IntoFilter};
use linqr::rows::{AsyncCursor, RowSource};
use linqr::scoped::{prepend_scope_logical, prepend_scope_logical_ops, prepend_scope_plan};
use linqr::streaming::{eval_projected_scalars, StreamingSelection, StreamingStages};
use linqr::{EvalError, FromRow, LinqSource, Plan, PlanAlgebraError, Queryable, Question};
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::task::{Context, Poll};

// Keep a permanently ready upstream from monopolizing the runtime.
const ROWS_PER_POLL: usize = 64;

/// A fallible sequence. Ordinary streams need no wrapper. A source with startup
/// work can delay the cursor open until it is ready to deliver results.
pub trait RowStream {
    type Item;

    fn poll_open(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), FeedError>> {
        Poll::Ready(Ok(()))
    }

    /// Must also start the source on first demand from a terminal or cursor.
    fn poll_row(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Self::Item>, FeedError>>;
}

impl<S: Stream> RowStream for S {
    type Item = S::Item;
    fn poll_row(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Self::Item>, FeedError>> {
        self.poll_next(cx).map(Ok)
    }
}

/// A source that owns its stream for the lifetime of a run.
pub struct Feed<S> {
    stream: S,
}

impl<S: RowStream> Feed<S> {
    pub fn new(stream: S) -> Self {
        Self { stream }
    }

    /// Recover an unopened input to configure it before executing a query.
    pub fn into_inner(self) -> S {
        self.stream
    }
}

impl<S: RowStream> Feed<S>
where
    S::Item: Queryable,
{
    /// Returns a sealed stream handle that only observes arrivals matching `f`.
    /// The mandatory scope runs ahead of stage 0 and cannot be widened by `.or(..)` or `.take(..)`.
    pub fn scoped<R, F>(self, f: F) -> ScopedFeed<S>
    where
        R: IntoFilter<S::Item>,
        F: Fn(&<S::Item as Queryable>::Proxy) -> R,
    {
        ScopedFeed {
            stream: self.stream,
            mandatory_scope: S::Item::filter(f),
        }
    }

    /// Seals a typed [`Filter`] ahead of all caller-supplied query stages.
    pub fn scoped_filter(self, filter: &Filter<S::Item>) -> ScopedFeed<S> {
        ScopedFeed {
            stream: self.stream,
            mandatory_scope: filter.clone(),
        }
    }

    /// Validates and seals a filter-only [`Plan`] ahead of all caller-supplied query stages.
    pub fn try_scoped_plan(self, plan: &Plan<S::Item>) -> Result<ScopedFeed<S>, PlanAlgebraError> {
        let filter = Filter::try_from(plan.clone())?;
        Ok(self.scoped_filter(&filter))
    }
}

/// A live stream source with a private, mandatory filter applied ahead of stage 0.
pub struct ScopedFeed<S: RowStream>
where
    S::Item: Queryable,
{
    stream: S,
    mandatory_scope: Filter<S::Item>,
}

impl<S: RowStream> ScopedFeed<S>
where
    S::Item: Queryable,
{
    /// Narrows this scoped feed further by conjoining another mandatory filter.
    pub fn scoped<R, F>(self, f: F) -> Self
    where
        R: IntoFilter<S::Item>,
        F: Fn(&<S::Item as Queryable>::Proxy) -> R,
    {
        Self {
            stream: self.stream,
            mandatory_scope: self.mandatory_scope.query(f),
        }
    }

    /// Narrows this scoped feed further by conjoining another typed [`Filter`].
    pub fn scoped_filter(self, filter: &Filter<S::Item>) -> Self {
        Self {
            stream: self.stream,
            mandatory_scope: self.mandatory_scope.then(filter),
        }
    }

    /// Validates and narrows this scoped feed further with a filter-only [`Plan`].
    pub fn try_scoped_plan(self, plan: &Plan<S::Item>) -> Result<Self, PlanAlgebraError> {
        let filter = Filter::try_from(plan.clone())?;
        Ok(self.scoped_filter(&filter))
    }
}

impl<S: RowStream> LinqSource for Feed<S>
where
    S::Item: Queryable,
{
    type Entity = S::Item;
    type Family = AsyncAdapter;
}

impl<S: RowStream> LinqSource for ScopedFeed<S>
where
    S::Item: Queryable,
{
    type Entity = S::Item;
    type Family = AsyncAdapter;
}

/// A feed could not execute its plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FeedError {
    /// A failure opening or reading the upstream source.
    Input(std::io::ErrorKind, String),
    UnsupportedSort,
    UnsupportedGroup,
    UnsupportedDistinct,
    UnsupportedJoin,
    Evaluation(EvalError),
}

fn unsupported_barrier<T: Queryable>(plan: &LogicalPlan<T>) -> FeedError {
    for stage in plan.stages() {
        match stage {
            LogicalStage::Group(spec) => {
                return if spec.distinct {
                    FeedError::UnsupportedDistinct
                } else {
                    FeedError::UnsupportedGroup
                };
            }
            LogicalStage::Sort(_) => return FeedError::UnsupportedSort,
            _ => {}
        }
    }
    FeedError::UnsupportedSort
}

fn prepare_stages<T: Queryable>(plan: LogicalPlan<T>) -> Result<StreamingStages<T>, FeedError> {
    plan.validate()?;
    let barrier = unsupported_barrier(&plan);
    StreamingStages::new(plan).ok_or(barrier)
}

fn prepare_selection<T: Queryable, Out: FromRow, M>(
    plan: Plan<T, Out, M>,
) -> Result<StreamingSelection<T, Out, M>, FeedError> {
    plan.validate()?;
    let barrier = unsupported_barrier(&plan);
    StreamingSelection::new(plan).ok_or(barrier)
}

impl From<EvalError> for FeedError {
    fn from(error: EvalError) -> Self {
        Self::Evaluation(error)
    }
}

impl fmt::Display for FeedError {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Input(_, message) => fmt.write_str(message),
            Self::UnsupportedSort => fmt.write_str("live feeds do not support sorting"),
            Self::UnsupportedGroup => fmt.write_str("live feeds do not support unbounded group_by"),
            Self::UnsupportedDistinct => {
                fmt.write_str("live feeds do not support unbounded distinct")
            }
            Self::UnsupportedJoin => fmt.write_str("live feeds do not support unbounded joins"),
            Self::Evaluation(error) => error.fmt(fmt),
        }
    }
}

impl std::error::Error for FeedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Input(..)
            | Self::UnsupportedSort
            | Self::UnsupportedGroup
            | Self::UnsupportedDistinct
            | Self::UnsupportedJoin => None,
            Self::Evaluation(error) => Some(error),
        }
    }
}

mod fold;
pub use fold::{FeedAggregate, FeedCount, FeedDecision, FeedNotExists, RollingQuestion};
use fold::{FeedFold, Measures, Tally};

#[doc(hidden)]
pub enum CollectedRows<T> {
    Entities(Vec<T>),
    Projected(Vec<Vec<Scalar>>),
}

struct FeedCollect<S: RowStream>
where
    S::Item: Queryable,
{
    stream: Option<Pin<Box<S>>>,
    plan: LogicalPlan<S::Item>,
    stages: Result<StreamingStages<S::Item>, FeedError>,
    rows: Option<CollectedRows<S::Item>>,
    opened: bool,
}

impl<S: RowStream> FeedCollect<S>
where
    S::Item: Queryable,
{
    fn start(stream: S, plan: LogicalPlan<S::Item>) -> Self {
        let rows = if plan.projections().is_empty() {
            CollectedRows::Entities(Vec::new())
        } else {
            CollectedRows::Projected(Vec::new())
        };
        let stages = prepare_stages(plan.clone());
        Self {
            stream: Some(Box::pin(stream)),
            plan,
            stages,
            rows: Some(rows),
            opened: false,
        }
    }
}

#[doc(hidden)]
pub struct FeedLimitedCollect<S: RowStream>
where
    S::Item: Queryable,
{
    inner: FeedCollect<S>,
    limit_one: bool,
}

impl<S: RowStream> Future for FeedLimitedCollect<S>
where
    S::Item: Queryable,
{
    type Output = Result<CollectedRows<S::Item>, FeedError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };
        let stages = match this.inner.stages.as_mut() {
            Ok(stages) => stages,
            Err(err) => {
                let err = err.clone();
                this.inner.stream = None;
                return Poll::Ready(Err(err));
            }
        };
        if stages.is_done() {
            this.inner.stream = None;
            return Poll::Ready(Ok(this.inner.rows.take().unwrap()));
        }
        let stream = this
            .inner
            .stream
            .as_mut()
            .expect("feed was polled after completion");
        if !this.inner.opened {
            match stream.as_mut().poll_open(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(err)) => {
                    this.inner.stream = None;
                    return Poll::Ready(Err(err));
                }
                Poll::Ready(Ok(())) => this.inner.opened = true,
            }
        }
        for _ in 0..ROWS_PER_POLL {
            if stages.is_done() {
                this.inner.stream = None;
                return Poll::Ready(Ok(this.inner.rows.take().unwrap()));
            }
            let row = match stream.as_mut().poll_row(cx) {
                Poll::Ready(Ok(Some(row))) => row,
                Poll::Ready(Ok(None)) => {
                    this.inner.stream = None;
                    return Poll::Ready(Ok(this.inner.rows.take().unwrap()));
                }
                Poll::Ready(Err(err)) => {
                    this.inner.stream = None;
                    return Poll::Ready(Err(err));
                }
                Poll::Pending => return Poll::Pending,
            };
            match stages.accept(&row) {
                Ok(true) => {
                    match this.inner.rows.as_mut().unwrap() {
                        CollectedRows::Entities(items) => items.push(row),
                        CollectedRows::Projected(proj) => {
                            let vals = eval_projected_scalars(&row, &this.inner.plan)?
                                .expect("projected plan has projections");
                            proj.push(vals);
                        }
                    }
                    if this.limit_one {
                        this.inner.stream = None;
                        return Poll::Ready(Ok(this.inner.rows.take().unwrap()));
                    }
                }
                Ok(false) => {}
                Err(error) => {
                    this.inner.stream = None;
                    return Poll::Ready(Err(FeedError::Evaluation(error)));
                }
            }
        }
        if stages.is_done() {
            this.inner.stream = None;
            return Poll::Ready(Ok(this.inner.rows.take().unwrap()));
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

fn decode_collected_feed<T: Queryable, Out: FromRow>(
    collected: CollectedRows<T>,
) -> Result<Vec<Out>, FeedError> {
    match collected {
        CollectedRows::Entities(items) => items
            .into_iter()
            .map(|item| item.into_out().map_err(FeedError::from))
            .collect(),
        CollectedRows::Projected(rows) => rows
            .into_iter()
            .map(|row| {
                Out::try_from_row(&mut row.into_iter())
                    .map_err(|error| EvalError::from(error).into())
            })
            .collect(),
    }
}

/// Future resolving [`AsyncExecutor::fetch_async`] on a [`Feed`] or [`ScopedFeed`].
#[doc(hidden)]
pub struct FeedFetchFuture<S: RowStream, Out>
where
    S::Item: Queryable,
{
    inner: FeedLimitedCollect<S>,
    _out: PhantomData<fn() -> Out>,
}

impl<S: RowStream, Out: FromRow> Future for FeedFetchFuture<S, Out>
where
    S::Item: Queryable,
{
    type Output = Result<Vec<Out>, FeedError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let inner = unsafe { self.map_unchecked_mut(|s| &mut s.inner) };
        match inner.poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(res) => Poll::Ready(res.and_then(decode_collected_feed::<S::Item, Out>)),
        }
    }
}

/// Future returned by [`RowSource::open_rows`] on a [`Feed`] or [`ScopedFeed`].
#[doc(hidden)]
pub struct OpenFeedFuture<S: RowStream, Out, M>
where
    S::Item: Queryable,
{
    stream: Option<Pin<Box<S>>>,
    selection: Option<Result<StreamingSelection<S::Item, Out, M>, FeedError>>,
}

impl<S: RowStream, Out: FromRow, M> Future for OpenFeedFuture<S, Out, M>
where
    S::Item: Queryable,
{
    type Output = Result<(RunFacts, FeedCursor<S, Out, M>), FeedError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };
        let selection = match this
            .selection
            .take()
            .expect("OpenFeedFuture polled after completion")
        {
            Ok(selection) => selection,
            Err(err) => {
                this.stream = None;
                return Poll::Ready(Err(err));
            }
        };
        if selection.is_done() {
            this.stream = None;
            return Poll::Ready(Ok((
                RunFacts::stream(),
                FeedCursor {
                    stream: None,
                    selection,
                    seen_delta: 0,
                },
            )));
        }
        let stream = this
            .stream
            .as_mut()
            .expect("OpenFeedFuture polled after completion");
        match stream.as_mut().poll_open(cx) {
            Poll::Pending => {
                this.selection = Some(Ok(selection));
                Poll::Pending
            }
            Poll::Ready(Err(err)) => {
                this.stream = None;
                Poll::Ready(Err(err))
            }
            Poll::Ready(Ok(())) => Poll::Ready(Ok((
                RunFacts::stream(),
                FeedCursor {
                    stream: this.stream.take(),
                    selection,
                    seen_delta: 0,
                },
            ))),
        }
    }
}

/// Live pull-first cursor backing [`Feed`]'s and [`ScopedFeed`]'s [`RowSource`].
pub struct FeedCursor<S: RowStream, Out, M>
where
    S::Item: Queryable,
{
    stream: Option<Pin<Box<S>>>,
    selection: StreamingSelection<S::Item, Out, M>,
    seen_delta: u64,
}

impl<S: RowStream, Out: FromRow, M> FeedCursor<S, Out, M>
where
    S::Item: Queryable,
{
    /// Opens a pull cursor directly from a [`RowStream`] and [`Plan`].
    pub fn open(stream: S, plan: Plan<S::Item, Out, M>) -> OpenFeedFuture<S, Out, M> {
        let selection = prepare_selection(plan);
        let stream = selection.is_ok().then(|| Box::pin(stream));
        OpenFeedFuture {
            stream,
            selection: Some(selection),
        }
    }
}

#[doc(hidden)]
pub struct NextFeedItem<'a, S: RowStream, Out, M>(&'a mut FeedCursor<S, Out, M>)
where
    S::Item: Queryable;

impl<S: RowStream, Out: FromRow, M> Future for NextFeedItem<'_, S, Out, M>
where
    S::Item: Queryable,
{
    type Output = Result<Option<Out>, FeedError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let rows = &mut *self.0;
        for _ in 0..ROWS_PER_POLL {
            if rows.selection.is_done() {
                rows.stream = None;
                return Poll::Ready(Ok(None));
            }
            let polled = match rows.stream.as_mut() {
                Some(stream) => stream.as_mut().poll_row(cx),
                None => return Poll::Ready(Ok(None)),
            };
            let item = match polled {
                Poll::Ready(Ok(Some(item))) => item,
                Poll::Ready(Ok(None)) => {
                    rows.stream = None;
                    return Poll::Ready(Ok(None));
                }
                Poll::Ready(Err(err)) => {
                    rows.stream = None;
                    return Poll::Ready(Err(err));
                }
                Poll::Pending => return Poll::Pending,
            };
            rows.seen_delta = rows.seen_delta.saturating_add(1);
            match rows.selection.push(item) {
                Ok(Some(out)) => {
                    if rows.selection.is_done() {
                        rows.stream = None;
                    }
                    return Poll::Ready(Ok(Some(out)));
                }
                Ok(None) => {}
                Err(err) => {
                    rows.stream = None;
                    return Poll::Ready(Err(FeedError::Evaluation(err)));
                }
            }
        }
        if rows.selection.is_done() {
            rows.stream = None;
            return Poll::Ready(Ok(None));
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

impl<S: RowStream, Out: FromRow, M> AsyncCursor for FeedCursor<S, Out, M>
where
    S::Item: Queryable,
{
    type Item = Out;
    type Error = FeedError;
    type NextFuture<'c>
        = NextFeedItem<'c, S, Out, M>
    where
        Self: 'c;

    fn take_seen_input(&mut self) -> u64 {
        std::mem::take(&mut self.seen_delta)
    }

    fn next_item(&mut self) -> Self::NextFuture<'_> {
        NextFeedItem(self)
    }
}

macro_rules! impl_feed_sources {
    ($ty:ident, |$this:ident, $plan:ident| $logical:expr, $typed_plan:expr, |$sthis:ident, $splan:ident, $sops:ident| $agg_logical:expr, $scope_opt:expr) => {
        impl<S: RowStream> AsyncExecutor for $ty<S>
        where
            S::Item: Queryable,
        {
            type Error = FeedError;
            type FetchFuture<Out: FromRow> = FeedFetchFuture<S, Out>;
            type CountFuture = FeedCount<S>;
            type BoolFuture = FeedDecision<S>;
            type AggregateFuture<Out: FromRow> = FeedAggregate<S, Out>;

            fn fetch_async<Out: FromRow>(
                self,
                $plan: LogicalPlan<S::Item>,
                fetch: Fetch,
            ) -> Self::FetchFuture<Out> {
                let $this = self;
                let effective = $logical;
                FeedFetchFuture {
                    inner: FeedLimitedCollect {
                        inner: FeedCollect::start($this.stream, effective),
                        limit_one: fetch == Fetch::First,
                    },
                    _out: PhantomData,
                }
            }

            fn count_async(self, $plan: LogicalPlan<S::Item>) -> Self::CountFuture {
                let $this = self;
                let effective = $logical;
                FeedFold::start($this.stream, effective, Tally::new(()))
            }

            fn exists_async(self, $plan: LogicalPlan<S::Item>) -> Self::BoolFuture {
                let $this = self;
                let effective = $logical;
                FeedFold::start($this.stream, effective, Tally::new(Cardinality::AtLeast(1)))
            }

            fn cardinality_async(
                self,
                $plan: LogicalPlan<S::Item>,
                question: Cardinality,
            ) -> Self::BoolFuture {
                let $this = self;
                let effective = $logical;
                FeedFold::start($this.stream, effective, Tally::new(question))
            }

            fn aggregate_async<Out: FromRow>(
                self,
                $splan: LogicalPlan<S::Item>,
                $sops: Vec<AggregateOp>,
            ) -> Self::AggregateFuture<Out> {
                let $sthis = self;
                let (effective, ops) = $agg_logical;
                let measures = Measures::new(effective.clone(), ops);
                FeedFold::start($sthis.stream, effective, measures)
            }
        }

        impl<S: RowStream, Out: FromRow, M> RowSource<Out, M> for $ty<S>
        where
            S::Item: Queryable,
        {
            type Item = Out;
            type Error = FeedError;
            type Cursor<'a>
                = FeedCursor<S, Out, M>
            where
                Self: 'a,
                Out: 'a,
                M: 'a;
            type OpenFuture<'a>
                = OpenFeedFuture<S, Out, M>
            where
                Self: 'a,
                Out: 'a,
                M: 'a;

            fn initial_facts(&self, _plan: &LogicalPlan<Self::Entity>) -> RunFacts {
                RunFacts::stream()
            }

            fn open_rows<'a>(self, $plan: Plan<S::Item, Out, M>) -> Self::OpenFuture<'a>
            where
                Self: 'a,
                Out: 'a,
                M: 'a,
            {
                let $this = self;
                let effective = $typed_plan;
                FeedCursor::open($this.stream, effective)
            }
        }

        impl<S: RowStream> $ty<S>
        where
            S::Item: Queryable,
        {
            /// Observe rolling answers to `question` from a single pass through the input stream.
            pub fn changes<K>(
                self,
                question: &Question<S::Item, K>,
            ) -> Changes<K::Rolling<S>, K::Value>
            where
                K: RollingQuestion<S::Item> + Clone,
                K::Value: PartialEq + Clone,
            {
                let (plan, op) = question.clone().into_parts();
                let split_fn = $scope_opt;
                let (stream, scope) = split_fn(self);
                Changes::new(op.start_rolling(stream, scope.as_ref(), plan))
            }
        }
    };
}

impl_feed_sources!(
    Feed,
    |this, plan| plan,
    plan,
    |this, plan, ops| (plan, ops),
    |this: Self| -> (S, Option<Filter<S::Item>>) { (this.stream, None) }
);
impl_feed_sources!(
    ScopedFeed,
    |this, plan| prepend_scope_logical(&this.mandatory_scope, &plan),
    prepend_scope_plan(&this.mandatory_scope, &plan),
    |this, plan, ops| prepend_scope_logical_ops(&this.mandatory_scope, &plan, &ops),
    |this: Self| -> (S, Option<Filter<S::Item>>) { (this.stream, Some(this.mandatory_scope)) }
);

// ============================================================================
// Zero-poll upfront refusal for unbounded joins and relationship filters
// ============================================================================

/// Join backend for [`Feed`] and [`ScopedFeed`]. Live feeds drop input streams immediately and
/// refuse unbounded joins with [`FeedError::UnsupportedJoin`] on zero upstream polls.
#[derive(Clone, Copy, Debug)]
pub struct FeedJoin;

/// Relationship-filtered source returned by `.with(..)` / `.without(..)` / `.has(..)` /
/// `.lacks(..)` on a [`Feed`] or [`ScopedFeed`]. Drops upstream streams immediately and refuses
/// execution with [`FeedError::UnsupportedJoin`] on zero polls.
pub struct FeedRelated<T: Queryable>(PhantomData<fn() -> T>);

impl<T: Queryable> LinqSource for FeedRelated<T> {
    type Entity = T;
    type Family = AsyncAdapter;
}

/// Joined source returned by `.join(..)` / `.inner_join(..)` / `.left_join(..)` on a [`Feed`] or
/// [`ScopedFeed`]. Drops upstream streams immediately and refuses execution with
/// [`FeedError::UnsupportedJoin`] on zero polls.
pub struct FeedJoined<Shape: Queryable>(PhantomData<fn() -> Shape>);

impl<Shape: Queryable> LinqSource for FeedJoined<Shape> {
    type Entity = Shape;
    type Family = AsyncAdapter;
}

impl<Shape: Queryable> JoinedTreeSource for FeedJoined<Shape> {
    type Backend = FeedJoin;

    fn join_tree(&self) -> Option<&JoinTree<Self::Backend>> {
        None
    }
}

impl<S: RowStream> JoinSource for Feed<S>
where
    S::Item: Queryable,
{
    type Backend = FeedJoin;

    fn join_leaf(self, _plan: LogicalPlan<Self::Entity>) -> Self::Backend {
        drop(self.stream);
        FeedJoin
    }
}

impl<S: RowStream> JoinStart for Feed<S> where S::Item: Queryable {}

impl<S: RowStream> JoinSource for ScopedFeed<S>
where
    S::Item: Queryable,
{
    type Backend = FeedJoin;

    fn join_leaf(self, _plan: LogicalPlan<Self::Entity>) -> Self::Backend {
        drop(self.stream);
        FeedJoin
    }
}

impl<S: RowStream> JoinStart for ScopedFeed<S> where S::Item: Queryable {}

impl<T: Queryable> JoinSource for FeedRelated<T> {
    type Backend = FeedJoin;

    fn join_leaf(self, _plan: LogicalPlan<Self::Entity>) -> Self::Backend {
        FeedJoin
    }
}

impl<T: Queryable> JoinStart for FeedRelated<T> {}

impl JoinBackend for FeedJoin {
    type Family = AsyncAdapter;
    type Source<Shape: Queryable> = FeedJoined<Shape>;

    fn into_source<Shape: Queryable>(_tree: JoinTree<Self>) -> Self::Source<Shape> {
        FeedJoined(PhantomData)
    }
}

impl<S> RelationshipBackend<S> for FeedJoin
where
    S: JoinSource<Backend = Self>,
{
    type Filtered = FeedRelated<S::Entity>;

    fn related(
        left: S,
        _plan: LogicalPlan<S::Entity>,
        _right: Self,
        _on: Result<JoinExpression, EvalError>,
        _presence: bool,
    ) -> Self::Filtered {
        drop(left);
        FeedRelated(PhantomData)
    }
}

/// Immediate error future used for zero-poll refusals on joined or relationship-filtered feeds.
pub struct FeedErrFuture<T> {
    error: Option<FeedError>,
    _out: PhantomData<fn() -> T>,
}

impl<T> FeedErrFuture<T> {
    fn new(error: FeedError) -> Self {
        Self {
            error: Some(error),
            _out: PhantomData,
        }
    }
}

impl<T> Unpin for FeedErrFuture<T> {}

impl<T> Future for FeedErrFuture<T> {
    type Output = Result<T, FeedError>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        Poll::Ready(Err(self
            .error
            .take()
            .expect("feed error future was polled after completion")))
    }
}

/// Empty refused cursor backing [`RowSource`] on [`FeedRelated`] and [`FeedJoined`].
#[doc(hidden)]
pub struct RefusedFeedCursor<Out>(PhantomData<fn() -> Out>);

impl<Out> AsyncCursor for RefusedFeedCursor<Out> {
    type Item = Out;
    type Error = FeedError;
    type NextFuture<'c>
        = FeedErrFuture<Option<Out>>
    where
        Self: 'c;

    fn next_item(&mut self) -> Self::NextFuture<'_> {
        FeedErrFuture::new(FeedError::UnsupportedJoin)
    }
}

macro_rules! impl_refused_join_source {
    ($ty:ty, $entity:ident) => {
        impl<$entity: Queryable> AsyncExecutor for $ty {
            type Error = FeedError;
            type FetchFuture<Out: FromRow> = FeedErrFuture<Vec<Out>>;
            type CountFuture = FeedErrFuture<usize>;
            type BoolFuture = FeedErrFuture<bool>;
            type AggregateFuture<Out: FromRow> = FeedErrFuture<Out>;

            fn fetch_async<Out: FromRow>(
                self,
                _plan: LogicalPlan<$entity>,
                _fetch: Fetch,
            ) -> Self::FetchFuture<Out> {
                FeedErrFuture::new(FeedError::UnsupportedJoin)
            }

            fn count_async(self, _plan: LogicalPlan<$entity>) -> Self::CountFuture {
                FeedErrFuture::new(FeedError::UnsupportedJoin)
            }

            fn exists_async(self, _plan: LogicalPlan<$entity>) -> Self::BoolFuture {
                FeedErrFuture::new(FeedError::UnsupportedJoin)
            }

            fn cardinality_async(
                self,
                _plan: LogicalPlan<$entity>,
                _question: Cardinality,
            ) -> Self::BoolFuture {
                FeedErrFuture::new(FeedError::UnsupportedJoin)
            }

            fn aggregate_async<Out: FromRow>(
                self,
                _plan: LogicalPlan<$entity>,
                _ops: Vec<AggregateOp>,
            ) -> Self::AggregateFuture<Out> {
                FeedErrFuture::new(FeedError::UnsupportedJoin)
            }
        }

        impl<$entity: Queryable, Out: FromRow, M> RowSource<Out, M> for $ty {
            type Item = Out;
            type Error = FeedError;
            type Cursor<'a>
                = RefusedFeedCursor<Out>
            where
                Self: 'a,
                Out: 'a,
                M: 'a;
            type OpenFuture<'a>
                = std::future::Ready<Result<(RunFacts, Self::Cursor<'a>), FeedError>>
            where
                Self: 'a,
                Out: 'a,
                M: 'a;

            fn initial_facts(&self, _plan: &LogicalPlan<Self::Entity>) -> RunFacts {
                RunFacts::stream()
            }

            fn open_rows<'a>(self, _plan: Plan<$entity, Out, M>) -> Self::OpenFuture<'a>
            where
                Self: 'a,
                Out: 'a,
                M: 'a,
            {
                std::future::ready(Err(FeedError::UnsupportedJoin))
            }
        }
    };
}

impl_refused_join_source!(FeedRelated<T>, T);
impl_refused_join_source!(FeedJoined<Shape>, Shape);
