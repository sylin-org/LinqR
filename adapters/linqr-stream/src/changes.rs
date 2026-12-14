//! Successive answers, independent of transport and of the population being observed.
use futures_core::Stream;
use futures_util::{stream, StreamExt, TryFutureExt};
use linqr::exec::ExecAsync;
use linqr::prelude::*;
use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::task::{Context, Poll};

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Updated,
    Removed,
}

/// Presence is separate from value. In particular `Some(&None)` is an answer.
pub fn transition<T: PartialEq>(old: Option<&T>, new: Option<&T>) -> Option<ChangeKind> {
    match (old, new) {
        (None, Some(_)) => Some(ChangeKind::Added),
        (Some(_), None) => Some(ChangeKind::Removed),
        (Some(a), Some(b)) if a != b => Some(ChangeKind::Updated),
        _ => None,
    }
}

/// A fallible stream of complete answers. State belongs to this subscription.
/// Dropping it drops the upstream, including a pending read or refresh.
pub struct Changes<S, T> {
    input: Option<Pin<Box<S>>>,
    previous: Option<T>,
    remaining: Option<usize>,
}

impl<S, T> Unpin for Changes<S, T> {}

impl<S, T, E> Changes<S, T>
where
    S: Stream<Item = Result<T, E>>,
    T: Clone + PartialEq,
{
    pub fn new(input: S) -> Self {
        Self {
            input: Some(Box::pin(input)),
            previous: None,
            remaining: None,
        }
    }

    /// Bound deliveries, including the first answer. Zero never polls upstream.
    pub fn take(mut self, n: usize) -> Self {
        self.remaining = Some(self.remaining.map_or(n, |old| old.min(n)));
        self
    }
}

impl<S, T, E> Stream for Changes<S, T>
where
    S: Stream<Item = Result<T, E>>,
    T: Clone + PartialEq,
{
    type Item = Result<T, E>;
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.remaining == Some(0) {
            this.input = None;
        }
        let Some(input) = &mut this.input else {
            return Poll::Ready(None);
        };
        // Even an infinite, always-ready sequence of equal answers must yield.
        for _ in 0..super::ROWS_PER_POLL {
            match std::task::ready!(input.as_mut().poll_next(cx)) {
                Some(Ok(value)) => {
                    if transition(this.previous.as_ref(), Some(&value)).is_none() {
                        continue;
                    }
                    if let Some(left) = &mut this.remaining {
                        *left -= 1;
                    }
                    if this.remaining == Some(0) {
                        this.input = None;
                    } else {
                        this.previous = Some(value.clone());
                    }
                    return Poll::Ready(Some(Ok(value)));
                }
                end => {
                    this.input = None;
                    return Poll::Ready(end);
                }
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

/// Every answer of a [`Changes`], in order, once its input ends.
pub struct AllChanges<S, T> {
    changes: Changes<S, T>,
    seen: Vec<T>,
}

impl<S, T> Unpin for AllChanges<S, T> {}

impl<S, T, E> Future for AllChanges<S, T>
where
    S: Stream<Item = Result<T, E>>,
    T: Clone + PartialEq,
{
    type Output = Result<Vec<T>, E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        // An input that is always ready with a new answer must still yield.
        for _ in 0..super::ROWS_PER_POLL {
            match std::task::ready!(Pin::new(&mut this.changes).poll_next(cx)) {
                Some(Ok(value)) => this.seen.push(value),
                Some(Err(error)) => return Poll::Ready(Err(error)),
                None => return Poll::Ready(Ok(std::mem::take(&mut this.seen))),
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

/// Awaiting the changes of a finite input collects every answer in order. An input that never
/// ends never completes: read it as a stream instead.
impl<S, T, E> IntoFuture for Changes<S, T>
where
    S: Stream<Item = Result<T, E>>,
    T: Clone + PartialEq,
{
    type Output = Result<Vec<T>, E>;
    type IntoFuture = AllChanges<S, T>;

    fn into_future(self) -> Self::IntoFuture {
        AllChanges {
            changes: self,
            seen: Vec::new(),
        }
    }
}

/// Re-evaluates `question` against `source` once immediately, then once per signal yielded by
/// `signals`, suppressing consecutive equal answers via [`Changes`].
///
/// Evaluation occurs only on initial subscription and on explicit items from `signals` (never on
/// a background polling timer).
pub fn watch_on<S, K, Signals, T, E>(
    source: S,
    question: &Question<S::Entity, K>,
    signals: Signals,
) -> Changes<impl Stream<Item = Result<T, E>> + use<S, K, Signals, T, E>, T>
where
    S: LinqSource + Clone,
    K: Clone,
    Question<S::Entity, K>: ExecAsync<S, Output = T, Error = E>,
    Signals: Stream,
    T: Clone + PartialEq,
{
    let question = question.clone();
    // Start on the first poll. Wait for each refresh before consuming another signal.
    let ticks = stream::once(std::future::ready(())).chain(signals.map(|_| ()));
    Changes::new(ticks.then(move |()| {
        question
            .clone()
            .exec_async(source.clone(), ())
            .map_ok(|(answer, _)| answer)
    }))
}

/// Extension trait adding [`watch_on`](WatchOnExt::watch_on) to any cloneable [`LinqSource`].
pub trait WatchOnExt: LinqSource + Clone {
    fn watch_on<K, Signals, T, E>(
        self,
        question: &Question<Self::Entity, K>,
        signals: Signals,
    ) -> Changes<impl Stream<Item = Result<T, E>> + use<Self, K, Signals, T, E>, T>
    where
        K: Clone,
        Question<Self::Entity, K>: ExecAsync<Self, Output = T, Error = E>,
        Signals: Stream,
        T: Clone + PartialEq,
    {
        watch_on(self, question, signals)
    }
}

impl<S: LinqSource + Clone> WatchOnExt for S {}
