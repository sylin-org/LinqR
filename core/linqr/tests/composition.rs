//! A saved query can acquire checked operands after capture.
use linqr::prelude::*;

#[derive(Queryable, Debug)]
struct Ticket {
    points: i64,
    cost: f64,
}

#[derive(Projection, Debug)]
struct Ratio {
    score: i64,
    points: i64,
}

fn tickets() -> Vec<Ticket> {
    vec![
        Ticket {
            points: 0,
            cost: f64::NAN,
        },
        Ticket {
            points: 1,
            cost: 1.0,
        },
    ]
}

#[test]
fn a_saved_condition_uses_the_current_rows_and_the_same_plan_as_an_inline_condition() {
    let rows = vec![
        Ticket {
            points: 0,
            cost: 0.0,
        },
        Ticket {
            points: 2,
            cost: 1.0,
        },
    ];
    let positive = Ticket::rule(|t| t.points > 0);
    let saved = rows.query(positive.test()).plan();
    let inline = rows.query(|t| t.points > 0).plan();
    assert_eq!(saved.stages(), inline.stages());
    assert_eq!(saved.params_unredacted(), inline.params_unredacted());
    assert_eq!(saved.to_string(), inline.to_string());

    assert_eq!(rows.take(1).query(positive.test()).count(), Ok(0));
    assert_eq!(rows.query(positive.test()).take(1).count(), Ok(1));
    let over_three = i64::rule(|p| *p > 3);
    assert_eq!(
        rows.select(|t| t.points + 2).query(over_three.test()).all(),
        Ok(vec![4])
    );
    assert_eq!(
        rows.under(&positive)
            .query(positive.or(|_| true).test())
            .count(),
        Ok(1)
    );
    assert_eq!(rows.into_source().query(positive.test()).count(), Ok(1));
}

#[test]
fn a_frozen_condition_shares_its_stages_and_does_not_cross_captures() {
    let rows = tickets();
    let guarded = Ticket::rule(|t| t.points != 0).and(|t| 10 / t.points > 1);
    let qualifies = guarded.test();
    let bound = rows.try_query(&qualifies).unwrap().plan();
    assert_eq!(bound.stages(), guarded.stages());
    assert!(std::ptr::eq(bound.arena(), guarded.arena()));
    assert_eq!(rows.query(&qualifies).count(), Ok(1));
    assert_eq!(rows.take(2).query(&qualifies).count(), Ok(1));

    let shifted = || qualifies(&Ticket::make_proxy_at(Default::default(), 1));
    assert_eq!(
        rows.try_query(|_| shifted()).err(),
        Some(CaptureError::InvalidReference)
    );
    assert_eq!(
        rows.take(2).try_query(|_| shifted()).err(),
        Some(CaptureError::InvalidReference)
    );

    let previous = std::cell::RefCell::new(None);
    let _ = rows.query(|t| {
        previous.replace(Some(qualifies(t)));
        true
    });
    assert_eq!(
        rows.try_query(|_| previous.take().unwrap()).err(),
        Some(CaptureError::ForeignCapture)
    );
    let _ = rows.query(|t| {
        previous.replace(Some(qualifies(t)));
        true
    });
    assert_eq!(
        rows.take(2).try_query(|_| previous.take().unwrap()).err(),
        Some(CaptureError::ForeignCapture)
    );
    assert_eq!(rows.query(&qualifies).count(), Ok(1));
}

#[test]
fn composition_preserves_guards_in_both_field_orders() {
    let rows = tickets();
    let project = Ticket::plan().select(q!(|t| Ratio {
        score: 9 / t.points,
        points: t.points
    }));
    let guarded = Ratio::plan().query(|r| r.points != 0 && r.score > 0);
    let exposed = Ratio::plan().query(|r| r.score > 0 && r.points != 0);
    let first = Ticket::plan().select(|t| (9 / t.points, t.points));
    let second = Ticket::plan().select(|t| (t.points, 9 / t.points));
    let expected = Err(EvalError::DivisionByZero);
    assert_eq!(project.then(&guarded).on(&rows).count(), Ok(1));
    assert_eq!(project.then(&exposed).on(&rows).count(), expected);
    for p in [
        first.query(|p| p.1 != 0 && p.0 > 0),
        first.query(q!(|p| p.1 != 0 && p.0 > 0)),
        second.query(|p| p.0 != 0 && p.1 > 0),
        second.query(q!(|p| p.0 != 0 && p.1 > 0)),
    ] {
        assert_eq!(p.on(&rows).count(), Ok(1));
    }
    for p in [
        first.query(|p| p.0 > 0 && p.1 != 0),
        first.query(q!(|p| p.0 > 0 && p.1 != 0)),
        second.query(|p| p.1 > 0 && p.0 != 0),
        second.query(q!(|p| p.1 > 0 && p.0 != 0)),
    ] {
        assert_eq!(p.on(&rows).count(), expected);
    }
}

#[test]
fn refused_queries_stay_refused_without_probing_subsequent_steps() {
    let ids: Vec<i64> = (1..=100).collect();
    let bad = Ticket::rule(|t| ids.iter().any(|&id| t.points == id));
    let rows = tickets();
    let expected = Err(EvalError::Capture(CaptureError::DecisionsPerProbe));
    assert_eq!(rows.query(bad.test()).count(), expected);
    assert_eq!(
        rows.try_query(bad.test()).err(),
        Some(CaptureError::DecisionsPerProbe)
    );
    assert_eq!(rows.take(0).query(bad.test()).count(), expected);
    assert_eq!(rows.query((!&bad).test()).count(), expected);
    assert_eq!(rows.query((Rule::empty() | &bad).test()).count(), expected);
    assert_eq!(Ticket::plan().then(&bad).on(&rows).count(), expected);
    let probed = std::cell::Cell::new(false);
    let totals = bad.aggregate(|t| {
        probed.set(true);
        t.count()
    });
    assert_eq!(
        rows.ask(&totals).unwrap_err(),
        EvalError::Capture(CaptureError::DecisionsPerProbe)
    );
    let grouped = rows.query(bad.test()).group_by(|t| t.points).select(|t| {
        probed.set(true);
        (t.key(), t.count())
    });
    assert_eq!(grouped.count(), expected);
    let _ = bad.and(|_| {
        probed.set(true);
        true
    });
    let _ = bad.or(|_| {
        probed.set(true);
        true
    });
    let bad = bad.order_by(|t| t.points).select(|t| {
        probed.set(true);
        t.points
    });
    assert!(!probed.get());
    assert_eq!(bad.on(&rows).count(), expected);
}

#[test]
fn a_late_refusal_preserves_completed_projection_expressions() {
    let refused = Ticket::plan()
        .select(q!(|t| Ratio {
            score: 9 / t.points,
            points: t.points
        }))
        .order_by(|r| {
            (
                r.score,
                if r.points > 0 {
                    SortDir::Asc
                } else {
                    SortDir::Desc
                },
            )
        });
    let prefixed = Ticket::plan().query(|t| t.cost > 0.0).then(&refused);
    for plan in [&refused, &prefixed] {
        assert_eq!(plan.projections().len(), 2);
        assert_eq!(plan.projection_checks().count(), 1);
        assert_eq!(
            plan.on(&tickets()).count(),
            Err(EvalError::Capture(CaptureError::RowDependentDirection))
        );
    }
}

#[test]
fn row_dependent_direction_is_refused() {
    assert!(matches!(
        tickets()
            .order_by(|t| if t.points == 0 {
                t.points.asc()
            } else {
                t.points.desc()
            })
            .count(),
        Err(EvalError::Capture(_))
    ));
}

#[test]
fn membership_validates_the_consumed_operand() {
    let rows = tickets();
    for p in [
        Ticket::plan().select(|t| t.cost.is_in([1.0])),
        Ticket::plan().select(q!(|t| t.cost.is_in([1.0]))),
    ] {
        assert_eq!(p.on(&rows).all(), Err(EvalError::NonFiniteFloat));
        assert_eq!(p.on(&rows).count(), Err(EvalError::NonFiniteFloat));
        assert_eq!(p.on(&rows).exists(), Err(EvalError::NonFiniteFloat));
        assert_eq!(p.on(&rows).exactly(1), Err(EvalError::NonFiniteFloat));
    }
    assert_eq!(rows.query(|t| (t.points + 1).is_in([2, 3])).count(), Ok(1));
    assert_eq!(
        rows.query(|t| (9 / t.points).is_in([])).count(),
        Err(EvalError::DivisionByZero)
    );
}

#[test]
fn rule_test_rejects_row_dependent_branching_without_poisoning_outer_capture() {
    #[derive(Queryable)]
    struct Row {
        open: bool,
        points: i64,
    }
    let rows = vec![
        Row {
            open: true,
            points: 5,
        },
        Row {
            open: false,
            points: 15,
        },
    ];
    let r1 = Row::rule(|t| t.points > 10);
    let r2 = Row::rule(|t| t.points < 0);

    // Branching on a bool column must fail instead of silently picking the else branch.
    assert!(matches!(
        rows.query(|t| if t.open { r1.test()(t) } else { r2.test()(t) })
            .all(),
        Err(EvalError::Capture(_))
    ));
    assert!(Row::try_rule(|t| if t.open { r1.test()(t) } else { r2.test()(t) }).is_err());

    // Branching on a comparison must fail and must not poison an enclosing capture.
    assert!(matches!(
        rows.query(|t| if t.points > 10 {
            r1.test()(t)
        } else {
            r2.test()(t)
        })
        .all(),
        Err(EvalError::Capture(_))
    ));
    let outer = Row::try_rule(|t| {
        let _ = Row::try_rule(|inner| {
            if inner.points > 10 {
                r1.test()(inner)
            } else {
                r2.test()(inner)
            }
        });
        t.open
    })
    .unwrap();
    assert!(outer.matches(&rows[0]).is_ok());
}

#[test]
fn empty_plan_entry_points_share_rule_structure() {
    let rows = tickets();
    let r = Ticket::rule(|t| t.points >= 0).and(|t| t.points >= 1);
    let via_on = r.on(&rows).plan();
    let via_plan = Ticket::plan().query(r.test());
    let via_empty = Rule::empty().query(r.test());
    let via_when = rows.when(true, r.test()).plan();
    assert_eq!(via_on.describe(), via_plan.describe());
    assert_eq!(via_on.describe(), via_empty.describe());
    assert_eq!(via_on.describe(), via_when.describe());
    assert_eq!(via_on.stages().len(), 2);
    assert_eq!(via_plan.stages().len(), 2);
    assert_eq!(via_empty.stages().len(), 2);
    assert_eq!(via_when.stages().len(), 2);
}
