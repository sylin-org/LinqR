//! Standalone execution lifecycle observation. Sources report exact cardinalities
//! when they learn them; monitors and counters belong to the run and never enter its logical plan.

use std::fmt::Display;
use std::marker::PhantomData;
use std::time::{Duration, Instant};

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

    /// The source knows its input count and optionally its exact output count.
    pub fn collection(input: u64, output: Option<u64>) -> Self {
        Self {
            input_total: Some(input),
            output_total: output,
            batch_size: None,
            observes_input: true,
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

    /// The same run without an input count or an input counter.
    pub(crate) fn without_input(self) -> Self {
        Self {
            input_total: None,
            observes_input: false,
            ..self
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

    /// Records the cursor batch size requested by the execution.
    pub fn with_batch_size(mut self, size: u32) -> Self {
        self.batch_size = Some(size);
        self
    }

    /// Records an exact output count known ahead of execution.
    pub fn with_output_total(mut self, total: u64) -> Self {
        self.output_total = Some(total);
        self
    }

    /// Returns `true` when the source counts input rows as it visits them.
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
    pub(crate) fn initial(facts: RunFacts) -> Self {
        Self {
            facts,
            seen: facts.observes_input().then_some(0),
            yielded: 0,
            finished: false,
        }
    }

    /// Returns `true` once the run has completed cleanly.
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Percentage of selected rows delivered, when the run knows their exact total.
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

/// Wall-clock measurements for one successful execution. Times start at dispatch
/// and include scheduling, backpressure, and any callbacks already run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunReport {
    pub progress: Progress,
    pub opened_after: Duration,
    pub first_row_after: Option<Duration>,
    pub elapsed: Duration,
}

/// Observer receiving lifecycle and item notifications for a single execution.
pub trait Observe<Item: ?Sized> {
    #[doc(hidden)]
    const ACTIVE: bool = true;
    fn on_start(&mut self, _facts: RunFacts) {}
    fn on_item(&mut self, _item: &Item, _progress: Progress) {}
    fn on_progress(&mut self, _progress: Progress) {}
    fn on_finish(&mut self, _report: RunReport) {}
    fn on_error(&mut self, _error: &dyn Display, _progress: Progress) {}
    fn on_cancel(&mut self, _progress: Progress) {}
}

impl<Item: ?Sized> Observe<Item> for () {
    const ACTIVE: bool = false;
}

impl<Item: ?Sized, M: Observe<Item> + ?Sized> Observe<Item> for &mut M {
    const ACTIVE: bool = M::ACTIVE;

    fn on_start(&mut self, facts: RunFacts) {
        (**self).on_start(facts);
    }

    fn on_item(&mut self, item: &Item, progress: Progress) {
        (**self).on_item(item, progress);
    }

    fn on_progress(&mut self, progress: Progress) {
        (**self).on_progress(progress);
    }

    fn on_finish(&mut self, report: RunReport) {
        (**self).on_finish(report);
    }

    fn on_error(&mut self, error: &dyn Display, progress: Progress) {
        (**self).on_error(error, progress);
    }

    fn on_cancel(&mut self, progress: Progress) {
        (**self).on_cancel(progress);
    }
}

/// Internal wrapper forcing active timing and progress collection for observed and measured answers.
#[doc(hidden)]
pub struct Reporting<M>(pub M);

impl<Item: ?Sized, M: Observe<Item>> Observe<Item> for Reporting<M> {
    const ACTIVE: bool = true;

    fn on_start(&mut self, facts: RunFacts) {
        self.0.on_start(facts);
    }

    fn on_item(&mut self, item: &Item, progress: Progress) {
        self.0.on_item(item, progress);
    }

    fn on_progress(&mut self, progress: Progress) {
        self.0.on_progress(progress);
    }

    fn on_finish(&mut self, report: RunReport) {
        self.0.on_finish(report);
    }

    fn on_error(&mut self, error: &dyn Display, progress: Progress) {
        self.0.on_error(error, progress);
    }

    fn on_cancel(&mut self, progress: Progress) {
        self.0.on_cancel(progress);
    }
}

struct LifecycleHooks<'a> {
    starts: Vec<Box<dyn FnMut(RunFacts) + Send + 'a>>,
    progresses: Vec<Box<dyn FnMut(Progress) + Send + 'a>>,
    percents: Vec<Box<dyn FnMut(u8) + Send + 'a>>,
    last_percent: Option<u8>,
    finishes: Vec<Box<dyn FnMut(RunReport) + Send + 'a>>,
    errors: Vec<Box<dyn FnMut(&dyn Display, Progress) + Send + 'a>>,
    cancels: Vec<Box<dyn FnMut(Progress) + Send + 'a>>,
    last_report: Option<RunReport>,
}

impl<'a> LifecycleHooks<'a> {
    fn new() -> Self {
        Self {
            starts: Vec::new(),
            progresses: Vec::new(),
            percents: Vec::new(),
            last_percent: None,
            finishes: Vec::new(),
            errors: Vec::new(),
            cancels: Vec::new(),
            last_report: None,
        }
    }

    fn dispatch_start(&mut self, facts: RunFacts) {
        self.last_percent = None;
        for hook in &mut self.starts {
            hook(facts);
        }
    }

    fn dispatch_progress(&mut self, progress: Progress) {
        for hook in &mut self.progresses {
            hook(progress);
        }
        if !self.percents.is_empty() {
            if let Some(value) = progress.percent() {
                if self.last_percent != Some(value) {
                    self.last_percent = Some(value);
                    for hook in &mut self.percents {
                        hook(value);
                    }
                }
            }
        }
    }

    fn dispatch_finish(&mut self, report: RunReport) {
        self.last_report = Some(report);
        for hook in &mut self.finishes {
            hook(report);
        }
    }

    fn dispatch_error(&mut self, error: &dyn Display, progress: Progress) {
        for hook in &mut self.errors {
            hook(error, progress);
        }
    }

    fn dispatch_cancel(&mut self, progress: Progress) {
        for hook in &mut self.cancels {
            hook(progress);
        }
    }
}

/// Reusable, composable execution monitor that receives lifecycle hooks and item callbacks.
pub struct Monitor<'a, Item: ?Sized> {
    lifecycle: LifecycleHooks<'a>,
    items: Vec<Box<dyn FnMut(&Item, Progress) + Send + 'a>>,
}

impl<Item: ?Sized> Default for Monitor<'_, Item> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'a> Monitor<'a, ()> {
    /// Creates an item-agnostic lifecycle monitor implementing `Observe<T>` for all `T: ?Sized`.
    pub fn lifecycle() -> LifecycleMonitor<'a> {
        LifecycleMonitor::new()
    }
}

impl<'a, Item: ?Sized> Monitor<'a, Item> {
    /// Creates an empty monitor with no registered hooks.
    pub fn new() -> Self {
        Self {
            lifecycle: LifecycleHooks::new(),
            items: Vec::new(),
        }
    }

    /// Registers a callback invoked when a run starts.
    pub fn on_start(mut self, f: impl FnMut(RunFacts) + Send + 'a) -> Self {
        self.lifecycle.starts.push(Box::new(f));
        self
    }

    /// Registers a callback invoked for each delivered item.
    pub fn on_item(mut self, f: impl FnMut(&Item, Progress) + Send + 'a) -> Self {
        self.items.push(Box::new(f));
        self
    }

    /// Registers a callback invoked whenever progress advances.
    pub fn on_progress(mut self, f: impl FnMut(Progress) + Send + 'a) -> Self {
        self.lifecycle.progresses.push(Box::new(f));
        self
    }

    /// Registers a callback invoked on deduplicated whole-percentage transitions per run.
    pub fn on_percent(mut self, f: impl FnMut(u8) + Send + 'a) -> Self {
        self.lifecycle.percents.push(Box::new(f));
        self
    }

    /// Registers a callback invoked when a run completes cleanly.
    pub fn on_finish(mut self, f: impl FnMut(RunReport) + Send + 'a) -> Self {
        self.lifecycle.finishes.push(Box::new(f));
        self
    }

    /// Registers a callback invoked when a run fails with an error.
    pub fn on_error(mut self, f: impl FnMut(&dyn Display, Progress) + Send + 'a) -> Self {
        self.lifecycle.errors.push(Box::new(f));
        self
    }

    /// Registers a callback invoked if an active run is dropped before completion or failure.
    pub fn on_cancel(mut self, f: impl FnMut(Progress) + Send + 'a) -> Self {
        self.lifecycle.cancels.push(Box::new(f));
        self
    }

    /// Returns the report from the most recent completed run, if any.
    pub fn last_report(&self) -> Option<RunReport> {
        self.lifecycle.last_report
    }
}

impl<Item: ?Sized> Observe<Item> for Monitor<'_, Item> {
    fn on_start(&mut self, facts: RunFacts) {
        self.lifecycle.dispatch_start(facts);
    }

    fn on_item(&mut self, item: &Item, progress: Progress) {
        for hook in &mut self.items {
            hook(item, progress);
        }
    }

    fn on_progress(&mut self, progress: Progress) {
        self.lifecycle.dispatch_progress(progress);
    }

    fn on_finish(&mut self, report: RunReport) {
        self.lifecycle.dispatch_finish(report);
    }

    fn on_error(&mut self, error: &dyn Display, progress: Progress) {
        self.lifecycle.dispatch_error(error, progress);
    }

    fn on_cancel(&mut self, progress: Progress) {
        self.lifecycle.dispatch_cancel(progress);
    }
}

/// Item-agnostic lifecycle monitor implementing `Observe<T>` for all `T: ?Sized`.
pub struct LifecycleMonitor<'a> {
    lifecycle: LifecycleHooks<'a>,
}

impl Default for LifecycleMonitor<'_> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'a> LifecycleMonitor<'a> {
    /// Creates an empty lifecycle monitor with no registered hooks.
    pub fn new() -> Self {
        Self {
            lifecycle: LifecycleHooks::new(),
        }
    }

    /// Registers a callback invoked when a run starts.
    pub fn on_start(mut self, f: impl FnMut(RunFacts) + Send + 'a) -> Self {
        self.lifecycle.starts.push(Box::new(f));
        self
    }

    /// Registers a callback invoked whenever progress advances.
    pub fn on_progress(mut self, f: impl FnMut(Progress) + Send + 'a) -> Self {
        self.lifecycle.progresses.push(Box::new(f));
        self
    }

    /// Registers a callback invoked on deduplicated whole-percentage transitions per run.
    pub fn on_percent(mut self, f: impl FnMut(u8) + Send + 'a) -> Self {
        self.lifecycle.percents.push(Box::new(f));
        self
    }

    /// Registers a callback invoked when a run completes cleanly.
    pub fn on_finish(mut self, f: impl FnMut(RunReport) + Send + 'a) -> Self {
        self.lifecycle.finishes.push(Box::new(f));
        self
    }

    /// Registers a callback invoked when a run fails with an error.
    pub fn on_error(mut self, f: impl FnMut(&dyn Display, Progress) + Send + 'a) -> Self {
        self.lifecycle.errors.push(Box::new(f));
        self
    }

    /// Registers a callback invoked if an active run is dropped before completion or failure.
    pub fn on_cancel(mut self, f: impl FnMut(Progress) + Send + 'a) -> Self {
        self.lifecycle.cancels.push(Box::new(f));
        self
    }

    /// Returns the report from the most recent completed run, if any.
    pub fn last_report(&self) -> Option<RunReport> {
        self.lifecycle.last_report
    }
}

impl<T: ?Sized> Observe<T> for LifecycleMonitor<'_> {
    fn on_start(&mut self, facts: RunFacts) {
        self.lifecycle.dispatch_start(facts);
    }

    fn on_progress(&mut self, progress: Progress) {
        self.lifecycle.dispatch_progress(progress);
    }

    fn on_finish(&mut self, report: RunReport) {
        self.lifecycle.dispatch_finish(report);
    }

    fn on_error(&mut self, error: &dyn Display, progress: Progress) {
        self.lifecycle.dispatch_error(error, progress);
    }

    fn on_cancel(&mut self, progress: Progress) {
        self.lifecycle.dispatch_cancel(progress);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RunState {
    Opening,
    Active,
    Completed,
    Failed,
}

/// Source-facing execution driver that tracks progress and guarantees cancellation on drop.
pub struct ActiveRun<Item: ?Sized, M: Observe<Item> = ()> {
    monitor: M,
    dispatch_start: Instant,
    opened_after: Duration,
    first_row_after: Option<Duration>,
    progress: Progress,
    state: RunState,
    _item: PhantomData<fn(&Item)>,
}

impl<Item: ?Sized, M: Observe<Item>> ActiveRun<Item, M> {
    /// Opens a run and dispatches initial `on_start` and `on_progress` notifications.
    pub fn begin(monitor: M, dispatch_start: Instant, facts: RunFacts) -> Self {
        let mut run = Self::opening(monitor, dispatch_start, facts);
        run.opened(facts);
        run
    }

    /// The open owns the run. Wait for startup facts before notifying observers.
    pub(crate) fn opening(monitor: M, dispatch_start: Instant, facts: RunFacts) -> Self {
        Self {
            monitor,
            dispatch_start,
            opened_after: Duration::ZERO,
            first_row_after: None,
            progress: Progress::initial(facts),
            state: RunState::Opening,
            _item: PhantomData,
        }
    }

    pub(crate) fn opened(&mut self, facts: RunFacts) {
        self.state = RunState::Active;
        self.opened_after = self.dispatch_start.elapsed();
        self.progress = Progress::initial(facts);
        self.monitor.on_start(facts);
        self.monitor.on_progress(self.progress);
    }

    fn ensure_started(&mut self) {
        if self.state == RunState::Opening {
            self.opened(self.progress.facts);
        }
    }

    /// Returns the current progress snapshot.
    pub fn progress(&self) -> Progress {
        self.progress
    }

    /// Publishes an exact selected total learned during this run without restarting it.
    pub fn report_output_total(&mut self, total: u64) -> bool {
        if let Some(known) = self.progress.facts.output_total {
            return total == known;
        }
        if total < self.progress.yielded {
            return false;
        }
        self.progress.facts.output_total = Some(total);
        self.monitor.on_progress(self.progress);
        true
    }

    /// Records newly examined input when the source announced an observable input at startup.
    pub fn advance_input(&mut self, count: u64) {
        let Some(seen) = &mut self.progress.seen else {
            return;
        };
        let next = seen.saturating_add(count);
        if next != *seen {
            *seen = next;
            self.monitor.on_progress(self.progress);
        }
    }

    /// Records a delivered item and notifies the monitor.
    pub fn observe_item(&mut self, item: &Item) {
        if self.progress.yielded == 0 {
            self.first_row_after = Some(self.dispatch_start.elapsed());
        }
        self.progress.yielded = self.progress.yielded.saturating_add(1);
        self.monitor.on_item(item, self.progress);
        self.monitor.on_progress(self.progress);
    }

    /// Advances the delivered output count without an item reference.
    pub fn advance_output(&mut self, count: u64) {
        let next = self.progress.yielded.saturating_add(count);
        if next != self.progress.yielded {
            self.progress.yielded = next;
            self.monitor.on_progress(self.progress);
        }
    }

    /// Completes the run cleanly, fires final progress and finish hooks, and returns the report.
    pub fn complete(mut self) -> RunReport {
        self.state = RunState::Completed;
        self.progress.finished = true;
        self.monitor.on_progress(self.progress);
        let report = RunReport {
            progress: self.progress,
            opened_after: self.opened_after,
            first_row_after: self.first_row_after,
            elapsed: self.dispatch_start.elapsed(),
        };
        self.monitor.on_finish(report);
        report
    }

    /// Marks the run as failed and notifies error hooks without triggering cancellation on drop.
    pub fn fail(mut self, err: &dyn Display) {
        self.ensure_started();
        self.state = RunState::Failed;
        self.monitor.on_error(err, self.progress);
    }
}

/// Builds a synthetic zero-syscall report for unmonitored hot-path runs (`Mon = ()`).
#[doc(hidden)]
pub fn unmonitored_report(facts: RunFacts, yielded: u64) -> RunReport {
    RunReport {
        progress: Progress {
            facts,
            seen: facts.input_total,
            yielded,
            finished: true,
        },
        opened_after: Duration::ZERO,
        first_row_after: (yielded > 0).then_some(Duration::ZERO),
        elapsed: Duration::ZERO,
    }
}

impl<Item: ?Sized, M: Observe<Item>> Drop for ActiveRun<Item, M> {
    fn drop(&mut self) {
        self.ensure_started();
        if self.state == RunState::Active {
            self.monitor.on_cancel(self.progress);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_total_uses_the_existing_position_and_belongs_to_one_run() {
        let mut percentages = Vec::new();
        let monitor = Monitor::new().on_percent(|p| percentages.push(p));
        let mut run = ActiveRun::begin(monitor, Instant::now(), RunFacts::unknown());
        run.observe_item(&());
        assert_eq!(run.progress().percent(), None);
        assert!(!run.report_output_total(0));
        assert!(run.report_output_total(2));
        assert!(run.report_output_total(2));
        assert!(!run.report_output_total(3));
        run.observe_item(&());
        assert_eq!(run.complete().progress.output_percent(), Some(100));
        assert_eq!(percentages, [50, 100]);
        let another = ActiveRun::<(), _>::begin((), Instant::now(), RunFacts::unknown());
        assert_eq!(another.complete().progress.output_percent(), None);
    }

    #[test]
    fn a_large_source_retains_integer_precision() {
        let mut run = ActiveRun::<(), _>::begin((), Instant::now(), RunFacts::input(u64::MAX));
        run.advance_input(u64::MAX - 1);
        assert_eq!(run.progress().percent(), Some(99));
        run.advance_input(1);
        assert_eq!(run.complete().progress.percent(), Some(100));
    }

    #[test]
    fn dropped_active_run_invokes_on_cancel_only() {
        let mut canceled = None;
        let mut finished = false;
        let mut errored = false;
        {
            let monitor = Monitor::new()
                .on_cancel(|p| canceled = Some(p.yielded))
                .on_finish(|_| finished = true)
                .on_error(|_, _| errored = true);
            let mut run = ActiveRun::begin(monitor, Instant::now(), RunFacts::output(5));
            run.observe_item(&10i32);
            run.observe_item(&20i32);
        }
        assert_eq!(canceled, Some(2));
        assert!(!finished);
        assert!(!errored);
    }

    #[test]
    fn failed_run_invokes_on_error_and_not_on_cancel() {
        let mut error_msg = None;
        let mut error_yielded = None;
        let mut canceled = false;
        let mut finished = false;
        {
            let monitor = Monitor::<i32>::new()
                .on_error(|err, p| {
                    error_msg = Some(err.to_string());
                    error_yielded = Some(p.yielded);
                })
                .on_cancel(|_| canceled = true)
                .on_finish(|_| finished = true);
            let mut run = ActiveRun::begin(monitor, Instant::now(), RunFacts::unknown());
            run.observe_item(&42);
            run.fail(&"boom");
        }
        assert_eq!(error_msg.as_deref(), Some("boom"));
        assert_eq!(error_yielded, Some(1));
        assert!(!canceled);
        assert!(!finished);
    }

    #[test]
    fn monitor_reuse_resets_percent_deduplication_and_updates_last_report() {
        let mut percents = Vec::new();
        let mut monitor = Monitor::<()>::new().on_percent(|p| percents.push(p));
        assert_eq!(monitor.last_report(), None);

        let mut run1 = ActiveRun::begin(&mut monitor, Instant::now(), RunFacts::output(1));
        run1.observe_item(&());
        let report1 = run1.complete();
        assert_eq!(monitor.last_report(), Some(report1));
        assert_eq!(report1.progress.yielded, 1);

        let run2 = ActiveRun::begin(&mut monitor, Instant::now(), RunFacts::output(2));
        let report2 = run2.complete();
        assert_eq!(monitor.last_report(), Some(report2));
        assert_eq!(report2.progress.yielded, 0);

        let mut run3 = ActiveRun::begin(&mut monitor, Instant::now(), RunFacts::output(2));
        run3.observe_item(&());
        run3.observe_item(&());
        let report3 = run3.complete();
        assert_eq!(monitor.last_report(), Some(report3));
        assert_eq!(report3.progress.yielded, 2);
        drop(monitor);

        assert_eq!(percents, [0, 100, 0, 0, 50, 100]);
    }

    #[test]
    fn lifecycle_monitor_observes_any_item_type() {
        let mut percents = Vec::new();
        let mut monitor = Monitor::<()>::lifecycle().on_percent(|p| percents.push(p));

        let mut int_run =
            ActiveRun::<i32, _>::begin(&mut monitor, Instant::now(), RunFacts::output(1));
        int_run.observe_item(&7);
        let r1 = int_run.complete();
        assert_eq!(monitor.last_report(), Some(r1));

        let mut str_run =
            ActiveRun::<str, _>::begin(&mut monitor, Instant::now(), RunFacts::output(1));
        str_run.observe_item("hello");
        let r2 = str_run.complete();
        assert_eq!(monitor.last_report(), Some(r2));
        drop(monitor);

        assert_eq!(percents, [0, 100, 0, 100]);
    }
}
