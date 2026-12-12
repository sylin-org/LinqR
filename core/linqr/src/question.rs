//! Save a complete question and run it on compatible sources.
//!
//! The terminal selects the execution contract. A collection returns its answer
//! directly, while an asynchronous database handle returns a future.

use crate::cardinality::{Cardinality, CardinalitySource};
use crate::group::AggregateSource;
use crate::ir::{AggregateOp, LogicalPlan, Plan};
use crate::query::{LinqSource, Terminals};
use crate::{FromRow, Queryable, ScalarPresenter};
use std::marker::PhantomData;

/// A logical plan over `T` and a terminal `K`, independent of a particular source.
///
/// Call `source.run(&question)` to get the answer or `source.observe(&question)`
/// to attach callbacks for one execution.
pub struct Question<T: Queryable, K> {
    plan: LogicalPlan<T>,
    terminal: K,
}

impl<T: Queryable, K: Clone> Clone for Question<T, K> {
    fn clone(&self) -> Self {
        Self {
            plan: self.plan.clone(),
            terminal: self.terminal.clone(),
        }
    }
}

impl<T: Queryable, K> Question<T, K> {
    pub(crate) fn new(plan: LogicalPlan<T>, terminal: K) -> Self {
        Self { plan, terminal }
    }
    pub fn plan(&self) -> &LogicalPlan<T> {
        &self.plan
    }
    pub fn terminal(&self) -> &K {
        &self.terminal
    }
    pub fn into_parts(self) -> (LogicalPlan<T>, K) {
        (self.plan, self.terminal)
    }

    pub fn describe(&self) -> String
    where
        K: Terminal,
    {
        format!(
            "{} | {}",
            self.plan.describe(),
            self.terminal.describe(&self.plan)
        )
    }

    pub(crate) fn execute<S: LinqSource<Entity = T>>(self, source: S) -> K::Output
    where
        K: Answer<S>,
    {
        self.terminal.answer(source, self.plan)
    }
}

pub trait Terminal: Clone {
    fn describe<T: Queryable>(&self, plan: &LogicalPlan<T>) -> String;
}

pub trait Answer<S: LinqSource>: Terminal {
    type Output;
    fn answer(self, source: S, plan: LogicalPlan<S::Entity>) -> Self::Output;
}

#[derive(Clone, Copy)]
pub struct RowCount;
#[derive(Clone, Copy)]
pub struct Exists;

pub struct Measures<O> {
    ops: Vec<AggregateOp>,
    output: PhantomData<fn() -> O>,
}
impl<O> Measures<O> {
    pub(crate) fn new(ops: Vec<AggregateOp>) -> Self {
        Self {
            ops,
            output: PhantomData,
        }
    }
    pub fn ops(&self) -> &[AggregateOp] {
        &self.ops
    }
    pub fn into_ops(self) -> Vec<AggregateOp> {
        self.ops
    }
}
impl<O> Clone for Measures<O> {
    fn clone(&self) -> Self {
        Self::new(self.ops.clone())
    }
}
impl<O> Terminal for Measures<O> {
    fn describe<T: Queryable>(&self, plan: &LogicalPlan<T>) -> String {
        struct Redacted;
        impl ScalarPresenter for Redacted {}
        self.ops
            .iter()
            .map(|op| {
                let name = match op {
                    AggregateOp::Count => return "count".to_owned(),
                    AggregateOp::Sum { .. } => "sum",
                    AggregateOp::Min { .. } => "min",
                    AggregateOp::Max { .. } => "max",
                    AggregateOp::Avg { .. } => "avg",
                };
                let expr = plan.describe_expression(op.expr().unwrap(), &Redacted);
                format!("{name}({expr})")
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}
impl<S: AggregateSource, O: FromRow> Answer<S> for Measures<O> {
    type Output = S::AggregateResult<O>;
    fn answer(self, source: S, plan: LogicalPlan<S::Entity>) -> Self::Output {
        source.run_aggregate(plan, self.ops)
    }
}
impl Terminal for RowCount {
    fn describe<T: Queryable>(&self, _: &LogicalPlan<T>) -> String {
        "count".into()
    }
}
impl<S: Terminals> Answer<S> for RowCount {
    type Output = S::Count;
    fn answer(self, source: S, plan: LogicalPlan<S::Entity>) -> Self::Output {
        source.run_count(plan)
    }
}
impl Terminal for Exists {
    fn describe<T: Queryable>(&self, _: &LogicalPlan<T>) -> String {
        "exists".into()
    }
}
impl<S: Terminals> Answer<S> for Exists {
    type Output = S::Exists;
    fn answer(self, source: S, plan: LogicalPlan<S::Entity>) -> Self::Output {
        source.run_exists(plan)
    }
}
impl Terminal for Cardinality {
    fn describe<T: Queryable>(&self, _: &LogicalPlan<T>) -> String {
        match self {
            Self::ExactlyOne => "is_unique".into(),
            Self::AtLeast(n) => format!("at_least({n})"),
        }
    }
}
impl<S: CardinalitySource> Answer<S> for Cardinality {
    type Output = S::Decision;
    fn answer(self, source: S, plan: LogicalPlan<S::Entity>) -> Self::Output {
        source.run_cardinality(plan, self)
    }
}
impl<T: Queryable, O, M> Plan<T, O, M> {
    pub fn count(self) -> Question<T, RowCount> {
        Question::new(self.logical, RowCount)
    }
    pub fn exists(self) -> Question<T, Exists> {
        Question::new(self.logical, Exists)
    }
    pub fn at_least(self, n: usize) -> Question<T, Cardinality> {
        Question::new(self.logical, Cardinality::AtLeast(n))
    }
    pub fn is_unique(self) -> Question<T, Cardinality> {
        Question::new(self.logical, Cardinality::ExactlyOne)
    }
}

use crate::watch::{Delivery, Progress, RunFacts, Watcher};
use std::future::{ready, Future, Ready};
use std::pin::Pin;

// Marker types keep the Result and Future implementations disjoint on stable Rust.
#[doc(hidden)]
pub struct Immediate;
#[doc(hidden)]
pub struct Pending;

#[doc(hidden)]
pub trait Response<M> {
    type Value;
    type Error;
    type Awaitable: Future<Output = Result<Self::Value, Self::Error>>;
    const IMMEDIATE: bool;
    fn pending(self) -> Self::Awaitable;
}
impl<V, E> Response<Immediate> for Result<V, E> {
    type Value = V;
    type Error = E;
    type Awaitable = Ready<Self>;
    const IMMEDIATE: bool = true;
    fn pending(self) -> Self::Awaitable {
        ready(self)
    }
}
impl<V, E, F: Future<Output = Result<V, E>>> Response<Pending> for F {
    type Value = V;
    type Error = E;
    type Awaitable = F;
    const IMMEDIATE: bool = false;
    fn pending(self) -> Self {
        self
    }
}

#[doc(hidden)]
pub struct Single<S: LinqSource, K, M>(S, Question<S::Entity, K>, PhantomData<M>);
impl<S: LinqSource, K, M> Single<S, K, M> {
    pub(crate) fn new(source: S, question: Question<S::Entity, K>) -> Self {
        Self(source, question, PhantomData)
    }
}

impl<'a, S: LinqSource, K: Answer<S, Output = Result<V, E>>, V, E> Delivery<'a, V>
    for Single<S, K, Immediate>
{
    type Run = Result<Progress, E>;
    fn deliver(self, callbacks: Watcher<'a, V>) -> Self::Run {
        let mut observer = callbacks.begin(RunFacts::output(1));
        observer.emit(self.1.execute(self.0)?);
        Ok(observer.finish())
    }
}
impl<'a, S, K, V, E> Delivery<'a, V> for Single<S, K, Pending>
where
    S: LinqSource + Send + 'a,
    K: Answer<S> + Send + 'a,
    K::Output: Future<Output = Result<V, E>> + Send + 'a,
    V: 'a,
    E: 'a,
{
    type Run = Pin<Box<dyn Future<Output = Result<Progress, E>> + Send + 'a>>;
    fn deliver(self, callbacks: Watcher<'a, V>) -> Self::Run {
        Box::pin(async move {
            let mut observer = callbacks.begin(RunFacts::output(1));
            observer.emit(self.1.execute(self.0).await?);
            Ok(observer.finish())
        })
    }
}
