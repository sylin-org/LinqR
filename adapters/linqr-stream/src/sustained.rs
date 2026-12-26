//! Bounded, once-per-episode alerts driven entirely by explicit time.
use crate::{
    Feed, FeedError, PollBudgetGuard, RowStream, TimeWindowError as Error, TimedInput,
    window::validate_window_micros,
};
use futures_core::Stream;
use linqr::{Queryable, entity::HasKey, ir::Rule, value::Timestamp};
use std::{
    collections::BTreeMap,
    future::IntoFuture,
    pin::Pin,
    task::{Context, Poll, ready},
    time::Duration,
};

/// The latest matching observation at the first qualifying tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SustainedMatch<K, T> {
    pub key: K,
    pub started_at: Timestamp,
    pub triggered_at: Timestamp,
    pub row: T,
}

struct Episode<T> {
    start: Timestamp,
    latest: T,
    fired: bool,
}

/// A synchronous tracker for ordered observations. An episode remains active
/// until a nonmatch or explicit absence, including after it triggers.
pub struct SustainedTracker<K, T: Queryable> {
    duration: i64,
    capacity: usize,
    rule: Rule<T>,
    active: BTreeMap<K, Episode<T>>,
    last_tick: Option<Timestamp>,
    last_arrival: Option<Timestamp>,
}

impl<K: Ord + Clone, T: Queryable + Clone> SustainedTracker<K, T> {
    /// Validate duration and predicate before accepting input.
    pub fn new(
        duration: Duration,
        capacity: usize,
        rule: impl TryInto<Rule<T>>,
    ) -> Result<Self, Error> {
        let duration = validate_window_micros(duration)?;
        let rule = rule.try_into().map_err(|_| Error::ExpectedRule)?;
        rule.validate()
            .map_err(FeedError::from)
            .map_err(Error::Feed)?;
        Ok(Self {
            duration,
            capacity,
            rule,
            active: BTreeMap::new(),
            last_tick: None,
            last_arrival: None,
        })
    }
    fn check_time(&self, at: Timestamp) -> Result<(), Error> {
        if let Some(completed_tick) = self.last_tick
            && at <= completed_tick
        {
            return Err(Error::LateArrival {
                completed_tick,
                arrival: at,
            });
        }
        if let Some(previous) = self.last_arrival
            && at < previous
        {
            return Err(Error::ClockRegression {
                previous,
                observed: at,
            });
        }
        Ok(())
    }
    /// Update one key, resetting it immediately on recovery.
    pub fn push_arrival(&mut self, at: Timestamp, key: K, row: T) -> Result<(), Error> {
        self.check_time(at)?;
        if !self
            .rule
            .matches(&row)
            .map_err(FeedError::from)
            .map_err(Error::Feed)?
        {
            self.active.remove(&key);
        } else if let Some(ep) = self.active.get_mut(&key) {
            ep.latest = row;
        } else {
            if self.active.len() >= self.capacity {
                return Err(Error::CapacityExceeded {
                    max_rows: self.capacity,
                });
            }
            self.active.insert(
                key,
                Episode {
                    start: at,
                    latest: row,
                    fired: false,
                },
            );
        }
        self.last_arrival = Some(at);
        Ok(())
    }
    /// Clear a missing key before completing its snapshot tick.
    pub fn mark_absent(&mut self, at: Timestamp, key: &K) -> Result<(), Error> {
        self.check_time(at)?;
        self.active.remove(key);
        self.last_arrival = Some(at);
        Ok(())
    }
    /// Complete a tick and return newly triggered episodes in ascending key order.
    pub fn advance_tick(&mut self, at: Timestamp) -> Result<Vec<SustainedMatch<K, T>>, Error> {
        if let Some(previous) = self.last_tick.max(self.last_arrival)
            && at < previous
        {
            return Err(Error::ClockRegression {
                previous,
                observed: at,
            });
        }
        self.last_tick = Some(at);
        let mut ready = Vec::new();
        for (key, ep) in &mut self.active {
            if !ep.fired
                && i128::from(at.micros()) - i128::from(ep.start.micros())
                    >= i128::from(self.duration)
            {
                ep.fired = true;
                ready.push(SustainedMatch {
                    key: key.clone(),
                    started_at: ep.start,
                    triggered_at: at,
                    row: ep.latest.clone(),
                });
            }
        }
        Ok(ready)
    }
    /// Check that an explicit tick closed the last batch.
    pub fn finish(&self) -> Result<(), Error> {
        if self.last_tick.is_none() || self.last_tick < self.last_arrival {
            Err(Error::MissingFinalTick {
                last_arrival: self.last_arrival,
            })
        } else {
            Ok(())
        }
    }
}

/// Configuration for per-key alerts.
pub struct Sustained<S, F> {
    source: S,
    duration: Duration,
    capacity: usize,
    key: F,
}

impl<S: RowStream<Item = TimedInput<T>>, T: Queryable + Clone> Feed<S> {
    /// Track up to `capacity` matching keys. Only explicit ticks trigger alerts.
    pub fn sustained<K: Ord + Clone, F: Fn(&T) -> K>(
        self,
        duration: Duration,
        capacity: usize,
        key: F,
    ) -> Sustained<S, F> {
        Sustained {
            source: self.stream,
            duration,
            capacity,
            key,
        }
    }
    /// Use the entity's declared key.
    pub fn sustained_by_key(
        self,
        duration: Duration,
        capacity: usize,
    ) -> Sustained<S, fn(&T) -> T::Key>
    where
        T: HasKey,
        T::Key: Ord + Clone,
    {
        self.sustained(duration, capacity, T::key)
    }
}
impl<S, F> Sustained<S, F> {
    /// Apply a rule or filter-only plan. Await finite inputs or pull individual alerts.
    pub fn stream<K: Ord + Clone, T: Queryable + Clone>(
        self,
        rule: impl TryInto<Rule<T>>,
    ) -> SustainedAlerts<S, K, T, F>
    where
        S: RowStream<Item = TimedInput<T>>,
        F: Fn(&T) -> K,
    {
        let tracker = SustainedTracker::new(self.duration, self.capacity, rule);
        SustainedAlerts {
            source: Some(Box::pin(self.source)),
            tracker,
            key: self.key,
            opened: false,
            remaining: None,
            pending: Vec::new().into_iter(),
        }
    }
}

/// Pull-driven alerts. Dropping the stream releases its source and all episodes.
pub struct SustainedAlerts<S, K, T: Queryable, F> {
    source: Option<Pin<Box<S>>>,
    tracker: Result<SustainedTracker<K, T>, Error>,
    key: F,
    opened: bool,
    remaining: Option<usize>,
    pending: std::vec::IntoIter<SustainedMatch<K, T>>,
}
impl<S, K, T: Queryable, F> Unpin for SustainedAlerts<S, K, T, F> {}
impl<S, K, T: Queryable, F> SustainedAlerts<S, K, T, F> {
    /// Stop after at most `n` alerts, including when multiple keys fire together.
    pub fn take(mut self, n: usize) -> Self {
        self.remaining = Some(self.remaining.map_or(n, |m| m.min(n)));
        self
    }
    fn close(&mut self) {
        self.source = None;
        if let Ok(tracker) = &mut self.tracker {
            tracker.active.clear();
        }
        self.pending = Vec::new().into_iter();
    }
}
impl<S: RowStream<Item = TimedInput<T>>, K: Ord + Clone, T: Queryable + Clone, F: Fn(&T) -> K>
    Stream for SustainedAlerts<S, K, T, F>
{
    type Item = Result<SustainedMatch<K, T>, Error>;
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let Some(source) = &mut this.source else {
            return Poll::Ready(None);
        };
        let _budget = PollBudgetGuard::enter();
        let outcome = (|| -> Poll<Result<Option<_>, Error>> {
            let tracker = this.tracker.as_mut().map_err(|e| e.clone())?;
            if this.remaining == Some(0) {
                return Poll::Ready(Ok(None));
            }
            if !this.opened {
                ready!(source.as_mut().poll_open(cx)).map_err(Error::Feed)?;
                this.opened = true;
            }
            loop {
                if let Some(alert) = this.pending.next() {
                    if let Some(left) = &mut this.remaining {
                        *left -= 1;
                    }
                    return Poll::Ready(Ok(Some(alert)));
                }
                match ready!(crate::poll_budgeted(cx, |cx| source.as_mut().poll_row(cx)))
                    .map_err(Error::Feed)?
                {
                    None => return Poll::Ready(tracker.finish().map(|_| None)),
                    Some(TimedInput::Arrival { at, row }) => {
                        tracker.push_arrival(at, (this.key)(&row), row)?
                    }
                    Some(TimedInput::Tick(at)) => {
                        this.pending = tracker.advance_tick(at)?.into_iter()
                    }
                }
            }
        })();
        let result = ready!(outcome);
        if !matches!(result, Ok(Some(_))) || this.remaining == Some(0) {
            this.close();
        }
        Poll::Ready(result.transpose())
    }
}
impl<S: RowStream<Item = TimedInput<T>>, K: Ord + Clone, T: Queryable + Clone, F: Fn(&T) -> K>
    IntoFuture for SustainedAlerts<S, K, T, F>
{
    type Output = Result<Vec<SustainedMatch<K, T>>, Error>;
    type IntoFuture = crate::CollectStream<Self, SustainedMatch<K, T>>;
    fn into_future(self) -> Self::IntoFuture {
        crate::CollectStream::new(self)
    }
}
