//! Incremental evaluation of a plan over an ordered sequence of arriving rows.

use crate::entity::{FromRow, Queryable};
use crate::ir::{eval_expr, EvalError, LogicalPlan, LogicalStage, Plan, Scalar};

use crate::collections::prepared::ScanPosition;

/// The first operation that requires state beyond a single-row scan.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StreamBarrier {
    Sort,
    Group,
    Distinct,
}

/// An arriving row resumes the same selection used by in-memory queries and pagers.
pub struct StreamingStages<T: Queryable> {
    plan: LogicalPlan<T>,
    position: Result<ScanPosition, EvalError>,
}

impl<T: Queryable> StreamingStages<T> {
    pub fn new(plan: LogicalPlan<T>) -> Result<Self, StreamBarrier> {
        for stage in plan.stages() {
            match stage {
                LogicalStage::Filter(_) | LogicalStage::Skip(_) | LogicalStage::Take(_) => {}
                LogicalStage::Sort(_) => return Err(StreamBarrier::Sort),
                LogicalStage::Group(spec) if spec.distinct => return Err(StreamBarrier::Distinct),
                LogicalStage::Group(_) => return Err(StreamBarrier::Group),
            }
        }
        Ok(Self { position: ScanPosition::for_stream(&plan), plan })
    }

    pub fn is_done(&self) -> bool {
        self.position.as_ref().is_ok_and(|p| p.done)
    }

    pub fn accept(&mut self, row: &T) -> Result<bool, EvalError> {
        self.position.as_mut().map_err(|e| e.clone())?.accept(&self.plan, row)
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
    pub fn new(plan: Plan<T, Out, M>) -> Result<Self, StreamBarrier> {
        Self::from_logical(plan.logical)
    }

    pub fn from_logical(plan: LogicalPlan<T>) -> Result<Self, StreamBarrier> {
        Ok(Self {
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
