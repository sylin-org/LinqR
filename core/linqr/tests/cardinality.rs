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
    assert!(!rows.query(|r| r.id == 0u64).is_unique().unwrap());
    assert!(rows.query(q!(|r| r.visible)).take(1).is_unique().unwrap());
    assert!(!rows.take(1).query(|r| r.visible).is_unique().unwrap());
    assert!(rows.take(2).query(|r| r.visible).is_unique().unwrap());
    assert!(!rows.query(|r| r.visible).select(|r| r.visible).is_unique().unwrap());
    assert!(rows
        .query(|r| r.visible)
        .select(q!(|r| r.value))
        .at_least(2).unwrap());
    assert!(!rows.query(|r| r.visible).at_least(usize::MAX).unwrap());
}

#[test]
fn an_upstream_checked_filter_can_still_fail_after_the_probe_is_full() {
    let mut rows: Vec<_> = (0..130)
        .map(|id| Reading {
            id,
            visible: true,
            value: 1.0,
        })
        .collect();
    rows.last_mut().unwrap().value = f64::NAN;
    assert_eq!(rows.query(q!(|r| r.value > 0.0)).at_least(2), Err(EvalError::NonFiniteFloat));
}
