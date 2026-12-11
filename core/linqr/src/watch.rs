//! Observe a single execution. Sources supply exact cardinalities when opening a run.
//! Callbacks and counters belong to that run and never enter its logical plan.

use crate::ir::Plan;
use crate::query::{LinqSource, Query};
use std::future::{Future, IntoFuture};

/// Facts for this execution. Input and result counts refer to different sets of rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunFacts {
    /// Exact count of input rows for this execution, before its query stages.
    pub input_total: Option<u64>,
    /// Exact count of output rows after this execution's query stages.
    pub output_total: Option<u64>,
    /// Explicit batch size requested from a cursor. The source may deliver shorter batches.
    pub batch_size: Option<u32>,
    observes_input: bool,
}

impl RunFacts {
    /// The source knows its input length and can count the input it visits.
    pub fn input(total: u64) -> Self {
        Self::collection(total, None)
    }

    pub fn collection(input: u64, output: Option<u64>) -> Self {
        Self {
            input_total: Some(input),
            output_total: output,
            observes_input: true,
            batch_size: None,
        }
    }

    /// The source reports the exact number of rows in the result of this plan.
    pub fn output(total: u64) -> Self {
        Self {
            output_total: Some(total),
            ..Self::unknown()
        }
    }

    /// An open stream can count arrivals from the moment it begins reading.
    pub fn stream() -> Self {
        Self {
            observes_input: true,
            ..Self::unknown()
        }
    }

    /// The source exposes result rows, without an exact total or an input counter.
    pub fn unknown() -> Self {
        Self {
            input_total: None,
            output_total: None,
            batch_size: None,
            observes_input: false,
        }
    }

    pub fn with_batch_size(mut self, size: u32) -> Self {
        self.batch_size = Some(size);
        self
    }

    pub fn with_output_total(mut self, total: u64) -> Self {
        self.output_total = Some(total);
        self
    }

    pub fn observes_input(&self) -> bool {
        self.observes_input
    }
}

/// Result rows dispatched so far, and input rows observed when the source exposes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    pub facts: RunFacts,
    pub seen: Option<u64>,
    pub yielded: u64,
    finished: bool,
}

impl Progress {
    /// Percentage of selected rows delivered, when their exact total was supplied at startup.
    pub fn output_percent(&self) -> Option<u8> {
        Some(self.percent_of(self.yielded, self.facts.output_total?))
    }

    /// Uses results against an exact output total, otherwise input against its exact total.
    /// An exact empty run moves from 0 to 100 on successful completion.
    pub fn percent(&self) -> Option<u8> {
        let (done, total) = match self.facts.output_total {
            Some(total) => (self.yielded, total),
            None => (self.seen?, self.facts.input_total?),
        };
        Some(self.percent_of(done, total))
    }

    fn percent_of(&self, done: u64, total: u64) -> u8 {
        if total == 0 {
            if self.finished {
                100
            } else {
                0
            }
        } else {
            ((u128::from(done.min(total)) * 100) / u128::from(total)) as u8
        }
    }
}

/// Callbacks registered for one run. Each slot holds its most recent registration.
pub struct Watcher<'a, Item> {
    start: Option<Box<dyn FnOnce(RunFacts) + Send + 'a>>,
    each: Option<Box<dyn FnMut(Item) + Send + 'a>>,
    percent: Option<Box<dyn FnMut(u8) + Send + 'a>>,
}

impl<Item> Default for Watcher<'_, Item> {
    fn default() -> Self {
        Self {
            start: None,
            each: None,
            percent: None,
        }
    }
}

impl<'a, Item> Watcher<'a, Item> {
    /// Called by a source once its execution-specific metadata is available.
    pub fn begin(mut self, facts: RunFacts) -> RunObserver<'a, Item> {
        if let Some(start) = self.start.take() {
            start(facts);
        }
        let mut observer = RunObserver {
            callbacks: self,
            progress: Progress {
                facts,
                seen: facts.observes_input.then_some(0),
                yielded: 0,
                finished: false,
            },
            last_percent: None,
        };
        observer.notify_percent();
        observer
    }
}

/// Source-facing dispatcher. Rows travel directly to the callback, in result order.
pub struct RunObserver<'a, Item> {
    callbacks: Watcher<'a, Item>,
    progress: Progress,
    last_percent: Option<u8>,
}

impl<Item> RunObserver<'_, Item> {
    pub(crate) fn progress(&self) -> Progress {
        self.progress
    }

    /// Records newly examined input when the source announced an observable input at startup.
    pub fn advance_input(&mut self, count: u64) {
        let Some(seen) = &mut self.progress.seen else {
            return;
        };
        *seen = seen.saturating_add(count);
        if self.progress.facts.input_total.is_some() && self.progress.facts.output_total.is_none() {
            self.notify_percent();
        }
    }

    pub fn emit(&mut self, item: Item) {
        if let Some(each) = &mut self.callbacks.each {
            each(item);
        }
        self.advance_output(1);
    }

    pub(crate) fn advance_output(&mut self, count: u64) {
        self.progress.yielded = self.progress.yielded.saturating_add(count);
        if self.progress.facts.output_total.is_some() {
            self.notify_percent();
        }
    }

    fn notify_percent(&mut self) {
        if let Some(callback) = &mut self.callbacks.percent {
            if let Some(value) = self.progress.percent() {
                if self.last_percent != Some(value) {
                    self.last_percent = Some(value);
                    callback(value);
                }
            }
        }
    }

    pub fn finish(mut self) -> Progress {
        self.complete();
        self.progress
    }

    pub(crate) fn complete(&mut self) {
        self.progress.finished = true;
        self.notify_percent();
    }
}

/// A source opens the run, supplies its facts, and dispatches the result rows.
/// A synchronous source returns a result directly. An asynchronous source returns a future.
pub trait WatchSource<Out, M>: LinqSource {
    type Item;
    type Error;
    type Run<'a>
    where
        Self: 'a,
        Self::Item: 'a,
        Out: 'a,
        M: 'a;

    fn run_watch<'a>(
        self,
        plan: Plan<Self::Entity, Out, M>,
        watcher: Watcher<'a, Self::Item>,
    ) -> Self::Run<'a>
    where
        Self: 'a,
        Self::Item: 'a,
        Out: 'a,
        M: 'a;
}

pub struct Watched<'a, S: WatchSource<O, M>, O, M> {
    query: Query<S, O, (), M>,
    callbacks: Watcher<'a, S::Item>,
}

impl<S: WatchSource<O, M>, O, M> Query<S, O, (), M> {
    pub fn watch<'a>(self) -> Watched<'a, S, O, M> {
        Watched {
            query: self,
            callbacks: Watcher::default(),
        }
    }

    pub fn on_start<'a>(self, f: impl FnOnce(RunFacts) + Send + 'a) -> Watched<'a, S, O, M> {
        self.watch().on_start(f)
    }

    pub fn on_each<'a>(self, f: impl FnMut(S::Item) + Send + 'a) -> Watched<'a, S, O, M> {
        self.watch().on_each(f)
    }

    pub fn on_percent<'a>(self, f: impl FnMut(u8) + Send + 'a) -> Watched<'a, S, O, M> {
        self.watch().on_percent(f)
    }
}

impl<'a, S: WatchSource<O, M>, O, M> Watched<'a, S, O, M> {
    pub fn on_start(mut self, f: impl FnOnce(RunFacts) + Send + 'a) -> Self {
        self.callbacks.start = Some(Box::new(f));
        self
    }

    pub fn on_each(mut self, f: impl FnMut(S::Item) + Send + 'a) -> Self {
        self.callbacks.each = Some(Box::new(f));
        self
    }

    pub fn on_percent(mut self, f: impl FnMut(u8) + Send + 'a) -> Self {
        self.callbacks.percent = Some(Box::new(f));
        self
    }

    pub fn run(self) -> S::Run<'a>
    where
        S: 'a,
        S::Item: 'a,
        O: 'a,
        M: 'a,
    {
        let (source, plan) = self.query.into_parts();
        source.run_watch(plan, self.callbacks)
    }
}

impl<'a, S, O: 'a, M: 'a> IntoFuture for Watched<'a, S, O, M>
where
    S: WatchSource<O, M> + 'a,
    S::Item: 'a,
    S::Run<'a>: Future<Output = Result<Progress, S::Error>>,
{
    type Output = Result<Progress, S::Error>;
    type IntoFuture = S::Run<'a>;
    fn into_future(self) -> Self::IntoFuture {
        self.run()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_source_retains_integer_precision() {
        let mut observer = Watcher::<()>::default().begin(RunFacts::input(u64::MAX));
        observer.advance_input(u64::MAX - 1);
        assert_eq!(observer.progress.percent(), Some(99));
        observer.advance_input(1);
        assert_eq!(observer.finish().percent(), Some(100));
    }
}
