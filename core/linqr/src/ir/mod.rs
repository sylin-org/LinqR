//! The intermediate representation: scalars, the hash-consed, parameterized expression arena,
//! the ordered logical stages of a `Plan`, and the reference evaluator that defines what a plan
//! means. Nothing here knows how a plan would be run anywhere but in memory.

pub use crate::entity::*;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;
use std::marker::PhantomData;
use std::sync::{Arc, OnceLock};

mod arena;
mod eval;
mod node;
mod plan;
mod scalar;

pub use arena::*;
pub use eval::*;
pub use node::*;
pub use plan::*;
pub use scalar::*;

#[cfg(test)]
mod compact_capture {
    use super::plan::Snapshot;
    use super::{CmpOp, FieldId, KnownExpr, LogicalPlan};
    use crate::prelude::*;
    use crate::query::MeasureExpr;

    #[derive(Queryable)]
    struct Ticket {
        id: u64,
        open: bool,
        points: i64,
        #[linqr(val)]
        escalated: bool,
    }

    #[test]
    fn importing_a_rule_offsets_only_referenced_fields() {
        use super::{CaptureError, ExprNode, FieldMap, PlanArena};
        let rule = Ticket::rule(|t| t.open);
        let mut arena = PlanArena::for_schema(Ticket::schema());
        let id = rule.prepare().unwrap().import_predicate(&mut arena, 2);
        assert_eq!(arena.nodes.len(), 1);
        assert!(matches!(arena.node(id), ExprNode::Field(FieldId(3))));
        let mut refused = PlanArena::for_schema(Ticket::schema());
        refused.import_mapped(&arena, id, FieldMap::Offset(u16::MAX));
        assert_eq!(
            refused.capture_error(),
            Some(CaptureError::InvalidReference)
        );
    }

    fn compact(plan: &LogicalPlan<Ticket>) -> KnownExpr {
        let Snapshot::Inline {
            filter: Some(expr),
            tree,
        } = &plan.snapshot
        else {
            panic!("expected a single inline predicate");
        };
        assert!(tree.get().is_none());
        *expr
    }

    #[test]
    fn cursor_keys_contribute_to_column_demand_without_a_sort() {
        let mut plan = Ticket::plan();
        let key = plan.logical.field_expr(FieldId(2));
        let data = plan.logical.data_mut();
        data.cursor_keys.push(key);
        assert_eq!(plan.needed_fields(false), vec![FieldId(2)]);
    }

    #[test]
    fn both_inputs_share_the_inline_representation() {
        use CmpOp::*;
        use KnownExpr::*;
        let lo = 7i64;
        let max = u64::MAX;
        macro_rules! check {
            (|$t:ident| $body:expr, $expected:expr) => {{
                let plain = Ticket::rule(|$t| $body);
                let explicit = Ticket::rule(q!(|$t| $body));
                assert_eq!(compact(&plain), $expected);
                assert_eq!(compact(&explicit), $expected);
                assert_eq!(plain.describe(), explicit.describe());
                assert_eq!(plain.params_unredacted(), explicit.params_unredacted());
            }};
        }
        check!(|t| t.open, Field(FieldId(1)));
        check!(|t| t.escalated, Field(FieldId(3)));
        check!(|t| t.points > lo, Signed(FieldId(2), Ge, 8));
        check!(|t| t.points != lo, Signed(FieldId(2), Ne, lo));
        check!(|t| t.id <= max, Unsigned(FieldId(0), Le, max));
        assert_eq!(
            compact(&Ticket::rule(|t| lo < t.points)),
            Signed(FieldId(2), Ge, 8)
        );
    }

    #[test]
    fn cardinality_keeps_inline_questions_compact() {
        let rows = vec![Ticket {
            id: 1,
            open: true,
            points: 1,
            escalated: false,
        }];
        let filter = Ticket::rule(|t| t.open);
        let question = filter.exists();
        assert!(!question.plan().is_filter_only());
        assert!(!question.plan().has_group());
        assert!(rows.ask(&question).unwrap());
        assert_eq!(compact(question.plan()), compact(&filter));
    }

    #[test]
    fn source_measures_leave_the_predicate_unexpanded() {
        let mut plan = Ticket::plan().query(|t| t.open);
        assert!(matches!(
            plan.measure(|t| t.points),
            MeasureExpr::SourceField(FieldId(2))
        ));
        assert!(matches!(
            plan.measure(q!(|t| t.points)),
            MeasureExpr::SourceField(FieldId(2))
        ));
        assert_eq!(compact(&plan), KnownExpr::Field(FieldId(1)));
        let composed = plan.query(|t| t.points > 7);
        assert!(composed.known_filter().is_none());
        assert_eq!(composed.stages().len(), 2);
    }
}

#[test]
fn empty_aggregate_refuses_a_non_numeric_total() {
    let op = AggregateOp::Sum {
        expr: ExprId(0),
        total: ValueKind::Str,
    };
    assert!(matches!(op.empty_scalar(), Err(EvalError::InvalidValue(_))));
    assert_eq!(AggregateOp::Count.empty_scalar(), Ok(Scalar::U64(0)));
}
