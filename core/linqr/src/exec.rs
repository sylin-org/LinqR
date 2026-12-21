//! Unified lazy execution locus (`Exec`) for every query terminal.
//!
//! Building a [`Plan`], [`Query`], or [`Question`]
//! performs no I/O and scans no rows. Calling a terminal returns an [`Exec`], which can be:
//! - `.await`ed across all sources (driver futures for native async execution, a deferred
//!   first poll for in-memory collections and synchronous drivers);
//! - executed synchronously via `.run()` on synchronous sources (`Vec`, slices, `Sqlite`,
//!   `JsonDoc`, `MongoSync`), while async-only sources refuse `.run()` at compile time;
//! - instrumented at the leaf execution locus via `.monitor(mon)` or `.report()`.

use crate::cardinality::Cardinality;
use crate::collections::{self, MemCollect, MemSource};
use crate::entity::{ColumnType, FromRow, HasKey, Queryable};
use crate::group::Summary;
use crate::inspect::ExplainSource;
use crate::ir::{
    EvalError, LogicalPlan, LogicalStage, Plan, Projected, Scalar, ScalarRow, SortDir,
    WholeRowMode,
};
use crate::monitor::{unmonitored_report, ActiveRun, Observe, Reporting, RunFacts, RunReport};
use crate::query::{
    AsyncExecutor, Collect, Executor, Fetch, IntoFilter, IntoOrder, IntoSelect, LinqSource, Query,
    StagedMode,
};
use crate::question::{CountAnswer, Exists, Measures, NotExists, Question, RowCount, Terminal};
use crate::seek::{Cursor, SeekError, SeekLayout, SeekPage};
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

/// Synchronous answers can run on first poll without owning their question.
#[doc(hidden)]
pub trait Ready {}
impl Ready for SyncAdapter {}
impl Ready for InMemory {}

/// Native asynchronous execution. Implementing `Executor` independently enables `.run()`.
#[doc(hidden)]
pub struct AsyncAdapter;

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
    type Fut: Future<Output = Result<(Self::Output, RunReport), Self::Error>> + Unpin;

    fn exec_async(self, source: S, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<Self::Item>;
}

/// Family-dispatched synchronous execution of a [`Question`] terminal `Self`.
#[diagnostic::on_unimplemented(
    message = "`{S}` is an asynchronous source and cannot run `{Self}` synchronously with `.run()`",
    note = "await this `Exec` inside an `async` context (`.await`) instead"
)]
pub trait QuestionSync<S: LinqSource, Mon, Family>: Sized {
    type Item: ?Sized;
    type Output;
    type Error: Display;

    fn answer_sync(
        question: &Question<S::Entity, Self>,
        source: S,
        monitor: Mon,
    ) -> Result<(Self::Output, RunReport), Self::Error>
    where
        Mon: Observe<Self::Item>;
}

/// The same execution path accepts a freshly built or a saved question.
/// Only a driver taking ownership of the plan needs to detach a borrow.
#[doc(hidden)]
pub trait Binding: Sized {
    type Entity: Queryable;
    type Op;
    fn question(&self) -> &Question<Self::Entity, Self::Op>;
    fn detach(self) -> Question<Self::Entity, Self::Op>
    where
        Self::Op: Clone;
}

impl<T: Queryable, Op> Binding for Question<T, Op> {
    type Entity = T;
    type Op = Op;
    fn question(&self) -> &Self {
        self
    }
    fn detach(self) -> Self
    where
        Op: Clone,
    {
        self
    }
}

impl<T: Queryable, Op> Binding for &Question<T, Op> {
    type Entity = T;
    type Op = Op;
    fn question(&self) -> &Question<T, Op> {
        self
    }
    fn detach(self) -> Question<T, Op>
    where
        Op: Clone,
    {
        self.clone()
    }
}

#[doc(hidden)]
pub trait QuestionAsync<S: LinqSource, Mon, Family, Q> {
    type Item: ?Sized;
    type Output;
    type Error: Display;
    type Fut: Future<Output = Result<(Self::Output, RunReport), Self::Error>> + Unpin;

    fn answer_async(binding: Q, source: S, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<Self::Item>;
}

impl<S, Op, Mon, Q> ExecSync<S, Mon> for Q
where
    S: LinqSource,
    Q: Binding<Entity = S::Entity, Op = Op>,
    Op: QuestionSync<S, Mon, S::Family>,
{
    type Item = Op::Item;
    type Output = Op::Output;
    type Error = Op::Error;

    fn exec_sync(self, source: S, monitor: Mon) -> Result<(Self::Output, RunReport), Self::Error>
    where
        Mon: Observe<Self::Item>,
    {
        Op::answer_sync(self.question(), source, monitor)
    }
}

impl<S, Op, Mon, Q> ExecAsync<S, Mon> for Q
where
    S: LinqSource,
    Q: Binding<Entity = S::Entity, Op = Op>,
    Op: QuestionAsync<S, Mon, S::Family, Q>,
{
    type Item = Op::Item;
    type Output = Op::Output;
    type Error = Op::Error;
    type Fut = Op::Fut;

    fn exec_async(self, source: S, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<Self::Item>,
    {
        <Op as QuestionAsync<S, Mon, S::Family, Q>>::answer_async(self, source, monitor)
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

impl<S, Op, Mon, Q> Exec<S, Q, Mon>
where
    S: LinqSource,
    Q: Binding<Entity = S::Entity, Op = Op>,
{
    /// Borrows the underlying detached [`Question`].
    pub fn question(&self) -> &Question<S::Entity, Op> {
        self.op.question()
    }

    /// Formats the logical plan and terminal description (redacting bound parameter values).
    pub fn describe(&self) -> String
    where
        Op: Terminal,
    {
        self.question().describe()
    }

    /// Requests the source's native physical explanation for this terminal.
    pub fn explain(&self) -> S::Explanation
    where
        S: ExplainSource + Clone,
        Op: Terminal,
    {
        self.source.clone().explain(self.question())
    }
}

impl<S, K, Mon> IntoFuture for Exec<S, K, Mon>
where
    K: ExecAsync<S, Mon>,
    Mon: Observe<K::Item>,
{
    type Output = Result<K::Output, K::Error>;
    type IntoFuture = StripReportFuture<Dispatch<S, K, Mon, K::Fut>>;

    fn into_future(self) -> Self::IntoFuture {
        StripReportFuture {
            fut: Dispatch::Waiting(Some(self)),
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
    type IntoFuture = Dispatch<S, K, Reporting<Mon>, K::Fut>;

    fn into_future(self) -> Self::IntoFuture {
        Dispatch::Waiting(Some(self.0))
    }
}


// ============================================================================
// Closure-backed synchronous `FnExec` (for `Joined::pairs` & in-memory `Grouped`)
// ============================================================================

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
    type Fut = std::future::Ready<Result<(Dest, RunReport), Err>>;

    fn exec_async(self, source: S, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<Item>,
    {
        std::future::ready(self.exec_sync(source, monitor))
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
    fn fetch(&self) -> Fetch {
        Fetch::First
    }

    fn describe<T: Queryable>(&self, _plan: &LogicalPlan<T>) -> String {
        "one".into()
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

impl<Out, Dest: Collect<Out>, Mode> Terminal for CollectOp<Out, Dest, Mode> {
    fn fetch(&self) -> Fetch {
        Dest::FETCH
    }

    fn describe<T: Queryable>(&self, _plan: &LogicalPlan<T>) -> String {
        "collect".into()
    }
}

/// Terminal executing stateless keyset pagination (`.seek_after(cursor, limit)`).
pub struct SeekOp<Out>(PhantomData<fn() -> Out>);

impl<Out> Clone for SeekOp<Out> {
    fn clone(&self) -> Self { Self(PhantomData) }
}

impl<Out> Terminal for SeekOp<Out> {
    fn describe<T: Queryable>(&self, _: &LogicalPlan<T>) -> String { "seek_after".into() }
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
    pub(crate) fn new(policy: crate::policy::Policy<T>) -> Self {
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

    fn explained(&self, visit: &mut dyn FnMut(crate::ir::FieldId)) {
        self.policy.visit_fields(visit);
    }
}


mod futures;
mod memory;
mod adapter;
mod terminals;

pub use futures::{
    Dispatch, ObserveRowsFuture, ObserveScalarFuture, PrecheckedFuture, StripReportFuture,
};
use futures::run_sync_rows;
#[cfg(feature = "policy")]
pub use adapter::ExplainAuditFuture;
pub use adapter::{FinishCount, FinishSeekFuture};
pub use terminals::{After, KeyArg};
