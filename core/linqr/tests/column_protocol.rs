use linqr::prelude::*;

type TenantId = u64;
type Cents = i64;
type ActiveFlag = bool;
type OptionalLabel = Option<String>;

#[derive(Queryable, Debug, PartialEq)]
struct NestedMeta {
    updated_cents: Cents,
    active: ActiveFlag,
}

#[derive(Queryable, Debug, PartialEq)]
struct AliasedRow {
    id: TenantId,
    amount: Cents,
    enabled: ActiveFlag,
    label: OptionalLabel,
    meta: NestedMeta,
    #[linqr(val)]
    cold_flag: bool,
}

#[test]
fn type_aliases_nested_native_scanners_and_val_bool_not_work_seamlessly() {
    let rows = vec![
        AliasedRow {
            id: 1,
            amount: 500,
            enabled: true,
            label: Some("alpha".into()),
            meta: NestedMeta {
                updated_cents: 120,
                active: true,
            },
            cold_flag: false,
        },
        AliasedRow {
            id: 2,
            amount: 900,
            enabled: true,
            label: None,
            meta: NestedMeta {
                updated_cents: 40,
                active: true,
            },
            cold_flag: true,
        },
        AliasedRow {
            id: 3,
            amount: 750,
            enabled: false,
            label: Some("gamma".into()),
            meta: NestedMeta {
                updated_cents: 200,
                active: false,
            },
            cold_flag: false,
        },
    ];

    let unadorned: Vec<u64> = rows
        .query(|r| r.enabled && !r.cold_flag && r.meta.updated_cents >= 100 && r.amount >= 400)
        .select(|r| r.id)
        .collect()
        .unwrap();
    let explicit: Vec<u64> = rows
        .query(q!(|r| r.enabled
            && !r.cold_flag
            && r.meta.updated_cents >= 100
            && r.amount >= 400))
        .select(q!(|r| r.id))
        .collect()
        .unwrap();
    assert_eq!(unadorned, vec![1]);
    assert_eq!(explicit, vec![1]);
    let nested = AliasedRow::plan().query(|r| r.meta.active && r.enabled && !r.cold_flag);
    let explicit = AliasedRow::plan().query(q!(|r| r.meta.active && r.enabled && !r.cold_flag));
    assert_eq!(nested.describe(), explicit.describe());
    assert_eq!(nested.on(&rows).select(|r| r.id).all().unwrap(), [1]);
}

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq)]
enum Quad {
    A,
    B,
    C,
    D,
}

// Enum cardinalities do not multiply the number of capture probes.
#[derive(Queryable, Debug)]
struct EnumHeavy {
    id: u64,
    q1: Quad,
    q2: Quad,
    q3: Quad,
    flag: bool,
}

fn count_enum_heavy(rows: &Vec<EnumHeavy>) -> usize {
    rows.query(q!(|r| r.flag && r.q1 == Quad::B && r.q3 != Quad::D))
        .count()
        .unwrap()
}

#[test]
fn symbolic_enums_and_native_flags_share_one_predicate() {
    let rows = vec![
        EnumHeavy {
            id: 1,
            q1: Quad::B,
            q2: Quad::A,
            q3: Quad::C,
            flag: true,
        },
        EnumHeavy {
            id: 2,
            q1: Quad::B,
            q2: Quad::A,
            q3: Quad::D,
            flag: true,
        },
    ];
    assert_eq!(
        rows.query(q!(|r| r.flag && r.q1 == Quad::B && r.q3 != Quad::D))
            .count()
            .unwrap(),
        1
    );
    assert_eq!(
        rows.query(|r| r.flag && r.q1 == Quad::B && r.q3 != Quad::D)
            .count()
            .unwrap(),
        1
    );
    assert_eq!(count_enum_heavy(&rows), 1);
}

#[cfg(all(feature = "uuid", feature = "chrono", feature = "time"))]
#[test]
fn ecosystem_value_types_round_trip_and_refuse_unrepresentable_precision() {
    use chrono::{DateTime, NaiveDate, Timelike, Utc};
    use time::{Date as TimeDate, Month, OffsetDateTime, UtcOffset};
    use uuid::Uuid as ExtUuid;

    #[derive(Queryable, Debug, PartialEq)]
    struct ExternalEvent {
        id: ExtUuid,
        chrono_day: NaiveDate,
        chrono_at: DateTime<Utc>,
        time_day: TimeDate,
        time_at: OffsetDateTime,
    }

    let id1 = ExtUuid::from_u128(0x018f_1234_5678_7abc_8def_0000_0000_0001);
    let id2 = ExtUuid::from_u128(0x018f_1234_5678_7abc_8def_0000_0000_0002);
    let c_day = NaiveDate::from_ymd_opt(2026, 5, 1).unwrap();
    let c_at = DateTime::from_timestamp_micros(1_700_000_000_123_456).unwrap();
    let t_day = TimeDate::from_calendar_date(2026, Month::May, 1).unwrap();
    let t_at = OffsetDateTime::from_unix_timestamp_nanos(1_700_000_000_123_456_000).unwrap();

    let events = vec![
        ExternalEvent {
            id: id1,
            chrono_day: c_day,
            chrono_at: c_at,
            time_day: t_day,
            time_at: t_at,
        },
        ExternalEvent {
            id: id2,
            chrono_day: NaiveDate::from_ymd_opt(1969, 12, 31).unwrap(),
            chrono_at: DateTime::from_timestamp_micros(-1).unwrap(),
            time_day: TimeDate::from_calendar_date(1969, Month::December, 31).unwrap(),
            time_at: OffsetDateTime::from_unix_timestamp_nanos(-1_000).unwrap(),
        },
    ];

    // Cross-check date/timestamp encodings against built-in `linqr::Date` / `linqr::Timestamp`.
    assert_eq!(
        c_day.try_to_scalar().unwrap(),
        linqr::Date::from_ymd(2026, 5, 1).unwrap().to_scalar()
    );
    assert_eq!(
        t_day.try_to_scalar().unwrap(),
        linqr::Date::from_ymd(2026, 5, 1).unwrap().to_scalar()
    );

    let u1: Vec<ExtUuid> = events
        .query(|e| e.chrono_day >= c_day && e.chrono_at >= c_at && e.time_at >= t_at)
        .select(|e| e.id)
        .collect()
        .unwrap();
    let u2: Vec<ExtUuid> = events
        .query(q!(|e| e.chrono_day >= c_day
            && e.chrono_at >= c_at
            && e.time_at >= t_at))
        .select(q!(|e| e.id))
        .collect()
        .unwrap();
    assert_eq!(u1, vec![id1]);
    assert_eq!(u2, vec![id1]);

    // Sub-microsecond `chrono::DateTime<Utc>` and non-UTC `time::OffsetDateTime` are refused honestly.
    let sub_micro_chrono = c_at.with_nanosecond(123_456_789).unwrap();
    assert!(sub_micro_chrono.try_to_scalar().is_err());
    let plan = ExternalEvent::plan().query(|e| e.chrono_at >= sub_micro_chrono);
    assert!(matches!(
        linqr::ir::eval_unfused_rows(None, &plan, &events),
        Err(EvalError::InvalidValue(_))
    ));

    let mut invalid = events;
    invalid[1].chrono_at = sub_micro_chrono;
    assert_eq!(invalid.select(|e| e.chrono_at).exists(), Ok(true));
    assert!(matches!(
        invalid.select(|e| e.chrono_at).count(),
        Err(EvalError::InvalidValue(_))
    ));
    assert!(matches!(
        invalid.select(q!(|e| e.chrono_at)).count(),
        Err(EvalError::InvalidValue(_))
    ));
    let events = invalid;

    let non_utc_time = t_at.to_offset(UtcOffset::from_hms(2, 0, 0).unwrap());
    assert!(non_utc_time.try_to_scalar().is_err());
    let plan_tz = ExternalEvent::plan().query(q!(|e| e.time_at == non_utc_time));
    assert!(matches!(
        linqr::ir::eval_unfused_rows(None, &plan_tz, &events),
        Err(EvalError::InvalidValue(_))
    ));
}
