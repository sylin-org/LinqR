//! Save a complete question and execute it against any compatible source.
//!
//! A [`Question`] combines a detached [`LogicalPlan`] over `T` with a terminal `K`
//! (`all`, `first`, `count`, `exists`, `every`, `none`, `sum`, `aggregate`, `page`, etc.).
//! Call `source.ask(&question)` to get a result on sync sources or a future on async sources.

use crate::ir::{AggregateOp, LogicalPlan, Plan};
use crate::seek::{CursorInput, Position, SeekError, SeekLayout};
use crate::{Queryable, ScalarPresenter};
use std::marker::PhantomData;
use std::sync::{Arc, OnceLock};

/// A logical plan over `T` paired with a terminal `K`, independent of any particular source.
pub struct Question<T: Queryable, K> {
    input: Input<T>,
    terminal: K,
}

// Only a page needs preparation. A composed page gets a new cache because
// its effective order, uniqueness evidence and cursor shape can all change.
enum Input<T: Queryable> {
    Direct(LogicalPlan<T>),
    Page(Arc<Page<T>>),
}

struct Page<T: Queryable> {
    input: LogicalPlan<T>,
    position: Position,
    limit: usize,
    prepared: OnceLock<(LogicalPlan<T>, Result<SeekLayout, SeekError>)>,
}

impl<T: Queryable> Page<T> {
    fn prepare(&self) -> &(LogicalPlan<T>, Result<SeekLayout, SeekError>) {
        self.prepared
            .get_or_init(|| self.input.prepare_page(&self.position, self.limit))
    }
}

impl<T: Queryable, K> AsRef<LogicalPlan<T>> for Question<T, K> {
    fn as_ref(&self) -> &LogicalPlan<T> {
        self.plan()
    }
}

impl<T: Queryable, K: Clone> Clone for Question<T, K> {
    fn clone(&self) -> Self {
        let input = match &self.input {
            Input::Direct(plan) => Input::Direct(plan.clone()),
            Input::Page(page) => Input::Page(page.clone()),
        };
        Self {
            input,
            terminal: self.terminal.clone(),
        }
    }
}

impl<T: Queryable, K> Question<T, K> {
    pub(crate) fn new(plan: LogicalPlan<T>, terminal: K) -> Self {
        Self {
            input: Input::Direct(plan),
            terminal,
        }
    }

    pub(crate) fn page(
        input: LogicalPlan<T>,
        position: Position,
        limit: usize,
        terminal: K,
    ) -> Self {
        let page = Page {
            input,
            position,
            limit,
            prepared: OnceLock::new(),
        };
        Self {
            input: Input::Page(Arc::new(page)),
            terminal,
        }
    }

    pub(crate) fn prepend<S: Queryable, M>(&self, prefix: Plan<S, T, M>) -> Question<S, K::Decoder>
    where
        K: crate::exec::After<M>,
    {
        let decoder = self.terminal.after();
        match &self.input {
            Input::Direct(plan) => Question::new(prefix.append_logical(plan), decoder),
            Input::Page(page) => Question::page(
                prefix.append_logical(&page.input),
                page.position.clone(),
                page.limit,
                decoder,
            ),
        }
    }

    /// Returns the underlying logical plan for this question.
    pub fn plan(&self) -> &LogicalPlan<T> {
        match &self.input {
            Input::Direct(plan) => plan,
            Input::Page(page) => &page.prepare().0,
        }
    }

    /// Returns a reference to this question's terminal operation.
    pub fn terminal(&self) -> &K {
        &self.terminal
    }

    /// Consumes this question and returns its `(LogicalPlan, terminal)` components.
    pub fn into_parts(self) -> (LogicalPlan<T>, K) {
        let plan = match self.input {
            Input::Direct(plan) => plan,
            Input::Page(page) => page.prepare().0.clone(),
        };
        (plan, self.terminal)
    }

    pub(crate) fn preparation_error(&self) -> Option<PreparationError> {
        match &self.input {
            Input::Direct(_) => None,
            Input::Page(page) => page
                .prepare()
                .1
                .as_ref()
                .err()
                .map(|e| Box::new(e.clone()) as _),
        }
    }

    /// Describes the plan and terminal operation with captured values redacted.
    pub fn describe(&self) -> String
    where
        K: Terminal,
    {
        let plan = self.plan();
        let mut terminal = self.terminal.describe(plan);
        if let Input::Page(page) = &self.input {
            terminal = match &page.prepare().1 {
                Ok(layout) => format!("{terminal}(limit={})", layout.limit),
                Err(_) => format!("{terminal}(invalid)"),
            };
        }
        format!("{} | {}", plan.describe(), terminal)
    }
}

impl<T: Queryable, O> Question<T, crate::exec::SeekOp<O>> {
    /// Include the matching population before the page window and cursor.
    /// The count and page are separate reads unless the source pins a snapshot.
    pub fn with_total(self) -> Question<T, crate::exec::SeekOp<O, RowCount>> {
        Question {
            input: self.input,
            terminal: self.terminal.counted(),
        }
    }
}

impl<T: Queryable, O> Question<T, crate::exec::SeekOp<O, RowCount>> {
    /// Count the population before the page's own cursor predicate and window.
    pub fn count_plan(&self) -> LogicalPlan<T> {
        let Input::Page(page) = &self.input else {
            unreachable!("page question")
        };
        page.input.clone().counting(None)
    }
}

impl<T: Queryable, O, C> Question<T, crate::exec::SeekOp<O, C>> {
    /// Resume strictly after this cursor. A missing token selects the first page.
    pub fn after(self, cursor: impl CursorInput) -> Self {
        self.positioned(Position::After(cursor.into_cursor()))
    }

    /// Jump to a one-based page. Repeated or mixed positions are rejected.
    pub fn number(self, number: usize) -> Self {
        self.positioned(Position::Number(number))
    }

    fn positioned(self, position: Position) -> Self {
        let Input::Page(page) = self.input else {
            unreachable!("page question")
        };
        let position = if matches!(page.position, Position::First) {
            position
        } else {
            Position::Conflict
        };
        Self::page(page.input.clone(), position, page.limit, self.terminal)
    }

    pub(crate) fn layout(&self) -> Result<SeekLayout, SeekError> {
        let Input::Page(page) = &self.input else {
            unreachable!("seek question has a page")
        };
        page.prepare().1.clone()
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

    /// Formats a short human-readable description of this terminal operation.
    fn describe<T: Queryable>(&self, plan: &LogicalPlan<T>) -> String;

    /// Uses in the answer itself, in addition to those in the selection plan.
    fn visit_columns(&self, _visit: &mut dyn FnMut(crate::ir::FieldId, crate::ir::ColumnUsage)) {}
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
    /// Yield selected rows without a global fold.
    Rows,
    /// Count surviving rows, optionally stopping once the given cap is reached.
    Count(Option<usize>),
    /// Evaluate a sequence of global aggregate measures over surviving rows.
    Measures(Operations),
}

/// Ordered sequence of global aggregate operations evaluated by [`Reduction::Measures`].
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

    /// Returns the aggregate operations in declaration order.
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

/// A question that can be answered from a bounded count of selected rows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Cardinality {
    /// Satisfied when at least `n` rows survive.
    AtLeast(usize),
    /// Satisfied when exactly `n` rows survive.
    Exactly(usize),
}

impl Terminal for Cardinality {
    fn describe<T: Queryable>(&self, _: &LogicalPlan<T>) -> String {
        match self {
            Self::Exactly(n) => format!("exactly({n})"),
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
        match self {
            Self::AtLeast(n) => Some(n),
            Self::Exactly(n) => n.checked_add(1),
        }
    }
    fn finish(self, selected: usize) -> bool {
        match self {
            Self::AtLeast(n) => selected >= n,
            Self::Exactly(n) => selected == n,
        }
    }
}

impl<T: Queryable, O, M> Plan<T, O, M> {
    pub(crate) fn tally<C: CountAnswer>(self, answer: C) -> Question<T, C> {
        Question::new(self.logical.counting(answer.limit()), answer)
    }

    /// Builds a question that counts surviving rows.
    pub fn count(&self) -> Question<T, RowCount> {
        self.clone().tally(RowCount)
    }

    /// Builds a question that tests whether at least one row survives.
    pub fn exists(&self) -> Question<T, Exists> {
        self.clone().tally(Exists)
    }

    /// Builds a question that tests whether at least `n` rows survive.
    pub fn at_least(&self, n: usize) -> Question<T, Cardinality> {
        self.clone().tally(Cardinality::AtLeast(n))
    }

    /// Builds a question that tests whether exactly `n` rows survive.
    pub fn exactly(&self, n: usize) -> Question<T, Cardinality> {
        self.clone().tally(Cardinality::Exactly(n))
    }
}
