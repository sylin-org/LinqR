//! Successive answers, independent of transport and of the population being observed.
use futures_core::Stream;
use linqr::exec::{Answer, Binding, ExecAsync};
use linqr::prelude::*;
use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::task::{Context, Poll};

/// Successive answers. The input and its comparison state share one lifetime.
/// Dropping the subscription cancels a pending read and releases the state.
pub struct Changes<S, State> {
    active: Option<(Pin<Box<S>>, State)>,
    remaining: Option<usize>,
}

impl<S, State> Unpin for Changes<S, State> {}

impl<S: Stream, State> Changes<S, State> {
    pub(crate) fn with_state(input: S, state: State) -> Self {
        Self {
            active: Some((Box::pin(input), state)),
            remaining: None,
        }
    }

    /// Bound deliveries, including the first answer. Zero never polls upstream.
    pub fn take(mut self, n: usize) -> Self {
        self.remaining = Some(self.remaining.map_or(n, |old| old.min(n)));
        self
    }

    pub(crate) fn poll<T, E>(
        &mut self,
        cx: &mut Context<'_>,
        mut compare: impl FnMut(&mut State, S::Item, bool) -> Result<Option<T>, E>,
    ) -> Poll<Option<Result<T, E>>> {
        if self.remaining == Some(0) {
            self.active = None;
        }
        let Some((input, state)) = &mut self.active else {
            return Poll::Ready(None);
        };
        let _budget = super::PollBudgetGuard::enter();
        loop {
            let item =
                std::task::ready!(super::poll_budgeted(cx, |cx| input.as_mut().poll_next(cx)));
            let Some(item) = item else {
                self.active = None;
                return Poll::Ready(None);
            };
            let result = match compare(state, item, self.remaining == Some(1)) {
                Ok(None) => continue,
                Ok(Some(value)) => {
                    if let Some(left) = &mut self.remaining {
                        *left -= 1;
                    }
                    Ok(value)
                }
                Err(err) => Err(err),
            };
            if result.is_err() || self.remaining == Some(0) {
                self.active = None;
            }
            return Poll::Ready(Some(result));
        }
    }
}

impl<S, T, E> Changes<S, Option<T>>
where
    S: Stream<Item = Result<T, E>>,
    T: Clone + PartialEq,
{
    /// Deliver the first answer, then suppress consecutive equal values.
    pub fn new(input: S) -> Self {
        Self::with_state(input, None)
    }
}

impl<S, T, E> Stream for Changes<S, Option<T>>
where
    S: Stream<Item = Result<T, E>>,
    T: Clone + PartialEq,
{
    type Item = Result<T, E>;
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().poll(cx, |previous, item, last| {
            let value = item?;
            if previous.as_ref() == Some(&value) {
                return Ok(None);
            }
            if !last {
                *previous = Some(value.clone());
            }
            Ok(Some(value))
        })
    }
}

/// Awaiting the changes of a finite input collects every answer in order. An input that never
/// ends never completes: read it as a stream instead.
impl<S, State, T, E> IntoFuture for Changes<S, State>
where
    Self: Stream<Item = Result<T, E>>,
{
    type Output = Result<Vec<T>, E>;
    type IntoFuture = crate::CollectStream<Self, T>;

    fn into_future(self) -> Self::IntoFuture {
        crate::CollectStream::new(self)
    }
}

/// One subscription owns its active read. `unfold` keeps even a pinned, pending
/// future inside the stream already pinned by `Changes`.
pub(crate) fn refresh_on<Sig, Make, Fut>(
    signals: Sig,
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
            if let Some(input) = &mut signals {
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

/// Repeat a question on first poll and whenever a signal arrives.
/// Register the signal stream before reading the initial answer.
pub trait Follow: LinqSource + Clone {
    /// Whole answers read once per signal. Keyed views can coalesce pending invalidations.
    fn follow<Sig: Stream>(self, signals: Sig) -> Following<Self, Sig> {
        Following {
            source: self,
            signals,
        }
    }
}

impl<S: LinqSource + Clone> Follow for S {}

/// A source whose answers can change after explicit invalidation.
pub struct Following<S, Sig> {
    pub(crate) source: S,
    pub(crate) signals: Sig,
}

impl<S: LinqSource, Sig> LinqSource for Following<S, Sig> {
    type Entity = S::Entity;
    type Family = Self;
}

impl<S: LinqSource, Sig> linqr::FirstRow for Following<S, Sig> {}

impl<S, Sig, Q, K> Answer<Following<S, Sig>, Q, Following<S, Sig>> for ()
where
    S: LinqSource + Clone,
    Sig: Stream,
    Q: Binding<Entity = S::Entity, Op = K>,
    K: Clone,
    Question<S::Entity, K>: ExecAsync<S, Output: Clone + PartialEq>,
{
    type Output = Changes<
        Reads<S, Sig, Question<S::Entity, K>>,
        Option<<Question<S::Entity, K> as ExecAsync<S>>::Output>,
    >;

    fn answer(self, input: Following<S, Sig>, question: Q) -> Self::Output {
        Changes::new(Reads {
            source: input.source,
            signals: Box::pin(input.signals),
            question: question.detach(),
            initial: true,
            active: None,
        })
    }
}

/// Whole answers serialize one read per signal, including signals queued mid-read.
pub struct Reads<S: LinqSource, Sig, Q: ExecAsync<S>> {
    source: S,
    signals: Pin<Box<Sig>>,
    question: Q,
    initial: bool,
    active: Option<Q::Fut>,
}

impl<S: LinqSource, Sig, Q: ExecAsync<S>> Unpin for Reads<S, Sig, Q> {}

impl<S, Sig, Q> Stream for Reads<S, Sig, Q>
where
    S: LinqSource + Clone,
    Sig: Stream,
    Q: ExecAsync<S> + Clone,
{
    type Item = Result<Q::Output, Q::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.active.is_none() {
            if !this.initial && std::task::ready!(this.signals.as_mut().poll_next(cx)).is_none() {
                return Poll::Ready(None);
            }
            this.initial = false;
        }
        let read = this
            .active
            .get_or_insert_with(|| this.question.clone().exec_async(this.source.clone(), ()));
        let result = std::task::ready!(Pin::new(read).poll(cx));
        this.active = None;
        Poll::Ready(Some(result.map(|(value, _)| value)))
    }
}

#[cfg(test)]
mod tests {
    use crate::RowStream;
    use linqr::prelude::*;
    use std::future::{Future, IntoFuture};
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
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
        use crate::{Changes, CompleteSnapshot, Feed, KeyedView, ROWS_PER_POLL, TimedInput};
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
        check(
            KeyedView::new(1)
                .snapshots(stream::iter(snapshots))
                .into_future(),
        );
        let ticks = inputs.map(|i| TimedInput::tick(Timestamp::from_micros(i as i64)));
        check(
            Feed::new(stream::iter(ticks))
                .window(Duration::from_secs(1), 1)
                .ask(&Tick::rule(|t| t.id >= 0).count())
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
