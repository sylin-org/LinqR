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

// Snapshot and scalar watches count deliveries, not input polls. Only the
// comparison and the error conversion differ between them.
pub(crate) struct Deliveries<S> {
    input: Option<Pin<Box<S>>>,
    remaining: Option<usize>,
}

impl<S: Stream> Deliveries<S> {
    pub(crate) fn new(input: Option<S>) -> Self {
        Self {
            input: input.map(Box::pin),
            remaining: None,
        }
    }

    pub(crate) fn limit(&mut self, n: usize) {
        self.remaining = Some(self.remaining.map_or(n, |old| old.min(n)));
    }

    pub(crate) fn closed(&self) -> bool {
        self.input.is_none()
    }

    pub(crate) fn exhausted(&self) -> bool {
        self.remaining == Some(0)
    }

    pub(crate) fn poll<T, E>(
        &mut self,
        cx: &mut Context<'_>,
        mut compare: impl FnMut(S::Item, bool) -> Result<Option<T>, E>,
    ) -> Poll<Option<Result<T, E>>> {
        if self.exhausted() {
            self.input = None;
        }
        let Some(input) = &mut self.input else {
            return Poll::Ready(None);
        };
        let _budget = super::PollBudgetGuard::enter();
        loop {
            let item =
                std::task::ready!(super::poll_budgeted(cx, |cx| input.as_mut().poll_next(cx)));
            let Some(item) = item else {
                self.input = None;
                return Poll::Ready(None);
            };
            let result = match compare(item, self.remaining == Some(1)) {
                Ok(None) => continue,
                Ok(Some(value)) => {
                    if let Some(left) = &mut self.remaining {
                        *left -= 1;
                    }
                    Ok(value)
                }
                Err(err) => Err(err),
            };
            if result.is_err() || self.exhausted() {
                self.input = None;
            }
            return Poll::Ready(Some(result));
        }
    }
}

/// A fallible stream of complete answers. State belongs to this subscription.
/// Dropping it drops the upstream, including a pending read or refresh.
pub struct Changes<S, T> {
    deliveries: Deliveries<S>,
    previous: Option<T>,
}

impl<S, T> Unpin for Changes<S, T> {}

impl<S, T, E> Changes<S, T>
where
    S: Stream<Item = Result<T, E>>,
    T: Clone + PartialEq,
{
    pub fn new(input: S) -> Self {
        Self {
            deliveries: Deliveries::new(Some(input)),
            previous: None,
        }
    }

    /// Bound deliveries, including the first answer. Zero never polls upstream.
    pub fn take(mut self, n: usize) -> Self {
        self.deliveries.limit(n);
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
        let result = this.deliveries.poll(cx, |item, last| {
            let value = item?;
            if transition(this.previous.as_ref(), Some(&value)).is_none() {
                return Ok(None);
            }
            if !last {
                this.previous = Some(value.clone());
            }
            Ok(Some(value))
        });
        if this.deliveries.closed() {
            this.previous = None;
        }
        result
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
    type IntoFuture = crate::CollectStream<Self, T>;

    fn into_future(self) -> Self::IntoFuture {
        crate::CollectStream::new(self)
    }
}

/// Scheduling policy for [`refresh_on`].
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

/// One subscription owns its active read. `unfold` keeps even a pinned, pending
/// future inside the stream already pinned by `Deliveries`.
pub(crate) fn refresh_on<Sig, Make, Fut>(
    signals: Sig,
    policy: RefreshPolicy,
    make: Make,
) -> impl Stream<Item = Fut::Output>
where
    Sig: Stream,
    Make: FnMut() -> Fut,
    Fut: Future,
{
    use futures_util::{StreamExt, stream};

    let initial = (Some(Box::pin(signals)), make, true);
    stream::unfold(initial, move |(mut signals, mut make, dirty)| async move {
        if !dirty {
            signals.as_mut()?.next().await?;
        }
        let mut dirty = false;
        let mut read = std::pin::pin!(make());
        let item = std::future::poll_fn(|cx| {
            if let Poll::Ready(item) = read.as_mut().poll(cx) {
                return Poll::Ready(item);
            }
            if policy == RefreshPolicy::CoalescePending
                && let Some(input) = &mut signals
            {
                for _ in 0..super::ROWS_PER_POLL {
                    match input.as_mut().poll_next(cx) {
                        Poll::Ready(Some(_)) => dirty = true,
                        Poll::Ready(None) => {
                            signals = None;
                            return Poll::Pending;
                        }
                        Poll::Pending => return Poll::Pending,
                    }
                }
                cx.waker().wake_by_ref();
            }
            Poll::Pending
        })
        .await;
        Some((item, (signals, make, dirty)))
    })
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
    Changes::new(refresh_on(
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
    fn collecting_all_three_streams_yields_and_resumes_at_the_same_boundary() {
        use crate::{Changes, CompleteSnapshot, Feed, KeyedChanges, ROWS_PER_POLL, TimedInput};
        use futures_util::stream;
        use linqr::value::Timestamp;
        use std::time::Duration;

        fn check<T, E: std::fmt::Debug>(
            mut future: impl Future<Output = Result<Vec<T>, E>> + Unpin,
        ) {
            let mut cx = Context::from_waker(Waker::noop());
            assert!(Pin::new(&mut future).poll(&mut cx).is_pending());
            let Poll::Ready(Ok(items)) = Pin::new(&mut future).poll(&mut cx) else {
                panic!("collector failed to resume");
            };
            assert_eq!(items.len(), ROWS_PER_POLL + 1);
        }

        let inputs = 0..=ROWS_PER_POLL;
        check(Changes::new(stream::iter(inputs.clone().map(Ok::<_, ()>))).into_future());
        let snapshots = inputs
            .clone()
            .map(|i| Ok::<_, ()>(CompleteSnapshot::new(vec![(1, i)])));
        check(KeyedChanges::new(stream::iter(snapshots), 1).into_future());
        let ticks = inputs.map(|i| TimedInput::tick(Timestamp::from_micros(i as i64)));
        check(
            Feed::new(stream::iter(ticks))
                .sliding_window_count(&Tick::filter(|t| t.id >= 0), Duration::from_secs(1), 1)
                .into_future(),
        );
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
