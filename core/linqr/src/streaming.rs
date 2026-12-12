//! Incremental evaluation of a plan over an ordered sequence of arriving rows.

use crate::entity::{FromRow, Queryable};
use crate::ir::{eval_expr, EvalError, ExprId, LogicalPlan, LogicalStage, Plan, Scalar};

enum StreamStage {
    Filter(ExprId),
    Skip(usize),
    Take(usize),
}

/// Filters arrivals in stage order and keeps the counters for this execution's windows.
pub struct StreamingStages<T: Queryable> {
    plan: LogicalPlan<T>,
    stages: Vec<StreamStage>,
    done: bool,
}

impl<T: Queryable> StreamingStages<T> {
    /// A sort requires access to the whole input and is refused at opening.
    pub fn new(plan: LogicalPlan<T>) -> Option<Self> {
        let mut stages = Vec::with_capacity(plan.stages().len());
        let mut done = false;
        for stage in plan.stages() {
            stages.push(match *stage {
                LogicalStage::Filter(id) => StreamStage::Filter(id),
                LogicalStage::Skip(n) => StreamStage::Skip(n),
                LogicalStage::Take(n) => {
                    done |= n == 0;
                    StreamStage::Take(n)
                }
                LogicalStage::Sort(_) | LogicalStage::Group(_) => return None,
            });
        }
        Some(Self { plan, stages, done })
    }

    pub fn is_done(&self) -> bool {
        self.done
    }

    /// Whether an arrival qualifies. The final projection is evaluated only by callers
    /// that return the row's value.
    pub fn accept(&mut self, row: &T) -> Result<bool, EvalError> {
        self.plan.validate()?;
        if self.done {
            return Ok(false);
        }
        let arena = self.plan.arena();
        for stage in &mut self.stages {
            match stage {
                StreamStage::Filter(id) => {
                    if eval_expr(&arena.nodes, &arena.params, *id, row)? != Scalar::Bool(true) {
                        return Ok(false);
                    }
                }
                StreamStage::Skip(n) if *n > 0 => {
                    *n -= 1;
                    return Ok(false);
                }
                StreamStage::Skip(_) => {}
                StreamStage::Take(n) => {
                    *n -= 1;
                    self.done |= *n == 0;
                }
            }
        }
        Ok(true)
    }

    /// Accept one arrival for a cardinality decision without decoding its output.
    pub fn accept_for_count(&mut self, row: &T) -> Result<bool, EvalError> {
        if !self.accept(row)? {
            return Ok(false);
        }
        let arena = self.plan.arena();
        for id in self.plan.projection_checks() {
            eval_expr(&arena.nodes, &arena.params, id, row)?;
        }
        Ok(true)
    }
}

/// Runs the ordered single-row stages and projects each selected arrival.
pub struct StreamingSelection<T: Queryable, Out, M> {
    stages: StreamingStages<T>,
    values: Vec<Scalar>,
    output: std::marker::PhantomData<fn() -> (Out, M)>,
}

impl<T: Queryable, Out: FromRow, M> StreamingSelection<T, Out, M> {
    pub fn new(plan: Plan<T, Out, M>) -> Option<Self> {
        Self::from_logical(plan.logical)
    }

    pub fn from_logical(plan: LogicalPlan<T>) -> Option<Self> {
        Some(Self {
            stages: StreamingStages::new(plan)?,
            values: Vec::new(),
            output: std::marker::PhantomData,
        })
    }

    pub fn is_done(&self) -> bool {
        self.stages.is_done()
    }

    /// Pass one arrival through every stage. A failed evaluation ends the run.
    pub fn push(&mut self, item: T) -> Result<Option<Out>, EvalError> {
        if self.stages.accept(&item)? {
            crate::collections::project_item(item, &self.stages.plan, &mut self.values).map(Some)
        } else {
            Ok(None)
        }
    }
}

/// Evaluates `plan`'s projection list (or returns `None` when unprojected) for an accepted row.
#[doc(hidden)]
pub fn eval_projected_scalars<T: Queryable>(
    row: &T,
    plan: &LogicalPlan<T>,
) -> Result<Option<Vec<Scalar>>, EvalError> {
    if plan.projections().is_empty() {
        return Ok(None);
    }
    let arena = plan.arena();
    let mut values = Vec::with_capacity(plan.projections().len());
    for &id in plan.projections() {
        values.push(eval_expr(&arena.nodes, &arena.params, id, row)?);
    }
    Ok(Some(values))
}
