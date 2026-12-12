use linqr::prelude::*;

#[derive(Queryable)]
struct Entry {
    id: u64,
    label: String,
    value: i64,
}

fn entries() -> Vec<Entry> {
    [
        (1, "", i64::MIN),
        (2, "e\u{301}", 2),
        (3, "😀", 3),
        (4, "abcd", i64::MAX),
    ]
    .into_iter()
    .map(|(id, label, value)| Entry {
        id,
        label: label.into(),
        value,
    })
    .collect()
}

#[test]
fn inclusive_ranges_match_in_both_frontends() {
    let rows = entries();
    let (lo, hi) = (2, 3);
    let captured: Vec<u64> = rows
        .query(|p| p.value.between(lo, hi))
        .select(|p| p.id)
        .collect_into().unwrap();
    let explicit: Vec<u64> = rows
        .query(q!(|p| p.value.between(lo, hi)))
        .select(|p| p.id)
        .collect_into().unwrap();
    assert_eq!(captured, [2, 3]);
    assert_eq!(explicit, captured);
    assert_eq!(
        rows.query(|p| p.value.between(i64::MIN, i64::MAX)).count().unwrap(),
        4
    );
    assert_eq!(
        rows.query(q!(|p| p.value.between(i64::MIN, i64::MAX)))
            .count().unwrap(),
        4
    );
    assert_eq!(rows.query(|p| p.value.between(hi, lo)).count().unwrap(), 0);
    assert_eq!(rows.query(q!(|p| p.value.between(hi, lo))).count().unwrap(), 0);
}

#[test]
fn string_methods_match_in_filters_and_projections() {
    let rows = entries();
    let captured: Vec<(usize, usize)> = rows
        .select(|p| (p.label.len(), p.label.chars().count()))
        .collect_into().unwrap();
    let explicit: Vec<(usize, usize)> = rows
        .select(q!(|p| (p.label.len(), p.label.chars().count())))
        .collect_into().unwrap();
    assert_eq!(explicit, [(0, 0), (3, 2), (4, 1), (4, 4)]);
    assert_eq!(captured, explicit);

    let limit = 4usize;
    let captured: Vec<u64> = rows
        .query(|p| p.label.len() >= limit && p.label.chars().count() == 1)
        .select(|p| p.id)
        .collect_into().unwrap();
    let explicit: Vec<u64> = rows
        .query(q!(
            |p| p.label.len() >= limit && p.label.chars().count() == 1
        ))
        .select(|p| p.id)
        .collect_into().unwrap();
    assert_eq!(explicit, [3]);
    assert_eq!(captured, explicit);
    assert_eq!(rows.query(|p| p.label.is_empty()).count().unwrap(), 1);
    assert_eq!(rows.query(q!(|p| p.label.is_empty())).count().unwrap(), 1);
}

#[test]
fn membership_rejects_nonfinite_fields_and_values() {
    use linqr::ir::eval_unfused_rows;

    let probed = f64::plan().query(|p| p.is_in([0.0]));
    assert!(matches!(
        eval_unfused_rows(None, &probed, &[f64::INFINITY]),
        Err(EvalError::NonFiniteFloat)
    ));

    let explicit = f64::plan().query(q!(|p| (*p).is_in([0.0, f64::NAN])));
    assert!(matches!(
        eval_unfused_rows(None, &explicit, &[0.0]),
        Err(EvalError::NonFiniteFloat)
    ));
}
