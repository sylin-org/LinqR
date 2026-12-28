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
use linqr::ir::Rule;
use linqr::value::Timestamp;
use linqr::{LinqSource, Queryable};
use std::collections::VecDeque;
use std::fmt;
use std::future::IntoFuture;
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
    /// A tick counts matching arrivals. A page or projection cannot define membership.
    ExpectedRule,
    /// Upstream feed I/O or predicate evaluation failed.
    Feed(FeedError),
}

// Only consumers of explicit ticks use this clock. Propose the next state
// by value so a rejected predicate or capacity check cannot advance it.
#[derive(Clone, Copy, Default)]
pub(super) struct TickClock {
    last_tick: Option<Timestamp>,
    last_arrival: Option<Timestamp>,
}

impl TickClock {
    pub(super) fn arrival(self, at: Timestamp) -> Result<Self, TimeWindowError> {
        if let Some(completed_tick) = self.last_tick
            && at <= completed_tick
        {
            return Err(TimeWindowError::LateArrival {
                completed_tick,
                arrival: at,
            });
        }
        if let Some(previous) = self.last_arrival
            && at < previous
        {
            return Err(TimeWindowError::ClockRegression {
                previous,
                observed: at,
            });
        }
        Ok(Self {
            last_arrival: Some(at),
            ..self
        })
    }

    pub(super) fn tick(self, at: Timestamp) -> Result<Self, TimeWindowError> {
        if let Some(previous) = self.last_tick.max(self.last_arrival)
            && at < previous
        {
            return Err(TimeWindowError::ClockRegression {
                previous,
                observed: at,
            });
        }
        Ok(Self {
            last_tick: Some(at),
            ..self
        })
    }

    pub(super) fn finish(self) -> Result<(), TimeWindowError> {
        if self.last_tick.is_none() || self.last_tick < self.last_arrival {
            Err(TimeWindowError::MissingFinalTick {
                last_arrival: self.last_arrival,
            })
        } else {
            Ok(())
        }
    }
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
            Self::ClockRegression { previous, observed } => {
                write!(f, "explicit clock regressed from {previous} to {observed}")
            }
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
            Self::ExpectedRule => f.write_str("window counts require a filter-only question"),
            Self::Feed(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for TimeWindowError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Feed(err) => Some(err),
            Self::ExpectedRule
            | Self::InvalidWindow(_)
            | Self::LateArrival { .. }
            | Self::ClockRegression { .. }
            | Self::CapacityExceeded { .. }
            | Self::MissingFinalTick { .. } => None,
        }
    }
}

pub(crate) fn check_monotonic(
    last: Option<Timestamp>,
    observed: Timestamp,
) -> Result<(), TimeWindowError> {
    if let Some(previous) = last
        && observed < previous
    {
        return Err(TimeWindowError::ClockRegression { previous, observed });
    }
    Ok(())
}

pub(crate) fn validate_window_micros(window: Duration) -> Result<i64, TimeWindowError> {
    if window.is_zero() || !window.subsec_nanos().is_multiple_of(1_000) {
        return Err(TimeWindowError::InvalidWindow(window));
    }
    let micros =
        i64::try_from(window.as_micros()).map_err(|_| TimeWindowError::InvalidWindow(window))?;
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
    /// Count matching arrivals inside the half-open explicit-time window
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
    /// let filter = Ticket::rule(|t| t.open && t.points >= 8);
    /// let t = |secs| Timestamp::from_secs(secs).unwrap();
    /// let inputs = vec![
    ///     TimedInput::arrival(t(10), Ticket { id: 1, open: true, points: 8 }),
    ///     TimedInput::tick(t(10)),
    ///     TimedInput::tick(t(70)), // 10s <= 70s - 60s, expires without an arrival
    /// ];
    /// let counts = Feed::replay(inputs)
    ///     .window(Duration::from_secs(60), 16).query(filter.test()).count()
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
    pub fn window(self, duration: Duration, capacity: usize) -> Window<S, T> {
        Window {
            stream: self.stream,
            duration,
            capacity,
            entity: std::marker::PhantomData,
        }
    }
}

/// A bounded history evaluated at caller-supplied ticks.
pub struct Window<S, T> {
    stream: S,
    duration: Duration,
    capacity: usize,
    entity: std::marker::PhantomData<fn() -> T>,
}

impl<S, T: Queryable> LinqSource for Window<S, T> {
    type Entity = T;
    type Family = Self;
}

impl<S, T, Q> linqr::exec::Answer<Window<S, T>, Q, Window<S, T>> for ()
where
    S: RowStream<Item = TimedInput<T>>,
    T: Queryable,
    Q: linqr::exec::Binding<Entity = T, Op = linqr::question::RowCount>,
{
    type Output = SlidingWindowCount<S, T>;

    fn answer(self, input: Window<S, T>, question: Q) -> Self::Output {
        let setup = validate_window_micros(input.duration).and_then(|duration| {
            let filter = Rule::try_from(question.question().plan().clone().into_count_input())
                .map_err(|_| TimeWindowError::ExpectedRule)?;
            filter
                .validate()
                .map_err(FeedError::from)
                .map_err(TimeWindowError::Feed)?;
            Ok((duration, filter))
        });
        let (stream, window_micros, startup_error) = match setup {
            Ok((us, filter)) => (Some((Box::pin(input.stream), filter)), us, None),
            Err(e) => (None, 0, Some(e)),
        };
        SlidingWindowCount {
            stream,
            opened: false,
            startup_error,
            window_micros,
            max_rows: input.capacity,
            active: VecDeque::new(),
            clock: TickClock::default(),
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
    stream: Option<(Pin<Box<S>>, Rule<T>)>,
    opened: bool,
    startup_error: Option<TimeWindowError>,
    window_micros: i64,
    max_rows: usize,
    active: VecDeque<Timestamp>,
    clock: TickClock,
    remaining: Option<usize>,
}

impl<S, T: Queryable> Unpin for SlidingWindowCount<S, T> {}

impl<S, T: Queryable> SlidingWindowCount<S, T> {
    /// Bounds the number of delivered [`WindowCount`] ticks. Zero still reports a startup error without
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
        if let Some(err) = this.startup_error.take() {
            this.close_state();
            return Poll::Ready(Some(Err(err)));
        }
        if this.remaining == Some(0) {
            this.close_state();
            return Poll::Ready(None);
        }
        let Some((stream, _)) = &mut this.stream else {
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
        loop {
            let Some((stream, filter)) = &mut this.stream else {
                return Poll::Ready(None);
            };
            let polled =
                std::task::ready!(crate::poll_budgeted(cx, |cx| stream.as_mut().poll_row(cx)));
            match polled {
                Err(err) => {
                    this.close_state();
                    return Poll::Ready(Some(Err(TimeWindowError::Feed(err))));
                }
                Ok(None) => {
                    this.close_state();
                    return Poll::Ready(this.clock.finish().err().map(Err));
                }
                Ok(Some(TimedInput::Arrival { at, row })) => {
                    let next = match this.clock.arrival(at) {
                        Ok(next) => next,
                        Err(err) => {
                            this.close_state();
                            return Poll::Ready(Some(Err(err)));
                        }
                    };

                    // Monotonic ticks can never evaluate at t < at, so entries with
                    // entry_at <= at - window can never enter any future (t - window, t].
                    let matched = filter.matches(&row);
                    this.expire_through(at);

                    match matched {
                        Ok(true) => {
                            if this.active.len() >= this.max_rows {
                                let max_rows = this.max_rows;
                                this.close_state();
                                return Poll::Ready(Some(Err(TimeWindowError::CapacityExceeded {
                                    max_rows,
                                })));
                            }
                            this.active.push_back(at);
                        }
                        Ok(false) => {}
                        Err(err) => {
                            this.close_state();
                            return Poll::Ready(Some(Err(TimeWindowError::Feed(FeedError::from(
                                err,
                            )))));
                        }
                    }
                    this.clock = next;
                }
                Ok(Some(TimedInput::Tick(at))) => {
                    this.clock = match this.clock.tick(at) {
                        Ok(next) => next,
                        Err(err) => {
                            this.close_state();
                            return Poll::Ready(Some(Err(err)));
                        }
                    };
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
    }
}

impl<S, T> IntoFuture for SlidingWindowCount<S, T>
where
    S: RowStream<Item = TimedInput<T>>,
    T: Queryable,
{
    type Output = Result<Vec<WindowCount>, TimeWindowError>;
    type IntoFuture = crate::CollectStream<Self, WindowCount>;

    fn into_future(self) -> Self::IntoFuture {
        crate::CollectStream::new(self)
    }
}
