use linqr::prelude::*;

#[derive(Queryable)]
struct Reading {
    id: u64,
    visible: bool,
    value: f64,
}

#[test]
fn decisions_apply_to_final_rows_even_when_projected_values_are_equal() {
    let rows = vec![
        Reading {
            id: 1,
            visible: false,
            value: f64::NAN,
        },
        Reading {
            id: 2,
            visible: true,
            value: f64::NAN,
        },
        Reading {
            id: 3,
            visible: true,
            value: f64::NAN,
        },
    ];

    assert!(rows.query(|r| r.value > 0.0).at_least(0).unwrap());
    assert!(!rows.query(|r| r.id == 0u64).exactly(1).unwrap());
    assert!(rows.query(q!(|r| r.visible)).take(1).exactly(1).unwrap());
    assert!(!rows.take(1).query(|r| r.visible).exactly(1).unwrap());
    assert!(rows.take(2).query(|r| r.visible).exactly(1).unwrap());
    assert!(
        !rows
            .query(|r| r.visible)
            .select(|r| r.visible)
            .exactly(1)
            .unwrap()
    );
    assert_eq!(
        rows.query(|r| r.visible)
            .select(q!(|r| r.value))
            .at_least(2),
        Err(EvalError::NonFiniteFloat)
    );
    assert!(!rows.query(|r| r.visible).at_least(usize::MAX).unwrap());
}

#[test]
fn cardinality_checks_only_the_projected_rows_it_consumes() {
    let rows = vec![0_i64, i64::MAX];
    let direct = i64::plan().select(|n| *n + 1);
    let grouped = i64::plan()
        .group_by(|n| *n)
        .select(|g| g.key())
        .order_by(|n| *n)
        .select(q!(|n| *n + 1));

    for plan in [direct, grouped] {
        assert_eq!(plan.on(&rows).count(), Err(EvalError::ArithmeticOverflow));
        assert_eq!(plan.on(&rows).exists(), Ok(true));
        assert_eq!(
            plan.on(&rows).exactly(1),
            Err(EvalError::ArithmeticOverflow)
        );
        assert_eq!(plan.on(&rows).at_least(1), Ok(true));
        assert_eq!(plan.on(&rows).at_least(0), Ok(true));
    }
    assert_eq!(
        vec![i64::MAX].select(|n| *n + 1).exists(),
        Err(EvalError::ArithmeticOverflow)
    );
}

#[test]
fn a_completed_probe_never_reads_a_later_failure() {
    let mut rows: Vec<_> = (0..130)
        .map(|id| Reading {
            id,
            visible: true,
            value: 1.0,
        })
        .collect();
    rows.last_mut().unwrap().value = f64::NAN;
    assert_eq!(rows.query(q!(|r| r.value > 0.0)).at_least(2), Ok(true));
    assert_eq!(rows.query(|r| r.value > 0.0).exactly(1), Ok(false));
    assert_eq!(
        rows.query(|r| r.value > 0.0).at_least(130),
        Err(EvalError::NonFiniteFloat)
    );
}
