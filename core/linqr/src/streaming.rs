//! Incremental evaluation of a plan over an ordered sequence of arriving rows.

use crate::entity::{FromRow, Queryable};
use crate::ir::{eval_expr, EvalError, ExprId, LogicalStage, Plan, Scalar};

enum StreamStage {
    Filter(ExprId),
    Skip(usize),
    Take(usize),
}

/// Runs the ordered single-row stages of a plan on arrivals. Each open input owns its
/// window counters. A sort requires access to the whole input and is refused at opening.
pub struct StreamingSelection<T: Queryable, Out, M> {
    plan: Plan<T, Out, M>,
    stages: Vec<StreamStage>,
    values: Vec<Scalar>,
    done: bool,
}

impl<T: Queryable, Out: FromRow, M> StreamingSelection<T, Out, M> {
    pub fn new(plan: Plan<T, Out, M>) -> Option<Self> {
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
                LogicalStage::Sort(_) => return None,
            });
        }
        Some(Self {
            plan,
            stages,
            values: Vec::new(),
            done,
        })
    }

    pub fn is_done(&self) -> bool {
        self.done
    }

    fn accept(&mut self, row: &T) -> Result<bool, EvalError> {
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

    /// Pass one arrival through every stage. A failed evaluation ends the run.
    pub fn push(&mut self, item: T) -> Result<Option<Out>, EvalError> {
        if self.accept(&item)? {
            crate::collections::project_item(item, &self.plan, &mut self.values).map(Some)
        } else {
            Ok(None)
        }
    }
}
