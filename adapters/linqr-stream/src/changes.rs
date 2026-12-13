//! Successive answers, independent of transport and of the population being observed.
use futures_core::Stream;
use futures_util::{stream, StreamExt};
use linqr::prelude::*;
use linqr::question::{Answer, Response};
use linqr::watch::{Delivery, Observation, Watcher};
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Updated,
    Removed,
}

/// Presence is separate from value. In particular Some(&None) is an answer.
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

    pub fn watch<'a>(self) -> Observation<'a, Self, T> {
        Observation::new(self)
    }
    pub fn on_each<'a>(self, f: impl FnMut(T) + Send + 'a) -> Observation<'a, Self, T, linqr::watch::Consuming> {
        self.watch().on_each(f)
    }
    pub fn on_start<'a>(self, f: impl FnOnce(RunFacts) + Send + 'a) -> Observation<'a, Self, T> {
        self.watch().on_start(f)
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

impl<'a, S, T, E> Delivery<'a, T> for Changes<S, T>
where
    S: Stream<Item = Result<T, E>> + Send + 'a,
    T: Clone + PartialEq + Send + 'a,
    E: 'a,
{
    type Run = Pin<Box<dyn Future<Output = Result<Progress, E>> + Send + 'a>>;
    fn deliver(mut self, callbacks: Watcher<'a, T>) -> Self::Run {
        Box::pin(async move {
            let mut observer = callbacks.begin(RunFacts::unknown());
            while let Some(value) = self.next().await {
                observer.emit(value?);
            }
            Ok(observer.finish())
        })
    }
}

/// Re-run a saved question once now, then once per signal. Signals are supplied by
/// the caller, who can register an invalidation source before opening the result.
pub trait Observe: LinqSource + Clone {
    fn changes_on<K, T, E, M, Signals>(
        self,
        question: &Question<Self::Entity, K>,
        signals: Signals,
    ) -> Changes<impl Stream<Item = Result<T, E>>, T>
    where
        K: Answer<Self>,
        K::Output: Response<M, Value = T, Error = E>,
        Signals: Stream<Item = ()>,
        T: Clone + PartialEq,
    {
        let state = (self, question.clone(), Box::pin(signals), true);
        Changes::new(stream::unfold(
            state,
            |(source, q, mut signals, first)| async move {
                if !first {
                    signals.next().await?;
                }
                let answer = source.clone().run(&q).pending().await;
                Some((answer, (source, q, signals, false)))
            },
        ))
    }

    /// A synchronous snapshot answers once. An async source refreshes on the Tokio timer.
    /// Each delay starts when the consumer asks for the next answer.
    /// Use changes_on for native invalidations or another cadence.
    #[cfg(feature = "polling")]
    fn changes<K, T, E, M>(
        self,
        question: &Question<Self::Entity, K>,
    ) -> Changes<impl Stream<Item = Result<T, E>>, T>
    where
        K: Answer<Self>,
        K::Output: Response<M, Value = T, Error = E>,
        T: Clone + PartialEq,
    {
        let ticks =
            stream::repeat_with(|| ()).take(if K::Output::IMMEDIATE { 0 } else { usize::MAX });
        self.changes_on(
            question,
            ticks.then(|()| async { tokio::time::sleep(std::time::Duration::from_secs(1)).await }),
        )
    }
}
impl<S: LinqSource + Clone> Observe for S {}
