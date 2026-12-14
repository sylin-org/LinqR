//! Certifies the JSON document provider across every capability and mutant
//! and exercises `JsonDoc::new()`, `Db` / `Collection`, `Exec`, `Rows`, `Monitor`,
//! `Permit`, `inner_join` / `left_join` / semi-joins, `seek_after`, and the expression operators.

use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, GuardedError};
use linqr::ir::{ColumnDef, EvalError};
use linqr::prelude::*;
use linqr::Decimal;
use linqr_conformance::fixture::{LedgerLine, LedgerOrder, Tier};
use linqr_conformance::*;
use linqr_jsondoc::*;
use linqr_store::{decode_rows, PhysicalRequest, PhysicalTemplate, Scalar, StorageError, SyncDriver};
use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

fn noop_waker() -> Waker {
    fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(std::ptr::null(), &VTABLE)
    }
    fn noop(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
    unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
}

fn block_on_ready<F: IntoFuture>(fut: F) -> F::Output {
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    let mut pinned = Box::pin(fut.into_future());
    match Pin::as_mut(&mut pinned).poll(&mut cx) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("sync JsonDoc future did not resolve immediately"),
    }
}

/// The adapter the conformance kit drives via `JsonDoc` and `SyncDriver`.
#[derive(Clone)]
struct JsonDocTarget;

impl ConformanceTarget for JsonDocTarget {
    const NAME: &'static str = "linqr-jsondoc";

    fn execute_rows<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<T>, StorageError> {
        let db = JsonDoc::new();
        db.insert_named("t0", seed)?;
        let relations = [String::from("t0")];
        let rows = db.query_rows_sync(PhysicalRequest {
            template: tpl.clone(),
            params: params.to_vec(),
            relations: &relations,
            exact_output_total: false,
        })?;
        decode_rows(rows)
    }

    fn execute_count<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<usize, StorageError> {
        let db = JsonDoc::new();
        db.insert_named("t0", seed)?;
        let relations = [String::from("t0")];
        db.query_count_sync(PhysicalRequest {
            template: tpl.clone(),
            params: params.to_vec(),
            relations: &relations,
            exact_output_total: false,
        })
    }

    fn execute_exists<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<bool, StorageError> {
        let db = JsonDoc::new();
        db.insert_named("t0", seed)?;
        let relations = [String::from("t0")];
        db.query_exists_sync(PhysicalRequest {
            template: tpl.clone(),
            params: params.to_vec(),
            relations: &relations,
            exact_output_total: false,
        })
    }

    fn execute_aggregate<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Scalar>, StorageError> {
        let db = JsonDoc::new();
        db.insert_named("t0", seed)?;
        let relations = [String::from("t0")];
        let mut rows = db.query_rows_sync(PhysicalRequest {
            template: tpl.clone(),
            params: params.to_vec(),
            relations: &relations,
            exact_output_total: false,
        })?;
        Ok(rows.pop().unwrap_or_default())
    }

    fn execute_projected<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let db = JsonDoc::new();
        db.insert_named("t0", seed)?;
        let relations = [String::from("t0")];
        db.query_rows_sync(PhysicalRequest {
            template: tpl.clone(),
            params: params.to_vec(),
            relations: &relations,
            exact_output_total: false,
        })
    }

    fn execute_multi_projected<L: TckEntity, R: TckEntity>(
        &self,
        left_seed: &[L],
        right_seed: &[R],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let db = JsonDoc::new();
        db.insert_named("r0", left_seed)?;
        let slots = relation_slot_count(tpl);
        let mut relations = vec![String::from("r0")];
        if slots > 1 {
            db.insert_named("r1", right_seed)?;
            relations.resize(slots, String::from("r1"));
        }
        db.query_rows_sync(PhysicalRequest {
            template: tpl.clone(),
            params: params.to_vec(),
            relations: &relations,
            exact_output_total: false,
        })
    }
}

#[test]
fn jsondoc_is_certified_and_every_mutant_wrapped_around_it_is_caught() {
    let report = certify(&JsonDocTarget).unwrap_or_else(|why| panic!("{why}"));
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
        (serde_json::json!({ "ratio": 9_007_199_254_740_992_i64 }), Some(9_007_199_254_740_992.0)),
        (serde_json::json!({ "ratio": 9_223_372_036_854_775_808_u64 }), Some(9_223_372_036_854_775_808.0)),
        (serde_json::json!({ "ratio": 9_007_199_254_740_993_i64 }), None),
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
fn jsondoc_db_collection_exec_rows_monitor_scoped_permit_and_seek(
) -> Result<(), Box<dyn std::error::Error>> {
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

    // `.all().run()` and `.all().await` agree.
    let sync_rows = col.query(|i| i.tenant_id == 7).order_by(|i| i.id).all().run()?;
    let async_rows = block_on_ready(col.query(|i| i.tenant_id == 7).order_by(|i| i.id).all())?;
    assert_eq!(sync_rows, async_rows);
    assert_eq!(sync_rows.len(), 3);

    // `.rows()` pull cursor + `Monitor` + exact `output_total`.
    let mut started = Vec::new();
    let mut seen_ids = Vec::new();
    let mut finished = None;
    let mut cursor = col
        .query(|i| i.tenant_id == 7)
        .order_by(|i| i.id)
        .rows()
        .monitor(
            Monitor::new()
                .on_start(|facts| started.push(facts.output_total))
                .on_item(|item: &Item, _| seen_ids.push(item.id))
                .on_finish(|report| finished = Some(report.progress.yielded)),
        );
    assert_eq!(cursor.next_sync()?.map(|r| r.id), Some(1));
    assert_eq!(cursor.total(), Some(3));
    assert_eq!(cursor.next_sync()?.map(|r| r.id), Some(2));
    assert_eq!(cursor.next_sync()?.map(|r| r.id), Some(3));
    assert_eq!(cursor.next_sync()?, None);
    drop(cursor);
    assert_eq!(started, vec![Some(3)]);
    assert_eq!(seen_ids, vec![1, 2, 3]);
    assert_eq!(finished, Some(3));

    // `.scoped(..)` pushes mandatory scope ahead of stage 0 even with `.take(1)`.
    let scoped = col.scoped(|i| i.tenant_id == 9);
    let scoped_ids: Vec<u64> = scoped.take(1).select(|i| i.id).all().run()?;
    assert_eq!(scoped_ids, vec![4]);

    // `.permit(&permit)` enforces column denial and pushes row scope.
    let guard = Guard::allow_unclassified().with(DenySecret);
    let permit = Permit::new(Item::filter(|i| i.tenant_id == 7), guard, false);
    assert!(matches!(col.permit(&permit).all().run(), Err(GuardedError::Denied(_))));
    let permitted: Vec<(u64, String)> = col
        .permit(&permit)
        .query(|i| i.id >= 2)
        .order_by(|i| i.id)
        .select(|i| (i.id, i.label))
        .run()
        .unwrap();
    assert_eq!(
        permitted,
        vec![
            (2, "line1\nline2.rs".to_owned()),
            (3, "PRE-Beta.TXT".to_owned()),
        ]
    );

    // `.seek_after(..)` paginates across ordered pages including `Option<i64>` ordering.
    let page1: SeekPage<Item> = col
        .query(|i| i.tenant_id == 7)
        .order_by(|i| i.points.desc())
        .seek_after(None, 2)
        .run()
        .unwrap();
    assert_eq!(page1.items.iter().map(|i| i.id).collect::<Vec<_>>(), vec![1, 3]);
    let page2: SeekPage<Item> = col
        .query(|i| i.tenant_id == 7)
        .order_by(|i| i.points.desc())
        .seek_after(page1.next_cursor.as_ref(), 2)
        .run()
        .unwrap();
    assert_eq!(page2.items.iter().map(|i| i.id).collect::<Vec<_>>(), vec![2]);
    assert!(page2.next_cursor.is_none());

    // `.explain()` returns `ExecutionPlan` with rendered JSON pipeline steps.
    let plan = col.query(|i| i.tenant_id == 7).order_by(|i| i.id).explain()?;
    assert_eq!(plan.engine, "jsondoc");
    assert!(plan.sorts());

    // `replace` and `clear` mutate the collection.
    db.replace(&items[..1])?;
    assert_eq!(col.count().run()?, 1);
    db.clear::<Item>();
    assert_eq!(col.count().run()?, 0);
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
        .all()
        .run()?;
    assert_eq!(rs_ids, vec![1, 2]);

    let pre_ids: Vec<u64> = col
        .query(|i| i.label.istarts_with("pre") && i.label.iends_with("fix"))
        .select(|i| i.id)
        .all()
        .run()?;
    assert_eq!(pre_ids, vec![3]);

    let folded: Vec<(String, String)> = col
        .query(|i| i.label.ieq("hello"))
        .select(|i| (i.label.to_lowercase(), i.label.to_uppercase()))
        .all()
        .run()?;
    assert_eq!(folded, vec![("hello".to_owned(), "HELLO".to_owned())]);

    // Checked `u64` and `f64` arithmetic.
    let arith: Vec<(u64, f64)> = col
        .query(|i| i.id <= 2)
        .order_by(|i| i.id)
        .select(|i| (i.units / 3u64, 10.0f64 / i.rate))
        .all()
        .run()?;
    assert_eq!(arith, vec![(3, 5.0), (1, 2.5)]);

    let div_zero_err = col
        .query(|i| i.id == 3)
        .select(|i| 10.0f64 / i.rate)
        .all()
        .run()
        .unwrap_err();
    assert!(matches!(div_zero_err, StorageError::Eval(EvalError::DivisionByZero)));

    let u64_overflow = col
        .query(|i| i.id == 4)
        .select(|i| i.units + 1u64)
        .all()
        .run()
        .unwrap_err();
    assert!(matches!(
        u64_overflow,
        StorageError::Eval(EvalError::ArithmeticOverflow)
    ));

    // Associative `i64` sum in `$group`: `[i64::MAX, 1, -1]` sums to `i64::MAX`.
    let sums: Vec<(u64, i64)> = col
        .query(|i| i.tenant_id == 1)
        .group_by(|i| i.tenant_id)
        .select(|g| (g.key, g.sum(|i| i.points.unwrap_or(0))))
        .all()
        .run()?;
    assert_eq!(sums, vec![(1, i64::MAX)]);
    Ok(())
}

#[test]
fn jsondoc_supports_composite_inner_left_semi_joins_and_refuses_cross_database_joins(
) -> Result<(), StorageError> {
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

    // Semi-joins `.has` and `.lacks`
    let has_ids: Vec<u64> = tenant
        .has(&lines, |o, l| o.id == l.order_id)
        .order_by(|o| o.id)
        .select(|o| o.id)
        .all()
        .run()?;
    assert_eq!(has_ids, [1]);

    let lacks_ids: Vec<u64> = tenant
        .lacks(&lines, |o, l| o.id == l.order_id)
        .order_by(|o| o.id)
        .select(|o| o.id)
        .all()
        .run()?;
    assert_eq!(lacks_ids, [2]);

    // Joined `.sum`, `.count`, `.exists`, and `.select(..).group_by(..)`
    let sum: Decimal = tenant
        .inner_join(&lines, |o, l| o.id == l.order_id)
        .sum(|_, l| l.unit_price * l.qty)
        .run()?;
    assert_eq!(sum, dec("450"));

    assert_eq!(
        tenant
            .inner_join(&lines, |o, l| o.id == l.order_id)
            .count()
            .run()?,
        2
    );
    assert!(
        tenant
            .inner_join(&lines, |o, l| o.id == l.order_id)
            .exists()
            .run()?
    );

    let rollup: Vec<(String, u64, Decimal)> = tenant
        .inner_join(&lines, |o, l| o.id == l.order_id)
        .select(|o, l| (o.region.clone(), l.unit_price * l.qty))
        .group_by(|r| r.0.clone())
        .select(|g| (g.key, g.count(), g.sum(|r| r.1)))
        .order_by(|g| g.0.clone())
        .all()
        .run()?;
    assert_eq!(rollup, vec![("NA".to_owned(), 2, dec("450"))]);

    // Filtered right branch + `.left_join(..)`
    let left_rows: Vec<(u64, Option<String>)> = tenant
        .left_join(lines.query(|l| l.line_no >= 1), |o, l| o.id == l.order_id)
        .select(|o, l| (o.id, l.sku))
        .order_by(|r| (r.0, r.1.clone()))
        .all()
        .run()?;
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
        .inner_join(&other_lines, |o, l| o.id == l.order_id)
        .count()
        .run()
        .unwrap_err();
    assert!(matches!(err, StorageError::Unsupported(_)), "{err:?}");
    assert_eq!(
        err.reason::<JsonDocRefusal>(),
        Some(&JsonDocRefusal::DifferentDatabase)
    );
    Ok(())
}
