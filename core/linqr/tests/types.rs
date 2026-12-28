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

#[allow(clippy::too_many_arguments)]
fn sample(
    id: u64,
    level: i8,
    port: u16,
    delta: Option<i32>,
    grade: char,
    key: &[u8],
    weight: f64,
    gain: f32,
    drift: Option<f64>,
) -> Sample {
    Sample {
        id,
        level,
        port,
        delta,
        grade,
        key: key.to_vec(),
        weight,
        gain,
        drift,
    }
}

fn seed() -> Vec<Sample> {
    vec![
        sample(1, -128, 80, None, 'b', b"\x00", 0.5, 0.1, None),
        sample(2, 127, 65535, Some(-7), 'a', b"", -0.0, 2.5, Some(1.5)),
        sample(
            3,
            0,
            443,
            Some(i32::MAX),
            '\u{e9}',
            b"\x00\x01",
            0.0,
            -1.0,
            Some(-4.0),
        ),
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

    let by_closure: Vec<&Sample> = rows
        .query(|s| s.level < 0 || s.port > floor)
        .order_by(|s| (s.port, SortDir::Desc))
        .collect()
        .unwrap();
    let by_macro: Vec<&Sample> = rows
        .query(q!(|s| s.level < 0 || s.port > floor))
        .order_by(q!(|s| (s.port, SortDir::Desc)))
        .collect()
        .unwrap();
    assert_eq!(ids(&by_closure), [2, 4, 1]);
    assert_eq!(ids(&by_macro), ids(&by_closure));

    let limits: Vec<&Sample> = rows
        .query(|s| s.level == i8::MIN || s.port == u16::MAX || s.delta == Some(i32::MAX))
        .collect()
        .unwrap();
    assert_eq!(ids(&limits), [1, 2, 3]);
    let unset: Vec<&Sample> = rows
        .query(q!(|s| s.delta.is_none() || s.delta == Some(0)))
        .collect()
        .unwrap();
    assert_eq!(ids(&unset), [1, 4]);

    let ports: Vec<(u64, u16, Option<i32>)> = rows
        .order_by(|s| s.level)
        .select(|s| (s.id, s.port, s.delta))
        .collect()
        .unwrap();
    assert_eq!(
        ports,
        [
            (1, 80, None),
            (3, 443, Some(i32::MAX)),
            (4, 8080, Some(0)),
            (2, 65535, Some(-7))
        ]
    );
}

#[test]
fn chars_and_bytes_have_equality_and_a_sort_order() {
    let rows = seed();

    let b: Vec<&Sample> = rows.query(|s| s.grade == 'b').collect().unwrap();
    assert_eq!(ids(&b), [1, 4]);
    let by_grade: Vec<&Sample> = rows.order_by(|s| (s.grade, s.id)).collect().unwrap();
    assert_eq!(
        ids(&by_grade),
        [2, 1, 4, 3],
        "code point order: 'a' < 'b' < 'é'"
    );
    let accented: Vec<&Sample> = rows.query(q!(|s| s.grade == '\u{e9}')).collect().unwrap();
    assert_eq!(ids(&accented), [3]);

    let wanted = vec![0u8, 1];
    let exact: Vec<&Sample> = rows
        .query(|s| s.key == b"\x00" || s.key == wanted.as_slice())
        .collect()
        .unwrap();
    assert_eq!(ids(&exact), [1, 3]);
    let empty: Vec<&Sample> = rows.query(q!(|s| s.key == b"")).collect().unwrap();
    assert_eq!(ids(&empty), [2]);
    let by_key: Vec<&Sample> = rows.order_by(|s| s.key).collect().unwrap();
    assert_eq!(ids(&by_key), [2, 1, 3, 4], "byte-wise, a prefix first");
    let keys: Vec<Vec<u8>> = rows
        .query(|s| s.id >= 3)
        .order_by(|s| s.id)
        .select(|s| s.key)
        .collect()
        .unwrap();
    assert_eq!(keys, [vec![0u8, 1], vec![255u8]]);
}

#[test]
fn f32_decoding_requires_an_exact_widened_value() {
    use linqr::{ColumnType, ir::Real};

    for n in [
        0.0_f32,
        -0.0,
        0.1,
        f32::from_bits(1),
        f32::MAX,
        16_777_218.0,
    ] {
        let scalar = Scalar::F64(Real(f64::from(n)));
        assert_eq!(f32::try_from_scalar(scalar).unwrap().to_bits(), n.to_bits());
    }
    for n in [
        0.1_f64,
        16_777_217.0,
        f64::MIN_POSITIVE,
        f64::MAX,
        f64::INFINITY,
        f64::NAN,
    ] {
        assert!(f32::try_from_scalar(Scalar::F64(Real(n))).is_err(), "{n}");
    }
}

#[test]
fn floats_compare_by_value_and_negative_zero_is_zero() {
    let rows = seed();
    let cut = 0.25;

    let above: Vec<&Sample> = rows
        .query(|s| s.weight > cut)
        .order_by(|s| (s.weight, SortDir::Desc))
        .collect()
        .unwrap();
    let above_q: Vec<&Sample> = rows
        .query(q!(|s| s.weight > cut))
        .order_by(q!(|s| (s.weight, SortDir::Desc)))
        .collect()
        .unwrap();
    assert_eq!(ids(&above), [4, 1]);
    assert_eq!(ids(&above_q), ids(&above));

    let zero: Vec<&Sample> = rows.query(|s| s.weight == 0.0).collect().unwrap();
    assert_eq!(ids(&zero), [2, 3], "-0.0 and 0.0 are one value");
    let not_positive: Vec<&Sample> = rows
        .query(|s| s.weight <= 0.0 && s.gain >= 2.5f32)
        .collect()
        .unwrap();
    assert_eq!(ids(&not_positive), [2]);
    let drifting: Vec<&Sample> = rows
        .query(|s| s.drift == Some(1.5) || s.drift.is_none())
        .collect()
        .unwrap();
    assert_eq!(ids(&drifting), [1, 2, 4]);

    // The two zeros tie, and the tie is broken by the next key.
    let by_weight: Vec<&Sample> = rows
        .order_by(|s| (s.weight, (s.id, SortDir::Desc)))
        .collect()
        .unwrap();
    assert_eq!(ids(&by_weight), [3, 2, 1, 4]);
    let gains: Vec<f32> = rows
        .order_by(|s| s.id)
        .select(|s| s.gain)
        .collect()
        .unwrap();
    assert_eq!(
        gains,
        [0.1, 2.5, -1.0, 2.5],
        "an f32 is read back as itself"
    );
}

#[test]
fn groups_and_aggregates_take_the_new_types() {
    let rows = seed();

    let by_grade: Groups<char, &Sample> = rows.group_by(|s| s.grade).collect().unwrap();
    assert_eq!(by_grade.get(&'b').len(), 2);
    // The two zeros are one key.
    let by_weight: Groups<f64, &Sample> = rows.group_by(|s| s.weight).collect().unwrap();
    assert_eq!(by_weight.len(), 3);
    assert_eq!(by_weight.get(&0.0).len(), 2);

    // A sum of a narrow integer is held as `i64`, so it does not overflow at the column's width.
    let levels: BTreeMap<char, (i64, Option<i8>, Option<f64>)> = rows
        .group_by(|s| s.grade)
        .select(|g| (g.key(), (g.level.sum(), g.level.max(), g.port.avg())))
        .collect()
        .unwrap();
    assert_eq!(levels[&'b'], (-123, Some(5), Some(4080.0)));
    let wide: Vec<i64> = rows
        .group_by(|s| s.id > 100)
        .select(|g| g.delta.sum())
        .collect()
        .unwrap();
    assert_eq!(wide, [i64::from(i32::MAX) - 7]);

    let weights: Vec<(f32, f64, Option<f64>, Option<f64>)> = rows
        .group_by(|s| s.gain)
        .select(|g| (g.key(), g.weight.sum(), g.drift.avg(), g.weight.min()))
        .collect()
        .unwrap();
    assert_eq!(
        weights,
        [
            (0.1, 0.5, None, Some(0.5)),
            (2.5, 1e300, Some(1.5), Some(-0.0)),
            (-1.0, 0.0, Some(-4.0), Some(0.0))
        ]
    );
}

#[test]
fn a_query_that_reads_a_nan_is_an_error() {
    let mut rows = seed();
    rows[1].weight = f64::NAN;
    assert!(matches!(
        rows.query(|s| s.weight > 0.0).all(),
        Err(EvalError::NonFiniteFloat)
    ));
}

#[test]
fn a_bound_infinity_is_an_error() {
    let rows = seed();
    let ceiling = f64::INFINITY;
    assert!(matches!(
        rows.query(q!(|s| s.weight < ceiling)).all(),
        Err(EvalError::NonFiniteFloat)
    ));
}

#[derive(Queryable)]
struct Visit {
    id: u64,
    at: Timestamp,
    day: Date,
    session: Uuid,
    left: Option<Timestamp>,
}

fn visits() -> Vec<Visit> {
    let day = |y, m, d| Date::from_ymd(y, m, d).unwrap();
    let visit = |id, micros, day, session, left: Option<i64>| Visit {
        id,
        at: Timestamp::from_micros(micros),
        day,
        session: Uuid::from_u128(session),
        left: left.map(Timestamp::from_micros),
    };
    vec![
        visit(1, 1_700_000_000_000_001, day(2023, 11, 14), 7, None),
        visit(2, -1, day(1969, 12, 31), u128::MAX, Some(0)),
        visit(
            3,
            1_700_000_000_000_000,
            day(2024, 2, 29),
            1 << 120,
            Some(1_700_000_000_500_000),
        ),
        visit(4, 0, day(1970, 1, 1), 7, None),
    ]
}

#[test]
fn the_value_types_are_plain_values() {
    // A date is a day count with a calendar view; there is no 2023-02-29.
    let leap = Date::from_ymd(2024, 2, 29).unwrap();
    assert_eq!(leap.ymd(), (2024, 2, 29));
    assert_eq!(leap.to_string(), "2024-02-29");
    // A year outside 0000 to 9999 carries its sign and at least four digits.
    let written = |y| Date::from_ymd(y, 1, 1).unwrap().to_string();
    assert_eq!(
        [0, 1, 9999, -1, -44, -10_000, 10_000, 275_760].map(written),
        [
            "0000-01-01",
            "0001-01-01",
            "9999-01-01",
            "-0001-01-01",
            "-0044-01-01",
            "-10000-01-01",
            "+10000-01-01",
            "+275760-01-01"
        ]
    );
    assert_eq!(
        Date::from_ymd(-1, 12, 31)
            .unwrap()
            .start()
            .unwrap()
            .to_string(),
        "-0001-12-31T00:00:00.000000Z"
    );
    assert_eq!(Date::from_ymd(1970, 1, 1), Some(Date::from_days(0)));
    assert_eq!(Date::from_ymd(1969, 12, 31).map(Date::days), Some(-1));
    assert_eq!(Date::from_ymd(2023, 2, 29), None);
    assert_eq!(Date::from_ymd(2023, 13, 1), None);
    for days in [-800_000, -1, 0, 59, 60, 365, 19_782, 2_932_896] {
        let (y, m, d) = Date::from_days(days).ymd();
        assert_eq!(Date::from_ymd(y, m, d), Some(Date::from_days(days)));
    }

    // An instant is microseconds since the epoch, and knows the UTC day it falls on.
    let t = Timestamp::from_micros(1_700_000_000_123_456);
    assert_eq!(t.to_string(), "2023-11-14T22:13:20.123456Z");
    assert_eq!(
        Timestamp::from_micros(-1).to_string(),
        "1969-12-31T23:59:59.999999Z"
    );
    assert_eq!(Timestamp::from_micros(-1).date(), Date::from_days(-1));
    assert_eq!(
        Timestamp::from_millis(5),
        Some(Timestamp::from_micros(5_000))
    );
    assert_eq!(Timestamp::from_secs(i64::MAX), None);
    assert_eq!(leap.start().unwrap().date(), leap);
    let system = std::time::SystemTime::from(t);
    assert_eq!(Timestamp::try_from(system), Ok(t));
    assert!(
        Timestamp::try_from(system + std::time::Duration::from_nanos(100)).is_err(),
        "finer than a microsecond is refused, not rounded"
    );

    // A UUID is 16 bytes, written the canonical way and ordered as those bytes.
    let u = Uuid::parse_str("01234567-89ab-cdef-0123-456789abcdef").unwrap();
    assert_eq!(u.to_string(), "01234567-89ab-cdef-0123-456789abcdef");
    assert_eq!(Uuid::parse_str("0123456789ABCDEF0123456789abcdef"), Some(u));
    assert_eq!(Uuid::from_bytes(u.to_bytes()), u);
    assert_eq!(
        Uuid::parse_str("01234567-89ab-cdef-0123-456789abcdeg"),
        None
    );
    assert_eq!(
        Uuid::parse_str("01234567+89ab-cdef-0123-456789abcdef"),
        None
    );
    assert!(Uuid::from_u128(1 << 120) > Uuid::from_u128(u128::MAX >> 8));
}

#[test]
fn instants_days_and_uuids_compare_in_both_frontends() {
    let rows = visits();
    let (epoch, since) = (
        Timestamp::EPOCH,
        Timestamp::from_micros(1_700_000_000_000_000),
    );
    let ids = |rows: &[&Visit]| rows.iter().map(|v| v.id).collect::<Vec<_>>();

    let recent: Vec<&Visit> = rows
        .query(|v| v.at > since || v.at < epoch)
        .order_by(|v| (v.at, SortDir::Desc))
        .collect()
        .unwrap();
    let recent_q: Vec<&Visit> = rows
        .query(q!(|v| v.at > since || v.at < epoch))
        .order_by(q!(|v| (v.at, SortDir::Desc)))
        .collect()
        .unwrap();
    assert_eq!(ids(&recent), [1, 2], "one microsecond apart is apart");
    assert_eq!(ids(&recent_q), ids(&recent));

    let first = Date::from_ymd(1970, 1, 1).unwrap();
    let old: Vec<&Visit> = rows
        .query(|v| v.day <= first)
        .order_by(|v| v.day)
        .collect()
        .unwrap();
    assert_eq!(ids(&old), [2, 4]);

    let session = Uuid::from_u128(7);
    let same: Vec<&Visit> = rows.query(|v| v.session == session).collect().unwrap();
    assert_eq!(ids(&same), [1, 4]);
    let by_session: Vec<&Visit> = rows.order_by(|v| (v.session, v.id)).collect().unwrap();
    assert_eq!(ids(&by_session), [1, 4, 3, 2]);

    let open: Vec<&Visit> = rows
        .query(|v| v.left.is_none() || v.left == Some(epoch))
        .collect()
        .unwrap();
    assert_eq!(ids(&open), [1, 2, 4]);

    let per_session: Groups<Uuid, &Visit> = rows.group_by(|v| v.session).collect().unwrap();
    assert_eq!(per_session.get(&session).len(), 2);
    let spans: Vec<(Date, Option<Timestamp>, Option<Timestamp>)> = rows
        .query(|v| v.at >= epoch)
        .group_by(|v| v.day)
        .select(|g| (g.key(), g.at.min(), g.left.max()))
        .collect()
        .unwrap();
    assert_eq!(
        spans[0],
        (
            Date::from_ymd(2023, 11, 14).unwrap(),
            Some(Timestamp::from_micros(1_700_000_000_000_001)),
            None
        )
    );
    assert_eq!(spans.len(), 3);
}

#[test]
fn an_average_is_finite_whenever_its_values_are() {
    let mut rows = seed();
    for (row, weight) in rows
        .iter_mut()
        .zip([f64::MAX, f64::MAX, -f64::MAX, f64::MAX])
    {
        row.weight = weight;
    }
    // The sum of these overflows; their mean does not.
    let high: Vec<Option<f64>> = rows
        .query(|s| s.weight > 0.0)
        .group_by(|s| s.id > 100)
        .select(|g| g.weight.avg())
        .collect()
        .unwrap();
    assert_eq!(high, [Some(f64::MAX)]);
    let mixed: Vec<Option<f64>> = rows
        .group_by(|s| s.id > 100)
        .select(|g| g.weight.avg())
        .collect()
        .unwrap();
    // The fallback is a running mean: finite and within rounding of the true mean, not exact.
    let (got, want) = (mixed[0].unwrap(), f64::MAX / 2.0);
    assert!(
        ((got - want) / want).abs() < 1e-15,
        "{got} is not close to {want}"
    );
    // Where the sum is exact, the result is the plain quotient.
    let plain: Vec<Option<f64>> = seed()
        .group_by(|s| s.id > 100)
        .select(|g| g.port.avg())
        .collect()
        .unwrap();
    assert_eq!(plain, [Some((80.0 + 65535.0 + 443.0 + 8080.0) / 4.0)]);
}

#[test]
fn vectors_compute_exact_distances_enforce_finiteness_and_agree_across_frontends() {
    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct Doc {
        id: u64,
        tenant: u64,
        embedding: Vector<3>,
        backup: Option<Vector<3>>,
    }

    // Non-finite coordinates are refused; -0.0 normalizes to 0.0.
    assert!(Vector::try_new([1.0, f32::NAN, 0.0]).is_err());
    assert!(Vector::try_new([1.0, f32::INFINITY, 0.0]).is_err());
    assert_eq!(Vector::new([-0.0, 1.0, 0.0]), Vector::new([0.0, 1.0, 0.0]));

    let rows = vec![
        Doc {
            id: 1,
            tenant: 7,
            embedding: Vector::new([1.0, 0.0, 0.0]),
            backup: Some(Vector::new([0.0, 1.0, 0.0])),
        },
        Doc {
            id: 2,
            tenant: 7,
            embedding: Vector::new([0.0, 1.0, 0.0]),
            backup: None,
        },
        Doc {
            id: 3,
            tenant: 7,
            embedding: Vector::new([3.0, 4.0, 0.0]),
            backup: Some(Vector::new([1.0, 0.0, 0.0])),
        },
        // Different tenant with a zero-norm vector: must never be reached when pre-filtered to tenant 7.
        Doc {
            id: 4,
            tenant: 9,
            embedding: Vector::new([0.0, 0.0, 0.0]),
            backup: None,
        },
    ];
    let target = Vector::new([1.0, 0.0, 0.0]);

    // 1. Pre-filtered top-2 by L2 distance: closure vs q! agree identically.
    let closure_ids: Vec<u64> = (&rows)
        .query(|d| d.tenant == 7)
        .order_by(|d| d.embedding.l2_distance(&target))
        .take(2)
        .select(|d| d.id)
        .all()
        .unwrap();
    let macro_ids: Vec<u64> = (&rows)
        .query(q!(|d| d.tenant == 7))
        .order_by(q!(|d| d.embedding.l2_distance(&target)))
        .take(2)
        .select(q!(|d| d.id))
        .all()
        .unwrap();
    assert_eq!(closure_ids, vec![1, 2]);
    assert_eq!(macro_ids, closure_ids);

    // 2. Cosine distance & inner product match exact Rust methods; pre-filter skips tenant 9's zero-norm vector.
    let cos_scores: Vec<(u64, f64)> = (&rows)
        .query(|d| d.tenant == 7)
        .order_by(|d| d.id)
        .select(|d| (d.id, d.embedding.cosine_distance(&target)))
        .all()
        .unwrap();
    assert!((cos_scores[0].1 - 0.0).abs() < 1e-12);
    assert!((cos_scores[1].1 - 1.0).abs() < 1e-12);
    assert!((cos_scores[2].1 - (1.0 - 0.6)).abs() < 1e-12);

    let ip_top: Vec<(u64, f64)> = (&rows)
        .query(|d| d.tenant == 7)
        .order_by(|d| d.embedding.inner_product(&target).desc())
        .take(2)
        .select(|d| (d.id, d.embedding.inner_product(&target)))
        .all()
        .unwrap();
    assert_eq!(ip_top, vec![(3, 3.0), (1, 1.0)]);

    // 3. Unfiltered cosine distance hits tenant 9's zero-norm vector -> NonFiniteFloat error!
    let err = (&rows)
        .select(|d| d.embedding.cosine_distance(&target))
        .all()
        .unwrap_err();
    assert_eq!(err, linqr::EvalError::NonFiniteFloat);

    // 4. Optional vector column yields None for missing values and Some(dist) when present.
    let opt_dists: Vec<(u64, Option<f64>)> = (&rows)
        .query(|d| d.tenant == 7)
        .order_by(|d| d.id)
        .select(|d| (d.id, d.backup.l2_distance(&target)))
        .all()
        .unwrap();
    assert_eq!(opt_dists[0].0, 1);
    assert!((opt_dists[0].1.unwrap() - 2.0f64.sqrt()).abs() < 1e-12);
    assert_eq!(opt_dists[1], (2, None));
    assert_eq!(opt_dists[2], (3, Some(0.0)));

    // 5. Vector equality filter (closure and q!).
    let eq_hits: Vec<u64> = (&rows)
        .query(|d| d.embedding == target)
        .select(|d| d.id)
        .all()
        .unwrap();
    let eq_hits_q: Vec<u64> = (&rows)
        .query(q!(|d| d.embedding == target))
        .select(q!(|d| d.id))
        .all()
        .unwrap();
    assert_eq!(eq_hits, vec![1]);
    assert_eq!(eq_hits_q, vec![1]);
}

#[test]
fn midnight_checks_timestamp_range() {
    assert!(Date::from_days(106_751_992).start().is_none());
    assert!(Date::from_days(-106_751_992).start().is_none());
    assert!(Date::from_days(106_751_991).start().is_some());
}
