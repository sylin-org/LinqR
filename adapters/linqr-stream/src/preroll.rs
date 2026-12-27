//! Explicit-time capture of bounded history around a trigger.
use crate::{
    FeedError, PollBudgetGuard, RowStream, Signaled, TimeWindowError as Error, TimedInput,
    poll_budgeted,
    window::{check_monotonic, validate_window_micros},
};
use futures_core::Stream;
use linqr::{Queryable, ir::Rule, value::Timestamp};
use std::{
    collections::VecDeque,
    pin::Pin,
    task::{Context, Poll, ready},
    time::Duration,
};

/// The role of an arrival in its episode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreRollPhase {
    /// An earlier buffered arrival.
    PreRoll,
    /// An arrival that opened or extended the episode.
    Trigger,
    /// A non-triggering arrival through the inclusive deadline.
    PostRoll,
}

/// One emitted arrival. Episodes are numbered from one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreRollEvent<T> {
    pub episode: u64,
    pub phase: PreRollPhase,
    pub at: Timestamp,
    pub row: T,
}

/// A timestamped arrival, a clock advance or an independent trigger.
/// Ordinary [`TimedInput`] streams and [`Signaled`] timestamped rows
/// convert directly into this input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreRollInput<T> {
    /// An explicit true flag triggers even without a matching rule.
    Arrival {
        at: Timestamp,
        row: T,
        trigger: bool,
    },
    /// Advance time and expire old rows without recording an arrival.
    Tick(Timestamp),
    /// Open or extend an episode without fabricating a row.
    TriggerAt(Timestamp),
}

impl<T> From<TimedInput<T>> for PreRollInput<T> {
    fn from(input: TimedInput<T>) -> Self {
        match input {
            TimedInput::Arrival { at, row } => Self::Arrival {
                at,
                row,
                trigger: false,
            },
            TimedInput::Tick(at) => Self::Tick(at),
        }
    }
}

impl<T> From<Signaled<(Timestamp, T), bool>> for PreRollInput<T> {
    fn from(
        Signaled {
            item: (at, row),
            signal,
        }: Signaled<(Timestamp, T), bool>,
    ) -> Self {
        Self::Arrival {
            at,
            row,
            trigger: signal,
        }
    }
}

/// Owned output of one tracker step. A trigger moves the ring here.
/// No second collection is needed to flush it in order.
pub struct PreRollBatch<T> {
    episode: u64,
    history: VecDeque<(Timestamp, T)>,
    live: Option<PreRollEvent<T>>,
}

impl<T> Iterator for PreRollBatch<T> {
    type Item = PreRollEvent<T>;
    fn next(&mut self) -> Option<Self::Item> {
        if let Some((at, row)) = self.history.pop_front() {
            return Some(PreRollEvent {
                episode: self.episode,
                phase: PreRollPhase::PreRoll,
                at,
                row,
            });
        }
        self.live.take()
    }
}

/// Bounded recorder for monotonic timestamps. Equal times follow input order.
/// A trigger at `t` releases the most recent `max_buffered` earlier arrivals in
/// `(t - pre_roll, t]` and keeps recording through `t + post_roll`. A trigger
/// within that interval extends the same episode without replaying rows.
pub struct PreRollTracker<T: Queryable> {
    pre: i64,
    post: i64,
    max_buffered: usize,
    rule: Option<Rule<T>>,
    history: VecDeque<(Timestamp, T)>,
    last: Option<Timestamp>,
    deadline: Option<i64>,
    episode: u64,
}

fn span(duration: Duration) -> Result<i64, Error> {
    if duration.is_zero() {
        Ok(0)
    } else {
        validate_window_micros(duration)
    }
}

impl<T: Queryable> PreRollTracker<T> {
    /// Trigger on matching arrivals or explicit signals. Validate the rule
    /// before polling any source.
    pub fn new(
        pre_roll: Duration,
        post_roll: Duration,
        max_buffered: usize,
        rule: Rule<T>,
    ) -> Result<Self, Error> {
        let mut tracker = Self::external(pre_roll, post_roll, max_buffered)?;
        rule.validate()
            .map_err(FeedError::from)
            .map_err(Error::Feed)?;
        tracker.rule = Some(rule);
        Ok(tracker)
    }

    /// Trigger only on explicit inputs. Durations must fit whole microseconds.
    /// A zero pre-roll or capacity disables history. Zero post-roll admits
    /// only subsequent arrivals at exactly the trigger timestamp.
    pub fn external(
        pre_roll: Duration,
        post_roll: Duration,
        max_buffered: usize,
    ) -> Result<Self, Error> {
        Ok(Self {
            pre: span(pre_roll)?,
            post: span(post_roll)?,
            max_buffered,
            rule: None,
            history: VecDeque::new(),
            last: None,
            deadline: None,
            episode: 0,
        })
    }

    /// Record one arrival, evaluating any configured rule.
    pub fn push_arrival(&mut self, at: Timestamp, row: T) -> Result<PreRollBatch<T>, Error> {
        self.push(TimedInput::arrival(at, row))
    }

    /// Release the current history without adding a synthetic arrival.
    pub fn trigger_at(&mut self, at: Timestamp) -> Result<PreRollBatch<T>, Error> {
        self.push(PreRollInput::TriggerAt(at))
    }

    /// Process one ordered input. A rejected time or failed rule leaves the
    /// clock, history and episode unchanged. Consume each batch before the next
    /// input to keep outstanding history bounded.
    pub fn push(&mut self, input: impl Into<PreRollInput<T>>) -> Result<PreRollBatch<T>, Error> {
        let (at, row, mut trigger) = match input.into() {
            PreRollInput::Arrival { at, row, trigger } => (at, Some(row), trigger),
            PreRollInput::Tick(at) => (at, None, false),
            PreRollInput::TriggerAt(at) => (at, None, true),
        };
        check_monotonic(self.last, at)?;
        if let (Some(rule), Some(row)) = (&self.rule, &row) {
            trigger |= rule
                .matches(row)
                .map_err(FeedError::from)
                .map_err(Error::Feed)?;
        }

        self.last = Some(at);
        let now = at.micros();
        if self.deadline.is_some_and(|end| now > end) {
            self.deadline = None;
        }
        while self.history.front().is_some_and(|(ts, _)| {
            i128::from(now) - i128::from(ts.micros()) >= i128::from(self.pre)
        }) {
            self.history.pop_front();
        }
        if trigger {
            if self.deadline.is_none() {
                self.episode += 1;
            }
            self.deadline = Some(now.saturating_add(self.post));
        }
        let mut batch = PreRollBatch {
            episode: self.episode,
            history: VecDeque::new(),
            live: None,
        };
        if self.deadline.is_some() {
            batch.history = std::mem::take(&mut self.history);
            batch.live = row.map(|row| PreRollEvent {
                episode: self.episode,
                phase: if trigger {
                    PreRollPhase::Trigger
                } else {
                    PreRollPhase::PostRoll
                },
                at,
                row,
            });
        } else if self.max_buffered > 0
            && self.pre > 0
            && let Some(row) = row
        {
            if self.history.len() == self.max_buffered {
                self.history.pop_front();
            }
            self.history.push_back((at, row));
        }
        Ok(batch)
    }
}

/// Pull-driven recorder. A burst drains before the next input is polled.
/// End of input discards untriggered history. The first error closes the source.
pub struct PreRoll<S, T: Queryable> {
    source: Option<Pin<Box<S>>>,
    tracker: PreRollTracker<T>,
    pending: Option<PreRollBatch<T>>,
    opened: bool,
}

impl<S, T: Queryable> Unpin for PreRoll<S, T> {}

impl<S: RowStream, T: Queryable> PreRoll<S, T>
where
    S::Item: Into<PreRollInput<T>>,
{
    /// Accept a [`TimedInput`] source, explicit [`PreRollInput`]s, or timestamped
    /// rows paired with boolean flags by [`with_signal`](crate::with_signal).
    pub fn new(source: S, tracker: PreRollTracker<T>) -> Self {
        Self {
            source: Some(Box::pin(source)),
            tracker,
            pending: None,
            opened: false,
        }
    }

    fn poll_event(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<PreRollEvent<T>>, Error>> {
        let Some(source) = &mut self.source else {
            return Poll::Ready(Ok(None));
        };
        if !self.opened {
            ready!(source.as_mut().poll_open(cx)).map_err(Error::Feed)?;
            self.opened = true;
        }
        loop {
            if let Some(event) = self.pending.as_mut().and_then(Iterator::next) {
                return Poll::Ready(Ok(Some(event)));
            }
            self.pending = None;
            let Some(input) = ready!(poll_budgeted(cx, |cx| source.as_mut().poll_row(cx)))
                .map_err(Error::Feed)?
            else {
                return Poll::Ready(Ok(None));
            };
            self.pending = Some(self.tracker.push(input)?);
        }
    }
}

impl<S: RowStream, T: Queryable> Stream for PreRoll<S, T>
where
    S::Item: Into<PreRollInput<T>>,
{
    type Item = Result<PreRollEvent<T>, Error>;
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let _budget = PollBudgetGuard::enter();
        let result = ready!(this.poll_event(cx));
        if !matches!(result, Ok(Some(_))) {
            this.source = None;
            this.tracker.history.clear();
        }
        Poll::Ready(result.transpose())
    }
}
