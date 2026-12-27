//! Attach one observed state to each primary item.
use crate::{PollBudgetGuard, TimeWindowError, poll_budgeted, remaining_poll_budget};
use futures_core::Stream;
use futures_util::StreamExt;
use linqr::value::Timestamp;
use std::{
    marker::PhantomData,
    pin::Pin,
    task::{Context, Poll},
};

/// An owned primary item and the signal observed for that item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signaled<T, V> {
    pub item: T,
    pub signal: V,
}

/// Replay a single signal slot in caller order. Equal timestamps are valid.
/// A failed operation changes neither the clock nor the stored value.
pub struct SignalLatch<T, V> {
    latest: V,
    last: Option<Timestamp>,
    item: PhantomData<fn(T)>,
}

impl<T, V> SignalLatch<T, V> {
    /// Set the state used before the first update.
    pub fn new(initial: V) -> Self {
        Self {
            latest: initial,
            last: None,
            item: PhantomData,
        }
    }

    fn advance(&mut self, at: Timestamp) -> Result<(), TimeWindowError> {
        crate::window::check_monotonic(self.last, at)?;
        self.last = Some(at);
        Ok(())
    }

    /// Replace the previous signal without emitting an item.
    pub fn update(&mut self, at: Timestamp, value: V) -> Result<(), TimeWindowError> {
        self.advance(at)?;
        self.latest = value;
        Ok(())
    }

    /// Move the item and clone only the current signal.
    pub fn attach(&mut self, at: Timestamp, item: T) -> Result<Signaled<T, V>, TimeWindowError>
    where
        V: Clone,
    {
        self.advance(at)?;
        Ok(Signaled {
            item,
            signal: self.latest.clone(),
        })
    }
}

/// Poll the primary first, then drain ready signals within the shared poll budget
/// before delivering its item. Only the latest observed signal is retained.
/// The primary never waits for a signal. Closing the signal freezes its last
/// value. Closing the primary releases both sources and the stored value.
pub fn with_signal<P, S, V>(primary: P, signals: S, initial: V) -> WithSignal<P, S, V>
where
    P: Stream,
    S: Stream<Item = V>,
    V: Clone,
{
    WithSignal {
        inputs: Some(Inputs {
            primary: Box::pin(primary),
            signals: Some(Box::pin(signals)),
            latest: initial,
        }),
    }
}

/// Like [`with_signal`], with `None` until the first observed update.
pub fn with_latest<P, S>(
    primary: P,
    signals: S,
) -> WithSignal<P, impl Stream<Item = Option<S::Item>>, Option<S::Item>>
where
    P: Stream,
    S: Stream,
    S::Item: Clone,
{
    with_signal(primary, signals.map(Some), None)
}

struct Inputs<P, S, V> {
    primary: Pin<Box<P>>,
    signals: Option<Pin<Box<S>>>,
    latest: V,
}

/// Pull-driven output of [`with_signal`] or [`with_latest`]. State is constant
/// in the number of updates. Use a shared handle for expensive signal values.
pub struct WithSignal<P, S, V> {
    inputs: Option<Inputs<P, S, V>>,
}

impl<P, S, V> Unpin for WithSignal<P, S, V> {}

impl<P: Stream, S: Stream<Item = V>, V: Clone> Stream for WithSignal<P, S, V> {
    type Item = Signaled<P::Item, V>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let Some(inputs) = &mut this.inputs else {
            return Poll::Ready(None);
        };
        let _budget = PollBudgetGuard::enter();
        // Nested streams can spend the entire remaining budget. Give the
        // primary first use so a busy signal can never prevent its progress.
        let primary = poll_budgeted(cx, |cx| inputs.primary.as_mut().poll_next(cx));
        if let Poll::Ready(None) = primary {
            this.inputs = None;
            return Poll::Ready(None);
        }
        if let Some(signals) = &mut inputs.signals {
            // When the primary is pending it supplies the next wake. Exhausting
            // the signal budget alone must not start a busy wake loop.
            while remaining_poll_budget() > 0 {
                match poll_budgeted(cx, |cx| signals.as_mut().poll_next(cx)) {
                    Poll::Ready(Some(value)) => inputs.latest = value,
                    Poll::Ready(None) => {
                        inputs.signals = None;
                        break;
                    }
                    Poll::Pending => break,
                }
            }
        }
        primary.map(|next| {
            next.map(|item| Signaled {
                item,
                signal: inputs.latest.clone(),
            })
        })
    }
}
