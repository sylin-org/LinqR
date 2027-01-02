//! Terminal delivery follows the source family. A synchronous source answers now.
//! An asynchronous source starts work on first poll. A saved question does neither.

use crate::collections::{self, MemCollect, MemSource};
use crate::entity::{ColumnType, FromRow, HasKey, Queryable};
use crate::group::Group;
use crate::ir::{
    EvalError, LogicalPlan, LogicalStage, Plan, Projected, Scalar, ScalarRow, SortDir, WholeRowMode,
};
use crate::monitor::{
    ActiveRun, InputCounter, Observe, Reporting, RunFacts, RunReport, unmonitored_report,
};
#[cfg(feature = "policy")]
use crate::policy::Policy;
use crate::query::{
    AsyncExecutor, Collect, Executor, Fetch, IntoFilter, IntoOrder, IntoSelect, LinqSource, Query,
    StagedMode,
};
use crate::question::{
    Cardinality, CountAnswer, Exists, Measures, NotExists, Question, RowCount, Terminal,
};
use crate::seek::{CountedPage, SeekError, SeekLayout, SeekPage};
use std::fmt::Display;
use std::future::Future;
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

/// Execution family for synchronous [`Executor`] drivers.
#[doc(hidden)]
pub struct SyncAdapter;

/// Sources that answer directly. An async consumer can poll a ready result.
#[doc(hidden)]
pub trait Ready {}
impl Ready for SyncAdapter {}
impl Ready for InMemory {}

/// Sources that start work on first poll.
#[doc(hidden)]
pub struct AsyncAdapter;

// ============================================================================
// Core execution contracts
// ============================================================================

/// Synchronous execution capability for an operation `Self` against source `S`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be answered directly on `{S}`",
    note = "finish a `Rule` or `Plan` with a terminal such as `.all()`, `.first()`, or `.count()` before calling `.ask(...)`, or bind it with `rule.on(source)`"
)]
pub trait ExecSync<S, Mon = ()> {
    /// Item type observed by `Mon` during execution.
    type Item: ?Sized;
    /// Result value produced when execution succeeds.
    type Output;
    /// Error type returned if execution fails.
    type Error: Display;

    /// Executes this operation synchronously against `source`, reporting progress to `monitor`.
    fn exec_sync(self, source: S, monitor: Mon) -> Result<(Self::Output, RunReport), Self::Error>
    where
        Mon: Observe<Self::Item>;
}

/// Asynchronous execution capability for an operation `Self` against source `S`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be answered asynchronously on `{S}`",
    note = "finish a `Rule` or `Plan` with a terminal such as `.all()`, `.first()`, or `.count()` before calling `.ask(...)`, or bind it with `rule.on(source)`"
)]
pub trait ExecAsync<S, Mon = ()> {
    /// Item type observed by `Mon` during execution.
    type Item: ?Sized;
    /// Result value produced when execution succeeds.
    type Output;
    /// Error type returned if execution fails.
    type Error: Display;
    /// Future driving the asynchronous execution.
    type Fut: Future<Output = Result<(Self::Output, RunReport), Self::Error>> + Unpin;

    /// Starts asynchronous execution of this operation against `source`, reporting to `monitor`.
    fn exec_async(self, source: S, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<Self::Item>;
}

/// Family-dispatched synchronous execution of a [`Question`] terminal `Self`.
pub trait QuestionSync<S: LinqSource, Mon, Family>: Sized {
    /// Item type observed by `Mon` during execution.
    type Item: ?Sized;
    /// Result value produced when execution succeeds.
    type Output;
    /// Error type returned if execution fails.
    type Error: Display;

    /// Answers `question` synchronously against `source`, reporting progress to `monitor`.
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
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a saved question that can be passed to `.ask(...)`",
    note = "finish a `Rule` or `Plan` with a terminal such as `.all()`, `.first()`, or `.count()`, or bind it with `rule.on(source)`"
)]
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

/// A terminal chooses its value. Its source chooses when the value arrives.
/// Guarded sources delegate timing only, keeping the complete source for execution.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{K}` cannot be answered directly on `{S}`",
    note = "pass a saved `Question` (such as `rule.all()`, `rule.first()`, or `rule.count()`), a reviewed `Checked` question, or bind a `Rule`/`Plan` with `.on(source)`"
)]
pub trait Answer<S: LinqSource, K, Family = <S as LinqSource>::Family> {
    type Output;
    fn answer(self, source: S, question: K) -> Self::Output;
}

#[doc(hidden)]
pub type AnswerOf<S, K, R = ()> = <R as Answer<S, K>>::Output;

/// An ordinary call discards the report. Explicit observation returns it.
#[doc(hidden)]
pub trait Delivery {
    type Value<T>;
    fn finish<T>(result: (T, RunReport)) -> Self::Value<T>;
}

impl Delivery for () {
    type Value<T> = T;
    fn finish<T>((value, _): (T, RunReport)) -> T {
        value
    }
}

impl<M> Delivery for Reporting<M> {
    type Value<T> = (T, RunReport);
    fn finish<T>(result: (T, RunReport)) -> Self::Value<T> {
        result
    }
}

impl<S, K, R, F: Ready> Answer<S, K, F> for R
where
    S: LinqSource,
    K: ExecSync<S, R>,
    R: Delivery + Observe<K::Item>,
{
    type Output = Result<R::Value<K::Output>, K::Error>;

    fn answer(self, source: S, question: K) -> Self::Output {
        question.exec_sync(source, self).map(R::finish)
    }
}

impl<S, K, R> Answer<S, K, AsyncAdapter> for R
where
    S: LinqSource,
    K: ExecAsync<S, R>,
    R: Delivery + Observe<K::Item>,
{
    type Output = Dispatch<S, K, R>;

    fn answer(self, source: S, question: K) -> Self::Output {
        Dispatch::new(source, question, self)
    }
}

#[cfg(feature = "guard")]
impl<S, K, R, F> Answer<S, K, crate::guard::GuardedFamily<F>> for R
where
    S: LinqSource,
    R: Answer<S, K, F>,
{
    type Output = R::Output;
    fn answer(self, source: S, question: K) -> Self::Output {
        self.answer(source, question)
    }
}

// ============================================================================
// Terminal Operations (`AllOp`, `FirstOp`, `CollectOp`, `SeekOp`, `Policy`, Scalars)
// ============================================================================

/// Terminal fetching all matching rows (`Vec<Item>`).
pub struct AllOp<Out, Mode>(PhantomData<fn() -> (Out, Mode)>);

impl<Out, Mode> Default for AllOp<Out, Mode> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Out, Mode> AllOp<Out, Mode> {
    /// Creates a new `AllOp` terminal marker.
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
pub struct FirstOp<Out, Mode>(PhantomData<fn() -> (Out, Mode)>);

impl<Out, Mode> Default for FirstOp<Out, Mode> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Out, Mode> FirstOp<Out, Mode> {
    /// Creates a new `FirstOp` terminal marker.
    pub fn new() -> Self {
        Self(PhantomData)
    }
}

impl<Out, Mode> Clone for FirstOp<Out, Mode> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<Out, Mode> Copy for FirstOp<Out, Mode> {}

impl<Out, Mode> Terminal for FirstOp<Out, Mode> {
    fn fetch(&self) -> Fetch {
        Fetch::First
    }

    fn describe<T: Queryable>(&self, _plan: &LogicalPlan<T>) -> String {
        "first".into()
    }
}

type CollectPhantom<Out, Dest, Mode> = PhantomData<fn() -> (Out, Dest, Mode)>;

/// Terminal collecting matching rows into a container `Dest`.
pub struct CollectOp<Out, Dest, Mode>(CollectPhantom<Out, Dest, Mode>);

impl<Out, Dest, Mode> Default for CollectOp<Out, Dest, Mode> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Out, Dest, Mode> CollectOp<Out, Dest, Mode> {
    /// Creates a new `CollectOp` terminal marker.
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
    fn describe<T: Queryable>(&self, _plan: &LogicalPlan<T>) -> String {
        "collect".into()
    }
}

/// Stateless page. `RowCount` selects a page with a pre-window total.
pub struct SeekOp<Out, Count = ()>(PhantomData<fn() -> (Out, Count)>);

impl<Out, C> Clone for SeekOp<Out, C> {
    fn clone(&self) -> Self {
        Self(PhantomData)
    }
}

impl<Out> SeekOp<Out> {
    pub(crate) fn counted(self) -> SeekOp<Out, RowCount> {
        SeekOp(PhantomData)
    }
}

impl<Out> Terminal for SeekOp<Out> {
    fn describe<T: Queryable>(&self, _: &LogicalPlan<T>) -> String {
        "page".into()
    }
}

impl<Out> Terminal for SeekOp<Out, RowCount> {
    fn describe<T: Queryable>(&self, _: &LogicalPlan<T>) -> String {
        "page_with_total".into()
    }
}

mod adapter;
mod futures;
mod memory;
mod terminals;

#[cfg(feature = "policy")]
pub use adapter::ExplainAuditFuture;
pub use adapter::{FinishCount, FinishSeekFuture};
pub use futures::{Dispatch, ObserveRowsFuture, ObserveScalarFuture, PrecheckedFuture};
pub use terminals::{After, AskTarget, KeyArg, PageRequest};
