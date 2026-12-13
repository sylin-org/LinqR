//! Observe a single execution. Sources report exact cardinalities when they learn them.
//! Callbacks and counters belong to that run and never enter its logical plan.

use crate::ir::Plan;
use crate::query::{LinqSource, Query};
use std::future::{Future, IntoFuture};
use std::time::{Duration, Instant};

/// Wall-clock measurements for one successful watched execution. Times start at
/// dispatch and include scheduling, backpressure and any callbacks already run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunReport {
    pub progress: Progress,
    pub opened_after: Duration,
    pub first_row_after: Option<Duration>,
    pub elapsed: Duration,
}

struct Timing {
    start: Instant,
    opened: Duration,
    first: Option<Duration>,
}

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

/// Callbacks registered for one run. `start`, `tap`, and `percent` hooks compose in
/// registration order; `each` consumes the row value when set.
pub struct Watcher<'a, Item> {
    starts: Vec<Box<dyn FnOnce(RunFacts) + Send + 'a>>,
    finishes: Vec<Box<dyn FnOnce(RunReport) + Send + 'a>>,
    timing: Option<Timing>,
    taps: Vec<Box<dyn FnMut(&Item) + Send + 'a>>,
    each: Option<Box<dyn FnMut(Item) + Send + 'a>>,
    percents: Vec<Box<dyn FnMut(u8) + Send + 'a>>,
}

impl<Item> Default for Watcher<'_, Item> {
    fn default() -> Self {
        Self {
            starts: Vec::new(),
            finishes: Vec::new(),
            timing: None,
            taps: Vec::new(),
            each: None,
            percents: Vec::new(),
        }
    }
}

impl<'a, Item> Watcher<'a, Item> {
    /// Deliver an already computed batch through the ordinary observation path.
    pub fn deliver(self, facts: RunFacts, rows: impl IntoIterator<Item = Item>) -> Progress {
        let mut observer = self.begin(facts);
        for row in rows { observer.emit(row); }
        observer.finish()
    }

    /// Drain the very same fallible cursor used by paging. Dropping the future
    /// drops its reader. Only clean exhaustion completes the observer.
    pub async fn deliver_async<C>(self, facts: RunFacts, mut rows: C) -> Result<Progress, C::Error>
    where C: crate::paging::AsyncRows<Row = Item> {
        let mut observer = self.begin(facts);
        while let Some(row) = observer.read(&mut rows).await? { observer.emit(row); }
        Ok(observer.finish())
    }

    /// Called by a source once its execution-specific metadata is available.
    pub fn begin(mut self, facts: RunFacts) -> RunObserver<'a, Item> {
        if let Some(timing) = &mut self.timing {
            timing.opened = timing.start.elapsed();
        }
        for start in self.starts.drain(..) {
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

    /// Publish an exact selected total learned during this run, without
    /// restarting it. An estimate, the cursor batch size and the number
    /// delivered so far are not evidence of a total.
    pub fn report_output_total(&mut self, total: u64) -> bool {
        if let Some(known) = self.progress.facts.output_total {
            return total == known;
        }
        if total < self.progress.yielded { return false; }
        self.progress.facts.output_total = Some(total);
        self.notify_percent();
        true
    }

    pub(crate) async fn read<C: crate::paging::AsyncRows>(&mut self, rows: &mut C)
        -> Result<Option<C::Row>, C::Error> {
        let row = rows.next().await?;
        if self.progress.facts.output_total.is_none() {
            if let Some(n) = rows.output_total() {
                self.report_output_total(n);
            }
        }
        Ok(row)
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
        if self.progress.yielded == 0 {
            if let Some(timing) = &mut self.callbacks.timing {
                timing.first = Some(timing.start.elapsed());
            }
        }
        for tap in &mut self.callbacks.taps {
            tap(&item);
        }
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
        if !self.callbacks.percents.is_empty() {
            if let Some(value) = self.progress.percent() {
                if self.last_percent != Some(value) {
                    self.last_percent = Some(value);
                    for callback in &mut self.callbacks.percents {
                        callback(value);
                    }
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
        if let Some(timing) = self.callbacks.timing.take() {
            let report = RunReport {
                progress: self.progress,
                opened_after: timing.opened,
                first_row_after: timing.first,
                elapsed: timing.start.elapsed(),
            };
            for finish in self.callbacks.finishes.drain(..) {
                finish(report);
            }
        }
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

/// A delivery owns its source until exhaustion or cancellation. One callback
/// builder works with synchronous scans, asynchronous readers and live streams.
pub trait Delivery<'a, Item> {
    type Run;
    fn deliver(self, callbacks: Watcher<'a, Item>) -> Self::Run;
}

/// The sole owner of each delivered item has been selected.
pub enum Consuming {}

pub struct Observation<'a, D, Item, State = ()> {
    query: D,
    callbacks: Watcher<'a, Item>,
    state: std::marker::PhantomData<State>,
}

pub type Watched<'a, S, O, M, State = ()> =
    Observation<'a, Query<S, O, (), M>, <S as WatchSource<O, M>>::Item, State>;

impl<'a, S, O: 'a, M: 'a> Delivery<'a, S::Item> for Query<S, O, (), M>
where
    S: WatchSource<O, M> + 'a,
    S::Item: 'a,
{
    type Run = S::Run<'a>;
    fn deliver(self, callbacks: Watcher<'a, S::Item>) -> Self::Run {
        let (source, plan) = self.into_parts();
        source.run_watch(plan, callbacks)
    }
}

impl<S: WatchSource<O, M>, O, M, I: crate::join::QueryInput<S>> Query<S, O, (), M, I> {
    pub fn watch<'a>(self) -> Watched<'a, S, O, M> {
        Observation::new(Query::start(self.source.resolve(), self.plan))
    }

    /// Receive timing and counters once after successful delivery of all selected rows.
    pub fn on_finish<'a>(self, f: impl FnOnce(RunReport) + Send + 'a) -> Watched<'a, S, O, M> {
        self.watch().on_finish(f)
    }

    pub fn on_start<'a>(self, f: impl FnOnce(RunFacts) + Send + 'a) -> Watched<'a, S, O, M> {
        self.watch().on_start(f)
    }

    /// Borrows each selected row without consuming it, so downstream materializers (`.all()`,
    /// `.one()`, `.to_vec()`) can still collect the output rows.
    pub fn on_tap<'a>(self, f: impl FnMut(&S::Item) + Send + 'a) -> Watched<'a, S, O, M> {
        self.watch().on_tap(f)
    }

    pub fn on_each<'a>(self, f: impl FnMut(S::Item) + Send + 'a) -> Watched<'a, S, O, M, Consuming> {
        self.watch().on_each(f)
    }

    pub fn on_percent<'a>(self, f: impl FnMut(u8) + Send + 'a) -> Watched<'a, S, O, M> {
        self.watch().on_percent(f)
    }
}

/// Starts a watched execution directly on any [`WatchSource`] without an intermediate stage.
pub trait WatchExt<E: crate::entity::Queryable>:
    WatchSource<E, crate::ir::WholeRow, Entity = E>
{
    fn watch<'a>(self) -> Watched<'a, Self, E, crate::ir::WholeRow> {
        Query::start(self, Plan::new()).watch()
    }

    fn on_finish<'a>(
        self,
        f: impl FnOnce(RunReport) + Send + 'a,
    ) -> Watched<'a, Self, E, crate::ir::WholeRow> {
        self.watch().on_finish(f)
    }

    fn on_start<'a>(
        self,
        f: impl FnOnce(RunFacts) + Send + 'a,
    ) -> Watched<'a, Self, E, crate::ir::WholeRow> {
        Query::start(self, Plan::new()).on_start(f)
    }

    fn on_tap<'a>(
        self,
        f: impl FnMut(&Self::Item) + Send + 'a,
    ) -> Watched<'a, Self, E, crate::ir::WholeRow> {
        Query::start(self, Plan::new()).on_tap(f)
    }

    fn on_each<'a>(
        self,
        f: impl FnMut(Self::Item) + Send + 'a,
    ) -> Watched<'a, Self, E, crate::ir::WholeRow, Consuming> {
        Query::start(self, Plan::new()).on_each(f)
    }

    fn on_percent<'a>(
        self,
        f: impl FnMut(u8) + Send + 'a,
    ) -> Watched<'a, Self, E, crate::ir::WholeRow> {
        Query::start(self, Plan::new()).on_percent(f)
    }
}

impl<E: crate::entity::Queryable, S: WatchSource<E, crate::ir::WholeRow, Entity = E>> WatchExt<E>
    for S
{
}

const MAX_PREALLOC_CAPACITY: u64 = 65_536;

impl<'a, D, Item> Observation<'a, D, Item> {
    pub fn new(query: D) -> Self {
        Self { query, callbacks: Watcher::default(), state: std::marker::PhantomData }
    }

    /// Transfer each result to one consumer. Use `on_tap` to observe while collecting.
    pub fn on_each(mut self, f: impl FnMut(Item) + Send + 'a) -> Observation<'a, D, Item, Consuming> {
        self.callbacks.each = Some(Box::new(f));
        Observation { query: self.query, callbacks: self.callbacks, state: std::marker::PhantomData }
    }
}

impl<'a, D, Item, State> Observation<'a, D, Item, State> {

    pub fn on_finish(mut self, f: impl FnOnce(RunReport) + Send + 'a) -> Self {
        self.callbacks.finishes.push(Box::new(f));
        self
    }

    pub fn on_start(mut self, f: impl FnOnce(RunFacts) + Send + 'a) -> Self {
        self.callbacks.starts.push(Box::new(f));
        self
    }

    /// Borrows each selected row without consuming it. Multiple `on_tap` observers run in order.
    pub fn on_tap(mut self, f: impl FnMut(&Item) + Send + 'a) -> Self {
        self.callbacks.taps.push(Box::new(f));
        self
    }

    pub fn on_percent(mut self, f: impl FnMut(u8) + Send + 'a) -> Self {
        self.callbacks.percents.push(Box::new(f));
        self
    }

    pub fn run(self) -> D::Run
    where D: Delivery<'a, Item> {
        let mut callbacks = self.callbacks;
        if !callbacks.finishes.is_empty() {
            callbacks.timing = Some(Timing {
                start: Instant::now(),
                opened: Duration::ZERO,
                first: None,
            });
        }
        self.query.deliver(callbacks)
    }
}

impl<'a, S: WatchSource<O, M>, O, M> Watched<'a, S, O, M> {
    /// Materializes all selected rows into a `Vec` while firing any attached `on_start`,
    /// `on_tap`, and `on_percent` observers, pre-allocating capacity when `output_total` is known.
    pub fn all(self) -> WatchedAll<'a, S, O, M> {
        WatchedAll { watched: self }
    }

    /// Materializes at most one selected row (`Option<S::Item>`) while firing attached observers.
    pub fn one(mut self) -> WatchedOne<'a, S, O, M> {
        self.query
            .plan
            .logical
            .data_mut()
            .stages
            .push(crate::ir::LogicalStage::Take(1));
        WatchedOne { watched: self }
    }

    fn collecting(self) -> (S::Run<'a>, std::sync::Arc<std::sync::Mutex<Vec<S::Item>>>)
    where S: 'a, S::Item: Send + 'a, O: 'a, M: 'a {
        let out = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let start = out.clone();
        let each = out.clone();
        let run = self.on_start(move |facts| {
            if let Some(total) = facts.output_total {
                start.lock().unwrap().reserve(total.min(MAX_PREALLOC_CAPACITY) as usize);
            }
        }).on_each(move |item| each.lock().unwrap().push(item)).run();
        (run, out)
    }

    /// Synchronous vector materialization for in-memory watched queries.
    pub fn to_vec(self) -> Result<Vec<S::Item>, S::Error>
    where
        S: 'a,
        S::Item: Send + 'a,
        O: 'a,
        M: 'a,
        S::Run<'a>: Into<Result<Progress, S::Error>>,
    {
        let (run, out) = self.collecting();
        let _: Progress = run.into()?;
        let mutex = std::sync::Arc::try_unwrap(out)
            .ok()
            .expect("watch run released its callbacks");
        Ok(mutex.into_inner().unwrap())
    }
}

/// Materializes a [`Watched`] query into `Vec<S::Item>` on `.await`.
pub struct WatchedAll<'a, S: WatchSource<O, M>, O, M> {
    watched: Watched<'a, S, O, M>,
}

/// Materializes a [`Watched`] query into `Option<S::Item>` on `.await`.
pub struct WatchedOne<'a, S: WatchSource<O, M>, O, M> {
    watched: Watched<'a, S, O, M>,
}

/// Future returned when awaiting [`WatchedAll`].
pub struct WatchedAllFuture<R, Item> {
    run: R,
    out: Option<std::sync::Arc<std::sync::Mutex<Vec<Item>>>>,
}

impl<R, Item, E> Future for WatchedAllFuture<R, Item>
where
    R: Future<Output = Result<Progress, E>>,
{
    type Output = Result<Vec<Item>, E>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };
        match unsafe { std::pin::Pin::new_unchecked(&mut this.run) }.poll(cx) {
            std::task::Poll::Pending => std::task::Poll::Pending,
            std::task::Poll::Ready(Err(err)) => {
                this.out = None;
                std::task::Poll::Ready(Err(err))
            }
            std::task::Poll::Ready(Ok(_)) => {
                let out = this
                    .out
                    .take()
                    .expect("WatchedAllFuture polled after completion");
                let mutex = std::sync::Arc::try_unwrap(out)
                    .ok()
                    .expect("watch run released its callbacks");
                std::task::Poll::Ready(Ok(mutex.into_inner().unwrap()))
            }
        }
    }
}

/// Future returned when awaiting [`WatchedOne`].
pub struct WatchedOneFuture<R, Item>(WatchedAllFuture<R, Item>);

impl<R, Item, E> Future for WatchedOneFuture<R, Item>
where
    R: Future<Output = Result<Progress, E>>,
{
    type Output = Result<Option<Item>, E>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let inner = unsafe { self.map_unchecked_mut(|s| &mut s.0) };
        inner.poll(cx).map(|res| res.map(|v| v.into_iter().next()))
    }
}

impl<'a, S, O: 'a, M: 'a> IntoFuture for WatchedAll<'a, S, O, M>
where
    S: WatchSource<O, M> + 'a,
    S::Item: Send + 'a,
    S::Run<'a>: Future<Output = Result<Progress, S::Error>>,
{
    type Output = Result<Vec<S::Item>, S::Error>;
    type IntoFuture = WatchedAllFuture<S::Run<'a>, S::Item>;

    fn into_future(self) -> Self::IntoFuture {
        let (run, out) = self.watched.collecting();
        WatchedAllFuture {
            run,
            out: Some(out),
        }
    }
}

impl<'a, S, O: 'a, M: 'a> IntoFuture for WatchedOne<'a, S, O, M>
where
    S: WatchSource<O, M> + 'a,
    S::Item: Send + 'a,
    S::Run<'a>: Future<Output = Result<Progress, S::Error>>,
{
    type Output = Result<Option<S::Item>, S::Error>;
    type IntoFuture = WatchedOneFuture<S::Run<'a>, S::Item>;

    fn into_future(self) -> Self::IntoFuture {
        WatchedOneFuture(self.watched.all().into_future())
    }
}

impl<'a, D: Delivery<'a, Item>, Item, State> IntoFuture for Observation<'a, D, Item, State>
where D::Run: Future {
    type Output = <D::Run as Future>::Output;
    type IntoFuture = D::Run;
    fn into_future(self) -> Self::IntoFuture { self.run() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_total_uses_the_existing_position_and_belongs_to_one_run() {
        let mut percentages = Vec::new();
        let mut watcher = Watcher::default();
        watcher.percents.push(Box::new(|p| percentages.push(p)));
        let mut run = watcher.begin(RunFacts::unknown());
        run.emit(());
        assert_eq!(run.progress().percent(), None);
        assert!(!run.report_output_total(0));
        assert!(run.report_output_total(2));
        assert!(run.report_output_total(2));
        assert!(!run.report_output_total(3));
        run.emit(());
        assert_eq!(run.finish().output_percent(), Some(100));
        assert_eq!(percentages, [50, 100]);
        let another = Watcher::<()>::default().begin(RunFacts::unknown());
        assert_eq!(another.finish().output_percent(), None);
    }

    #[test]
    fn a_large_source_retains_integer_precision() {
        let mut observer = Watcher::<()>::default().begin(RunFacts::input(u64::MAX));
        observer.advance_input(u64::MAX - 1);
        assert_eq!(observer.progress.percent(), Some(99));
        observer.advance_input(1);
        assert_eq!(observer.finish().percent(), Some(100));
    }
}
