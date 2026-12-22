//! Successive answers, independent of transport and of the population being observed.
use futures_core::Stream;
use futures_util::TryFutureExt;
use linqr::exec::{AllOp, ExecAsync};
use linqr::prelude::*;
use linqr::query::StagedMode;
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

/// Scheduling policy for [`SignalRefresh`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RefreshPolicy {
    /// Run one initial read plus one serialized read for every signal item yielded by `signals`,
    /// regardless of whether the active read completes immediately or yields `Poll::Pending`.
    EverySignal,
    /// Treat signals as current-state invalidations: while an active read is `Poll::Pending`,
    /// drain ready signals (bounded per poll for fairness) into a single `dirty` flag so at least
    /// one follow-up read runs after the active read completes, even if `signals` closes mid-read.
    CoalescePending,
}

/// Serialized, signal-driven refresh driver shared by [`watch_on`], [`crate::watch_keyed_on`],
/// and [`crate::watch_keyed_snapshots`].
///
/// Runs one initial refresh on the first poll, then re-runs only when `signals` yields. At most
/// one refresh future runs at a time; [`RefreshPolicy`] governs whether signals arriving during
/// a pending read are queued one-per-refresh ([`RefreshPolicy::EverySignal`]) or coalesced into
/// a single follow-up current-state read ([`RefreshPolicy::CoalescePending`]).
pub(crate) struct SignalRefresh<Sig, Make, Fut> {
    signals: Option<Pin<Box<Sig>>>,
    make: Box<Make>,
    in_flight: Option<Pin<Box<Fut>>>,
    policy: RefreshPolicy,
    start_initial: bool,
    dirty: bool,
}

impl<Sig, Make, Fut> Unpin for SignalRefresh<Sig, Make, Fut> {}

impl<Sig, Make, Fut> SignalRefresh<Sig, Make, Fut>
where
    Sig: Stream,
    Make: FnMut() -> Fut,
    Fut: Future,
{
    pub(crate) fn new(signals: Sig, policy: RefreshPolicy, make: Make) -> Self {
        Self {
            signals: Some(Box::pin(signals)),
            make: Box::new(make),
            in_flight: None,
            policy,
            start_initial: true,
            dirty: false,
        }
    }
}

impl<Sig, Make, Fut> Stream for SignalRefresh<Sig, Make, Fut>
where
    Sig: Stream,
    Make: FnMut() -> Fut,
    Fut: Future,
{
    type Item = Fut::Output;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(fut) = &mut this.in_flight {
                match fut.as_mut().poll(cx) {
                    Poll::Ready(item) => {
                        this.in_flight = None;
                        return Poll::Ready(Some(item));
                    }
                    Poll::Pending => {
                        if this.policy == RefreshPolicy::CoalescePending {
                            let mut drained = 0usize;
                            while drained < super::ROWS_PER_POLL {
                                let Some(signals) = &mut this.signals else {
                                    break;
                                };
                                match signals.as_mut().poll_next(cx) {
                                    Poll::Ready(Some(_)) => {
                                        this.dirty = true;
                                        drained += 1;
                                    }
                                    Poll::Ready(None) => {
                                        this.signals = None;
                                        break;
                                    }
                                    Poll::Pending => break,
                                }
                            }
                            if drained == super::ROWS_PER_POLL && this.signals.is_some() {
                                cx.waker().wake_by_ref();
                            }
                        }
                        return Poll::Pending;
                    }
                }
            }

            if this.start_initial {
                this.start_initial = false;
                this.in_flight = Some(Box::pin((this.make)()));
                continue;
            }

            if this.dirty {
                this.dirty = false;
                this.in_flight = Some(Box::pin((this.make)()));
                continue;
            }

            let Some(signals) = &mut this.signals else {
                return Poll::Ready(None);
            };
            match signals.as_mut().poll_next(cx) {
                Poll::Ready(Some(_)) => {
                    this.in_flight = Some(Box::pin((this.make)()));
                }
                Poll::Ready(None) => {
                    this.signals = None;
                    return Poll::Ready(None);
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// Re-evaluates `question` against `source` once immediately on first poll, then once per signal
/// yielded by `signals` (serialized, one read per signal even when an active read yields
/// `Poll::Pending`), suppressing consecutive equal answers via [`Changes`].
///
/// Evaluation occurs only on initial subscription and on explicit items from `signals` (never on
/// a background polling timer). Register the invalidation source before acquiring the baseline so
/// concurrent writes are not missed.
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
    Changes::new(SignalRefresh::new(
        signals,
        RefreshPolicy::EverySignal,
        move || {
            question
                .clone()
                .exec_async(source.clone(), ())
                .map_ok(|(answer, _)| answer)
        },
    ))
}

/// Extension trait adding [`watch_on`](WatchOnExt::watch_on) and
/// [`watch_keyed_on`](WatchOnExt::watch_keyed_on) to any cloneable [`LinqSource`].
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

    /// Re-evaluates a complete keyed filter/projection plan on initial subscription and explicit
    /// invalidation signals, emitting [`crate::KeyedChange::Baseline`] followed by atomic
    /// [`crate::KeyedChange::Batch`] diffs.
    fn watch_keyed_on<Out, M, Row, K, KeyFn, Signals, E>(
        self,
        plan: &Plan<Self::Entity, Out, M>,
        key_fn: KeyFn,
        signals: Signals,
        max_rows: usize,
    ) -> crate::KeyedChanges<
        impl Stream<Item = Result<crate::CompleteSnapshot<K, Row>, E>>
            + use<Self, Out, M, Row, K, KeyFn, Signals, E>,
        K,
        Row,
    >
    where
        Out: FromRow,
        M: StagedMode + Clone,
        M::Staged: Clone,
        Question<Self::Entity, AllOp<Out, M::Staged>>: ExecAsync<Self, Output = Vec<Row>, Error = E>,
        Row: PartialEq + Clone,
        K: Ord + Clone,
        KeyFn: Fn(&Row) -> K + Clone,
        Signals: Stream,
    {
        crate::watch_keyed_on(self, plan, key_fn, signals, max_rows)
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
