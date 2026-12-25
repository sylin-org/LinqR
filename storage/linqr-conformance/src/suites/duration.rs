use super::*;
use fixture::SlaEvent;
use linqr::Duration;

fn tck_sla_events() -> Vec<SlaEvent> {
    let t0 = Timestamp::from_secs(1_700_000_000).unwrap();
    vec![
        SlaEvent {
            id: 1,
            opened_at: t0,
            resolved_at: t0.checked_add(Duration::from_secs(90).unwrap()).unwrap(),
            sla: Duration::from_secs(120).unwrap(),
            adjustment: Duration::from_micros(500_001),
            slack: Some(Duration::from_micros(-1_250_007)),
            milestones: vec![
                Duration::from_secs(30).unwrap(),
                Duration::from_micros(90_000_001),
            ],
        },
        SlaEvent {
            id: 2,
            opened_at: t0.checked_add(Duration::from_secs(10).unwrap()).unwrap(),
            resolved_at: t0.checked_add(Duration::from_secs(200).unwrap()).unwrap(),
            sla: Duration::from_secs(120).unwrap(),
            adjustment: Duration::from_micros(-250_001),
            slack: None,
            milestones: vec![Duration::from_secs(60).unwrap()],
        },
        SlaEvent {
            id: 3,
            opened_at: t0.checked_add(Duration::from_secs(50).unwrap()).unwrap(),
            resolved_at: t0.checked_add(Duration::from_secs(50).unwrap()).unwrap(),
            sla: Duration::from_secs(60).unwrap(),
            adjustment: Duration::ZERO,
            slack: Some(Duration::from_micros(1)),
            milestones: Vec::new(),
        },
        SlaEvent {
            id: 4,
            opened_at: t0.checked_add(Duration::from_secs(300).unwrap()).unwrap(),
            resolved_at: t0.checked_add(Duration::from_secs(600).unwrap()).unwrap(),
            sla: Duration::from_secs(180).unwrap(),
            adjustment: Duration::from_micros(250_000),
            slack: Some(Duration::from_secs(-60).unwrap()),
            milestones: vec![
                Duration::from_secs(-5).unwrap(),
                Duration::from_secs(180).unwrap(),
            ],
        },
    ]
}

pub(crate) fn duration<D: ConformanceTarget>(driver: &D, outcomes: &mut Vec<TckOutcome>) {
    let rows = tck_sla_events();
    let cap = CapabilityTag::DurationColumn;

    // 1. Round-trip + ordering by signed microsecond Duration (negative, zero, positive) + both frontends.
    let plan_ord_c = SlaEvent::plan()
        .query(|e| e.adjustment >= Duration::from_micros(-250_001))
        .order_by(|e| (e.adjustment, e.id));
    let plan_ord_q = SlaEvent::plan()
        .query(q!(|e| e.adjustment >= Duration::from_micros(-250_001)))
        .order_by(q!(|e| (e.adjustment, e.id)));
    assert_eq!(
        eval_unfused_rows(None, &plan_ord_c, &rows).unwrap(),
        eval_unfused_rows(None, &plan_ord_q, &rows).unwrap(),
    );
    check_rows(
        driver,
        outcomes,
        &rows,
        "duration_order_unadorned",
        cap,
        plan_ord_c,
    );
    check_rows(
        driver,
        outcomes,
        &rows,
        "duration_order_explicit",
        cap,
        plan_ord_q,
    );

    // 2. Checked Duration +/- Duration and unary -Duration + Timestamp - Timestamp > Duration
    //    and Timestamp + Duration < Timestamp across both frontends.
    let grace = Duration::from_secs(30).unwrap();
    let plan_arith_c = SlaEvent::plan()
        .query(move |e| {
            (e.resolved_at - e.opened_at > e.sla)
                || (e.opened_at + e.sla < e.resolved_at + grace)
                || (-e.adjustment > Duration::ZERO)
        })
        .order_by(|e| e.id)
        .select(|e| {
            (
                e.id,
                e.resolved_at - e.opened_at,
                e.sla + e.adjustment,
                e.opened_at + e.sla,
                e.resolved_at - e.sla,
            )
        });
    let plan_arith_q = SlaEvent::plan()
        .query(q!(|e| {
            (e.resolved_at - e.opened_at > e.sla)
                || (e.opened_at + e.sla < e.resolved_at + grace)
                || (-e.adjustment > Duration::ZERO)
        }))
        .order_by(q!(|e| e.id))
        .select(q!(|e| (
            e.id,
            e.resolved_at - e.opened_at,
            e.sla + e.adjustment,
            e.opened_at + e.sla,
            e.resolved_at - e.sla,
        )));
    assert_eq!(
        eval_unfused_projected(None, &plan_arith_c, &rows).unwrap(),
        eval_unfused_projected(None, &plan_arith_q, &rows).unwrap(),
    );
    check_projected(
        driver,
        outcomes,
        &rows,
        "duration_temporal_arith_unadorned",
        cap,
        &plan_arith_c,
        OrderState::TotalOrder,
    );
    check_projected(
        driver,
        outcomes,
        &rows,
        "duration_temporal_arith_explicit",
        cap,
        &plan_arith_q,
        OrderState::TotalOrder,
    );

    // 3. Duration aggregates: group_by Duration key + sum + min + max (including negative/micros).
    let plan_group = SlaEvent::plan()
        .group_by(|e| e.sla)
        .select(|g| {
            (
                g.key(),
                g.adjustment.sum(),
                g.adjustment.min(),
                g.adjustment.max(),
            )
        })
        .order_by(|r| r.0);
    check_projected(
        driver,
        outcomes,
        &rows,
        "duration_group_by_sum_min_max",
        cap,
        &plan_group,
        OrderState::TotalOrder,
    );

    // 4. Whole-query associative checked Duration sum (including [i64::MAX, 1, -1] cancellation).
    let extreme = vec![
        SlaEvent {
            adjustment: Duration::from_micros(i64::MAX),
            ..rows[0].clone()
        },
        SlaEvent {
            id: 2,
            adjustment: Duration::from_micros(1),
            ..rows[0].clone()
        },
        SlaEvent {
            id: 3,
            adjustment: Duration::from_micros(-1),
            ..rows[0].clone()
        },
    ];
    let sum_q = SlaEvent::plan().sum(|e| e.adjustment);
    let (sum_tpl, sum_params) = lower_to_physical(None, sum_q.plan(), Fetch::All).unwrap();
    let expected_sum = eval_unfused_aggregate(None, sum_q.plan(), &extreme).unwrap();
    assert_eq!(expected_sum, vec![Scalar::Duration(i64::MAX)]);
    outcomes.push(
        match driver.execute_aggregate(&extreme, &sum_tpl, &sum_params) {
            Ok(actual) if actual == expected_sum => TckOutcome::Verified(cap),
            Err(e) if e.is_refusal() => TckOutcome::Unsupported(cap),
            other => TckOutcome::Failed {
                case_name: "duration_associative_sum",
                capability: cap,
                reason: format!("expected {expected_sum:?}, got {other:?}"),
            },
        },
    );

    // 5. Checked Duration overflow fails with ArithmeticOverflow.
    let overflow_rows = vec![SlaEvent {
        adjustment: Duration::from_micros(i64::MAX),
        ..rows[0].clone()
    }];
    let ov_plan = SlaEvent::plan().select(|e| e.adjustment + Duration::from_micros(1));
    check_projected_error(
        driver,
        outcomes,
        &overflow_rows,
        "duration_add_overflow",
        cap,
        &ov_plan,
        EvalError::ArithmeticOverflow,
    );

    // 6. Vec<Duration> array column membership.
    let arr_plan = SlaEvent::plan()
        .query(|e| {
            e.milestones.contains(Duration::from_secs(60).unwrap())
                || e.milestones.any(|d| d < Duration::ZERO)
        })
        .order_by(|e| e.id);
    check_rows(
        driver,
        outcomes,
        &rows,
        "duration_array_column",
        cap,
        arr_plan,
    );
}
