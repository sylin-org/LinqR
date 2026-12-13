//! Unified lazy execution locus (`Exec`) for every query terminal.
//!
//! Building a [`Plan`](crate::Plan), [`Query`](crate::Query), or [`Question`](crate::Question)
//! performs no I/O and scans no rows. Calling a terminal returns an [`Exec`], which can be:
//! - `.await`ed across **all** sources (native async on async drivers, worker-offloaded on dual
//!   drivers, and zero-allocation `Poll::Ready` on in-memory collections and sync drivers);
//! - executed synchronously via `.run()` on synchronous sources (`Vec`, slices, `Sqlite`,
//!   `JsonDoc`, `MongoSync`), while async-only sources refuse `.run()` at compile time;
//! - instrumented at the leaf execution locus via `.monitor(mon)` or `.report()`.

use crate::cardinality::Cardinality;
use crate::collections::{self, MemCollect, MemSource};
use crate::entity::{ColumnType, FromRow, HasKey, Queryable};
use crate::group::Summary;
use crate::inspect::ExplainSource;
use crate::ir::{
    EvalError, ExprNode, LogicalPlan, LogicalStage, Plan, Projected, Scalar, ScalarRow, SortDir,
    WholeRowMode,
};
use crate::monitor::{unmonitored_report, ActiveRun, Observe, Reporting, RunFacts, RunReport};
use crate::query::{
    AsyncExecutor, Collect, Executor, Fetch, IntoFilter, IntoOrder, IntoSelect, LinqSource, Query,
    StagedMode,
};
use crate::question::{Exists, Measures, NotExists, Question, RowCount, Terminal};
use crate::seek::{Cursor, SeekError, SeekPage};
use std::fmt::Display;
use std::future::{Future, IntoFuture};
use std::marker::PhantomData;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Instant;

// ============================================================================
// Source family dispatch markers (disjoint type arguments for Rust coherence)
// ============================================================================

/// Execution family for in-memory [`MemSource`] collections.
#[doc(hidden)]
pub struct InMemory;

/// Execution family for synchronous [`Executor`] drivers (`JsonDoc`, `MongoSync`, `Entries`).
#[doc(hidden)]
pub struct SyncAdapter;

/// Execution family for dual sync + worker-async drivers (`Sqlite`).
#[doc(hidden)]
pub struct DualAdapter;

/// Execution family for async-only [`AsyncExecutor`] drivers (`Postgres`, `Mongo`, `Feed`).
#[doc(hidden)]
pub struct AsyncAdapter;

/// Execution family wrapper for [`Guarded`](crate::guard::Guarded) sources.
#[doc(hidden)]
pub struct GuardedFamily<F>(PhantomData<fn() -> F>);

/// Execution family wrapper for [`Permitted`](crate::guard::Permitted) sources.
#[doc(hidden)]
pub struct PermittedFamily<F>(PhantomData<fn() -> F>);

// ============================================================================
// Core execution contracts
// ============================================================================

/// Synchronous execution capability for an operation `Self` against source `S`.
#[diagnostic::on_unimplemented(
    message = "`{S}` is an asynchronous source and cannot be executed synchronously with `.run()`",
    note = "await this `Exec` inside an `async` context (`.await`) instead"
)]
pub trait ExecSync<S, Mon = ()> {
    type Item: ?Sized;
    type Output;
    type Error: Display;

    fn exec_sync(self, source: S, monitor: Mon) -> Result<(Self::Output, RunReport), Self::Error>
    where
        Mon: Observe<Self::Item>;
}

/// Asynchronous execution capability for an operation `Self` against source `S`.
pub trait ExecAsync<S, Mon = ()> {
    type Item: ?Sized;
    type Output;
    type Error: Display;
    type Fut: Future<Output = Result<(Self::Output, RunReport), Self::Error>>;

    fn exec_async(self, source: S, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<Self::Item>;
}

/// Family-dispatched synchronous execution of a [`Question`] terminal `Self`.
#[diagnostic::on_unimplemented(
    message = "`{S}` is an asynchronous source and cannot run `{Self}` synchronously with `.run()`",
    note = "await this `Exec` inside an `async` context (`.await`) instead"
)]
pub trait QuestionSync<S: LinqSource, Mon, Family> {
    type Item: ?Sized;
    type Output;
    type Error: Display;

    fn answer_sync(
        self,
        source: S,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Result<(Self::Output, RunReport), Self::Error>
    where
        Mon: Observe<Self::Item>;
}

/// Family-dispatched asynchronous execution of a [`Question`] terminal `Self`.
#[doc(hidden)]
pub trait QuestionAsync<S: LinqSource, Mon, Family> {
    type Item: ?Sized;
    type Output;
    type Error: Display;
    type Fut: Future<Output = Result<(Self::Output, RunReport), Self::Error>>;

    fn answer_async(
        self,
        source: S,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Self::Fut
    where
        Mon: Observe<Self::Item>;
}

impl<S, Op, Mon> ExecSync<S, Mon> for Question<S::Entity, Op>
where
    S: LinqSource,
    Op: QuestionSync<S, Mon, S::Family>,
{
    type Item = Op::Item;
    type Output = Op::Output;
    type Error = Op::Error;

    fn exec_sync(self, source: S, monitor: Mon) -> Result<(Self::Output, RunReport), Self::Error>
    where
        Mon: Observe<Self::Item>,
    {
        let (plan, op) = self.into_parts();
        op.answer_sync(source, plan, monitor)
    }
}

impl<S, Op, Mon> ExecAsync<S, Mon> for Question<S::Entity, Op>
where
    S: LinqSource,
    Op: QuestionAsync<S, Mon, S::Family>,
{
    type Item = Op::Item;
    type Output = Op::Output;
    type Error = Op::Error;
    type Fut = Op::Fut;

    fn exec_async(self, source: S, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<Self::Item>,
    {
        let (plan, op) = self.into_parts();
        op.answer_async(source, plan, monitor)
    }
}

// ============================================================================
// Lazy `Exec<S, K, Mon>` and `ExecReport<S, K, Mon>` endpoints
// ============================================================================

/// Lazy query execution handle returned by every terminal.
///
/// Nothing runs until `.await` or `.run()` is invoked. Attach a [`Monitor`](crate::Monitor)
/// or custom [`Observe`] implementation via `.monitor(mon)`, or request wall-clock and
/// cardinality measurements via `.report()`.
#[must_use = "an Exec does nothing unless `.await`ed or `.run()` is called"]
pub struct Exec<S, K, Mon = ()> {
    pub(crate) source: S,
    pub(crate) op: K,
    pub(crate) monitor: Mon,
}

impl<S, K> Exec<S, K, ()> {
    pub fn new(source: S, op: K) -> Self {
        Self {
            source,
            op,
            monitor: (),
        }
    }
}

impl<S, K, Mon> Exec<S, K, Mon> {
    /// Attaches an execution lifecycle observer ([`Monitor`](crate::Monitor),
    /// [`LifecycleMonitor`](crate::LifecycleMonitor), or any [`Observe`] implementation).
    pub fn monitor<M>(self, monitor: M) -> Exec<S, K, M>
    where
        K: ExecAsync<S, ()>,
        M: Observe<<K as ExecAsync<S, ()>>::Item>,
    {
        Exec {
            source: self.source,
            op: self.op,
            monitor,
        }
    }

    /// Configures and attaches a typed [`Monitor`](crate::Monitor) inline, inferring the item type
    /// automatically without closure parameter annotations.
    pub fn with_monitor<'a>(
        self,
        build: impl FnOnce(
            crate::monitor::Monitor<'a, <K as ExecAsync<S, ()>>::Item>,
        ) -> crate::monitor::Monitor<'a, <K as ExecAsync<S, ()>>::Item>,
    ) -> Exec<S, K, crate::monitor::Monitor<'a, <K as ExecAsync<S, ()>>::Item>>
    where
        K: ExecAsync<S, ()>,
    {
        self.monitor(build(crate::monitor::Monitor::new()))
    }

    /// Requests the execution [`RunReport`] alongside the output value:
    /// `let (rows, report) = query.all().report().await?;`.
    pub fn report(self) -> ExecReport<S, K, Mon> {
        ExecReport(Exec {
            source: self.source,
            op: self.op,
            monitor: Reporting(self.monitor),
        })
    }

    pub fn source(&self) -> &S {
        &self.source
    }

    pub fn operation(&self) -> &K {
        &self.op
    }

    pub fn into_parts(self) -> (S, K, Mon) {
        (self.source, self.op, self.monitor)
    }

    /// Executes synchronously on synchronous sources (`Vec`, slices, `Sqlite`, `JsonDoc`, `MongoSync`).
    /// Asynchronous-only sources refuse `.run()` at compile time.
    pub fn run(self) -> Result<K::Output, K::Error>
    where
        K: ExecSync<S, Mon>,
        Mon: Observe<K::Item>,
    {
        self.op
            .exec_sync(self.source, self.monitor)
            .map(|(out, _)| out)
    }
}

impl<S, Op, Mon> Exec<S, Question<S::Entity, Op>, Mon>
where
    S: LinqSource,
{
    /// Borrows the underlying detached [`Question`].
    pub fn question(&self) -> &Question<S::Entity, Op> {
        &self.op
    }

    /// Formats the logical plan and terminal description (redacting bound parameter values).
    pub fn describe(&self) -> String
    where
        Op: Terminal,
    {
        self.op.describe()
    }

    /// Requests the source's native physical explanation for this terminal.
    pub fn explain(&self) -> S::Explanation
    where
        S: ExplainSource + Clone,
        Op: Terminal,
        S::Demand: From<Op>,
    {
        self.source.clone().explain(&self.op)
    }
}

impl<S, K, Mon> IntoFuture for Exec<S, K, Mon>
where
    K: ExecAsync<S, Mon>,
    Mon: Observe<K::Item>,
{
    type Output = Result<K::Output, K::Error>;
    type IntoFuture = StripReportFuture<K::Fut>;

    fn into_future(self) -> Self::IntoFuture {
        StripReportFuture {
            fut: self.op.exec_async(self.source, self.monitor),
        }
    }
}

/// Execution handle returning `(Output, RunReport)`.
#[must_use = "an ExecReport does nothing unless `.await`ed or `.run()` is called"]
pub struct ExecReport<S, K, Mon = ()>(Exec<S, K, Reporting<Mon>>);

impl<S, K, Mon> ExecReport<S, K, Mon> {
    /// Attaches an execution lifecycle observer while also returning `(Output, RunReport)`.
    pub fn monitor<M>(self, monitor: M) -> ExecReport<S, K, M>
    where
        K: ExecAsync<S, ()>,
        M: Observe<<K as ExecAsync<S, ()>>::Item>,
    {
        ExecReport(Exec {
            source: self.0.source,
            op: self.0.op,
            monitor: Reporting(monitor),
        })
    }

    /// Configures and attaches a typed [`Monitor`](crate::Monitor) inline while returning `(Output, RunReport)`.
    pub fn with_monitor<'a>(
        self,
        build: impl FnOnce(
            crate::monitor::Monitor<'a, <K as ExecAsync<S, ()>>::Item>,
        ) -> crate::monitor::Monitor<'a, <K as ExecAsync<S, ()>>::Item>,
    ) -> ExecReport<S, K, crate::monitor::Monitor<'a, <K as ExecAsync<S, ()>>::Item>>
    where
        K: ExecAsync<S, ()>,
    {
        self.monitor(build(crate::monitor::Monitor::new()))
    }

    /// Runs synchronously and returns `(Output, RunReport)`.
    pub fn run(self) -> Result<(K::Output, RunReport), K::Error>
    where
        K: ExecSync<S, Reporting<Mon>>,
        Mon: Observe<K::Item>,
    {
        self.0.op.exec_sync(self.0.source, self.0.monitor)
    }
}

impl<S, K, Mon> IntoFuture for ExecReport<S, K, Mon>
where
    K: ExecAsync<S, Reporting<Mon>>,
    Mon: Observe<K::Item>,
{
    type Output = Result<(K::Output, RunReport), K::Error>;
    type IntoFuture = K::Fut;

    fn into_future(self) -> Self::IntoFuture {
        self.0.op.exec_async(self.0.source, self.0.monitor)
    }
}

// ============================================================================
// Zero-allocation futures & lifecycle helpers
// ============================================================================

/// Strips [`RunReport`] from an `ExecAsync` future without heap allocation.
pub struct StripReportFuture<Fut> {
    fut: Fut,
}

impl<Fut, Out, Err> Future for StripReportFuture<Fut>
where
    Fut: Future<Output = Result<(Out, RunReport), Err>>,
{
    type Output = Result<Out, Err>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let inner = unsafe { self.map_unchecked_mut(|s| &mut s.fut) };
        inner.poll(cx).map(|res| res.map(|(out, _)| out))
    }
}

/// Deferred zero-allocation future executing a synchronous `QuestionSync` on first poll.
pub struct ReadyQuestionFuture<S: LinqSource, Mon, Op, Family> {
    state: Option<(Op, S, LogicalPlan<S::Entity>, Mon)>,
    _family: PhantomData<fn() -> Family>,
}

impl<S: LinqSource, Mon, Op, Family> Unpin for ReadyQuestionFuture<S, Mon, Op, Family> {}

impl<S: LinqSource, Mon, Op, Family> ReadyQuestionFuture<S, Mon, Op, Family> {
    pub fn new(op: Op, source: S, plan: LogicalPlan<S::Entity>, monitor: Mon) -> Self {
        Self {
            state: Some((op, source, plan, monitor)),
            _family: PhantomData,
        }
    }
}

impl<S, Mon, Op, Family> Future for ReadyQuestionFuture<S, Mon, Op, Family>
where
    S: LinqSource,
    Op: QuestionSync<S, Mon, Family>,
    Mon: Observe<Op::Item>,
{
    type Output = Result<(Op::Output, RunReport), Op::Error>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        let (op, source, plan, monitor) = self
            .state
            .take()
            .expect("ReadyQuestionFuture polled after completion");
        Poll::Ready(op.answer_sync(source, plan, monitor))
    }
}

/// Immediately resolved failure future (used when upfront guard/seek checks fail before I/O).
pub enum PrecheckedFuture<Fut, Err> {
    Failed(Option<Err>),
    Running(Fut),
}

impl<Fut, Out, Err> Future for PrecheckedFuture<Fut, Err>
where
    Fut: Future<Output = Result<(Out, RunReport), Err>>,
{
    type Output = Result<(Out, RunReport), Err>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };
        match this {
            Self::Failed(slot) => Poll::Ready(Err(
                slot.take().expect("PrecheckedFuture polled after completion"),
            )),
            Self::Running(fut) => unsafe { Pin::new_unchecked(fut) }.poll(cx),
        }
    }
}

/// Drives [`ActiveRun`] around a native asynchronous scalar future (`count`, `exists`, `aggregate`).
/// Dropping the future before completion invokes `Monitor::on_cancel`.
pub struct ObserveScalarFuture<Fut, Out, Mon: Observe<Out>> {
    fut: Fut,
    run: Option<ActiveRun<Out, Mon>>,
}

impl<Fut, Out, Mon: Observe<Out>> ObserveScalarFuture<Fut, Out, Mon> {
    pub fn new(fut: Fut, monitor: Mon, dispatch_start: Instant, facts: RunFacts) -> Self {
        let run = Mon::ACTIVE.then(|| ActiveRun::begin(monitor, dispatch_start, facts));
        Self { fut, run }
    }
}

impl<Fut, Out, Err, Mon> Future for ObserveScalarFuture<Fut, Out, Mon>
where
    Fut: Future<Output = Result<Out, Err>>,
    Err: Display,
    Mon: Observe<Out>,
{
    type Output = Result<(Out, RunReport), Err>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };
        match unsafe { Pin::new_unchecked(&mut this.fut) }.poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(val)) => {
                let report = match this.run.take() {
                    Some(mut run) => {
                        run.observe_item(&val);
                        run.complete()
                    }
                    None => unmonitored_report(RunFacts::output(1), 1),
                };
                Poll::Ready(Ok((val, report)))
            }
            Poll::Ready(Err(err)) => {
                if let Some(run) = this.run.take() {
                    run.fail(&err);
                }
                Poll::Ready(Err(err))
            }
        }
    }
}

/// Drives [`ActiveRun`] around a native asynchronous row-fetch future, mapping `Vec<Out> -> Dest`.
pub struct ObserveRowsFuture<Fut, Out, Dest, Mon: Observe<Out>, Map> {
    fut: Fut,
    run: Option<ActiveRun<Out, Mon>>,
    map: Option<Map>,
    _dest: PhantomData<fn() -> Dest>,
}

impl<Fut, Out, Dest, Mon: Observe<Out>, Map> ObserveRowsFuture<Fut, Out, Dest, Mon, Map> {
    pub fn new(fut: Fut, monitor: Mon, dispatch_start: Instant, facts: RunFacts, map: Map) -> Self {
        let run = Mon::ACTIVE.then(|| ActiveRun::begin(monitor, dispatch_start, facts));
        Self {
            fut,
            run,
            map: Some(map),
            _dest: PhantomData,
        }
    }
}

impl<Fut, Out, Dest, Err, Mon, Map> Future for ObserveRowsFuture<Fut, Out, Dest, Mon, Map>
where
    Fut: Future<Output = Result<Vec<Out>, Err>>,
    Err: Display,
    Mon: Observe<Out>,
    Map: FnOnce(Vec<Out>) -> Result<Dest, Err>,
{
    type Output = Result<(Dest, RunReport), Err>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };
        match unsafe { Pin::new_unchecked(&mut this.fut) }.poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(rows)) => {
                let map = this.map.take().expect("ObserveRowsFuture polled after completion");
                let len = rows.len() as u64;
                if let Some(run) = this.run.as_mut() {
                    run.report_output_total(len);
                    for row in &rows {
                        run.observe_item(row);
                    }
                }
                match map(rows) {
                    Ok(dest) => {
                        let report = match this.run.take() {
                            Some(run) => run.complete(),
                            None => unmonitored_report(RunFacts::output(len), len),
                        };
                        Poll::Ready(Ok((dest, report)))
                    }
                    Err(err) => {
                        if let Some(run) = this.run.take() {
                            run.fail(&err);
                        }
                        Poll::Ready(Err(err))
                    }
                }
            }
            Poll::Ready(Err(err)) => {
                this.map = None;
                if let Some(run) = this.run.take() {
                    run.fail(&err);
                }
                Poll::Ready(Err(err))
            }
        }
    }
}

#[inline]
pub(crate) fn run_sync_scalar<Out, Err: Display, Mon: Observe<Out>>(
    monitor: Mon,
    f: impl FnOnce() -> Result<Out, Err>,
) -> Result<(Out, RunReport), Err> {
    if !Mon::ACTIVE {
        let val = f()?;
        return Ok((val, unmonitored_report(RunFacts::output(1), 1)));
    }
    let mut run = ActiveRun::begin(monitor, Instant::now(), RunFacts::output(1));
    match f() {
        Ok(val) => {
            run.observe_item(&val);
            let report = run.complete();
            Ok((val, report))
        }
        Err(err) => {
            run.fail(&err);
            Err(err)
        }
    }
}

#[inline]
pub(crate) fn run_sync_rows<Out, Dest, Err: Display, Mon: Observe<Out>>(
    monitor: Mon,
    fetch: impl FnOnce() -> Result<Vec<Out>, Err>,
    map: impl FnOnce(Vec<Out>) -> Result<Dest, Err>,
) -> Result<(Dest, RunReport), Err> {
    if !Mon::ACTIVE {
        let rows = fetch()?;
        let len = rows.len() as u64;
        let dest = map(rows)?;
        return Ok((dest, unmonitored_report(RunFacts::output(len), len)));
    }
    let mut run = ActiveRun::begin(monitor, Instant::now(), RunFacts::unknown());
    match fetch() {
        Ok(rows) => {
            run.report_output_total(rows.len() as u64);
            for row in &rows {
                run.observe_item(row);
            }
            match map(rows) {
                Ok(dest) => {
                    let report = run.complete();
                    Ok((dest, report))
                }
                Err(err) => {
                    run.fail(&err);
                    Err(err)
                }
            }
        }
        Err(err) => {
            run.fail(&err);
            Err(err)
        }
    }
}

// ============================================================================
// Closure-backed synchronous `FnExec` (for `Joined::pairs` & in-memory `Grouped`)
// ============================================================================

/// Zero-box closure future for `MemClosureOp`.
pub struct FnVecFuture<S, F, Map, Mon, Item, Dest> {
    state: Option<(S, F, Map, Mon)>,
    _marker: PhantomData<fn() -> (Item, Dest)>,
}

impl<S, F, Map, Mon, Item, Dest> Unpin for FnVecFuture<S, F, Map, Mon, Item, Dest> {}

impl<S, F, Map, Mon, Item, Dest, Err> Future for FnVecFuture<S, F, Map, Mon, Item, Dest>
where
    Err: Display,
    F: FnOnce(S) -> Result<Vec<Item>, Err>,
    Map: FnOnce(Vec<Item>) -> Dest,
    Mon: Observe<Item>,
{
    type Output = Result<(Dest, RunReport), Err>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        let (source, run_vec, map, monitor) = self
            .state
            .take()
            .expect("FnVecFuture polled after completion");
        Poll::Ready(run_sync_rows(monitor, || run_vec(source), |rows| Ok(map(rows))))
    }
}

/// Zero-allocation in-memory closure operation (used by `Joined::pairs` / `tuples` and `Grouped`).
pub struct MemClosureOp<Item, Dest, F, Map> {
    run_vec: F,
    map: Map,
    _marker: PhantomData<fn() -> (Item, Dest)>,
}

impl<Item, Dest, F, Map> MemClosureOp<Item, Dest, F, Map> {
    pub(crate) fn new(run_vec: F, map: Map) -> Self {
        Self {
            run_vec,
            map,
            _marker: PhantomData,
        }
    }
}

impl<S, Item, Dest, Err, F, Map, Mon> ExecSync<S, Mon> for MemClosureOp<Item, Dest, F, Map>
where
    Err: Display,
    F: FnOnce(S) -> Result<Vec<Item>, Err>,
    Map: FnOnce(Vec<Item>) -> Dest,
{
    type Item = Item;
    type Output = Dest;
    type Error = Err;

    fn exec_sync(self, source: S, monitor: Mon) -> Result<(Dest, RunReport), Err>
    where
        Mon: Observe<Item>,
    {
        let Self { run_vec, map, .. } = self;
        run_sync_rows(monitor, || run_vec(source), |rows| Ok(map(rows)))
    }
}

impl<S, Item, Dest, Err, F, Map, Mon> ExecAsync<S, Mon> for MemClosureOp<Item, Dest, F, Map>
where
    Err: Display,
    F: FnOnce(S) -> Result<Vec<Item>, Err>,
    Map: FnOnce(Vec<Item>) -> Dest,
    Mon: Observe<Item>,
{
    type Item = Item;
    type Output = Dest;
    type Error = Err;
    type Fut = FnVecFuture<S, F, Map, Mon, Item, Dest>;

    fn exec_async(self, source: S, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<Item>,
    {
        FnVecFuture {
            state: Some((source, self.run_vec, self.map, monitor)),
            _marker: PhantomData,
        }
    }
}

// ============================================================================
// Terminal Operations (`AllOp`, `OneOp`, `CollectOp`, `SeekOp`, `AuditOp`, Scalars)
// ============================================================================

/// Terminal fetching all matching rows (`Vec<Item>`).
pub struct AllOp<Out, Mode>(PhantomData<fn() -> (Out, Mode)>);

impl<Out, Mode> Default for AllOp<Out, Mode> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Out, Mode> AllOp<Out, Mode> {
    pub fn new() -> Self {
        Self(PhantomData)
    }
}

impl<Out, Mode> Clone for AllOp<Out, Mode> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<Out, Mode> Copy for AllOp<Out, Mode> {}

impl<Out, Mode> Terminal for AllOp<Out, Mode> {
    fn describe<T: Queryable>(&self, _plan: &LogicalPlan<T>) -> String {
        "all".into()
    }
}

impl<Out, Mode> From<AllOp<Out, Mode>> for Fetch {
    fn from(_: AllOp<Out, Mode>) -> Self {
        Fetch::All
    }
}

/// Terminal fetching at most one matching row (`Option<Item>`).
pub struct OneOp<Out, Mode>(PhantomData<fn() -> (Out, Mode)>);

impl<Out, Mode> Default for OneOp<Out, Mode> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Out, Mode> OneOp<Out, Mode> {
    pub fn new() -> Self {
        Self(PhantomData)
    }
}

impl<Out, Mode> Clone for OneOp<Out, Mode> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<Out, Mode> Copy for OneOp<Out, Mode> {}

impl<Out, Mode> Terminal for OneOp<Out, Mode> {
    fn describe<T: Queryable>(&self, _plan: &LogicalPlan<T>) -> String {
        "one".into()
    }
}

impl<Out, Mode> From<OneOp<Out, Mode>> for Fetch {
    fn from(_: OneOp<Out, Mode>) -> Self {
        Fetch::First
    }
}

/// Terminal collecting matching rows into a container `Dest`.
pub struct CollectOp<Out, Dest, Mode>(PhantomData<fn() -> (Out, Dest, Mode)>);

impl<Out, Dest, Mode> Default for CollectOp<Out, Dest, Mode> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Out, Dest, Mode> CollectOp<Out, Dest, Mode> {
    pub fn new() -> Self {
        Self(PhantomData)
    }
}

impl<Out, Dest, Mode> Clone for CollectOp<Out, Dest, Mode> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<Out, Dest, Mode> Copy for CollectOp<Out, Dest, Mode> {}

impl<Out, Dest, Mode> Terminal for CollectOp<Out, Dest, Mode> {
    fn describe<T: Queryable>(&self, _plan: &LogicalPlan<T>) -> String {
        "collect".into()
    }
}

impl<Out, Dest: Collect<Out>, Mode> From<CollectOp<Out, Dest, Mode>> for Fetch {
    fn from(_: CollectOp<Out, Dest, Mode>) -> Self {
        Dest::FETCH
    }
}

/// Terminal executing stateless keyset pagination (`.seek_after(cursor, limit)`).
pub struct SeekOp<Out> {
    cursor: Option<Cursor>,
    limit: usize,
    _out: PhantomData<fn() -> Out>,
}

impl<Out> SeekOp<Out> {
    pub fn new(cursor: Option<&Cursor>, limit: usize) -> Self {
        Self {
            cursor: cursor.cloned(),
            limit,
            _out: PhantomData,
        }
    }

    pub fn cursor(&self) -> Option<&Cursor> {
        self.cursor.as_ref()
    }

    pub fn limit(&self) -> usize {
        self.limit
    }
}

impl<Out> Clone for SeekOp<Out> {
    fn clone(&self) -> Self {
        Self {
            cursor: self.cursor.clone(),
            limit: self.limit,
            _out: PhantomData,
        }
    }
}

impl<Out> Terminal for SeekOp<Out> {
    fn describe<T: Queryable>(&self, _plan: &LogicalPlan<T>) -> String {
        format!("seek_after(limit={})", self.limit)
    }
}

impl<Out> From<SeekOp<Out>> for Fetch {
    fn from(_: SeekOp<Out>) -> Self {
        Fetch::All
    }
}

#[cfg(feature = "policy")]
pub struct AuditOp<T: Queryable> {
    policy: crate::policy::Policy<T>,
}

#[cfg(feature = "policy")]
impl<T: Queryable> Clone for AuditOp<T> {
    fn clone(&self) -> Self {
        Self {
            policy: self.policy.clone(),
        }
    }
}

#[cfg(feature = "policy")]
impl<T: Queryable> AuditOp<T> {
    pub fn new(policy: crate::policy::Policy<T>) -> Self {
        Self { policy }
    }

    pub fn policy(&self) -> &crate::policy::Policy<T> {
        &self.policy
    }
}

#[cfg(feature = "policy")]
impl<T: Queryable> Terminal for AuditOp<T> {
    fn describe<E: Queryable>(&self, _plan: &LogicalPlan<E>) -> String {
        "audit".into()
    }
}

#[cfg(feature = "policy")]
impl<T: Queryable> From<AuditOp<T>> for Fetch {
    fn from(_: AuditOp<T>) -> Self {
        Fetch::All
    }
}

// ============================================================================
// 1. `InMemory` implementations (`MemSource`)
// ============================================================================

impl<S, Mode, Mon> QuestionSync<S, Mon, InMemory> for AllOp<S::Entity, Mode>
where
    S: MemSource<Family = InMemory>,
    Mode: WholeRowMode,
{
    type Item = S::Item;
    type Output = Vec<S::Item>;
    type Error = EvalError;

    fn answer_sync(
        self,
        source: S,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Result<(Vec<S::Item>, RunReport), EvalError>
    where
        Mon: Observe<S::Item>,
    {
        collections::exec_mem_whole_all(source, &plan, monitor)
    }
}

impl<S, Mode, Mon> QuestionAsync<S, Mon, InMemory> for AllOp<S::Entity, Mode>
where
    S: MemSource<Family = InMemory>,
    Mode: WholeRowMode,
    Mon: Observe<S::Item>,
{
    type Item = S::Item;
    type Output = Vec<S::Item>;
    type Error = EvalError;
    type Fut = ReadyQuestionFuture<S, Mon, Self, InMemory>;

    fn answer_async(self, source: S, plan: LogicalPlan<S::Entity>, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<S::Item>,
    {
        ReadyQuestionFuture::new(self, source, plan, monitor)
    }
}

impl<S, Out, Mon> QuestionSync<S, Mon, InMemory> for AllOp<Out, Projected>
where
    S: MemSource<Family = InMemory>,
    Out: FromRow,
{
    type Item = Out;
    type Output = Vec<Out>;
    type Error = EvalError;

    fn answer_sync(
        self,
        source: S,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Result<(Vec<Out>, RunReport), EvalError>
    where
        Mon: Observe<Out>,
    {
        collections::exec_mem_projected_all(source, &plan, monitor)
    }
}

impl<S, Out, Mon> QuestionAsync<S, Mon, InMemory> for AllOp<Out, Projected>
where
    S: MemSource<Family = InMemory>,
    Out: FromRow,
    Mon: Observe<Out>,
{
    type Item = Out;
    type Output = Vec<Out>;
    type Error = EvalError;
    type Fut = ReadyQuestionFuture<S, Mon, Self, InMemory>;

    fn answer_async(self, source: S, plan: LogicalPlan<S::Entity>, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<Out>,
    {
        ReadyQuestionFuture::new(self, source, plan, monitor)
    }
}

impl<S, Mode, Mon> QuestionSync<S, Mon, InMemory> for OneOp<S::Entity, Mode>
where
    S: MemSource<Family = InMemory>,
    Mode: WholeRowMode,
{
    type Item = S::Item;
    type Output = Option<S::Item>;
    type Error = EvalError;

    fn answer_sync(
        self,
        source: S,
        mut plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Result<(Option<S::Item>, RunReport), EvalError>
    where
        Mon: Observe<S::Item>,
    {
        collections::limit_to_first(&mut plan);
        let (rows, report) = collections::exec_mem_whole_all(source, &plan, monitor)?;
        Ok((rows.into_iter().next(), report))
    }
}

impl<S, Mode, Mon> QuestionAsync<S, Mon, InMemory> for OneOp<S::Entity, Mode>
where
    S: MemSource<Family = InMemory>,
    Mode: WholeRowMode,
    Mon: Observe<S::Item>,
{
    type Item = S::Item;
    type Output = Option<S::Item>;
    type Error = EvalError;
    type Fut = ReadyQuestionFuture<S, Mon, Self, InMemory>;

    fn answer_async(self, source: S, plan: LogicalPlan<S::Entity>, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<S::Item>,
    {
        ReadyQuestionFuture::new(self, source, plan, monitor)
    }
}

impl<S, Out, Mon> QuestionSync<S, Mon, InMemory> for OneOp<Out, Projected>
where
    S: MemSource<Family = InMemory>,
    Out: FromRow,
{
    type Item = Out;
    type Output = Option<Out>;
    type Error = EvalError;

    fn answer_sync(
        self,
        source: S,
        mut plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Result<(Option<Out>, RunReport), EvalError>
    where
        Mon: Observe<Out>,
    {
        collections::limit_to_first(&mut plan);
        let (rows, report) = collections::exec_mem_projected_all(source, &plan, monitor)?;
        Ok((rows.into_iter().next(), report))
    }
}

impl<S, Out, Mon> QuestionAsync<S, Mon, InMemory> for OneOp<Out, Projected>
where
    S: MemSource<Family = InMemory>,
    Out: FromRow,
    Mon: Observe<Out>,
{
    type Item = Out;
    type Output = Option<Out>;
    type Error = EvalError;
    type Fut = ReadyQuestionFuture<S, Mon, Self, InMemory>;

    fn answer_async(self, source: S, plan: LogicalPlan<S::Entity>, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<Out>,
    {
        ReadyQuestionFuture::new(self, source, plan, monitor)
    }
}

impl<S, Out, Dest, Mode, Mon> QuestionSync<S, Mon, InMemory> for CollectOp<Out, Dest, Mode>
where
    S: MemSource<Family = InMemory>,
    Dest: MemCollect<S, Out, Mode>,
{
    type Item = Dest::Item;
    type Output = Dest;
    type Error = EvalError;

    fn answer_sync(
        self,
        source: S,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Result<(Dest, RunReport), EvalError>
    where
        Mon: Observe<Dest::Item>,
    {
        Dest::collect_mem(source, plan, monitor)
    }
}

impl<S, Out, Dest, Mode, Mon> QuestionAsync<S, Mon, InMemory> for CollectOp<Out, Dest, Mode>
where
    S: MemSource<Family = InMemory>,
    Dest: MemCollect<S, Out, Mode>,
    Mon: Observe<Dest::Item>,
{
    type Item = Dest::Item;
    type Output = Dest;
    type Error = EvalError;
    type Fut = ReadyQuestionFuture<S, Mon, Self, InMemory>;

    fn answer_async(self, source: S, plan: LogicalPlan<S::Entity>, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<Dest::Item>,
    {
        ReadyQuestionFuture::new(self, source, plan, monitor)
    }
}

impl<S, Mon> QuestionSync<S, Mon, InMemory> for RowCount
where
    S: MemSource<Family = InMemory>,
{
    type Item = usize;
    type Output = usize;
    type Error = EvalError;

    fn answer_sync(
        self,
        source: S,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Result<(usize, RunReport), EvalError>
    where
        Mon: Observe<usize>,
    {
        run_sync_scalar(monitor, || collections::mem_count(source, &plan))
    }
}

impl<S, Mon> QuestionAsync<S, Mon, InMemory> for RowCount
where
    S: MemSource<Family = InMemory>,
    Mon: Observe<usize>,
{
    type Item = usize;
    type Output = usize;
    type Error = EvalError;
    type Fut = ReadyQuestionFuture<S, Mon, Self, InMemory>;

    fn answer_async(self, source: S, plan: LogicalPlan<S::Entity>, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<usize>,
    {
        ReadyQuestionFuture::new(self, source, plan, monitor)
    }
}

impl<S, Mon> QuestionSync<S, Mon, InMemory> for Exists
where
    S: MemSource<Family = InMemory>,
{
    type Item = bool;
    type Output = bool;
    type Error = EvalError;

    fn answer_sync(
        self,
        source: S,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Result<(bool, RunReport), EvalError>
    where
        Mon: Observe<bool>,
    {
        run_sync_scalar(monitor, || collections::mem_exists(source, &plan))
    }
}

impl<S, Mon> QuestionAsync<S, Mon, InMemory> for Exists
where
    S: MemSource<Family = InMemory>,
    Mon: Observe<bool>,
{
    type Item = bool;
    type Output = bool;
    type Error = EvalError;
    type Fut = ReadyQuestionFuture<S, Mon, Self, InMemory>;

    fn answer_async(self, source: S, plan: LogicalPlan<S::Entity>, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<bool>,
    {
        ReadyQuestionFuture::new(self, source, plan, monitor)
    }
}

impl<S, Mon> QuestionSync<S, Mon, InMemory> for NotExists
where
    S: MemSource<Family = InMemory>,
{
    type Item = bool;
    type Output = bool;
    type Error = EvalError;

    fn answer_sync(
        self,
        source: S,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Result<(bool, RunReport), EvalError>
    where
        Mon: Observe<bool>,
    {
        run_sync_scalar(monitor, || collections::mem_exists(source, &plan).map(|b| !b))
    }
}

impl<S, Mon> QuestionAsync<S, Mon, InMemory> for NotExists
where
    S: MemSource<Family = InMemory>,
    Mon: Observe<bool>,
{
    type Item = bool;
    type Output = bool;
    type Error = EvalError;
    type Fut = ReadyQuestionFuture<S, Mon, Self, InMemory>;

    fn answer_async(self, source: S, plan: LogicalPlan<S::Entity>, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<bool>,
    {
        ReadyQuestionFuture::new(self, source, plan, monitor)
    }
}

impl<S, Mon> QuestionSync<S, Mon, InMemory> for Cardinality
where
    S: MemSource<Family = InMemory>,
{
    type Item = bool;
    type Output = bool;
    type Error = EvalError;

    fn answer_sync(
        self,
        source: S,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Result<(bool, RunReport), EvalError>
    where
        Mon: Observe<bool>,
    {
        run_sync_scalar(monitor, || collections::mem_cardinality(source, &plan, self))
    }
}

impl<S, Mon> QuestionAsync<S, Mon, InMemory> for Cardinality
where
    S: MemSource<Family = InMemory>,
    Mon: Observe<bool>,
{
    type Item = bool;
    type Output = bool;
    type Error = EvalError;
    type Fut = ReadyQuestionFuture<S, Mon, Self, InMemory>;

    fn answer_async(self, source: S, plan: LogicalPlan<S::Entity>, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<bool>,
    {
        ReadyQuestionFuture::new(self, source, plan, monitor)
    }
}

impl<S, Out, Mon> QuestionSync<S, Mon, InMemory> for Measures<Out>
where
    S: MemSource<Family = InMemory>,
    Out: FromRow,
{
    type Item = Out;
    type Output = Out;
    type Error = EvalError;

    fn answer_sync(
        self,
        source: S,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Result<(Out, RunReport), EvalError>
    where
        Mon: Observe<Out>,
    {
        let ops = self.into_ops();
        run_sync_scalar(monitor, || crate::group::eval_mem_aggregate(source, plan, ops))
    }
}

impl<S, Out, Mon> QuestionAsync<S, Mon, InMemory> for Measures<Out>
where
    S: MemSource<Family = InMemory>,
    Out: FromRow,
    Mon: Observe<Out>,
{
    type Item = Out;
    type Output = Out;
    type Error = EvalError;
    type Fut = ReadyQuestionFuture<S, Mon, Self, InMemory>;

    fn answer_async(self, source: S, plan: LogicalPlan<S::Entity>, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<Out>,
    {
        ReadyQuestionFuture::new(self, source, plan, monitor)
    }
}

impl<S, Out, Mon> QuestionSync<S, Mon, InMemory> for SeekOp<Out>
where
    S: MemSource<Family = InMemory>,
    Out: FromRow,
{
    type Item = SeekPage<Out>;
    type Output = SeekPage<Out>;
    type Error = SeekError<EvalError>;

    fn answer_sync(
        self,
        source: S,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Result<(SeekPage<Out>, RunReport), SeekError<EvalError>>
    where
        Mon: Observe<SeekPage<Out>>,
    {
        run_sync_scalar(monitor, || {
            let typed_plan = Plan::<S::Entity, Out, Projected>::from_logical(plan);
            let prepared = typed_plan.prepare_seek(self.cursor(), self.limit)?;
            let exec_plan = prepared.clone().into_logical_plan();
            let (raw_rows, _) =
                collections::exec_mem_projected_all::<S, ScalarRow, ()>(source, &exec_plan, ())
                    .map_err(SeekError::Source)?;
            let raw_vecs = raw_rows.into_iter().map(ScalarRow::into_vec).collect();
            prepared
                .finish_rows(raw_vecs)
                .map_err(|e| SeekError::Source(EvalError::Decode(e)))
        })
    }
}

impl<S, Out, Mon> QuestionAsync<S, Mon, InMemory> for SeekOp<Out>
where
    S: MemSource<Family = InMemory>,
    Out: FromRow,
    Mon: Observe<SeekPage<Out>>,
{
    type Item = SeekPage<Out>;
    type Output = SeekPage<Out>;
    type Error = SeekError<EvalError>;
    type Fut = ReadyQuestionFuture<S, Mon, Self, InMemory>;

    fn answer_async(self, source: S, plan: LogicalPlan<S::Entity>, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<SeekPage<Out>>,
    {
        ReadyQuestionFuture::new(self, source, plan, monitor)
    }
}

#[cfg(feature = "policy")]
impl<S, Mon> QuestionSync<S, Mon, InMemory> for AuditOp<S::Entity>
where
    S: MemSource<Family = InMemory>,
    S::Entity: FromRow,
{
    type Item = (S::Entity, Vec<crate::policy::Violation>);
    type Output = Vec<(S::Entity, Vec<crate::policy::Violation>)>;
    type Error = EvalError;

    fn answer_sync(
        self,
        source: S,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Result<(Self::Output, RunReport), EvalError>
    where
        Mon: Observe<Self::Item>,
    {
        let policy = self.policy;
        let combined = Plan::<S::Entity>::from_logical(plan).then(&policy.violating_filter());
        run_sync_rows(
            monitor,
            || {
                let (rows, _) = collections::exec_mem_projected_all::<S, S::Entity, ()>(
                    source,
                    &combined.logical,
                    (),
                )?;
                Ok(rows
                    .into_iter()
                    .map(|row| {
                        let violations = policy.explain(&row);
                        (row, violations)
                    })
                    .collect())
            },
            Ok,
        )
    }
}

#[cfg(feature = "policy")]
impl<S, Mon> QuestionAsync<S, Mon, InMemory> for AuditOp<S::Entity>
where
    S: MemSource<Family = InMemory>,
    S::Entity: FromRow,
    Mon: Observe<(S::Entity, Vec<crate::policy::Violation>)>,
{
    type Item = (S::Entity, Vec<crate::policy::Violation>);
    type Output = Vec<(S::Entity, Vec<crate::policy::Violation>)>;
    type Error = EvalError;
    type Fut = ReadyQuestionFuture<S, Mon, Self, InMemory>;

    fn answer_async(self, source: S, plan: LogicalPlan<S::Entity>, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<Self::Item>,
    {
        ReadyQuestionFuture::new(self, source, plan, monitor)
    }
}

// ============================================================================
// 2. `SyncAdapter` & `DualAdapter` synchronous implementations (`Executor`)
// ============================================================================

macro_rules! impl_executor_sync {
    ($family:ty) => {
        impl<S, Out, Mode, Mon> QuestionSync<S, Mon, $family> for AllOp<Out, Mode>
        where
            S: Executor<Family = $family>,
            Out: FromRow,
        {
            type Item = Out;
            type Output = Vec<Out>;
            type Error = S::Error;

            fn answer_sync(
                self,
                source: S,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Result<(Vec<Out>, RunReport), S::Error>
            where
                Mon: Observe<Out>,
            {
                run_sync_rows(monitor, || source.exec_fetch(&plan, Fetch::All), Ok)
            }
        }

        impl<S, Out, Mode, Mon> QuestionSync<S, Mon, $family> for OneOp<Out, Mode>
        where
            S: Executor<Family = $family>,
            Out: FromRow,
        {
            type Item = Out;
            type Output = Option<Out>;
            type Error = S::Error;

            fn answer_sync(
                self,
                source: S,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Result<(Option<Out>, RunReport), S::Error>
            where
                Mon: Observe<Out>,
            {
                run_sync_rows(
                    monitor,
                    || source.exec_fetch(&plan, Fetch::First),
                    |rows| Ok(rows.into_iter().next()),
                )
            }
        }

        impl<S, Out, Dest, Mode, Mon> QuestionSync<S, Mon, $family> for CollectOp<Out, Dest, Mode>
        where
            S: Executor<Family = $family>,
            Out: FromRow,
            Dest: Collect<Out>,
        {
            type Item = Out;
            type Output = Dest;
            type Error = S::Error;

            fn answer_sync(
                self,
                source: S,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Result<(Dest, RunReport), S::Error>
            where
                Mon: Observe<Out>,
            {
                run_sync_rows(
                    monitor,
                    || source.exec_fetch(&plan, Dest::FETCH),
                    |rows| Ok(Dest::from_vec(rows)),
                )
            }
        }

        impl<S, Mon> QuestionSync<S, Mon, $family> for RowCount
        where
            S: Executor<Family = $family>,
        {
            type Item = usize;
            type Output = usize;
            type Error = S::Error;

            fn answer_sync(
                self,
                source: S,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Result<(usize, RunReport), S::Error>
            where
                Mon: Observe<usize>,
            {
                run_sync_scalar(monitor, || source.exec_count(&plan))
            }
        }

        impl<S, Mon> QuestionSync<S, Mon, $family> for Exists
        where
            S: Executor<Family = $family>,
        {
            type Item = bool;
            type Output = bool;
            type Error = S::Error;

            fn answer_sync(
                self,
                source: S,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Result<(bool, RunReport), S::Error>
            where
                Mon: Observe<bool>,
            {
                run_sync_scalar(monitor, || source.exec_exists(&plan))
            }
        }

        impl<S, Mon> QuestionSync<S, Mon, $family> for NotExists
        where
            S: Executor<Family = $family>,
        {
            type Item = bool;
            type Output = bool;
            type Error = S::Error;

            fn answer_sync(
                self,
                source: S,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Result<(bool, RunReport), S::Error>
            where
                Mon: Observe<bool>,
            {
                run_sync_scalar(monitor, || source.exec_exists(&plan).map(|b| !b))
            }
        }

        impl<S, Mon> QuestionSync<S, Mon, $family> for Cardinality
        where
            S: Executor<Family = $family>,
        {
            type Item = bool;
            type Output = bool;
            type Error = S::Error;

            fn answer_sync(
                self,
                source: S,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Result<(bool, RunReport), S::Error>
            where
                Mon: Observe<bool>,
            {
                run_sync_scalar(monitor, || source.exec_cardinality(&plan, self))
            }
        }

        impl<S, Out, Mon> QuestionSync<S, Mon, $family> for Measures<Out>
        where
            S: Executor<Family = $family>,
            Out: FromRow,
        {
            type Item = Out;
            type Output = Out;
            type Error = S::Error;

            fn answer_sync(
                self,
                source: S,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Result<(Out, RunReport), S::Error>
            where
                Mon: Observe<Out>,
            {
                let ops = self.into_ops();
                run_sync_scalar(monitor, || source.exec_aggregate(&plan, &ops))
            }
        }

        impl<S, Out, Mon> QuestionSync<S, Mon, $family> for SeekOp<Out>
        where
            S: Executor<Family = $family>,
            Out: FromRow,
            S::Error: From<EvalError>,
        {
            type Item = SeekPage<Out>;
            type Output = SeekPage<Out>;
            type Error = SeekError<S::Error>;

            fn answer_sync(
                self,
                source: S,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Result<(SeekPage<Out>, RunReport), SeekError<S::Error>>
            where
                Mon: Observe<SeekPage<Out>>,
            {
                run_sync_scalar(monitor, || {
                    let typed_plan = Plan::<S::Entity, Out, Projected>::from_logical(plan);
                    let prepared = typed_plan
                        .prepare_seek(self.cursor(), self.limit)
                        .map_err(|e| e.map_source(S::Error::from))?;
                    let exec_plan = prepared.clone().into_logical_plan();
                    let raw_rows: Vec<ScalarRow> = source
                        .exec_fetch(&exec_plan, Fetch::All)
                        .map_err(SeekError::Source)?;
                    let raw_vecs = raw_rows.into_iter().map(ScalarRow::into_vec).collect();
                    prepared
                        .finish_rows(raw_vecs)
                        .map_err(|e| SeekError::Source(S::Error::from(EvalError::Decode(e))))
                })
            }
        }

        #[cfg(feature = "policy")]
        impl<S, Mon> QuestionSync<S, Mon, $family> for AuditOp<S::Entity>
        where
            S: Executor<Family = $family>,
            S::Entity: FromRow,
        {
            type Item = (S::Entity, Vec<crate::policy::Violation>);
            type Output = Vec<(S::Entity, Vec<crate::policy::Violation>)>;
            type Error = S::Error;

            fn answer_sync(
                self,
                source: S,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Result<(Self::Output, RunReport), S::Error>
            where
                Mon: Observe<Self::Item>,
            {
                let policy = self.policy;
                let combined = Plan::<S::Entity>::from_logical(plan).then(&policy.violating_filter());
                run_sync_rows(
                    monitor,
                    || {
                        let rows: Vec<S::Entity> = source.exec_fetch(&combined.logical, Fetch::All)?;
                        Ok(rows
                            .into_iter()
                            .map(|row| {
                                let violations = policy.explain(&row);
                                (row, violations)
                            })
                            .collect())
                    },
                    Ok,
                )
            }
        }
    };
}

impl_executor_sync!(SyncAdapter);
impl_executor_sync!(DualAdapter);

// `SyncAdapter` resolves `.await` immediately via zero-allocation `ReadyQuestionFuture`.
macro_rules! impl_sync_adapter_ready_async {
    ($(impl[$($g:tt)*] $op:ty => $item:ty $([where $($w:tt)*])?;)+) => {$(
        impl<S, Mon, $($g)*> QuestionAsync<S, Mon, SyncAdapter> for $op
        where
            S: Executor<Family = SyncAdapter>,
            Mon: Observe<$item>,
            $($($w)*)?
        {
            type Item = <Self as QuestionSync<S, Mon, SyncAdapter>>::Item;
            type Output = <Self as QuestionSync<S, Mon, SyncAdapter>>::Output;
            type Error = <Self as QuestionSync<S, Mon, SyncAdapter>>::Error;
            type Fut = ReadyQuestionFuture<S, Mon, Self, SyncAdapter>;

            fn answer_async(
                self,
                source: S,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Self::Fut
            where
                Mon: Observe<Self::Item>,
            {
                ReadyQuestionFuture::new(self, source, plan, monitor)
            }
        }
    )+};
}

impl_sync_adapter_ready_async! {
    impl[Out: FromRow, Mode] AllOp<Out, Mode> => Out;
    impl[Out: FromRow, Mode] OneOp<Out, Mode> => Out;
    impl[Out: FromRow, Dest: Collect<Out>, Mode] CollectOp<Out, Dest, Mode> => Out;
    impl[] RowCount => usize;
    impl[] Exists => bool;
    impl[] NotExists => bool;
    impl[] Cardinality => bool;
    impl[Out: FromRow] Measures<Out> => Out;
    impl[Out: FromRow] SeekOp<Out> => SeekPage<Out> [where S::Error: From<EvalError>];
}

#[cfg(feature = "policy")]
impl<S, Mon> QuestionAsync<S, Mon, SyncAdapter> for AuditOp<S::Entity>
where
    S: Executor<Family = SyncAdapter>,
    S::Entity: FromRow,
    Mon: Observe<(S::Entity, Vec<crate::policy::Violation>)>,
{
    type Item = (S::Entity, Vec<crate::policy::Violation>);
    type Output = Vec<(S::Entity, Vec<crate::policy::Violation>)>;
    type Error = S::Error;
    type Fut = ReadyQuestionFuture<S, Mon, Self, SyncAdapter>;

    fn answer_async(self, source: S, plan: LogicalPlan<S::Entity>, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<Self::Item>,
    {
        ReadyQuestionFuture::new(self, source, plan, monitor)
    }
}

// ============================================================================
// 3. `AsyncAdapter` & `DualAdapter` asynchronous implementations (`AsyncExecutor`)
// ============================================================================

/// Negates an async `bool` future without heap boxing.
pub struct NegateBoolFuture<Fut>(Fut);

impl<Fut, Err> Future for NegateBoolFuture<Fut>
where
    Fut: Future<Output = Result<bool, Err>>,
{
    type Output = Result<bool, Err>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let inner = unsafe { self.map_unchecked_mut(|s| &mut s.0) };
        inner.poll(cx).map(|res| res.map(|b| !b))
    }
}

/// Maps an async `Vec<ScalarRow>` future into `SeekPage<Out>` without heap boxing.
pub struct FinishSeekFuture<Fut, T: Queryable, Out, Err> {
    fut: Fut,
    prepared: Option<crate::seek::PreparedSeek<T, Out>>,
    _err: PhantomData<fn() -> Err>,
}

impl<Fut, T, Out, Err> Future for FinishSeekFuture<Fut, T, Out, Err>
where
    T: Queryable,
    Out: FromRow,
    Err: From<EvalError>,
    Fut: Future<Output = Result<Vec<ScalarRow>, Err>>,
{
    type Output = Result<SeekPage<Out>, SeekError<Err>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };
        match unsafe { Pin::new_unchecked(&mut this.fut) }.poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => {
                this.prepared = None;
                Poll::Ready(Err(SeekError::Source(err)))
            }
            Poll::Ready(Ok(raw_rows)) => {
                let prepared = this
                    .prepared
                    .take()
                    .expect("FinishSeekFuture polled after completion");
                let raw_vecs = raw_rows.into_iter().map(ScalarRow::into_vec).collect();
                Poll::Ready(
                    prepared
                        .finish_rows(raw_vecs)
                        .map_err(|e| SeekError::Source(Err::from(EvalError::Decode(e)))),
                )
            }
        }
    }
}

#[cfg(feature = "policy")]
pub struct ExplainAuditFuture<Fut, T: Queryable> {
    fut: Fut,
    policy: Option<crate::policy::Policy<T>>,
}

#[cfg(feature = "policy")]
impl<Fut, T, Err> Future for ExplainAuditFuture<Fut, T>
where
    T: Queryable,
    Fut: Future<Output = Result<Vec<T>, Err>>,
{
    type Output = Result<Vec<(T, Vec<crate::policy::Violation>)>, Err>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };
        match unsafe { Pin::new_unchecked(&mut this.fut) }.poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => {
                this.policy = None;
                Poll::Ready(Err(err))
            }
            Poll::Ready(Ok(rows)) => {
                let policy = this
                    .policy
                    .take()
                    .expect("ExplainAuditFuture polled after completion");
                let explained = rows
                    .into_iter()
                    .map(|row| {
                        let violations = policy.explain(&row);
                        (row, violations)
                    })
                    .collect();
                Poll::Ready(Ok(explained))
            }
        }
    }
}

macro_rules! impl_async_executor {
    ($family:ty) => {
        impl<S, Out, Mode, Mon> QuestionAsync<S, Mon, $family> for AllOp<Out, Mode>
        where
            S: AsyncExecutor<Family = $family>,
            Out: FromRow,
            Mon: Observe<Out>,
        {
            type Item = Out;
            type Output = Vec<Out>;
            type Error = S::Error;
            type Fut = ObserveRowsFuture<
                S::FetchFuture<Out>,
                Out,
                Vec<Out>,
                Mon,
                fn(Vec<Out>) -> Result<Vec<Out>, S::Error>,
            >;

            fn answer_async(
                self,
                source: S,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Self::Fut {
                let start = Instant::now();
                ObserveRowsFuture::new(
                    source.fetch_async::<Out>(plan, Fetch::All),
                    monitor,
                    start,
                    RunFacts::unknown(),
                    Ok,
                )
            }
        }

        impl<S, Out, Mode, Mon> QuestionAsync<S, Mon, $family> for OneOp<Out, Mode>
        where
            S: AsyncExecutor<Family = $family>,
            Out: FromRow,
            Mon: Observe<Out>,
        {
            type Item = Out;
            type Output = Option<Out>;
            type Error = S::Error;
            type Fut = ObserveRowsFuture<
                S::FetchFuture<Out>,
                Out,
                Option<Out>,
                Mon,
                fn(Vec<Out>) -> Result<Option<Out>, S::Error>,
            >;

            fn answer_async(
                self,
                source: S,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Self::Fut {
                let start = Instant::now();
                ObserveRowsFuture::new(
                    source.fetch_async::<Out>(plan, Fetch::First),
                    monitor,
                    start,
                    RunFacts::unknown(),
                    |rows| Ok(rows.into_iter().next()),
                )
            }
        }

        impl<S, Out, Dest, Mode, Mon> QuestionAsync<S, Mon, $family> for CollectOp<Out, Dest, Mode>
        where
            S: AsyncExecutor<Family = $family>,
            Out: FromRow,
            Dest: Collect<Out>,
            Mon: Observe<Out>,
        {
            type Item = Out;
            type Output = Dest;
            type Error = S::Error;
            type Fut = ObserveRowsFuture<
                S::FetchFuture<Out>,
                Out,
                Dest,
                Mon,
                fn(Vec<Out>) -> Result<Dest, S::Error>,
            >;

            fn answer_async(
                self,
                source: S,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Self::Fut {
                let start = Instant::now();
                ObserveRowsFuture::new(
                    source.fetch_async::<Out>(plan, Dest::FETCH),
                    monitor,
                    start,
                    RunFacts::unknown(),
                    |rows| Ok(Dest::from_vec(rows)),
                )
            }
        }

        impl<S, Mon> QuestionAsync<S, Mon, $family> for RowCount
        where
            S: AsyncExecutor<Family = $family>,
            Mon: Observe<usize>,
        {
            type Item = usize;
            type Output = usize;
            type Error = S::Error;
            type Fut = ObserveScalarFuture<S::CountFuture, usize, Mon>;

            fn answer_async(
                self,
                source: S,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Self::Fut {
                let start = Instant::now();
                ObserveScalarFuture::new(
                    source.count_async(plan),
                    monitor,
                    start,
                    RunFacts::output(1),
                )
            }
        }

        impl<S, Mon> QuestionAsync<S, Mon, $family> for Exists
        where
            S: AsyncExecutor<Family = $family>,
            Mon: Observe<bool>,
        {
            type Item = bool;
            type Output = bool;
            type Error = S::Error;
            type Fut = ObserveScalarFuture<S::BoolFuture, bool, Mon>;

            fn answer_async(
                self,
                source: S,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Self::Fut {
                let start = Instant::now();
                ObserveScalarFuture::new(
                    source.exists_async(plan),
                    monitor,
                    start,
                    RunFacts::output(1),
                )
            }
        }

        impl<S, Mon> QuestionAsync<S, Mon, $family> for NotExists
        where
            S: AsyncExecutor<Family = $family>,
            Mon: Observe<bool>,
        {
            type Item = bool;
            type Output = bool;
            type Error = S::Error;
            type Fut = ObserveScalarFuture<NegateBoolFuture<S::BoolFuture>, bool, Mon>;

            fn answer_async(
                self,
                source: S,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Self::Fut {
                let start = Instant::now();
                ObserveScalarFuture::new(
                    NegateBoolFuture(source.exists_async(plan)),
                    monitor,
                    start,
                    RunFacts::output(1),
                )
            }
        }

        impl<S, Mon> QuestionAsync<S, Mon, $family> for Cardinality
        where
            S: AsyncExecutor<Family = $family>,
            Mon: Observe<bool>,
        {
            type Item = bool;
            type Output = bool;
            type Error = S::Error;
            type Fut = ObserveScalarFuture<S::BoolFuture, bool, Mon>;

            fn answer_async(
                self,
                source: S,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Self::Fut {
                let start = Instant::now();
                ObserveScalarFuture::new(
                    source.cardinality_async(plan, self),
                    monitor,
                    start,
                    RunFacts::output(1),
                )
            }
        }

        impl<S, Out, Mon> QuestionAsync<S, Mon, $family> for Measures<Out>
        where
            S: AsyncExecutor<Family = $family>,
            Out: FromRow,
            Mon: Observe<Out>,
        {
            type Item = Out;
            type Output = Out;
            type Error = S::Error;
            type Fut = ObserveScalarFuture<S::AggregateFuture<Out>, Out, Mon>;

            fn answer_async(
                self,
                source: S,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Self::Fut {
                let start = Instant::now();
                ObserveScalarFuture::new(
                    source.aggregate_async::<Out>(plan, self.into_ops()),
                    monitor,
                    start,
                    RunFacts::output(1),
                )
            }
        }

        impl<S, Out, Mon> QuestionAsync<S, Mon, $family> for SeekOp<Out>
        where
            S: AsyncExecutor<Family = $family>,
            Out: FromRow,
            S::Error: From<EvalError>,
            Mon: Observe<SeekPage<Out>>,
        {
            type Item = SeekPage<Out>;
            type Output = SeekPage<Out>;
            type Error = SeekError<S::Error>;
            type Fut = PrecheckedFuture<
                ObserveScalarFuture<
                    FinishSeekFuture<S::FetchFuture<ScalarRow>, S::Entity, Out, S::Error>,
                    SeekPage<Out>,
                    Mon,
                >,
                SeekError<S::Error>,
            >;

            fn answer_async(
                self,
                source: S,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Self::Fut {
                let start = Instant::now();
                let typed_plan = Plan::<S::Entity, Out, Projected>::from_logical(plan);
                let prepared = match typed_plan
                    .prepare_seek(self.cursor(), self.limit)
                    .map_err(|e| e.map_source(S::Error::from))
                {
                    Ok(p) => p,
                    Err(err) => {
                        if Mon::ACTIVE {
                            ActiveRun::begin(monitor, start, RunFacts::output(1)).fail(&err);
                        }
                        return PrecheckedFuture::Failed(Some(err));
                    }
                };
                let exec_plan = prepared.clone().into_logical_plan();
                let inner = FinishSeekFuture {
                    fut: source.fetch_async::<ScalarRow>(exec_plan, Fetch::All),
                    prepared: Some(prepared),
                    _err: PhantomData,
                };
                PrecheckedFuture::Running(ObserveScalarFuture::new(
                    inner,
                    monitor,
                    start,
                    RunFacts::output(1),
                ))
            }
        }

        #[cfg(feature = "policy")]
        impl<S, Mon> QuestionAsync<S, Mon, $family> for AuditOp<S::Entity>
        where
            S: AsyncExecutor<Family = $family>,
            S::Entity: FromRow,
            Mon: Observe<(S::Entity, Vec<crate::policy::Violation>)>,
        {
            type Item = (S::Entity, Vec<crate::policy::Violation>);
            type Output = Vec<(S::Entity, Vec<crate::policy::Violation>)>;
            type Error = S::Error;
            type Fut = ObserveRowsFuture<
                ExplainAuditFuture<S::FetchFuture<S::Entity>, S::Entity>,
                (S::Entity, Vec<crate::policy::Violation>),
                Vec<(S::Entity, Vec<crate::policy::Violation>)>,
                Mon,
                fn(
                    Vec<(S::Entity, Vec<crate::policy::Violation>)>,
                ) -> Result<Vec<(S::Entity, Vec<crate::policy::Violation>)>, S::Error>,
            >;

            fn answer_async(
                self,
                source: S,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Self::Fut {
                let start = Instant::now();
                let policy = self.policy;
                let combined =
                    Plan::<S::Entity>::from_logical(plan).then(&policy.violating_filter());
                let fut = ExplainAuditFuture {
                    fut: source.fetch_async::<S::Entity>(combined.logical, Fetch::All),
                    policy: Some(policy),
                };
                ObserveRowsFuture::new(fut, monitor, start, RunFacts::unknown(), Ok)
            }
        }
    };
}

impl_async_executor!(AsyncAdapter);
impl_async_executor!(DualAdapter);

// ============================================================================
// 4. `DX4` Domain Terminals (`KeyArg`, `find`, `every`, `none`, `top`, `bottom`, `pluck`)
//    and Canonical `Plan` / `Query` / `LinqSource` Terminal Methods
// ============================================================================

/// Argument conversion for `.find(key)` preserving integer literal inference (`orders.find(42)`)
/// while accepting `&K` and `&str` for `String` keys (`users.find("alice")`).
pub trait KeyArg<K: ColumnType> {
    fn into_key_scalar(self) -> Scalar;
}

impl<K: ColumnType> KeyArg<K> for K {
    fn into_key_scalar(self) -> Scalar {
        self.to_scalar()
    }
}

impl<K: ColumnType> KeyArg<K> for &K {
    fn into_key_scalar(self) -> Scalar {
        self.to_scalar()
    }
}

impl KeyArg<String> for &str {
    fn into_key_scalar(self) -> Scalar {
        Scalar::Str(self.to_owned())
    }
}

fn append_find_key<T: Queryable, O: HasKey, M>(mut plan: Plan<T, O, M>, key_scalar: Scalar) -> Plan<T, O, M> {
    if plan.capture_error().is_some() {
        return plan;
    }
    let key_expr = plan.logical.field_expr(O::KEY_FIELD);
    let data = plan.logical.data_mut();
    let param = data.arena.alloc_param_id(key_scalar);
    let rhs = data.arena.intern(ExprNode::Param(param));
    let eq = data.arena.intern(ExprNode::Cmp(crate::ir::CmpOp::Eq, key_expr, rhs));
    data.stages.push(LogicalStage::Filter(eq));
    data.refresh_mask();
    plan
}

fn append_top_order<T: Queryable, O: Queryable, M: StagedMode, K: IntoOrder<O>, F: Fn(&O::Proxy) -> K>(
    plan: Plan<T, O, M>,
    n: usize,
    f: F,
) -> Plan<T, O, M::Staged> {
    let had_error = plan.capture_error().is_some();
    let mut ordered = plan.order_by(f);
    if !had_error && ordered.capture_error().is_none() {
        if let Some(LogicalStage::Sort(keys)) = ordered.logical.data_mut().stages.last_mut() {
            for spec in keys {
                spec.dir = match spec.dir {
                    SortDir::Asc => SortDir::Desc,
                    SortDir::Desc => SortDir::Asc,
                };
            }
        }
    }
    ordered.take(n)
}

impl<T: Queryable, Out, M> Plan<T, Out, M> {
    /// Detached question fetching all selected rows.
    pub fn all(self) -> Question<T, AllOp<Out, M>> {
        Question::new(self.logical, AllOp::new())
    }

    /// Detached question fetching at most the first selected row.
    pub fn one(self) -> Question<T, OneOp<Out, M>> {
        Question::new(self.logical, OneOp::new())
    }

    /// Detached question collecting selected rows into `Dest`.
    pub fn collect<Dest>(self) -> Question<T, CollectOp<Out, Dest, M>> {
        Question::new(self.logical, CollectOp::new())
    }

    /// Detached question performing stateless keyset pagination.
    pub fn seek_after(self, cursor: Option<&Cursor>, limit: usize) -> Question<T, SeekOp<Out>>
    where
        Out: FromRow,
    {
        Question::new(self.logical, SeekOp::new(cursor, limit))
    }
}

impl<T: Queryable, O: Queryable, M> Plan<T, O, M> {
    /// Detached question fetching a single row by its primary key (`O::KEY_FIELD`).
    pub fn find<K: KeyArg<O::Key>>(self, key: K) -> Question<T, OneOp<O, M>>
    where
        O: HasKey,
    {
        let filtered = append_find_key(self, key.into_key_scalar());
        Question::new(filtered.logical, OneOp::new())
    }

    /// Detached universal quantifier: `true` iff every surviving row satisfies `f` (vacuously `true` on empty).
    pub fn every<R, F>(self, f: F) -> Question<T, NotExists>
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        Question::new(self.unless(f).logical, NotExists)
    }

    /// Detached negated existential quantifier: `true` iff zero surviving rows satisfy `f`.
    pub fn none<R, F>(self, f: F) -> Question<T, NotExists>
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        Question::new(self.query(f).logical, NotExists)
    }

    /// Detached top-`n` question (descending order on `f` followed by `take(n)`).
    pub fn top<K, F>(self, n: usize, f: F) -> Question<T, AllOp<O, M::Staged>>
    where
        M: StagedMode,
        K: IntoOrder<O>,
        F: Fn(&O::Proxy) -> K,
    {
        append_top_order(self, n, f).all()
    }

    /// Detached bottom-`n` question (ascending order on `f` followed by `take(n)`).
    pub fn bottom<K, F>(self, n: usize, f: F) -> Question<T, AllOp<O, M::Staged>>
    where
        M: StagedMode,
        K: IntoOrder<O>,
        F: Fn(&O::Proxy) -> K,
    {
        self.order_by(f).take(n).all()
    }

    /// Detached projection-and-fetch shorthand (`select(f).all()`).
    pub fn pluck<P, F>(self, f: F) -> Question<T, AllOp<P::Out, Projected>>
    where
        P: IntoSelect<O>,
        F: Fn(&O::Proxy) -> P,
    {
        self.select(f).all()
    }
}

impl<S: LinqSource, Out, M, I: crate::join::QueryInput<S>> Query<S, Out, M, I> {
    /// Lazily fetches all selected rows. Call `.await` or `.run()`.
    pub fn all(self) -> Exec<S, Question<S::Entity, AllOp<Out, M>>> {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.all())
    }

    /// Lazily fetches at most the first selected row. Call `.await` or `.run()`.
    pub fn one(self) -> Exec<S, Question<S::Entity, OneOp<Out, M>>> {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.one())
    }

    /// Lazily collects selected rows into `Dest` (`HashSet`, `BTreeSet`, `HashMap`, `BTreeMap`, `VecDeque`, `Vec`, `Option`).
    pub fn collect<Dest>(self) -> Exec<S, Question<S::Entity, CollectOp<Out, Dest, M>>> {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.collect())
    }

    /// Lazily counts the surviving rows (after `skip` / `take` windows).
    pub fn count(self) -> Exec<S, Question<S::Entity, RowCount>> {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.count())
    }

    /// Lazily tests whether at least one row survives.
    pub fn exists(self) -> Exec<S, Question<S::Entity, Exists>> {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.exists())
    }

    /// Lazily tests whether at least `n` rows survive.
    pub fn at_least(self, n: usize) -> Exec<S, Question<S::Entity, Cardinality>> {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.at_least(n))
    }

    /// Lazily tests whether exactly one row survives.
    pub fn is_unique(self) -> Exec<S, Question<S::Entity, Cardinality>> {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.is_unique())
    }

    /// Lazily executes stateless keyset pagination after `cursor` for up to `limit` items.
    pub fn seek_after(
        self,
        cursor: Option<&Cursor>,
        limit: usize,
    ) -> Exec<S, Question<S::Entity, SeekOp<Out>>>
    where
        Out: FromRow,
    {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.seek_after(cursor, limit))
    }

    /// Opens a pull-first [`Rows`](crate::Rows) cursor over the selected rows.
    pub fn rows<'a>(self) -> crate::rows::Rows<'a, S, Out, M>
    where
        S: crate::rows::RowSource<Out, M> + 'a,
        Out: 'a,
        M: 'a,
    {
        let (source, plan) = self.into_parts();
        crate::rows::Rows::new(source, plan)
    }
}

impl<S: LinqSource, O: Queryable, M, I: crate::join::QueryInput<S>> Query<S, O, M, I> {
    /// Fetches a single entity by its primary key (`O::KEY_FIELD`).
    pub fn find<K: KeyArg<O::Key>>(self, key: K) -> Exec<S, Question<S::Entity, OneOp<O, M>>>
    where
        O: HasKey,
    {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.find(key))
    }

    /// Universal quantifier: `true` iff every surviving row satisfies `f`.
    pub fn every<R, F>(self, f: F) -> Exec<S, Question<S::Entity, NotExists>>
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.every(f))
    }

    /// Negated existential quantifier: `true` iff zero surviving rows satisfy `f`.
    pub fn none<R, F>(self, f: F) -> Exec<S, Question<S::Entity, NotExists>>
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.none(f))
    }

    /// Top-`n` rows ordered descending by `f`.
    pub fn top<K, F>(self, n: usize, f: F) -> Exec<S, Question<S::Entity, AllOp<O, M::Staged>>>
    where
        M: StagedMode,
        K: IntoOrder<O>,
        F: Fn(&O::Proxy) -> K,
    {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.top(n, f))
    }

    /// Bottom-`n` rows ordered ascending by `f`.
    pub fn bottom<K, F>(self, n: usize, f: F) -> Exec<S, Question<S::Entity, AllOp<O, M::Staged>>>
    where
        M: StagedMode,
        K: IntoOrder<O>,
        F: Fn(&O::Proxy) -> K,
    {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.bottom(n, f))
    }

    /// Projects `f` and fetches all results (`select(f).all()`).
    pub fn pluck<P, F>(self, f: F) -> Exec<S, Question<S::Entity, AllOp<P::Out, Projected>>>
    where
        P: IntoSelect<O>,
        F: Fn(&O::Proxy) -> P,
    {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.pluck(f))
    }

    /// Sums `f` with checked associative accumulation.
    pub fn sum<P, F>(
        self,
        f: F,
    ) -> Exec<S, Question<S::Entity, Measures<crate::group::TotalOf<P::Out>>>>
    where
        P: IntoSelect<O>,
        P::Out: crate::group::Measure,
        <P::Out as crate::group::Measure>::Base: crate::group::Summable,
        F: Fn(&O::Proxy) -> P,
    {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.sum(f))
    }

    /// Computes the arithmetic mean of `f` (`None` on empty or all-null input).
    pub fn avg<P, F>(self, f: F) -> Exec<S, Question<S::Entity, Measures<Option<f64>>>>
    where
        P: IntoSelect<O>,
        P::Out: crate::group::Measure,
        <P::Out as crate::group::Measure>::Base: crate::group::Summable,
        F: Fn(&O::Proxy) -> P,
    {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.avg(f))
    }

    /// Computes the minimum non-null value of `f`.
    pub fn min<P, F>(
        self,
        f: F,
    ) -> Exec<S, Question<S::Entity, Measures<Option<<P::Out as crate::group::Measure>::Base>>>>
    where
        P: IntoSelect<O>,
        P::Out: crate::group::Measure,
        F: Fn(&O::Proxy) -> P,
    {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.min(f))
    }

    /// Computes the maximum non-null value of `f`.
    pub fn max<P, F>(
        self,
        f: F,
    ) -> Exec<S, Question<S::Entity, Measures<Option<<P::Out as crate::group::Measure>::Base>>>>
    where
        P: IntoSelect<O>,
        P::Out: crate::group::Measure,
        F: Fn(&O::Proxy) -> P,
    {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.max(f))
    }

    /// Computes multiple aggregate measures in a single pass.
    pub fn summarize<Sh: crate::group::SummaryShape>(
        self,
        build: impl FnOnce(&Summary<'_, S::Entity, O, M>) -> Sh,
    ) -> Exec<S, Question<S::Entity, Measures<Sh::Out>>> {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.summarize(build))
    }

    /// Pushes a [`Policy`](crate::policy::Policy)'s negated `Must` rules down to the source and
    /// attaches [`Policy::explain`](crate::policy::Policy::explain) diagnostics to violating rows.
    #[cfg(feature = "policy")]
    pub fn audit(
        self,
        policy: &crate::policy::Policy<S::Entity>,
    ) -> Exec<S, Question<S::Entity, AuditOp<S::Entity>>>
    where
        M: WholeRowMode,
    {
        let (source, plan) = self.into_parts();
        Exec::new(source, Question::new(plan.logical, AuditOp::new(policy.clone())))
    }
}

