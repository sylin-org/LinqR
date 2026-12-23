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
//! async fn print_visible(stream: impl Stream<Item = Event>) -> Result<(), PageError<FeedError>> {
//!     let visible = Feed::new(stream).query(|event| event.visible);
//!     let mut rows = visible.take(10).select(|event| event.id).rows();
//!     while let Some(id) = rows.next().await? {
//!         println!("{id}");
//!     }
//!     Ok(())
//! }
//! ```

// The crate README compiles and runs with the documentation tests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

mod changes;
pub use changes::{transition, watch_on, ChangeKind, Changes, WatchOnExt};
mod keyed;
pub use keyed::{
    reconcile_keyed, validate_keyed_snapshot, watch_keyed_on, watch_keyed_snapshots,
    CompleteSnapshot, KeyedCdcOp, KeyedCdcOutcome, KeyedCdcState, KeyedChange,
    KeyedChanges, KeyedError,
};
mod window;
pub use window::{SlidingWindowCount, TimeWindowError, TimedInput, WindowCount};
use futures_core::Stream;
use linqr::exec::AsyncAdapter;
use linqr::ir::{Filter, LogicalPlan};
use linqr::question::Measures;
use linqr::join::{
    JoinBackend, JoinExpression, JoinSource, JoinStart, JoinTree, JoinedTreeSource,
    RelationshipBackend,
};
use linqr::monitor::RunFacts;
use linqr::query::{AsyncExecutor, Fetch};
use linqr::rows::{AsyncCursor, RowSource};
use linqr::scoped::{prepend_scope_logical, prepend_scope_plan, NarrowScope, OneShotSource};
use linqr::streaming::{StreamBarrier, StreamingSelection, StreamingStages};
use linqr::{EvalError, FromRow, LinqSource, Plan, Queryable, Question, ScopeExt};
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::task::{Context, Poll};

// Keep a permanently ready upstream from monopolizing the runtime.
const ROWS_PER_POLL: usize = 64;

thread_local! {
    static POLL_BUDGET: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

pub(crate) struct PollBudgetGuard(bool);

impl PollBudgetGuard {
    pub(crate) fn enter() -> Self {
        let owns = POLL_BUDGET.with(|slot| {
            if slot.get().is_none() {
                slot.set(Some(ROWS_PER_POLL));
                true
            } else {
                false
            }
        });
        Self(owns)
    }
}

impl Drop for PollBudgetGuard {
    fn drop(&mut self) {
        if self.0 {
            POLL_BUDGET.with(|slot| slot.set(None));
        }
    }
}

pub(crate) fn remaining_poll_budget() -> usize {
    POLL_BUDGET.with(|slot| slot.get().unwrap_or(ROWS_PER_POLL))
}

pub(crate) fn consume_poll_budget() -> bool {
    POLL_BUDGET.with(|slot| match slot.get() {
        Some(0) => false,
        Some(n) => {
            slot.set(Some(n - 1));
            true
        }
        None => true,
    })
}

// Charge one ready item unless a nested stream already charged its input.
// Exhaustion schedules a wake. An upstream Pending supplies its own wake.
fn poll_budgeted<T>(
    cx: &mut Context<'_>,
    poll: impl FnOnce(&mut Context<'_>) -> Poll<T>,
) -> Poll<T> {
    let before = remaining_poll_budget();
    if before == 0 {
        cx.waker().wake_by_ref();
        return Poll::Pending;
    }
    let value = std::task::ready!(poll(cx));
    if remaining_poll_budget() == before {
        consume_poll_budget();
    }
    Poll::Ready(value)
}

/// Collects a finite stream of scalar changes, keyed changes or window counts.
/// Awaiting shares one poll budget across all deliveries in the same poll.
pub struct CollectStream<S, T> {
    stream: S,
    seen: Vec<T>,
}

impl<S: Unpin, T> Unpin for CollectStream<S, T> {}

impl<S, T> CollectStream<S, T> {
    fn new(stream: S) -> Self {
        Self {
            stream,
            seen: Vec::new(),
        }
    }
}

impl<S, T, E> Future for CollectStream<S, T>
where
    S: Stream<Item = Result<T, E>> + Unpin,
{
    type Output = Result<Vec<T>, E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let _budget = PollBudgetGuard::enter();
        while let Some(item) = std::task::ready!(Pin::new(&mut this.stream).poll_next(cx)) {
            this.seen.push(item?);
        }
        Poll::Ready(Ok(std::mem::take(&mut this.seen)))
    }
}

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

impl<I: Iterator> Feed<futures_util::stream::Iter<I>> {
    /// A finite feed that delivers `rows` in order, then ends.
    pub fn replay<R: IntoIterator<IntoIter = I>>(rows: R) -> Self {
        Self::new(futures_util::stream::iter(rows))
    }
}

impl<S: RowStream> ScopeExt for Feed<S>
where
    S::Item: Queryable,
{
    type Scoped = ScopedFeed<S>;

    fn scoped_filter(self, filter: &Filter<S::Item>) -> Self::Scoped {
        ScopedFeed {
            stream: self.stream,
            mandatory_scope: filter.clone(),
        }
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

impl<S: RowStream> ScopeExt for ScopedFeed<S>
where
    S::Item: Queryable,
{
    type Scoped = Self;

    fn scoped_filter(self, filter: &Filter<S::Item>) -> Self {
        self.narrow(filter)
    }
}

impl<S: RowStream> NarrowScope for ScopedFeed<S>
where
    S::Item: Queryable,
{
    type Entity = S::Item;
    type OwnedSource = Self;

    fn narrow(mut self, filter: &Filter<S::Item>) -> Self {
        self.mandatory_scope = self.mandatory_scope.then(filter);
        self
    }

    fn into_owned_source(self) -> Self {
        self
    }
}

impl<S: RowStream> OneShotSource for ScopedFeed<S> where S::Item: Queryable {}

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

impl From<StreamBarrier> for FeedError {
    fn from(barrier: StreamBarrier) -> Self {
        match barrier {
            StreamBarrier::Sort => Self::UnsupportedSort,
            StreamBarrier::Group => Self::UnsupportedGroup,
            StreamBarrier::Distinct => Self::UnsupportedDistinct,
        }
    }
}

fn prepare_stages<T: Queryable>(plan: LogicalPlan<T>) -> Result<StreamingStages<T>, FeedError> {
    plan.validate()?;
    Ok(StreamingStages::new(plan)?)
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
pub use fold::{FeedAggregate, FeedCount, RollingQuestion};
use fold::{FeedFold, Tally};

enum Read<S: RowStream, Out>
where
    S::Item: Queryable,
{
    Opening(OpenFeedFuture<S, Out, ()>),
    Reading(FeedCursor<S, Out, ()>),
}

/// Collect from the same cursor as `.rows()`, with one input budget per poll.
#[doc(hidden)]
pub struct FeedFetchFuture<S: RowStream, Out>
where
    S::Item: Queryable,
{
    state: Read<S, Out>,
    fetch: Fetch,
    rows: Vec<Out>,
}

// Only the boxed stream is pinned. Results move out of the vector on completion.
impl<S: RowStream, Out> Unpin for FeedFetchFuture<S, Out> where S::Item: Queryable {}

impl<S: RowStream, Out: FromRow> Future for FeedFetchFuture<S, Out>
where
    S::Item: Queryable,
{
    type Output = Result<Vec<Out>, FeedError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let Read::Opening(open) = &mut this.state {
            let (_, cursor) = std::task::ready!(Pin::new(open).poll(cx))?;
            this.state = Read::Reading(cursor);
        }
        let Read::Reading(cursor) = &mut this.state else { unreachable!() };
        let mut budget = ROWS_PER_POLL;
        while let Some(row) = std::task::ready!(cursor.poll_item(cx, &mut budget))? {
            this.rows.push(row);
            if this.fetch == Fetch::First {
                cursor.stream = None;
                break;
            }
        }
        Poll::Ready(Ok(std::mem::take(&mut this.rows)))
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

// The stream is pinned independently. The selection moves into the cursor.
impl<S: RowStream, Out, M> Unpin for OpenFeedFuture<S, Out, M> where S::Item: Queryable {}

impl<S: RowStream, Out: FromRow, M> Future for OpenFeedFuture<S, Out, M>
where
    S::Item: Queryable,
{
    type Output = Result<(RunFacts, FeedCursor<S, Out, M>), FeedError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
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
    fn poll_item(
        &mut self,
        cx: &mut Context<'_>,
        budget: &mut usize,
    ) -> Poll<Result<Option<Out>, FeedError>> {
        while *budget > 0 {
            *budget -= 1;
            if self.selection.is_done() {
                self.stream = None;
                return Poll::Ready(Ok(None));
            }
            let polled = match self.stream.as_mut() {
                Some(stream) => stream.as_mut().poll_row(cx),
                None => return Poll::Ready(Ok(None)),
            };
            let item = match polled {
                Poll::Ready(Ok(Some(item))) => item,
                Poll::Ready(Ok(None)) => {
                    self.stream = None;
                    return Poll::Ready(Ok(None));
                }
                Poll::Ready(Err(err)) => {
                    self.stream = None;
                    return Poll::Ready(Err(err));
                }
                Poll::Pending => return Poll::Pending,
            };
            self.seen_delta = self.seen_delta.saturating_add(1);
            match self.selection.push(item) {
                Ok(Some(out)) => {
                    if self.selection.is_done() {
                        self.stream = None;
                    }
                    return Poll::Ready(Ok(Some(out)));
                }
                Ok(None) => {}
                Err(err) => {
                    self.stream = None;
                    return Poll::Ready(Err(FeedError::Evaluation(err)));
                }
            }
        }
        if self.selection.is_done() {
            self.stream = None;
            return Poll::Ready(Ok(None));
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }

    /// Opens a pull cursor directly from a [`RowStream`] and [`Plan`].
    pub fn open(stream: S, plan: Plan<S::Item, Out, M>) -> OpenFeedFuture<S, Out, M> {
        Self::open_logical(stream, plan.into())
    }

    fn open_logical(stream: S, plan: LogicalPlan<S::Item>) -> OpenFeedFuture<S, Out, M> {
        let selection = plan.validate().map_err(FeedError::from)
            .and_then(|_| StreamingSelection::from_logical(plan).map_err(FeedError::from));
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
        let mut budget = ROWS_PER_POLL;
        self.0.poll_item(cx, &mut budget)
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
    ($ty:ident, |$this:ident, $plan:ident| $logical:expr, $typed_plan:expr, $scope_opt:expr) => {
        impl<S: RowStream> AsyncExecutor for $ty<S>
        where
            S::Item: Queryable,
        {
            type Error = FeedError;
            type FetchFuture<Out: FromRow> = FeedFetchFuture<S, Out>;
            type CountFuture = FeedCount<S>;
            type AggregateFuture<Out: FromRow> = FeedAggregate<S, Out>;

            fn fetch_async<Out: FromRow>(
                self,
                $plan: LogicalPlan<S::Item>,
                fetch: Fetch,
            ) -> Self::FetchFuture<Out> {
                let $this = self;
                let effective = $logical;
                FeedFetchFuture {
                    state: Read::Opening(FeedCursor::open_logical($this.stream, effective)),
                    fetch,
                    rows: Vec::new(),
                }
            }

            fn count_async(self, $plan: LogicalPlan<S::Item>) -> Self::CountFuture {
                let $this = self;
                let effective = $logical;
                FeedFold::start(
                    $this.stream,
                    effective,
                    Tally::new(linqr::question::RowCount),
                )
            }

            fn aggregate_async<Out: FromRow>(
                self,
                question: Question<S::Item, Measures<Out>>,
            ) -> Self::AggregateFuture<Out> {
                let (stream, scope) = ($scope_opt)(self);
                fold::start_question(stream, scope.as_ref(), question)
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
            ) -> Changes<FeedFold<S, K::Reducer>, K::Value>
            where
                K: RollingQuestion<S::Item> + Clone,
                K::Value: PartialEq + Clone,
            {
                let (stream, scope) = ($scope_opt)(self);
                Changes::new(fold::start_question(stream, scope.as_ref(), question.clone()))
            }
        }
    };
}

impl_feed_sources!(
    Feed,
    |this, plan| plan,
    plan,
    |this: Self| -> (S, Option<Filter<S::Item>>) { (this.stream, None) }
);
impl_feed_sources!(
    ScopedFeed,
    |this, plan| prepend_scope_logical(&this.mandatory_scope, &plan),
    prepend_scope_plan(&this.mandatory_scope, &plan),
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

            fn aggregate_async<Out: FromRow>(
                self,
                _question: Question<$entity, Measures<Out>>,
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
