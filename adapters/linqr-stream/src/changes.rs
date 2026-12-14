//! Successive answers, independent of transport and of the population being observed.
use futures_core::Stream;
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

enum WatchPhase<Fut> {
    RunNow,
    WaitSignal,
    Running(Fut),
    Done,
}

/// Signal-driven stream re-evaluating a [`Question`] once on subscription and then only when
/// `signals` yields an invalidation item.
pub struct WatchOn<S: LinqSource, K, Signals, Fut> {
    source: S,
    question: Question<S::Entity, K>,
    signals: Signals,
    phase: WatchPhase<Fut>,
}

impl<S, K, Signals> Stream
    for WatchOn<S, K, Signals, <Question<S::Entity, K> as ExecAsync<S, ()>>::Fut>
where
    S: LinqSource + Clone,
    K: Clone,
    Question<S::Entity, K>: ExecAsync<S, ()>,
    Signals: Stream,
{
    type Item = Result<
        <Question<S::Entity, K> as ExecAsync<S, ()>>::Output,
        <Question<S::Entity, K> as ExecAsync<S, ()>>::Error,
    >;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // SAFETY: `signals` and a running future are structurally pinned. A phase change drops
        // the finished future in place and installs one that has not been polled. Nothing is
        // moved out, and `WatchOn` has no `Drop` or `Unpin` implementation of its own.
        let this = unsafe { self.get_unchecked_mut() };
        loop {
            match &mut this.phase {
                WatchPhase::Done => return Poll::Ready(None),
                WatchPhase::RunNow => {
                    let fut = <Question<S::Entity, K> as ExecAsync<S>>::exec_async(
                        this.question.clone(),
                        this.source.clone(),
                        (),
                    );
                    this.phase = WatchPhase::Running(fut);
                }
                WatchPhase::WaitSignal => {
                    let signals = unsafe { Pin::new_unchecked(&mut this.signals) };
                    match signals.poll_next(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Some(_)) => {
                            this.phase = WatchPhase::RunNow;
                        }
                        Poll::Ready(None) => {
                            this.phase = WatchPhase::Done;
                            return Poll::Ready(None);
                        }
                    }
                }
                WatchPhase::Running(fut) => {
                    let pinned = unsafe { Pin::new_unchecked(fut) };
                    match pinned.poll(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(res) => {
                            this.phase = WatchPhase::WaitSignal;
                            return Poll::Ready(Some(res.map(|(out, _report)| out)));
                        }
                    }
                }
            }
        }
    }
}

/// Re-evaluates `question` against `source` once immediately, then once per signal yielded by
/// `signals`, suppressing consecutive equal answers via [`Changes`].
///
/// Evaluation occurs only on initial subscription and on explicit items from `signals` (never on
/// a background polling timer).
pub fn watch_on<S, K, Signals>(
    source: S,
    question: &Question<S::Entity, K>,
    signals: Signals,
) -> Changes<
    WatchOn<S, K, Signals, <Question<S::Entity, K> as ExecAsync<S, ()>>::Fut>,
    <Question<S::Entity, K> as ExecAsync<S, ()>>::Output,
>
where
    S: LinqSource + Clone,
    K: Clone,
    Question<S::Entity, K>: ExecAsync<S, ()>,
    <Question<S::Entity, K> as ExecAsync<S, ()>>::Output: Clone + PartialEq,
    Signals: Stream,
{
    Changes::new(WatchOn {
        source,
        question: question.clone(),
        signals,
        phase: WatchPhase::RunNow,
    })
}

/// Extension trait adding [`watch_on`](WatchOnExt::watch_on) to any cloneable [`LinqSource`].
pub trait WatchOnExt: LinqSource + Clone {
    fn watch_on<K, Signals>(
        self,
        question: &Question<Self::Entity, K>,
        signals: Signals,
    ) -> Changes<
        WatchOn<Self, K, Signals, <Question<Self::Entity, K> as ExecAsync<Self, ()>>::Fut>,
        <Question<Self::Entity, K> as ExecAsync<Self, ()>>::Output,
    >
    where
        K: Clone,
        Question<Self::Entity, K>: ExecAsync<Self, ()>,
        <Question<Self::Entity, K> as ExecAsync<Self, ()>>::Output: Clone + PartialEq,
        Signals: Stream,
    {
        watch_on(self, question, signals)
    }
}

impl<S: LinqSource + Clone> WatchOnExt for S {}
