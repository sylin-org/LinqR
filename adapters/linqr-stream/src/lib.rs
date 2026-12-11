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
use linqr::streaming::StreamingSelection;
use linqr::watch::{Progress, RunFacts, RunObserver, WatchSource, Watcher};
use linqr::{EvalError, FromRow, LinqSource, Plan, Queryable};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

/// A source that owns its stream for the lifetime of a watch.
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

        // A permanently ready upstream must still give the runtime a chance to run other tasks.
        const ROWS_PER_POLL: usize = 64;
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
