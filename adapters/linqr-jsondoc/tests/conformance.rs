//! Certifies the JSON document provider across every capability and mutant
//! and exercises `JsonDoc::new()`, `Db` / `Collection`, `Rows`, `Monitor`,
//! `Permit`, `join` / `left_join` / semi-joins, `page`, and the expression operators.

#[path = "../../../storage/linqr-conformance/tests/support/matrix.rs"]
mod matrix;

use linqr::Decimal;
use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, GuardedError};
use linqr::ir::{ColumnDef, EvalError};
use linqr::prelude::*;
use linqr_conformance::fixture::{LedgerLine, LedgerOrder, Tier};
use linqr_conformance::*;
use linqr_jsondoc::*;
use linqr_store::{StorageError, SyncDriver};

#[test]
fn window_mean_of_extreme_values_stays_finite_and_skips_nulls() {
    use linqr_conformance::fixture::Measurement;
    let rows = [None, Some(f64::MAX), Some(f64::MAX), Some(-f64::MAX)]
        .into_iter()
        .enumerate()
        .map(|(i, drift)| Measurement {
            id: i as u64,
            ratio: 0.0,
            level: 0.0,
            drift,
        })
        .collect::<Vec<_>>();
    let db = JsonDoc::new();
    db.insert(&rows).unwrap();
    let docs = db.collection::<Measurement>();
    let plan = Measurement::plan()
        .window()
        .order_by(|m| m.id)
        .select(|w| (w.id, w.running_avg(w.drift), w.partition().avg(w.drift)))
        .order_by(|r| r.0);
    let means = plan.on(&docs).all().unwrap();
    assert_eq!(means, plan.on(&rows).all().unwrap());
    assert_eq!(means[0].1, None);
    assert_eq!(means[2].1, Some(f64::MAX));
    assert_eq!(
        means[3].1,
        (&docs).order_by(|m| m.id).avg(|m| m.drift).unwrap()
    );
    assert!(
        means
            .iter()
            .all(|r| (r.2.unwrap() / f64::MAX - 1.0 / 3.0).abs() < f64::EPSILON)
    );
}

#[test]
fn integer_window_mean_adds_before_rounding() {
    #[derive(Queryable)]
    struct Sample {
        id: i64,
        value: i64,
    }
    let rows = [
        Sample {
            id: 1,
            value: (1_i64 << 53) + 1,
        },
        Sample {
            id: 2,
            value: -(1_i64 << 53),
        },
    ];
    let db = JsonDoc::new();
    db.insert(&rows).unwrap();
    let table = db.collection::<Sample>();
    let plan = Sample::plan()
        .window()
        .order_by(|s| s.id)
        .select(|w| w.partition().avg(w.value(q!(|s| s.value))));
    assert_eq!(plan.on(&table).all().unwrap(), [Some(0.5), Some(0.5)]);
}

/// The adapter the conformance kit drives via `JsonDoc` and `SyncDriver`.
#[derive(Clone)]
struct JsonDocTarget(JsonDocDb);

impl SplitStoreFixture for JsonDocTarget {
    const NAME: &'static str = "linqr-jsondoc";

    fn seed_split<T: TckEntity>(
        &self,
        slot: usize,
        rows: &[T],
    ) -> Result<
        linqr_store::Dataset<
            '_,
            impl SyncDriver<Explanation = Result<linqr_store::ExecutionPlan, StorageError>>
            + linqr_store::SplitDriver,
            T,
        >,
        StorageError,
    > {
        let name = format!("r{slot}");
        self.0.replace_named(&name, rows)?;
        Ok(self.0.dataset_named(name))
    }
}

#[test]
fn jsondoc_is_certified_and_every_mutant_wrapped_around_it_is_caught() {
    let fixture = JsonDocTarget(JsonDoc::new());
    let report = certify(&fixture).unwrap_or_else(|why| panic!("{why}"));
    let local = certify_local(&fixture, 256).unwrap_or_else(|why| panic!("{why}"));
    assert_eq!(local.local_budget, Some(256));
    assert!(
        local
            .verified_capabilities
            .contains(&CapabilityTag::TextPattern)
    );
    matrix::check(&report);
    let expected: Vec<_> = CapabilityTag::ALL
        .iter()
        .copied()
        .filter(|c| *c != CapabilityTag::TextPattern)
        .collect();
    assert_eq!(
        report.verified_capabilities.into_iter().collect::<Vec<_>>(),
        expected,
        "{:#?}",
        report.outcomes
    );
}

#[test]
fn out_of_domain_documents_return_engine_error_instead_of_panicking() {
    #[derive(linqr::Queryable, Debug)]
    struct NarrowDoc {
        tiny: i8,
        grade: char,
    }

    for bad in [
        serde_json::json!({ "tiny": 300, "grade": "A" }),
        serde_json::json!({ "tiny": 12, "grade": "AB" }),
        serde_json::json!({ "grade": "A" }),
    ] {
        let err = from_document::<NarrowDoc>(&bad).unwrap_err();
        assert!(matches!(err, StorageError::Engine(_)), "{err:?}");
        assert!(err.reason::<linqr::DecodeError>().is_some(), "{err:?}");
    }
}

#[test]
fn an_integer_in_a_float_field_is_read_exactly_or_refused() {
    #[derive(linqr::Queryable, Debug)]
    struct Reading {
        ratio: f64,
    }

    // 2^53 and 2^63 are floats. Their odd neighbours and `u64::MAX` are not.
    for (stored, exact) in [
        (serde_json::json!({ "ratio": 3 }), Some(3.0)),
        (
            serde_json::json!({ "ratio": 9_007_199_254_740_992_i64 }),
            Some(9_007_199_254_740_992.0),
        ),
        (
            serde_json::json!({ "ratio": 9_223_372_036_854_775_808_u64 }),
            Some(9_223_372_036_854_775_808.0),
        ),
        (
            serde_json::json!({ "ratio": 9_007_199_254_740_993_i64 }),
            None,
        ),
        (serde_json::json!({ "ratio": i64::MAX }), None),
        (serde_json::json!({ "ratio": u64::MAX }), None),
    ] {
        match (from_document::<Reading>(&stored), exact) {
            (Ok(row), Some(expected)) => assert_eq!(row.ratio, expected),
            (Err(err), None) => assert!(matches!(err, StorageError::Engine(_)), "{err:?}"),
            (other, _) => panic!("{stored}: {other:?}"),
        }
    }
}

#[guard]
#[derive(Queryable, Clone, Debug, PartialEq)]
struct Item {
    id: u64,
    tenant_id: u64,
    label: String,
    #[guard(class = "pii.secret", veil = "zero")]
    secret: String,
    points: Option<i64>,
    units: u64,
    rate: f64,
}

struct DenySecret;

impl GuardContributor<bool> for DenySecret {
    fn check_column(
        &self,
        column: &ColumnDef,
        _usage: ColumnUsage,
        allow_secret: &bool,
    ) -> AccessDecision {
        if column.note("guard", "class") == Some("pii.secret") && !*allow_secret {
            AccessDecision::Deny("secret denied".into())
        } else {
            AccessDecision::Abstain
        }
    }
}

#[test]
fn jsondoc_db_collection_exec_rows_monitor_row_scope_and_seek()
-> Result<(), Box<dyn std::error::Error>> {
    let items = vec![
        Item {
            id: 1,
            tenant_id: 7,
            label: "Pre_Alpha.rs".into(),
            secret: "s1".into(),
            points: Some(20),
            units: 10,
            rate: 2.0,
        },
        Item {
            id: 2,
            tenant_id: 7,
            label: "line1\nline2.rs".into(),
            secret: "s2".into(),
            points: None,
            units: 4,
            rate: 4.0,
        },
        Item {
            id: 3,
            tenant_id: 7,
            label: "PRE-Beta.TXT".into(),
            secret: "s3".into(),
            points: Some(5),
            units: 2,
            rate: 0.0,
        },
        Item {
            id: 4,
            tenant_id: 9,
            label: "Other.rs".into(),
            secret: "s4".into(),
            points: Some(99),
            units: 1,
            rate: 1.0,
        },
    ];

    let db = JsonDoc::new();
    db.insert(&items)?;
    let col_owned = db.collection::<Item>();
    let col = &col_owned;

    let sync_rows = col.query(|i| i.tenant_id == 7).order_by(|i| i.id).all()?;
    assert_eq!(sync_rows.len(), 3);

    // `.stream()` pull cursor + `Monitor` + exact `output_total`.
    let mut started = Vec::new();
    let mut seen_ids = Vec::new();
    let mut finished = None;
    let mut cursor = col
        .query(|i| i.tenant_id == 7)
        .order_by(|i| i.id)
        .with_total()
        .observe(
            Monitor::new()
                .on_start(|facts| started.push(facts.output_total))
                .on_item(|item: &Item, _| seen_ids.push(item.id))
                .on_finish(|report| finished = Some(report.progress.yielded)),
        )
        .stream();
    assert_eq!(cursor.next()?.map(|r| r.id), Some(1));
    assert_eq!(cursor.total(), Some(3));
    assert_eq!(cursor.next()?.map(|r| r.id), Some(2));
    assert_eq!(cursor.next()?.map(|r| r.id), Some(3));
    assert_eq!(cursor.next()?, None);
    drop(cursor);
    assert_eq!(started, vec![Some(3)]);
    assert_eq!(seen_ids, vec![1, 2, 3]);
    assert_eq!(finished, Some(3));

    // `.scoped(..)` pushes mandatory scope ahead of stage 0 even with `.take(1)`.
    let scoped = col.scoped(|i| i.tenant_id == 9);
    let scoped_ids: Vec<u64> = scoped.take(1).select(|i| i.id).all()?;
    assert_eq!(scoped_ids, vec![4]);

    // `.under(&permit)` enforces column denial and pushes row scope.
    let guard = Guard::allow_unclassified().with(DenySecret);
    let permit = Permit::new(Item::rule(|i| i.tenant_id == 7), guard, false);
    assert!(matches!(
        col.under(&permit).all(),
        Err(GuardedError::Denied(_))
    ));
    let permitted: Vec<(u64, String)> = col
        .under(&permit)
        .query(|i| i.id >= 2)
        .order_by(|i| i.id)
        .select(|i| (i.id, i.label))
        .all()
        .unwrap();
    assert_eq!(
        permitted,
        vec![
            (2, "line1\nline2.rs".to_owned()),
            (3, "PRE-Beta.TXT".to_owned()),
        ]
    );

    // `.page(..)` paginates across ordered pages including `Option<i64>` ordering.
    let page1: SeekPage<Item> = col
        .query(|i| i.tenant_id == 7)
        .order_by(|i| i.points.desc())
        .page(2)
        .run()
        .unwrap();
    assert_eq!(
        page1.items.iter().map(|i| i.id).collect::<Vec<_>>(),
        vec![1, 3]
    );
    let page2: SeekPage<Item> = col
        .query(|i| i.tenant_id == 7)
        .order_by(|i| i.points.desc())
        .page(2)
        .after(page1.next.as_ref())
        .run()
        .unwrap();
    assert_eq!(
        page2.items.iter().map(|i| i.id).collect::<Vec<_>>(),
        vec![2]
    );
    assert!(page2.next.is_none());

    // `.explain()` returns `ExecutionPlan` with rendered JSON pipeline steps.
    let plan = col
        .query(|i| i.tenant_id == 7)
        .order_by(|i| i.id)
        .explain()?;
    assert_eq!(plan.engine, "jsondoc");
    assert!(plan.sorts());

    // `replace` and `clear` mutate the collection.
    db.replace(&items[..1])?;
    assert_eq!(col.count()?, 1);
    db.clear::<Item>();
    assert_eq!(col.count()?, 0);
    Ok(())
}

#[test]
fn jsondoc_supports_the_expression_operators() -> Result<(), StorageError> {
    let items = vec![
        Item {
            id: 1,
            tenant_id: 1,
            label: "Pre_Linq.rs".into(),
            secret: "a".into(),
            points: Some(i64::MAX),
            units: 10,
            rate: 2.0,
        },
        Item {
            id: 2,
            tenant_id: 1,
            label: "multi\nline.rs".into(),
            secret: "b".into(),
            points: Some(1),
            units: 5,
            rate: 4.0,
        },
        Item {
            id: 3,
            tenant_id: 1,
            label: "PRE-FIX".into(),
            secret: "c".into(),
            points: Some(-1),
            units: 2,
            rate: 0.0,
        },
        Item {
            id: 4,
            tenant_id: 2,
            label: "HeLLo".into(),
            secret: "d".into(),
            points: None,
            units: u64::MAX,
            rate: 1.0,
        },
    ];

    let db = JsonDoc::new();
    db.insert(&items)?;
    let col_owned = db.collection::<Item>();
    let col = &col_owned;

    // SuffixRegex (`ends_with`) including embedded `\n` and `.` escaping, plus case folding.
    let rs_ids: Vec<u64> = col
        .query(|i| i.label.ends_with(".rs"))
        .order_by(|i| i.id)
        .select(|i| i.id)
        .all()?;
    assert_eq!(rs_ids, vec![1, 2]);

    let pre_ids: Vec<u64> = col
        .query(|i| i.label.istarts_with("pre") && i.label.iends_with("fix"))
        .select(|i| i.id)
        .all()?;
    assert_eq!(pre_ids, vec![3]);

    let folded: Vec<(String, String)> = col
        .query(|i| i.label.ieq("hello"))
        .select(|i| (i.label.to_lowercase(), i.label.to_uppercase()))
        .all()?;
    assert_eq!(folded, vec![("hello".to_owned(), "HELLO".to_owned())]);

    // Checked `u64` and `f64` arithmetic.
    let arith: Vec<(u64, f64)> = col
        .query(|i| i.id <= 2)
        .order_by(|i| i.id)
        .select(|i| (i.units / 3u64, 10.0f64 / i.rate))
        .all()?;
    assert_eq!(arith, vec![(3, 5.0), (1, 2.5)]);

    let div_zero_err = col
        .query(|i| i.id == 3)
        .select(|i| 10.0f64 / i.rate)
        .all()
        .unwrap_err();
    assert!(matches!(
        div_zero_err,
        StorageError::Eval(EvalError::DivisionByZero)
    ));

    let u64_overflow = col
        .query(|i| i.id == 4)
        .select(|i| i.units + 1u64)
        .all()
        .unwrap_err();
    assert!(matches!(
        u64_overflow,
        StorageError::Eval(EvalError::ArithmeticOverflow)
    ));

    // Associative `i64` sum in `$group`: `[i64::MAX, 1, -1]` sums to `i64::MAX`.
    let sums: Vec<(u64, i64)> = col
        .query(|i| i.tenant_id == 1)
        .group_by(|i| i.tenant_id)
        .select(|g| (g.key(), (g.points.unwrap_or(0)).sum()))
        .all()?;
    assert_eq!(sums, vec![(1, i64::MAX)]);
    Ok(())
}

#[test]
fn jsondoc_supports_composite_inner_left_semi_joins_and_refuses_cross_database_joins()
-> Result<(), StorageError> {
    let dec = |s: &str| s.parse::<Decimal>().unwrap();
    let orders_seed = vec![
        LedgerOrder {
            id: 1,
            tenant_id: 7,
            region: "NA".into(),
            customer: "Acme".into(),
            tier: Tier::Vip,
            tax_rate: dec("0.08"),
            credit: None,
        },
        LedgerOrder {
            id: 2,
            tenant_id: 7,
            region: "NA".into(),
            customer: "Beta".into(),
            tier: Tier::Standard,
            tax_rate: dec("0.08"),
            credit: Some(dec("5.00")),
        },
        LedgerOrder {
            id: 3,
            tenant_id: 9,
            region: "EU".into(),
            customer: "Other".into(),
            tier: Tier::Vip,
            tax_rate: dec("0.20"),
            credit: None,
        },
    ];
    let lines_seed = vec![
        LedgerLine {
            id: 10,
            order_id: 1,
            line_no: 1,
            sku: "GPU-1".into(),
            qty: dec("2"),
            unit_price: dec("199.95"),
            rebate: None,
        },
        LedgerLine {
            id: 11,
            order_id: 1,
            line_no: 2,
            sku: "NIC-1".into(),
            qty: dec("1"),
            unit_price: dec("50.10"),
            rebate: None,
        },
        LedgerLine {
            id: 12,
            order_id: 3,
            line_no: 1,
            sku: "GPU-1".into(),
            qty: dec("10"),
            unit_price: dec("199.95"),
            rebate: None,
        },
    ];

    let db = JsonDoc::new();
    db.insert(&orders_seed)?;
    db.insert(&lines_seed)?;
    let orders = db.collection::<LedgerOrder>();
    let lines = db.collection::<LedgerLine>();
    let tenant_owned = orders.scoped(|o| o.tenant_id == 7);
    let tenant = &tenant_owned;

    // Semi-joins `.with` and `.without`
    let has_ids: Vec<u64> = tenant
        .with(lines.on(|o, l| o.id == l.order_id))
        .order_by(|o| o.id)
        .select(|o| o.id)
        .all()?;
    assert_eq!(has_ids, [1]);

    let lacks_ids: Vec<u64> = tenant
        .without(lines.on(|o, l| o.id == l.order_id))
        .order_by(|o| o.id)
        .select(|o| o.id)
        .all()?;
    assert_eq!(lacks_ids, [2]);

    // Joined `.sum`, `.count`, `.exists`, and `.select(..).group_by(..)`
    let sum: Decimal = tenant
        .join(lines.on(|o, l| o.id == l.order_id))
        .sum(|_, l| l.unit_price * l.qty)?;
    assert_eq!(sum, dec("450"));

    assert_eq!(tenant.join(lines.on(|o, l| o.id == l.order_id)).count()?, 2);
    assert!(tenant.join(lines.on(|o, l| o.id == l.order_id)).exists()?);

    let rollup: Vec<(String, u64, Decimal)> = tenant
        .join(lines.on(|o, l| o.id == l.order_id))
        .select(|o, l| (o.region, l.unit_price * l.qty))
        .group_by(|r| r.0)
        .select(|g| (g.key(), g.count(), g.1.sum()))
        .order_by(|g| g.0)
        .all()?;
    assert_eq!(rollup, vec![("NA".to_owned(), 2, dec("450"))]);

    // Filtered right branch + `.left_join(..)`
    let left_rows: Vec<(u64, Option<String>)> = tenant
        .left_join(
            lines
                .query(|l| l.line_no >= 1)
                .on(|o, l| o.id == l.order_id),
        )
        .select(|o, l| (o.id, l.sku))
        .order_by(|r| (r.0, r.1))
        .all()?;
    assert_eq!(
        left_rows,
        vec![
            (1, Some("GPU-1".to_owned())),
            (1, Some("NIC-1".to_owned())),
            (2, None),
        ]
    );

    // Cross-database join is refused cleanly.
    let other_db = JsonDoc::new();
    other_db.insert(&lines_seed)?;
    let other_lines = other_db.collection::<LedgerLine>();
    let err = tenant
        .join(other_lines.on(|o, l| o.id == l.order_id))
        .count()
        .unwrap_err();
    assert!(matches!(err, StorageError::Unsupported(_)), "{err:?}");
    assert_eq!(
        err.reason::<JsonDocRefusal>(),
        Some(&JsonDocRefusal::DifferentDatabase)
    );
    Ok(())
}
