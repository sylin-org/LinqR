//! Column types beyond `bool`, `u64`, `i64`, `String` and enums, in memory and in both frontends.

use linqr::prelude::*;
use std::collections::BTreeMap;

#[derive(Queryable)]
struct Sample {
    id: u64,
    level: i8,
    port: u16,
    delta: Option<i32>,
    grade: char,
    key: Vec<u8>,
    weight: f64,
    gain: f32,
    drift: Option<f64>,
}

fn sample(id: u64, level: i8, port: u16, delta: Option<i32>, grade: char, key: &[u8], weight: f64, gain: f32, drift: Option<f64>) -> Sample {
    Sample { id, level, port, delta, grade, key: key.to_vec(), weight, gain, drift }
}

fn seed() -> Vec<Sample> {
    vec![
        sample(1, -128, 80, None, 'b', b"\x00", 0.5, 0.1, None),
        sample(2, 127, 65535, Some(-7), 'a', b"", -0.0, 2.5, Some(1.5)),
        sample(3, 0, 443, Some(i32::MAX), '\u{e9}', b"\x00\x01", 0.0, -1.0, Some(-4.0)),
        sample(4, 5, 8080, Some(0), 'b', b"\xff", 1e300, 2.5, None),
    ]
}

fn ids(rows: &[&Sample]) -> Vec<u64> {
    rows.iter().map(|s| s.id).collect()
}

#[test]
fn integer_widths_compare_as_numbers_in_both_frontends() {
    let rows = seed();
    let floor: u16 = 443;

    let by_closure: Vec<&Sample> = rows.query(|s| s.level < 0 || s.port > floor).order_by(|s| (s.port, SortDir::Desc)).into();
    let by_macro: Vec<&Sample> = rows.query(q!(|s| s.level < 0 || s.port > floor)).order_by(q!(|s| (s.port, SortDir::Desc))).into();
    assert_eq!(ids(&by_closure), [2, 4, 1]);
    assert_eq!(ids(&by_macro), ids(&by_closure));

    let limits: Vec<&Sample> = rows.query(|s| s.level == i8::MIN || s.port == u16::MAX || s.delta == Some(i32::MAX)).into();
    assert_eq!(ids(&limits), [1, 2, 3]);
    let unset: Vec<&Sample> = rows.query(q!(|s| s.delta.is_none() || s.delta == Some(0))).into();
    assert_eq!(ids(&unset), [1, 4]);

    let ports: Vec<(u64, u16, Option<i32>)> = rows.order_by(|s| s.level).select(|s| (s.id, s.port, s.delta)).into();
    assert_eq!(ports, [(1, 80, None), (3, 443, Some(i32::MAX)), (4, 8080, Some(0)), (2, 65535, Some(-7))]);
}

#[test]
fn chars_and_bytes_have_equality_and_a_sort_order() {
    let rows = seed();

    let b: Vec<&Sample> = rows.query(|s| s.grade == 'b').into();
    assert_eq!(ids(&b), [1, 4]);
    let by_grade: Vec<&Sample> = rows.order_by(|s| (s.grade, s.id)).into();
    assert_eq!(ids(&by_grade), [2, 1, 4, 3], "code point order: 'a' < 'b' < 'é'");
    let accented: Vec<&Sample> = rows.query(q!(|s| s.grade == '\u{e9}')).into();
    assert_eq!(ids(&accented), [3]);

    let wanted = vec![0u8, 1];
    let exact: Vec<&Sample> = rows.query(|s| s.key == b"\x00" || s.key == wanted.as_slice()).into();
    assert_eq!(ids(&exact), [1, 3]);
    let empty: Vec<&Sample> = rows.query(q!(|s| s.key == b"")).into();
    assert_eq!(ids(&empty), [2]);
    let by_key: Vec<&Sample> = rows.order_by(|s| s.key).into();
    assert_eq!(ids(&by_key), [2, 1, 3, 4], "byte-wise, a prefix first");
    let keys: Vec<Vec<u8>> = rows.query(|s| s.id >= 3).order_by(|s| s.id).select(|s| s.key).into();
    assert_eq!(keys, [vec![0u8, 1], vec![255u8]]);
}

#[test]
fn floats_compare_by_value_and_negative_zero_is_zero() {
    let rows = seed();
    let cut = 0.25;

    let above: Vec<&Sample> = rows.query(|s| s.weight > cut).order_by(|s| (s.weight, SortDir::Desc)).into();
    let above_q: Vec<&Sample> = rows.query(q!(|s| s.weight > cut)).order_by(q!(|s| (s.weight, SortDir::Desc))).into();
    assert_eq!(ids(&above), [4, 1]);
    assert_eq!(ids(&above_q), ids(&above));

    let zero: Vec<&Sample> = rows.query(|s| s.weight == 0.0).into();
    assert_eq!(ids(&zero), [2, 3], "-0.0 and 0.0 are one value");
    let not_positive: Vec<&Sample> = rows.query(|s| s.weight <= 0.0 && s.gain >= 2.5f32).into();
    assert_eq!(ids(&not_positive), [2]);
    let drifting: Vec<&Sample> = rows.query(|s| s.drift == Some(1.5) || s.drift.is_none()).into();
    assert_eq!(ids(&drifting), [1, 2, 4]);

    // The two zeros tie, and the tie is broken by the next key.
    let by_weight: Vec<&Sample> = rows.order_by(|s| (s.weight, (s.id, SortDir::Desc))).into();
    assert_eq!(ids(&by_weight), [3, 2, 1, 4]);
    let gains: Vec<f32> = rows.order_by(|s| s.id).select(|s| s.gain).into();
    assert_eq!(gains, [0.1, 2.5, -1.0, 2.5], "an f32 is read back as itself");
}

#[test]
fn groups_and_aggregates_take_the_new_types() {
    let rows = seed();

    let by_grade: Groups<char, &Sample> = rows.group_by(|s| s.grade).into();
    assert_eq!(by_grade.get(&'b').len(), 2);
    // The two zeros are one key.
    let by_weight: Groups<f64, &Sample> = rows.group_by(|s| s.weight).into();
    assert_eq!(by_weight.len(), 3);
    assert_eq!(by_weight.get(&0.0).len(), 2);

    // A sum of a narrow integer is held as `i64`, so it does not overflow at the column's width.
    let levels: BTreeMap<char, (i64, Option<i8>, Option<f64>)> =
        rows.group_by(|s| s.grade).select(|g| (g.key, (g.sum(|s| s.level), g.max(|s| s.level), g.avg(|s| s.port)))).into();
    assert_eq!(levels[&'b'], (-123, Some(5), Some(4080.0)));
    let wide: Vec<i64> = rows.group_by(|s| s.id > 100).select(|g| g.sum(|s| s.delta)).into();
    assert_eq!(wide, [i64::from(i32::MAX) - 7]);

    let weights: Vec<(f32, f64, Option<f64>, Option<f64>)> =
        rows.group_by(|s| s.gain).select(|g| (g.key, g.sum(|s| s.weight), g.avg(|s| s.drift), g.min(|s| s.weight))).into();
    assert_eq!(weights, [(0.1, 0.5, None, Some(0.5)), (2.5, 1e300, Some(1.5), Some(-0.0)), (-1.0, 0.0, Some(-4.0), Some(0.0))]);
}

#[test]
#[should_panic(expected = "NonFiniteFloat")]
fn a_query_that_reads_a_nan_is_an_error() {
    let mut rows = seed();
    rows[1].weight = f64::NAN;
    let _: Vec<&Sample> = rows.query(|s| s.weight > 0.0).into();
}

#[test]
#[should_panic(expected = "NonFiniteFloat")]
fn a_bound_infinity_is_an_error() {
    let rows = seed();
    let ceiling = f64::INFINITY;
    let _: Vec<&Sample> = rows.query(q!(|s| s.weight < ceiling)).into();
}
