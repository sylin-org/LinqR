//! Watches a caller-owned stream using LinqR's filters, projections and windows.
//!
//! The feed follows arrival order and observes an unknown input total. It stops polling
//! when the stream closes, a `take` stage is exhausted, or the watch is dropped. Sorting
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
use linqr::ir::LogicalPlan;
use linqr::streaming::{StreamingSelection, StreamingStages};
use linqr::watch::{Progress, RunFacts, RunObserver, WatchSource, Watcher};
use linqr::{EvalError, FromRow, LinqSource, Plan, Queryable};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

// Keep a permanently ready upstream from monopolizing the runtime.
const ROWS_PER_POLL: usize = 64;

/// A source that owns its stream for the lifetime of a run.
pub struct Feed<S> {
    stream: S,
}

impl<S: Stream> Feed<S> {
    pub fn new(stream: S) -> Self {
        Self { stream }
    }
}

impl<S: Stream> LinqSource for Feed<S>
where
    S::Item: Queryable,
{
    type Entity = S::Item;
}

/// A feed could not execute its plan.
#[derive(Debug)]
pub enum FeedError {
    UnsupportedSort,
    Evaluation(EvalError),
}

impl fmt::Display for FeedError {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedSort => fmt.write_str("live feeds do not support sorting"),
            Self::Evaluation(error) => error.fmt(fmt),
        }
    }
}

impl std::error::Error for FeedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::UnsupportedSort => None,
            Self::Evaluation(error) => Some(error),
        }
    }
}

impl<S: Stream, Out: FromRow, M> WatchSource<Out, M> for Feed<S>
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

    fn run_watch<'a>(self, plan: Plan<S::Item, Out, M>, watcher: Watcher<'a, Out>) -> Self::Run<'a>
    where
        Self: 'a,
        Out: 'a,
        M: 'a,
    {
        FeedRun {
            stream: Some(Box::pin(self.stream)),
            selection: StreamingSelection::new(plan),
            watcher: Some(watcher),
            observer: None,
        }
    }
}

/// Future returned when a watch starts consuming a [`Feed`].
pub struct FeedRun<'a, S: Stream, Out: FromRow, M>
where
    S::Item: Queryable,
{
    stream: Option<Pin<Box<S>>>,
    selection: Option<StreamingSelection<S::Item, Out, M>>,
    watcher: Option<Watcher<'a, Out>>,
    observer: Option<RunObserver<'a, Out>>,
}

impl<S: Stream, Out: FromRow, M> FeedRun<'_, S, Out, M>
where
    S::Item: Queryable,
{
    fn resolve(&mut self, error: Option<FeedError>) -> Poll<Result<Progress, FeedError>> {
        self.stream = None;
        let observer = self.observer.take();
        Poll::Ready(match error {
            Some(error) => Err(error),
            None => Ok(observer.expect("feed has started").finish()),
        })
    }
}

impl<S: Stream, Out: FromRow, M> Future for FeedRun<'_, S, Out, M>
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
        let Some(selection) = &mut this.selection else {
            this.watcher = None;
            return this.resolve(Some(FeedError::UnsupportedSort));
        };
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
            let row = match stream.as_mut().poll_next(cx) {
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

impl<S: Stream> CardinalitySource for Feed<S>
where
    S::Item: Queryable,
{
    type Decision = FeedDecision<S>;

    fn run_cardinality(self, plan: LogicalPlan<S::Item>, question: Cardinality) -> Self::Decision {
        FeedDecision {
            stream: Some(Box::pin(self.stream)),
            stages: (question.bound() != 0)
                .then(|| StreamingStages::new(plan))
                .flatten(),
            question,
            selected: 0,
        }
    }
}

/// Future that polls a feed until the cardinality question has an answer.
pub struct FeedDecision<S: Stream>
where
    S::Item: Queryable,
{
    stream: Option<Pin<Box<S>>>,
    stages: Option<StreamingStages<S::Item>>,
    question: Cardinality,
    selected: usize,
}

impl<S: Stream> FeedDecision<S>
where
    S::Item: Queryable,
{
    fn poll_decision(&mut self, cx: &mut Context<'_>) -> Poll<Result<bool, FeedError>> {
        let stream = self
            .stream
            .as_mut()
            .expect("feed was polled after completion");
        if let Some(answer) = self.question.decisive(self.selected) {
            return Poll::Ready(Ok(answer));
        }
        let Some(stages) = self.stages.as_mut() else {
            return Poll::Ready(Err(FeedError::UnsupportedSort));
        };
        for _ in 0..ROWS_PER_POLL {
            if stages.is_done() {
                break;
            }
            let row = match stream.as_mut().poll_next(cx) {
                Poll::Ready(Some(row)) => row,
                Poll::Ready(None) => return Poll::Ready(Ok(self.question.finish(self.selected))),
                Poll::Pending => return Poll::Pending,
            };
            match stages.accept(&row) {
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

impl<S: Stream> Future for FeedDecision<S>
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
