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
        let _budget = super::PollBudgetGuard::enter();
        // Even an infinite, always-ready sequence of equal answers must yield.
        while super::remaining_poll_budget() > 0 {
            let before = super::remaining_poll_budget();
            let polled = std::task::ready!(input.as_mut().poll_next(cx));
            if super::remaining_poll_budget() == before {
                let _ = super::consume_poll_budget();
            }
            match polled {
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
        let _budget = super::PollBudgetGuard::enter();
        // An input that is always ready with a new answer must still yield.
        while super::remaining_poll_budget() > 0 {
            let before = super::remaining_poll_budget();
            let polled = std::task::ready!(Pin::new(&mut this.changes).poll_next(cx));
            if super::remaining_poll_budget() == before {
                let _ = super::consume_poll_budget();
            }
            match polled {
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

#[cfg(test)]
mod tests {
    use crate::RowStream;
    use linqr::prelude::*;
    use std::future::{Future, IntoFuture};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::task::{Context, Poll, Waker};

    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct Tick {
        id: i64,
    }

    struct CountingStream {
        polls: Arc<AtomicUsize>,
        remaining: usize,
    }

    impl RowStream for CountingStream {
        type Item = Tick;

        fn poll_row(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<Option<Self::Item>, crate::FeedError>> {
            self.polls.fetch_add(1, Ordering::Relaxed);
            if self.remaining == 0 {
                Poll::Ready(Ok(None))
            } else {
                self.remaining -= 1;
                Poll::Ready(Ok(Some(Tick {
                    id: self.remaining as i64,
                })))
            }
        }
    }

    #[test]
    fn all_changes_shares_single_poll_budget_with_feed_fold() {
        let polls = Arc::new(AtomicUsize::new(0));
        let stream = CountingStream {
            polls: polls.clone(),
            remaining: 1000,
        };
        let question = Plan::<Tick>::new().query(|t| t.id >= 0).count();
        let fold = crate::fold::start_question(stream, None, question);
        let mut fut = super::Changes::new(fold).into_future();
        let mut cx = Context::from_waker(Waker::noop());

        let first = Pin::new(&mut fut).poll(&mut cx);
        assert!(matches!(first, Poll::Pending));
        assert!(
            polls.load(Ordering::Relaxed) <= crate::ROWS_PER_POLL,
            "single outer poll must not exceed ROWS_PER_POLL ({}), got {}",
            crate::ROWS_PER_POLL,
            polls.load(Ordering::Relaxed)
        );
    }
}
