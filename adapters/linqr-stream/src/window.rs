//! Explicit-time sliding window counting over live and replayed [`Feed`] streams (M5).
//!
//! Neither `linqr` nor `linqr-stream` reads a wall clock. The caller supplies ordered UTC
//! [`Timestamp`]s and monotonic evaluation ticks via [`TimedInput`]. At each tick `t`, the
//! sliding window counts qualifying arrivals in the half-open interval `(t - window, t]`,
//! processing equal timestamps in input order.
//!
//! Live streams (`Feed::new`) and deterministic replays (`Feed::replay`) execute through the
//! exact same state machine and poll budget.

use crate::{Feed, FeedError, PollBudgetGuard, RowStream};
use futures_core::Stream;
use linqr::ir::Filter;
use linqr::value::Timestamp;
use linqr::Queryable;
use std::collections::VecDeque;
use std::fmt;
use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

/// One explicit-time input event for windowed stream evaluation.
///
/// Timestamps use LinqR's [`Timestamp`] (UTC microseconds since `1970-01-01T00:00:00Z`), keeping
/// clocks, history retention, and scheduling in the application.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TimedInput<T> {
    /// One record arriving at explicit UTC timestamp `at`.
    Arrival { at: Timestamp, row: T },
    /// One monotonic evaluation tick requesting the window answer for `(at - window, at]`.
    Tick(Timestamp),
}

impl<T> TimedInput<T> {
    /// Creates an arrival event at `at`.
    pub const fn arrival(at: Timestamp, row: T) -> Self {
        Self::Arrival { at, row }
    }

    /// Creates an evaluation tick at `at`.
    pub const fn tick(at: Timestamp) -> Self {
        Self::Tick(at)
    }
}

/// Count of qualifying arrivals inside `(at - window, at]` at explicit evaluation tick `at`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowCount {
    pub at: Timestamp,
    pub count: usize,
}

/// Error produced during explicit-time sliding window evaluation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TimeWindowError {
    /// Window duration was zero, finer than one microsecond, or exceeded `i64::MAX` microseconds.
    InvalidWindow(Duration),
    /// An arrival carried a timestamp at or behind an already completed tick (`arrival <= completed_tick`).
    LateArrival {
        completed_tick: Timestamp,
        arrival: Timestamp,
    },
    /// An arrival or tick timestamp regressed behind a previously observed timestamp.
    ClockRegression {
        previous: Timestamp,
        observed: Timestamp,
    },
    /// Active qualifying arrivals inside the window exceeded the configured `max_rows` budget.
    CapacityExceeded { max_rows: usize },
    /// The input ended without an explicit final evaluation tick covering all arrivals.
    MissingFinalTick { last_arrival: Option<Timestamp> },
    /// Upstream feed I/O or predicate evaluation failed.
    Feed(FeedError),
}

impl fmt::Display for TimeWindowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidWindow(d) => write!(
                f,
                "sliding window duration {d:?} must be a positive whole number of microseconds within i64 range"
            ),
            Self::LateArrival {
                completed_tick,
                arrival,
            } => write!(
                f,
                "late arrival at {arrival} is at or behind completed tick {completed_tick}"
            ),
            Self::ClockRegression { previous, observed } => write!(
                f,
                "explicit clock regressed from {previous} to {observed}"
            ),
            Self::CapacityExceeded { max_rows } => write!(
                f,
                "active sliding window state exceeded row budget of {max_rows}"
            ),
            Self::MissingFinalTick {
                last_arrival: Some(at),
            } => write!(
                f,
                "input ended without an explicit final tick covering arrival at {at}"
            ),
            Self::MissingFinalTick { last_arrival: None } => {
                f.write_str("input ended without an explicit final tick")
            }
            Self::Feed(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for TimeWindowError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Feed(err) => Some(err),
            Self::InvalidWindow(_)
            | Self::LateArrival { .. }
            | Self::ClockRegression { .. }
            | Self::CapacityExceeded { .. }
            | Self::MissingFinalTick { .. } => None,
        }
    }
}

fn validate_window_micros(window: Duration) -> Result<i64, TimeWindowError> {
    if window.is_zero() || window.subsec_nanos() % 1_000 != 0 {
        return Err(TimeWindowError::InvalidWindow(window));
    }
    let micros = i64::try_from(window.as_micros()).map_err(|_| TimeWindowError::InvalidWindow(window))?;
    if micros <= 0 {
        return Err(TimeWindowError::InvalidWindow(window));
    }
    Ok(micros)
}

impl<S, T> Feed<S>
where
    S: RowStream<Item = TimedInput<T>>,
    T: Queryable,
{
    /// Counts qualifying arrivals matching `filter` inside the half-open explicit-time window
    /// `(t - window, t]` at each monotonic evaluation tick `t`.
    ///
    /// Equal timestamps are processed in input order. Ticks may expire rows without any new
    /// arrivals. Refuses invalid windows, capture errors, late arrivals (`arrival <= completed_tick`),
    /// clock regressions, active window state beyond `max_rows`, and inputs that end without an
    /// explicit final tick.
    ///
    /// Live streams (`Feed::new`) and deterministic replays (`Feed::replay`) execute identically:
    ///
    /// ```
    /// use linqr::prelude::*;
    /// use linqr::value::Timestamp;
    /// use linqr_stream::{Feed, TimedInput, WindowCount};
    /// use std::time::Duration;
    ///
    /// #[derive(Queryable, Clone)]
    /// struct Ticket { id: u64, open: bool, points: i64 }
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let filter = Ticket::filter(|t| t.open && t.points >= 8);
    /// let t = |secs| Timestamp::from_secs(secs).unwrap();
    /// let inputs = vec![
    ///     TimedInput::arrival(t(10), Ticket { id: 1, open: true, points: 8 }),
    ///     TimedInput::tick(t(10)),
    ///     TimedInput::tick(t(70)), // 10s <= 70s - 60s, expires without an arrival
    /// ];
    /// let counts = Feed::replay(inputs)
    ///     .sliding_window_count(&filter, Duration::from_secs(60), 16)
    ///     .await?;
    /// assert_eq!(
    ///     counts,
    ///     vec![
    ///         WindowCount { at: t(10), count: 1 },
    ///         WindowCount { at: t(70), count: 0 },
    ///     ]
    /// );
    /// # Ok(())
    /// # }
    /// ```
    pub fn sliding_window_count(
        self,
        filter: &Filter<T>,
        window: Duration,
        max_rows: usize,
    ) -> SlidingWindowCount<S, T> {
        let mut startup_error = None;
        let window_micros = match validate_window_micros(window) {
            Ok(us) => us,
            Err(err) => {
                startup_error = Some(err);
                0
            }
        };
        if startup_error.is_none() {
            if let Err(err) = filter.validate() {
                startup_error = Some(TimeWindowError::Feed(FeedError::from(err)));
            }
        }
        let stream = if startup_error.is_some() {
            None
        } else {
            Some(Box::pin(self.stream))
        };
        SlidingWindowCount {
            stream,
            opened: false,
            startup_error,
            filter: filter.clone(),
            window_micros,
            max_rows,
            active: VecDeque::new(),
            last_arrival: None,
            last_tick: None,
            unclosed_arrivals: false,
            remaining: None,
        }
    }
}

/// Pull-based stream yielding one [`WindowCount`] per explicit evaluation tick `t` for qualifying
/// arrivals in `(t - window, t]`.
///
/// State belongs solely to this stream. Dropping it immediately releases the upstream stream and
/// the bounded active-timestamp queue.
pub struct SlidingWindowCount<S, T: Queryable> {
    stream: Option<Pin<Box<S>>>,
    opened: bool,
    startup_error: Option<TimeWindowError>,
    filter: Filter<T>,
    window_micros: i64,
    max_rows: usize,
    active: VecDeque<Timestamp>,
    last_arrival: Option<Timestamp>,
    last_tick: Option<Timestamp>,
    unclosed_arrivals: bool,
    remaining: Option<usize>,
}

impl<S, T: Queryable> Unpin for SlidingWindowCount<S, T> {}

impl<S, T: Queryable> SlidingWindowCount<S, T> {
    /// Bounds the number of delivered [`WindowCount`] ticks. Zero completes immediately without
    /// opening or polling upstream.
    pub fn take(mut self, n: usize) -> Self {
        self.remaining = Some(self.remaining.map_or(n, |old| old.min(n)));
        self
    }

    fn close_state(&mut self) {
        self.stream = None;
        self.active.clear();
    }

    fn expire_through(&mut self, reference_time: Timestamp) {
        let cutoff = i128::from(reference_time.micros()) - i128::from(self.window_micros);
        while let Some(&front) = self.active.front() {
            if i128::from(front.micros()) <= cutoff {
                self.active.pop_front();
            } else {
                break;
            }
        }
    }
}

impl<S, T> Stream for SlidingWindowCount<S, T>
where
    S: RowStream<Item = TimedInput<T>>,
    T: Queryable,
{
    type Item = Result<WindowCount, TimeWindowError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.remaining == Some(0) {
            this.startup_error = None;
            this.close_state();
            return Poll::Ready(None);
        }
        if let Some(err) = this.startup_error.take() {
            this.close_state();
            return Poll::Ready(Some(Err(err)));
        }
        let Some(stream) = &mut this.stream else {
            return Poll::Ready(None);
        };
        if !this.opened {
            match std::task::ready!(stream.as_mut().poll_open(cx)) {
                Ok(()) => this.opened = true,
                Err(err) => {
                    this.close_state();
                    return Poll::Ready(Some(Err(TimeWindowError::Feed(err))));
                }
            }
        }

        let _budget = PollBudgetGuard::enter();
        while crate::remaining_poll_budget() > 0 {
            let before = crate::remaining_poll_budget();
            let polled = {
                let Some(stream) = &mut this.stream else {
                    return Poll::Ready(None);
                };
                std::task::ready!(stream.as_mut().poll_row(cx))
            };
            if crate::remaining_poll_budget() == before {
                let _ = crate::consume_poll_budget();
            }

            match polled {
                Err(err) => {
                    this.close_state();
                    return Poll::Ready(Some(Err(TimeWindowError::Feed(err))));
                }
                Ok(None) => {
                    let missing_tick = this.last_tick.is_none() || this.unclosed_arrivals;
                    let last_arrival = this.last_arrival;
                    this.close_state();
                    if missing_tick {
                        return Poll::Ready(Some(Err(TimeWindowError::MissingFinalTick {
                            last_arrival,
                        })));
                    }
                    return Poll::Ready(None);
                }
                Ok(Some(TimedInput::Arrival { at, row })) => {
                    if let Some(completed_tick) = this.last_tick {
                        if at <= completed_tick {
                            this.close_state();
                            return Poll::Ready(Some(Err(TimeWindowError::LateArrival {
                                completed_tick,
                                arrival: at,
                            })));
                        }
                    }
                    if let Some(previous) = this.last_arrival {
                        if at < previous {
                            this.close_state();
                            return Poll::Ready(Some(Err(TimeWindowError::ClockRegression {
                                previous,
                                observed: at,
                            })));
                        }
                    }
                    this.last_arrival = Some(at);
                    this.unclosed_arrivals = true;

                    // Monotonic ticks can never evaluate at t < at, so entries with
                    // entry_at <= at - window can never enter any future (t - window, t].
                    this.expire_through(at);

                    match this.filter.matches(&row) {
                        Ok(true) => {
                            if this.active.len() >= this.max_rows {
                                let max_rows = this.max_rows;
                                this.close_state();
                                return Poll::Ready(Some(Err(
                                    TimeWindowError::CapacityExceeded { max_rows },
                                )));
                            }
                            this.active.push_back(at);
                        }
                        Ok(false) => {}
                        Err(err) => {
                            this.close_state();
                            return Poll::Ready(Some(Err(TimeWindowError::Feed(
                                FeedError::from(err),
                            ))));
                        }
                    }
                }
                Ok(Some(TimedInput::Tick(at))) => {
                    let high_water = match (this.last_tick, this.last_arrival) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        (Some(a), None) => Some(a),
                        (None, Some(b)) => Some(b),
                        (None, None) => None,
                    };
                    if let Some(previous) = high_water {
                        if at < previous {
                            this.close_state();
                            return Poll::Ready(Some(Err(TimeWindowError::ClockRegression {
                                previous,
                                observed: at,
                            })));
                        }
                    }
                    this.last_tick = Some(at);
                    this.unclosed_arrivals = false;
                    this.expire_through(at);
                    let count = this.active.len();
                    if let Some(left) = &mut this.remaining {
                        *left -= 1;
                        if *left == 0 {
                            this.close_state();
                        }
                    }
                    return Poll::Ready(Some(Ok(WindowCount { at, count })));
                }
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

/// Every [`WindowCount`] of a finite [`SlidingWindowCount`], in tick order, once its input ends.
pub struct AllWindowCounts<S, T: Queryable> {
    window: SlidingWindowCount<S, T>,
    seen: Vec<WindowCount>,
}

impl<S, T: Queryable> Unpin for AllWindowCounts<S, T> {}

impl<S, T> Future for AllWindowCounts<S, T>
where
    S: RowStream<Item = TimedInput<T>>,
    T: Queryable,
{
    type Output = Result<Vec<WindowCount>, TimeWindowError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let _budget = PollBudgetGuard::enter();
        while crate::remaining_poll_budget() > 0 {
            let before = crate::remaining_poll_budget();
            let polled = std::task::ready!(Pin::new(&mut this.window).poll_next(cx));
            if crate::remaining_poll_budget() == before {
                let _ = crate::consume_poll_budget();
            }
            match polled {
                Some(Ok(item)) => this.seen.push(item),
                Some(Err(err)) => return Poll::Ready(Err(err)),
                None => return Poll::Ready(Ok(std::mem::take(&mut this.seen))),
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

impl<S, T> IntoFuture for SlidingWindowCount<S, T>
where
    S: RowStream<Item = TimedInput<T>>,
    T: Queryable,
{
    type Output = Result<Vec<WindowCount>, TimeWindowError>;
    type IntoFuture = AllWindowCounts<S, T>;

    fn into_future(self) -> Self::IntoFuture {
        AllWindowCounts {
            window: self,
            seen: Vec::new(),
        }
    }
}
