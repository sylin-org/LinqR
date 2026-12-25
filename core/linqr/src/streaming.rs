//! Incremental evaluation of a plan over an ordered sequence of arriving rows.

use crate::entity::{FromRow, Queryable};
use crate::ir::{EvalError, LogicalPlan, LogicalStage, Plan, Scalar, eval_expr};

use crate::collections::prepared::ScanPosition;

/// The first operation that requires state beyond a single-row scan.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StreamBarrier {
    /// A sort stage requires buffering rows before emitting output.
    Sort,
    /// A grouping stage requires accumulating per-group state across rows.
    Group,
    /// A distinct stage requires tracking previously seen rows.
    Distinct,
}

/// An arriving row resumes the same selection used by in-memory queries and pagers.
pub struct StreamingStages<T: Queryable> {
    plan: LogicalPlan<T>,
    position: Result<ScanPosition, EvalError>,
    errored: bool,
}

impl<T: Queryable> StreamingStages<T> {
    /// Prepares `plan` for incremental row-by-row evaluation, rejecting plans with a [`StreamBarrier`].
    pub fn new(plan: LogicalPlan<T>) -> Result<Self, StreamBarrier> {
        for stage in plan.stages() {
            match stage {
                LogicalStage::Filter(_) | LogicalStage::Skip(_) | LogicalStage::Take(_) => {}
                LogicalStage::Sort(_) => return Err(StreamBarrier::Sort),
                LogicalStage::Group(spec) if spec.distinct => return Err(StreamBarrier::Distinct),
                LogicalStage::Group(_)
                | LogicalStage::GroupWindow(_)
                | LogicalStage::Analytic(_) => {
                    return Err(StreamBarrier::Group);
                }
            }
        }
        Ok(Self {
            position: ScanPosition::for_stream(&plan),
            plan,
            errored: false,
        })
    }

    /// Returns `true` once a limit has been reached or an evaluation error has latched.
    pub fn is_done(&self) -> bool {
        self.errored || self.position.as_ref().is_ok_and(|p| p.done)
    }

    fn latch_error(&mut self, err: EvalError) {
        self.position = Err(err);
        self.errored = true;
    }

    /// Evaluates the streaming stages on one arriving `row`, returning whether it survives.
    pub fn accept(&mut self, row: &T) -> Result<bool, EvalError> {
        let res = match &mut self.position {
            Ok(pos) => pos.accept(&self.plan, row),
            Err(err) => {
                self.errored = true;
                return Err(err.clone());
            }
        };
        if let Err(err) = &res {
            self.latch_error(err.clone());
        }
        res
    }

    /// Accept one arrival for a cardinality decision without decoding its output.
    pub fn accept_for_count(&mut self, row: &T) -> Result<bool, EvalError> {
        if !self.accept(row)? {
            return Ok(false);
        }
        let arena = self.plan.arena();
        for id in self.plan.projection_checks() {
            if let Err(err) = eval_expr(&arena.nodes, &arena.params, id, row) {
                self.position = Err(err.clone());
                self.errored = true;
                return Err(err);
            }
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
    /// Prepares a typed [`Plan`] for incremental row-by-row selection and projection.
    pub fn new(plan: Plan<T, Out, M>) -> Result<Self, StreamBarrier> {
        Self::from_logical(plan.logical)
    }

    /// Prepares a [`LogicalPlan`] for incremental row-by-row selection and projection.
    pub fn from_logical(plan: LogicalPlan<T>) -> Result<Self, StreamBarrier> {
        Ok(Self {
            stages: StreamingStages::new(plan)?,
            values: Vec::new(),
            output: std::marker::PhantomData,
        })
    }

    /// Returns `true` once a limit has been reached or an evaluation error has latched.
    pub fn is_done(&self) -> bool {
        self.stages.is_done()
    }

    /// Pass one arrival through every stage. A failed evaluation ends the run.
    pub fn push(&mut self, item: T) -> Result<Option<Out>, EvalError> {
        if self.stages.accept(&item)? {
            match crate::collections::project_item(item, &self.stages.plan, &mut self.values) {
                Ok(out) => Ok(Some(out)),
                Err(err) => {
                    self.stages.latch_error(err.clone());
                    Err(err)
                }
            }
        } else {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prelude::*;
    use std::str::FromStr;

    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct Item {
        id: i64,
        denom: i64,
    }

    #[test]
    fn streaming_selection_fail_stops_after_filter_and_projection_errors() {
        // Filter error (division by zero) latches is_done() and replays the error.
        let plan = Plan::<Item>::new().query(|i| i.id / i.denom > 0);
        let mut sel = StreamingSelection::new(plan).unwrap();
        assert!(!sel.is_done());
        assert_eq!(
            sel.push(Item { id: 4, denom: 2 }).unwrap(),
            Some(Item { id: 4, denom: 2 })
        );
        assert!(!sel.is_done());
        assert!(sel.push(Item { id: 4, denom: 0 }).is_err());
        assert!(sel.is_done());
        assert!(sel.push(Item { id: 6, denom: 2 }).is_err());

        // Projection error also latches is_done().
        let proj_plan = Plan::<Item>::new().select(|i| i.id / i.denom);
        let mut proj_sel = StreamingSelection::new(proj_plan).unwrap();
        assert_eq!(proj_sel.push(Item { id: 10, denom: 2 }).unwrap(), Some(5));
        assert!(proj_sel.push(Item { id: 10, denom: 0 }).is_err());
        assert!(proj_sel.is_done());
        assert!(proj_sel.push(Item { id: 10, denom: 5 }).is_err());
    }

    #[test]
    fn cursor_rejects_oversized_base64_before_decoding() {
        let oversized = "A".repeat(3_000_000);
        let err = crate::seek::Cursor::from_str(&oversized)
            .unwrap()
            .decode_tokens()
            .unwrap_err();
        assert!(err.contains("exceeds maximum"), "unexpected error: {err}");
    }

    #[test]
    fn unwind_safe_arena_guards_preserve_arena_on_closure_panic() {
        let mut plan = Plan::<Item>::new().query(|i| i.id > 0);
        let before_nodes = plan.logical.arena().nodes.len();
        assert!(before_nodes > 0);

        // Direct test of run_explicit preserving the caller's arena across unwind.
        let mut arena = plan.logical.arena().clone();
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::explicit::run_explicit::<Item, bool, ()>(
                &mut arena,
                |_| panic!("boom"),
                |_, _| (),
            );
        }));
        assert!(res.is_err());
        assert_eq!(arena.nodes.len(), before_nodes);

        // Direct test of Group::build preserving the caller's arena across unwind.
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ =
                crate::group::Group::<Item, i64>::build(&mut plan, |_g| -> crate::group::Count {
                    panic!("boom in group select");
                });
        }));
        assert!(res.is_err());
        assert_eq!(plan.logical.arena().nodes.len(), before_nodes);
    }
}
