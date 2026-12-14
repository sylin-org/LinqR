//! A saved query can acquire checked operands after capture.
use linqr::prelude::*;

#[derive(Queryable, Debug)]
struct Ticket { points: i64, cost: f64 }

#[derive(Projection, Debug)]
struct Ratio { score: i64, points: i64 }

fn tickets() -> Vec<Ticket> {
    vec![Ticket { points: 0, cost: f64::NAN }, Ticket { points: 1, cost: 1.0 }]
}

#[test]
fn composition_preserves_guards_in_both_field_orders() {
    let rows = tickets();
    let project = Ticket::plan().select(q!(|t| Ratio { score: 9 / t.points, points: t.points }));
    let guarded = Ratio::plan().query(|r| r.points != 0 && r.score > 0);
    let exposed = Ratio::plan().query(|r| r.score > 0 && r.points != 0);
    let first = Ticket::plan().select(|t| (9 / t.points, t.points));
    let second = Ticket::plan().select(|t| (t.points, 9 / t.points));
    let expected = Err(EvalError::DivisionByZero);
    assert_eq!(rows.apply(&project.clone().then(&guarded)).count().run(), Ok(1));
    assert_eq!(rows.apply(&project.then(&exposed)).count().run(), expected);
    for p in [
        first.clone().query(|p| p.1 != 0 && p.0 > 0),
        first.clone().query(q!(|p| p.1 != 0 && p.0 > 0)),
        second.clone().query(|p| p.0 != 0 && p.1 > 0),
        second.clone().query(q!(|p| p.0 != 0 && p.1 > 0)),
    ] {
        assert_eq!(rows.apply(&p).count().run(), Ok(1));
    }
    for p in [
        first.clone().query(|p| p.0 > 0 && p.1 != 0),
        first.query(q!(|p| p.0 > 0 && p.1 != 0)),
        second.clone().query(|p| p.1 > 0 && p.0 != 0),
        second.query(q!(|p| p.1 > 0 && p.0 != 0)),
    ] {
        assert_eq!(rows.apply(&p).count().run(), expected);
    }
}

#[test]
fn refused_queries_stay_refused_without_probing_subsequent_steps() {
    let ids: Vec<i64> = (1..=100).collect();
    let bad = Ticket::plan().query(|t| ids.iter().any(|&id| t.points == id));
    let rows = tickets();
    let expected = Err(EvalError::Capture(CaptureError::DecisionsPerProbe));
    assert_eq!(rows.apply(&bad).count().run(), expected);
    assert_eq!(rows.apply(&bad.clone().not()).count().run(), expected);
    assert_eq!(rows.apply(&Ticket::plan().or_plan(&bad)).count().run(), expected);
    assert_eq!(rows.apply(&Ticket::plan().then(&bad)).count().run(), expected);
    let probed = std::cell::Cell::new(false);
    let bad = bad.order_by(|t| t.points).select(|t| { probed.set(true); t.points });
    assert!(!probed.get());
    assert_eq!(rows.apply(&bad).count().run(), expected);
}

#[test]
fn a_late_refusal_preserves_completed_projection_expressions() {
    let refused = Ticket::plan().select(q!(|t| Ratio { score: 9 / t.points, points: t.points }))
        .order_by(|r| (r.score, if r.points > 0 { SortDir::Asc } else { SortDir::Desc }));
    let prefixed = Ticket::plan().query(|t| t.cost > 0.0).apply(&refused);
    for plan in [&refused, &prefixed] {
        assert_eq!(plan.projections().len(), 2);
        assert_eq!(plan.projection_checks().count(), 1);
        assert_eq!(tickets().apply(plan).count().run(),
            Err(EvalError::Capture(CaptureError::RowDependentDirection)));
    }
}

#[test]
fn row_dependent_direction_is_refused() {
    assert!(matches!(tickets().order_by(|t| if t.points == 0 { t.points.asc() } else { t.points.desc() }).count().run(),
        Err(EvalError::Capture(_))));
}

#[test]
fn membership_validates_the_consumed_operand() {
    let rows = tickets();
    for p in [
        Ticket::plan().select(|t| t.cost.is_in([1.0])),
        Ticket::plan().select(q!(|t| t.cost.is_in([1.0]))),
    ] {
        assert_eq!(rows.apply(&p).all().run(), Err(EvalError::NonFiniteFloat));
        assert_eq!(rows.apply(&p).count().run(), Err(EvalError::NonFiniteFloat));
        assert_eq!(rows.apply(&p).exists().run(), Err(EvalError::NonFiniteFloat));
        assert_eq!(rows.apply(&p).is_unique().run(), Err(EvalError::NonFiniteFloat));
    }
    assert_eq!(rows.query(|t| (t.points + 1).is_in([2, 3])).count().run(), Ok(1));
    assert_eq!(rows.query(|t| (9 / t.points).is_in(&[])).count().run(), Err(EvalError::DivisionByZero));
}
