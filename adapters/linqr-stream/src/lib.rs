//! Consumes a caller-owned stream using LinqR's filters, projections, windows, pagers, and aggregates.
//!
//! The feed follows arrival order and observes an unknown input total. It stops polling
//! when the stream closes, a `take` stage is exhausted, or the consumer/pager is dropped. Sorting
//! requires buffering and is refused before the first upstream poll.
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
//!     Feed::new(stream)
//!         .query(|event| event.visible)
//!         .take(10)
//!         .select(q!(|event| event.id))
//!         .on_each(|id| println!("{id}"))
//!         .await?;
//!     Ok(())
//! }
//! ```

use futures_core::Stream;
use linqr::cardinality::{Cardinality, CardinalitySource};
use linqr::collections::MemItem;
use linqr::group::{AggregateSource, SumTotal};
use linqr::ir::{
    eval_expr, AggregateAcc, AggregateOp, ExprId, Filter, LogicalPlan, LogicalStage, Scalar,
};
use linqr::join::{
    JoinBackend, JoinExpression, JoinSource, JoinStart, JoinTree, JoinedTreeSource,
    RelationshipBackend,
};
use linqr::paging::{AsyncPager, AsyncRows, OpenRows, PagingSource};
use linqr::query::{AsyncExecutor, Fetch, IntoFilter, Terminals, TryMapFuture};
use linqr::scoped::{prepend_scope_logical, prepend_scope_logical_ops, prepend_scope_plan};
use linqr::streaming::{eval_projected_scalars, StreamingSelection, StreamingStages};
use linqr::watch::{Progress, RunFacts, RunObserver, WatchSource, Watcher};
use linqr::{EvalError, FromRow, LinqSource, Plan, Queryable};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

// Keep a permanently ready upstream from monopolizing the runtime.
const ROWS_PER_POLL: usize = 64;

/// A fallible sequence. Ordinary streams need no wrapper. A source with startup
/// work can delay the observer's on_start until it is ready to deliver results.
pub trait RowStream {
    type Item;

    fn poll_open(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), FeedError>> {
        Poll::Ready(Ok(()))
    }

    /// Must also start the source on first demand from a non-watched terminal.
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
}

impl<S: RowStream> LinqSource for Feed<S>
where
    S::Item: Queryable,
{
    type Entity = S::Item;
}

impl<S: RowStream> LinqSource for ScopedFeed<S>
where
    S::Item: Queryable,
{
    type Entity = S::Item;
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

/// Future returned when a watch starts consuming a [`Feed`].
pub struct FeedRun<'a, S: RowStream, Out: FromRow, M>
where
    S::Item: Queryable,
{
    stream: Option<Pin<Box<S>>>,
    selection: Result<StreamingSelection<S::Item, Out, M>, FeedError>,
    watcher: Option<Watcher<'a, Out>>,
    observer: Option<RunObserver<'a, Out>>,
}

impl<S: RowStream, Out: FromRow, M> FeedRun<'_, S, Out, M>
where
    S::Item: Queryable,
{
    fn start<'a>(
        stream: S,
        plan: Plan<S::Item, Out, M>,
        watcher: Watcher<'a, Out>,
    ) -> FeedRun<'a, S, Out, M> {
        FeedRun {
            stream: Some(Box::pin(stream)),
            selection: prepare_selection(plan),
            watcher: Some(watcher),
            observer: None,
        }
    }

    fn resolve(&mut self, error: Option<FeedError>) -> Poll<Result<Progress, FeedError>> {
        self.stream = None;
        let observer = self.observer.take();
        Poll::Ready(match error {
            Some(error) => Err(error),
            None => Ok(observer.expect("feed has started").finish()),
        })
    }
}

impl<S: RowStream, Out: FromRow, M> Future for FeedRun<'_, S, Out, M>
where
    S::Item: Queryable,
{
    type Output = Result<Progress, FeedError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let stream = this
            .stream
            .as_mut()
            .expect("feed was polled after completion");
        let selection = match &mut this.selection {
            Ok(selection) => selection,
            Err(err) => {
                let err = err.clone();
                this.watcher = None;
                return this.resolve(Some(err));
            }
        };
        if this.observer.is_none() && !selection.is_done() {
            match stream.as_mut().poll_open(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(err)) => return this.resolve(Some(err)),
                Poll::Ready(Ok(())) => {}
            }
        }
        let observer = this.observer.get_or_insert_with(|| {
            this.watcher
                .take()
                .expect("feed starts once")
                .begin(RunFacts::stream())
        });

        for _ in 0..ROWS_PER_POLL {
            if selection.is_done() {
                return this.resolve(None);
            }
            let row = match stream.as_mut().poll_row(cx)? {
                Poll::Ready(Some(row)) => row,
                Poll::Ready(None) => return this.resolve(None),
                Poll::Pending => return Poll::Pending,
            };
            observer.advance_input(1);
            match selection.push(row) {
                Ok(Some(item)) => observer.emit(item),
                Ok(None) => {}
                Err(error) => return this.resolve(Some(FeedError::Evaluation(error))),
            }
        }

        if selection.is_done() {
            return this.resolve(None);
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

/// Future that polls a feed until the cardinality question has an answer.
pub struct FeedDecision<S: RowStream>
where
    S::Item: Queryable,
{
    stream: Option<Pin<Box<S>>>,
    stages: Result<Option<StreamingStages<S::Item>>, FeedError>,
    question: Cardinality,
    selected: usize,
}

impl<S: RowStream> FeedDecision<S>
where
    S::Item: Queryable,
{
    fn start(stream: S, plan: LogicalPlan<S::Item>, question: Cardinality) -> Self {
        let stages = if question.bound() == 0 {
            plan.validate().map(|()| None).map_err(FeedError::from)
        } else {
            prepare_stages(plan).map(Some)
        };
        Self {
            stream: Some(Box::pin(stream)),
            stages,
            question,
            selected: 0,
        }
    }

    fn poll_decision(&mut self, cx: &mut Context<'_>) -> Poll<Result<bool, FeedError>> {
        let stream = self
            .stream
            .as_mut()
            .expect("feed was polled after completion");
        let stages = match self.stages.as_mut() {
            Ok(Some(stages)) => stages,
            Ok(None) => return Poll::Ready(Ok(self.question.finish(0))),
            Err(err) => return Poll::Ready(Err(err.clone())),
        };
        for _ in 0..ROWS_PER_POLL {
            if stages.is_done() {
                break;
            }
            let row = match stream.as_mut().poll_row(cx)? {
                Poll::Ready(Some(row)) => row,
                Poll::Ready(None) => return Poll::Ready(Ok(self.question.finish(self.selected))),
                Poll::Pending => return Poll::Pending,
            };
            match stages.accept_for_count(&row) {
                Ok(true) => {
                    self.selected += 1;
                    if let Some(answer) = self.question.decisive(self.selected) {
                        return Poll::Ready(Ok(answer));
                    }
                }
                Ok(false) => {}
                Err(error) => return Poll::Ready(Err(FeedError::Evaluation(error))),
            }
        }
        if stages.is_done() {
            return Poll::Ready(Ok(self.question.finish(self.selected)));
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

impl<S: RowStream> Future for FeedDecision<S>
where
    S::Item: Queryable,
{
    type Output = Result<bool, FeedError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let result = this.poll_decision(cx);
        if result.is_ready() {
            this.stream = None;
        }
        result
    }
}

/// Future counting every selected arrival on a [`Feed`].
pub struct FeedCount<S: RowStream>
where
    S::Item: Queryable,
{
    stream: Option<Pin<Box<S>>>,
    stages: Result<StreamingStages<S::Item>, FeedError>,
    count: usize,
}

impl<S: RowStream> FeedCount<S>
where
    S::Item: Queryable,
{
    fn start(stream: S, plan: LogicalPlan<S::Item>) -> Self {
        Self {
            stream: Some(Box::pin(stream)),
            stages: prepare_stages(plan),
            count: 0,
        }
    }
}

impl<S: RowStream> Future for FeedCount<S>
where
    S::Item: Queryable,
{
    type Output = Result<usize, FeedError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let stream = this
            .stream
            .as_mut()
            .expect("feed was polled after completion");
        let stages = match this.stages.as_mut() {
            Ok(stages) => stages,
            Err(err) => {
                let err = err.clone();
                this.stream = None;
                return Poll::Ready(Err(err));
            }
        };
        for _ in 0..ROWS_PER_POLL {
            if stages.is_done() {
                this.stream = None;
                return Poll::Ready(Ok(this.count));
            }
            let row = match stream.as_mut().poll_row(cx)? {
                Poll::Ready(Some(row)) => row,
                Poll::Ready(None) => {
                    this.stream = None;
                    return Poll::Ready(Ok(this.count));
                }
                Poll::Pending => return Poll::Pending,
            };
            match stages.accept_for_count(&row) {
                Ok(true) => this.count += 1,
                Ok(false) => {}
                Err(error) => {
                    this.stream = None;
                    return Poll::Ready(Err(FeedError::Evaluation(error)));
                }
            }
        }
        if stages.is_done() {
            this.stream = None;
            return Poll::Ready(Ok(this.count));
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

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
        let stream = this
            .inner
            .stream
            .as_mut()
            .expect("feed was polled after completion");
        let stages = match this.inner.stages.as_mut() {
            Ok(stages) => stages,
            Err(err) => {
                let err = err.clone();
                this.inner.stream = None;
                return Poll::Ready(Err(err));
            }
        };
        for _ in 0..ROWS_PER_POLL {
            if stages.is_done() {
                this.inner.stream = None;
                return Poll::Ready(Ok(this.inner.rows.take().unwrap()));
            }
            let row = match stream.as_mut().poll_row(cx)? {
                Poll::Ready(Some(row)) => row,
                Poll::Ready(None) => {
                    this.inner.stream = None;
                    return Poll::Ready(Ok(this.inner.rows.take().unwrap()));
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

/// Single-pass $O(1)$-memory aggregate fold future over a live [`Feed`] or [`ScopedFeed`].
pub struct FeedAggregate<S: RowStream, Out>
where
    S::Item: Queryable,
{
    stream: Option<Pin<Box<S>>>,
    plan: LogicalPlan<S::Item>,
    stages: Result<StreamingStages<S::Item>, FeedError>,
    ops: Vec<AggregateOp>,
    accs: Vec<AggregateAcc>,
    _out: std::marker::PhantomData<fn() -> Out>,
}

impl<S: RowStream, Out: FromRow> Future for FeedAggregate<S, Out>
where
    S::Item: Queryable,
{
    type Output = Result<Out, FeedError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };
        let stream = this
            .stream
            .as_mut()
            .expect("feed was polled after completion");
        let stages = match this.stages.as_mut() {
            Ok(stages) => stages,
            Err(err) => {
                let err = err.clone();
                this.stream = None;
                return Poll::Ready(Err(err));
            }
        };
        let finish = |accs: &mut Vec<AggregateAcc>| -> Result<Out, FeedError> {
            let scalars: Vec<Scalar> = std::mem::take(accs)
                .into_iter()
                .map(AggregateAcc::finish)
                .collect();
            Ok(Out::try_from_row(&mut scalars.into_iter()).map_err(EvalError::from)?)
        };
        let arena = this.plan.arena();
        for _ in 0..ROWS_PER_POLL {
            if stages.is_done() {
                this.stream = None;
                return Poll::Ready(finish(&mut this.accs));
            }
            let row = match stream.as_mut().poll_row(cx)? {
                Poll::Ready(Some(row)) => row,
                Poll::Ready(None) => {
                    this.stream = None;
                    return Poll::Ready(finish(&mut this.accs));
                }
                Poll::Pending => return Poll::Pending,
            };
            match stages.accept(&row) {
                Ok(true) => {
                    for (acc, &op) in this.accs.iter_mut().zip(&this.ops) {
                        let res = match op.expr() {
                            None => acc.step_scalar(Scalar::Null),
                            Some(expr) => eval_expr(&arena.nodes, &arena.params, expr, &row)
                                .and_then(|val| acc.step_scalar(val)),
                        };
                        if let Err(err) = res {
                            this.stream = None;
                            return Poll::Ready(Err(FeedError::Evaluation(err)));
                        }
                    }
                }
                Ok(false) => {}
                Err(error) => {
                    this.stream = None;
                    return Poll::Ready(Err(FeedError::Evaluation(error)));
                }
            }
        }
        if stages.is_done() {
            this.stream = None;
            return Poll::Ready(finish(&mut this.accs));
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

/// Live micro-batch cursor backing [`Feed`]'s [`AsyncPager`].
#[doc(hidden)]
pub struct FeedRows<S: RowStream, Out, M>
where
    S::Item: Queryable,
{
    stream: Pin<Box<S>>,
    selection: StreamingSelection<S::Item, Out, M>,
}

impl<S: RowStream, Out: FromRow, M> FeedRows<S, Out, M>
where
    S::Item: Queryable,
{
    /// Bind a fallible source to the same cursor used by feed paging.
    pub fn new(stream: S, plan: Plan<S::Item, Out, M>) -> Result<Self, FeedError> {
        let selection = prepare_selection(plan)?;
        Ok(Self {
            stream: Box::pin(stream),
            selection,
        })
    }
}

struct NextFeedItem<'a, S: RowStream, Out, M>(&'a mut FeedRows<S, Out, M>)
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
                return Poll::Ready(Ok(None));
            }
            let item = match rows.stream.as_mut().poll_row(cx)? {
                Poll::Ready(Some(item)) => item,
                Poll::Ready(None) => return Poll::Ready(Ok(None)),
                Poll::Pending => return Poll::Pending,
            };
            match rows.selection.push(item) {
                Ok(Some(out)) => return Poll::Ready(Ok(Some(out))),
                Ok(None) => {}
                Err(err) => return Poll::Ready(Err(FeedError::Evaluation(err))),
            }
        }
        if rows.selection.is_done() {
            return Poll::Ready(Ok(None));
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

impl<S: RowStream + Send, Out: FromRow + Send, M: Send> AsyncRows for FeedRows<S, Out, M>
where
    S::Item: Queryable + Send,
{
    type Row = Out;
    type Error = FeedError;

    fn next(&mut self) -> impl Future<Output = Result<Option<Out>, FeedError>> + Send {
        NextFeedItem(self)
    }
}

/// Asynchronous pager over a live [`Feed`] or [`ScopedFeed`], delivering micro-batches on `.pull(size)`.
pub type FeedPager<'a, S, Out, M> =
    AsyncPager<OpenRows<'a, FeedRows<S, Out, M>, FeedError>, FeedRows<S, Out, M>>;

fn open_feed_pager<'a, S, Out, M>(
    stream: S,
    plan: Plan<S::Item, Out, M>,
) -> FeedPager<'a, S, Out, M>
where
    S: RowStream + Send + 'a,
    S::Item: Queryable + Send + 'a,
    Out: FromRow + Send + 'a,
    M: Send + 'a,
{
    AsyncPager::new(Box::pin(async move {
        Ok((RunFacts::stream(), FeedRows::new(stream, plan)?))
    }))
}

macro_rules! impl_feed_sources {
    ($ty:ident, |$this:ident, $plan:ident| $logical:expr, $typed_plan:expr, |$sthis:ident, $splan:ident, $sops:ident| $agg_logical:expr) => {
        impl<S: RowStream, Out: FromRow, M> WatchSource<Out, M> for $ty<S>
        where
            S::Item: Queryable,
        {
            type Item = Out;
            type Error = FeedError;
            type Run<'a>
                = FeedRun<'a, S, Out, M>
            where
                Self: 'a,
                Out: 'a,
                M: 'a;

            fn run_watch<'a>(
                self,
                $plan: Plan<S::Item, Out, M>,
                watcher: Watcher<'a, Out>,
            ) -> Self::Run<'a>
            where
                Self: 'a,
                Out: 'a,
                M: 'a,
            {
                let $this = self;
                let effective = $typed_plan;
                FeedRun::start($this.stream, effective, watcher)
            }
        }

        impl<S: RowStream> CardinalitySource for $ty<S>
        where
            S::Item: Queryable,
        {
            type Decision = FeedDecision<S>;

            fn run_cardinality(
                self,
                $plan: LogicalPlan<S::Item>,
                question: Cardinality,
            ) -> Self::Decision {
                let $this = self;
                let effective = $logical;
                FeedDecision::start($this.stream, effective, question)
            }
        }

        impl<S: RowStream> Terminals for $ty<S>
        where
            S::Item: Queryable,
        {
            type Count = FeedCount<S>;
            type Exists = FeedDecision<S>;

            fn run_count(self, $plan: LogicalPlan<S::Item>) -> Self::Count {
                let $this = self;
                let effective = $logical;
                FeedCount::start($this.stream, effective)
            }

            fn run_exists(self, $plan: LogicalPlan<S::Item>) -> Self::Exists {
                let $this = self;
                let effective = $logical;
                FeedDecision::start($this.stream, effective, Cardinality::AtLeast(1))
            }
        }

        impl<S: RowStream + Send> AsyncExecutor for $ty<S>
        where
            S::Item: Queryable + Send,
        {
            type Error = FeedError;
            type FetchFuture<Out: FromRow> = TryMapFuture<
                FeedLimitedCollect<S>,
                fn(CollectedRows<S::Item>) -> Result<Vec<Out>, FeedError>,
            >;

            fn fetch_async<Out: FromRow>(
                self,
                $plan: LogicalPlan<S::Item>,
                fetch: Fetch,
            ) -> Self::FetchFuture<Out> {
                let $this = self;
                let effective = $logical;
                let fut = FeedLimitedCollect {
                    inner: FeedCollect::start($this.stream, effective),
                    limit_one: fetch == Fetch::First,
                };
                TryMapFuture::new(fut, decode_collected_feed::<S::Item, Out>)
            }
        }

        impl<S: RowStream + Send, Out: FromRow + Send, M: Send> PagingSource<Out, M> for $ty<S>
        where
            S::Item: Queryable + Send,
        {
            type Pager<'a>
                = FeedPager<'a, S, Out, M>
            where
                Self: 'a,
                Out: 'a,
                M: 'a;

            fn open_pager<'a>(self, $plan: Plan<S::Item, Out, M>) -> Self::Pager<'a>
            where
                Self: 'a,
                Out: 'a,
                M: 'a,
            {
                let $this = self;
                let effective = $typed_plan;
                open_feed_pager($this.stream, effective)
            }
        }

        impl<S: RowStream> AggregateSource for $ty<S>
        where
            S::Item: Queryable,
        {
            type AggregateResult<Out: FromRow> = FeedAggregate<S, Out>;

            fn run_aggregate<Out: FromRow>(
                self,
                $splan: LogicalPlan<S::Item>,
                $sops: Vec<AggregateOp>,
            ) -> Self::AggregateResult<Out> {
                let $sthis = self;
                let (effective, ops) = $agg_logical;
                let stages = prepare_stages(effective.clone());
                let accs = ops.iter().copied().map(AggregateAcc::from_op).collect();
                FeedAggregate {
                    stream: Some(Box::pin($sthis.stream)),
                    plan: effective,
                    stages,
                    ops,
                    accs,
                    _out: std::marker::PhantomData,
                }
            }
        }
    };
}

impl_feed_sources!(Feed, |this, plan| plan, plan, |this, plan, ops| (plan, ops));
impl_feed_sources!(
    ScopedFeed,
    |this, plan| prepend_scope_logical(&this.mandatory_scope, &plan),
    prepend_scope_plan(&this.mandatory_scope, &plan),
    |this, plan, ops| prepend_scope_logical_ops(&this.mandatory_scope, &plan, &ops)
);

// ============================================================================
// Zero-poll upfront refusal for unbounded joins and relationship filters
// ============================================================================

/// Join backend for [`Feed`] and [`ScopedFeed`]. Live feeds drop input streams immediately and
/// refuse unbounded joins with [`FeedError::UnsupportedJoin`] on zero upstream polls.
#[derive(Clone, Copy, Debug)]
pub struct FeedJoin;

/// Relationship-filtered source returned by `.with(..)` / `.without(..)` on a [`Feed`] or
/// [`ScopedFeed`]. Drops upstream streams immediately and refuses execution with
/// [`FeedError::UnsupportedJoin`] on zero polls.
pub struct FeedRelated<T: Queryable>(std::marker::PhantomData<fn() -> T>);

impl<T: Queryable> LinqSource for FeedRelated<T> {
    type Entity = T;
}

/// Joined source returned by `.join(..).select(..)` on a [`Feed`] or [`ScopedFeed`]. Drops
/// upstream streams immediately and refuses execution with [`FeedError::UnsupportedJoin`] on zero
/// polls.
pub struct FeedJoined<Shape: Queryable>(std::marker::PhantomData<fn() -> Shape>);

impl<Shape: Queryable> LinqSource for FeedJoined<Shape> {
    type Entity = Shape;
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
    type Sum<V: SumTotal> = FeedErrFuture<V>;
    type Source<Shape: Queryable> = FeedJoined<Shape>;

    fn into_source<Shape: Queryable>(_tree: JoinTree<Self>) -> Self::Source<Shape> {
        FeedJoined(std::marker::PhantomData)
    }

    fn sum<Shape: Queryable, V: SumTotal>(
        _tree: JoinTree<Self>,
        measure: Result<(LogicalPlan<Shape>, ExprId), EvalError>,
    ) -> Self::Sum<V> {
        FeedErrFuture::new(match measure {
            Ok(_) => FeedError::UnsupportedJoin,
            Err(error) => error.into(),
        })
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
        FeedRelated(std::marker::PhantomData)
    }
}

/// Immediate error future used for zero-poll refusals on joined or relationship-filtered feeds.
pub struct FeedErrFuture<T> {
    error: Option<FeedError>,
    _out: std::marker::PhantomData<fn() -> T>,
}

impl<T> FeedErrFuture<T> {
    fn new(error: FeedError) -> Self {
        Self {
            error: Some(error),
            _out: std::marker::PhantomData,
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

/// Empty refused cursor backing [`RefusedFeedPager`].
#[doc(hidden)]
pub struct RefusedFeedRows<Out>(std::marker::PhantomData<fn() -> Out>);

impl<Out: Send> AsyncRows for RefusedFeedRows<Out> {
    type Row = Out;
    type Error = FeedError;

    fn next(&mut self) -> impl Future<Output = Result<Option<Out>, FeedError>> + Send {
        async { Err(FeedError::UnsupportedJoin) }
    }
}

/// Asynchronous pager that immediately fails on `.pull(..)` with [`FeedError::UnsupportedJoin`].
pub type RefusedFeedPager<'a, Out> =
    AsyncPager<OpenRows<'a, RefusedFeedRows<Out>, FeedError>, RefusedFeedRows<Out>>;

fn open_refused_join_pager<'a, Out: Send + 'a>() -> RefusedFeedPager<'a, Out> {
    AsyncPager::new(Box::pin(async { Err(FeedError::UnsupportedJoin) }))
}

macro_rules! impl_refused_join_source {
    ($ty:ty, $entity:ident) => {
        impl<$entity: Queryable, Out: FromRow, M> WatchSource<Out, M> for $ty {
            type Item = Out;
            type Error = FeedError;
            type Run<'a>
                = FeedErrFuture<Progress>
            where
                Self: 'a,
                Out: 'a,
                M: 'a;

            fn run_watch<'a>(
                self,
                _plan: Plan<$entity, Out, M>,
                _watcher: Watcher<'a, Out>,
            ) -> Self::Run<'a>
            where
                Self: 'a,
                Out: 'a,
                M: 'a,
            {
                FeedErrFuture::new(FeedError::UnsupportedJoin)
            }
        }

        impl<$entity: Queryable> CardinalitySource for $ty {
            type Decision = FeedErrFuture<bool>;

            fn run_cardinality(
                self,
                _plan: LogicalPlan<$entity>,
                _question: Cardinality,
            ) -> Self::Decision {
                FeedErrFuture::new(FeedError::UnsupportedJoin)
            }
        }

        impl<$entity: Queryable> Terminals for $ty {
            type Count = FeedErrFuture<usize>;
            type Exists = FeedErrFuture<bool>;

            fn run_count(self, _plan: LogicalPlan<$entity>) -> Self::Count {
                FeedErrFuture::new(FeedError::UnsupportedJoin)
            }

            fn run_exists(self, _plan: LogicalPlan<$entity>) -> Self::Exists {
                FeedErrFuture::new(FeedError::UnsupportedJoin)
            }
        }

        impl<$entity: Queryable> AsyncExecutor for $ty {
            type Error = FeedError;
            type FetchFuture<Out: FromRow> = FeedErrFuture<Vec<Out>>;

            fn fetch_async<Out: FromRow>(
                self,
                _plan: LogicalPlan<$entity>,
                _fetch: Fetch,
            ) -> Self::FetchFuture<Out> {
                FeedErrFuture::new(FeedError::UnsupportedJoin)
            }
        }

        impl<$entity: Queryable, Out: FromRow + Send, M: Send> PagingSource<Out, M> for $ty {
            type Pager<'a>
                = RefusedFeedPager<'a, Out>
            where
                Self: 'a,
                Out: 'a,
                M: 'a;

            fn open_pager<'a>(self, _plan: Plan<$entity, Out, M>) -> Self::Pager<'a>
            where
                Self: 'a,
                Out: 'a,
                M: 'a,
            {
                open_refused_join_pager()
            }
        }

        impl<$entity: Queryable> AggregateSource for $ty {
            type AggregateResult<Out: FromRow> = FeedErrFuture<Out>;

            fn run_aggregate<Out: FromRow>(
                self,
                _plan: LogicalPlan<$entity>,
                _ops: Vec<AggregateOp>,
            ) -> Self::AggregateResult<Out> {
                FeedErrFuture::new(FeedError::UnsupportedJoin)
            }
        }
    };
}

impl_refused_join_source!(FeedRelated<T>, T);
impl_refused_join_source!(FeedJoined<Shape>, Shape);
