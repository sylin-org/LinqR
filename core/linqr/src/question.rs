//! Save a complete question and execute it against any compatible source.
//!
//! A [`Question`] combines a detached [`LogicalPlan`] over `T` with a terminal `K`
//! (`all`, `one`, `count`, `exists`, `every`, `none`, `sum`, `summarize`, `seek_after`, etc.).
//! Call `source.exec(&question)` to obtain a lazy [`Exec`](crate::Exec) handle, then `.await` or `.run()`.

use crate::cardinality::Cardinality;
use crate::ir::{AggregateOp, LogicalPlan, Plan};
use crate::{Queryable, ScalarPresenter};
use std::marker::PhantomData;

/// A logical plan over `T` paired with a terminal `K`, independent of any particular source.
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
}

/// A terminal's typed preparation failure, erased only at the inspection boundary.
pub type PreparationError = Box<dyn std::error::Error + Send + Sync>;

/// Metadata contract for a terminal inside a [`Question`].
pub trait Terminal: Clone {
    /// The shape of a row fetch. Scalar reductions are part of the logical plan.
    fn fetch(&self) -> crate::query::Fetch {
        crate::query::Fetch::All
    }

    /// An invalid question has no execution plan to inspect.
    fn preparation_error(&self) -> Option<PreparationError> {
        None
    }

    fn describe<T: Queryable>(&self, plan: &LogicalPlan<T>) -> String;
}

/// Terminal counting surviving rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowCount;

/// Terminal testing whether at least one row survives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exists;

/// Terminal testing whether zero rows survive (used by `.every(f)` and `.none(f)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotExists;

// Keep a scalar and the common (count, measure) pair in the question.
// Larger summaries spill once, in declaration order.
#[derive(Clone)]
enum Ops {
    Inline {
        values: [AggregateOp; 2],
        len: usize,
    },
    Many(Vec<AggregateOp>),
}

/// The last logical operation. A global fold has one result even for empty input.
/// Its operands use the same arena as every preceding stage.
#[derive(Clone)]
pub enum Reduction {
    Rows,
    Count(Option<usize>),
    Measures(Operations),
}

#[derive(Clone)]
pub struct Operations(Ops);

impl Operations {
    pub(crate) fn build(emit: impl FnOnce(&mut dyn FnMut(AggregateOp))) -> Self {
        let mut ops = Ops::Inline {
            values: [AggregateOp::Count; 2],
            len: 0,
        };
        emit(&mut |op| match &mut ops {
            Ops::Inline { values, len } if *len < values.len() => {
                values[*len] = op;
                *len += 1;
            }
            Ops::Inline { values, .. } => ops = Ops::Many(vec![values[0], values[1], op]),
            Ops::Many(values) => values.push(op),
        });
        Self(ops)
    }

    pub fn as_slice(&self) -> &[AggregateOp] {
        match &self.0 {
            Ops::Inline { values, len } => &values[..*len],
            Ops::Many(values) => values,
        }
    }

    pub(crate) fn remap(&mut self, map: &mut impl FnMut(crate::ir::ExprId) -> crate::ir::ExprId) {
        let slice = match &mut self.0 {
            Ops::Inline { values, len } => &mut values[..*len],
            Ops::Many(values) => values.as_mut_slice(),
        };
        for op in slice {
            *op = op.remap(map);
        }
    }
}

/// The Rust decoder for the single output of a global reduction.
pub struct Measures<O>(pub(crate) PhantomData<fn() -> O>);
impl<O> Clone for Measures<O> {
    fn clone(&self) -> Self {
        Self(PhantomData)
    }
}

impl<T: Queryable, O> Question<T, Measures<O>> {
    pub(crate) fn reduce(mut plan: LogicalPlan<T>, ops: Operations) -> Self {
        plan.reduction = Reduction::Measures(ops);
        Question::new(plan, Measures(PhantomData))
    }
}

impl<O> Terminal for Measures<O> {
    fn describe<T: Queryable>(&self, plan: &LogicalPlan<T>) -> String {
        struct Redacted;
        impl ScalarPresenter for Redacted {}
        plan.measures()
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

impl Terminal for RowCount {
    fn describe<T: Queryable>(&self, _: &LogicalPlan<T>) -> String {
        "count".into()
    }
}

impl Terminal for Exists {
    fn describe<T: Queryable>(&self, _: &LogicalPlan<T>) -> String {
        "exists".into()
    }
}

impl Terminal for NotExists {
    fn describe<T: Queryable>(&self, _: &LogicalPlan<T>) -> String {
        "not_exists".into()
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

/// Count decoders carry only the conversion from the selected count to Rust.
#[doc(hidden)]
pub trait CountAnswer: Copy {
    type Value;
    fn limit(self) -> Option<usize>;
    fn finish(self, n: usize) -> Self::Value;
}

impl CountAnswer for RowCount {
    type Value = usize;
    fn limit(self) -> Option<usize> {
        None
    }
    fn finish(self, n: usize) -> usize {
        n
    }
}
impl CountAnswer for Exists {
    type Value = bool;
    fn limit(self) -> Option<usize> {
        Some(1)
    }
    fn finish(self, n: usize) -> bool {
        n != 0
    }
}
impl CountAnswer for NotExists {
    type Value = bool;
    fn limit(self) -> Option<usize> {
        Some(1)
    }
    fn finish(self, n: usize) -> bool {
        n == 0
    }
}
impl CountAnswer for Cardinality {
    type Value = bool;
    fn limit(self) -> Option<usize> {
        Some(self.bound())
    }
    fn finish(self, n: usize) -> bool {
        self.finish(n)
    }
}

impl<T: Queryable, O, M> Plan<T, O, M> {
    pub(crate) fn tally<C: CountAnswer>(self, answer: C) -> Question<T, C> {
        Question::new(self.logical.counting(answer.limit()), answer)
    }

    pub fn count(self) -> Question<T, RowCount> {
        self.tally(RowCount)
    }

    pub fn exists(self) -> Question<T, Exists> {
        self.tally(Exists)
    }

    pub fn at_least(self, n: usize) -> Question<T, Cardinality> {
        self.tally(Cardinality::AtLeast(n))
    }

    pub fn is_unique(self) -> Question<T, Cardinality> {
        self.tally(Cardinality::ExactlyOne)
    }
}
