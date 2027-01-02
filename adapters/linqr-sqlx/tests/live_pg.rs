//! Live PostgreSQL conformance and end-to-end join, semi-join, grouping, decimal, permit,
//! keyset seek, rows/pages cursor, and monitor suite.
//!
//! Discovers PostgreSQL from `LINQR_TEST_POSTGRES_URI`. Without a reachable
//! server, normal `cargo test` prints `SKIPPED` and passes; `cargo test -p linqr-sqlx --test live_pg -- --include-ignored`
//! enforces that a live server is reachable and certifies the supported capabilities.

#[path = "../../../storage/linqr-conformance/tests/support/matrix.rs"]
mod matrix;

use linqr::Decimal;
use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, GuardedError, Permit};
use linqr::ir::ColumnDef;
use linqr::prelude::*;
use linqr_conformance::fixture::*;
use linqr_conformance::*;
use linqr_live::postgres::{Fixture, URI_ENV, discover_uri};
use linqr_live::unique_name as next_table_name;
use linqr_sqlx::{Postgres, SqlxRefusal, StorageError};
use std::future::IntoFuture;

#[test]
#[ignore = "fails when no PostgreSQL server is reachable; run with --include-ignored to enforce the live suite"]
fn a_postgresql_server_is_reachable() {
    let uri = discover_uri().unwrap_or_else(|| panic!("{URI_ENV} is required"));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(Postgres::connect(&uri))
        .unwrap_or_else(|why| panic!("PostgreSQL is unusable: {why}"));
}

struct Target<'a> {
    rt: &'a tokio::runtime::Runtime,
    fixture: Fixture<'a>,
}

#[test]
fn checked_windows_use_the_partition_and_keep_nulls_and_decimal_prefix_errors() {
    use linqr::FrameBound::{CurrentRow, Preceding};
    let Some(uri) = discover_uri() else { return };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let fixture = Fixture::connect(&rt, &uri).unwrap();
    #[derive(Queryable)]
    struct Entry {
        id: u64,
        units: u64,
        flag: Option<bool>,
        price: Decimal,
        weight: f64,
    }
    let mut rows = [1u64, 2, 3].map(|id| Entry {
        id,
        units: id,
        flag: (id > 1).then_some(id == 2),
        price: id.to_string().parse().unwrap(),
        weight: id as f64,
    });
    let table = fixture.load(0, &rows).unwrap();
    let window = || Entry::plan().window().order_by(|e| e.id);
    let plan = window()
        .select(|w| {
            (
                w.id,
                w.running_sum(w.units),
                w.partition().sum(w.price),
                w.running_sum(w.price),
                w.running_sum(w.weight),
                w.partition().sum(w.weight),
                w.running_min(w.flag),
                w.running_max(w.flag),
            )
        })
        .order_by(|r| r.0);
    let sliding = window().select(|w| w.rows(Preceding(1), CurrentRow).sum(w.price));
    let previous = window()
        .select(|w| {
            let frame = w.rows(Preceding(1), Preceding(1));
            (
                w.id,
                frame.count(),
                frame.min(w.flag),
                frame.max(w.flag),
                frame.sum(w.units),
            )
        })
        .order_by(|r| r.0);
    rt.block_on(async {
        let totals = plan.on(&table).all().await.unwrap();
        assert_eq!(totals, plan.on(&rows[..]).all().unwrap());
        assert_eq!(totals[0].6, None);
        assert_eq!(totals[1].6, Some(true));
        assert_eq!(totals[2].6, Some(false));
        assert_eq!(totals[2].7, Some(true));
        // The first frame is empty. The second contains one null flag.
        assert_eq!(
            previous.on(&table).all().await.unwrap(),
            [
                (1, 0, None, None, 0),
                (2, 1, None, None, 1),
                (3, 1, Some(true), Some(true), 2),
            ]
        );
        assert_eq!(totals[2].1, 6);
        assert_eq!(totals[0].2, "6".parse::<Decimal>().unwrap());
        assert_eq!(totals[1].4, 3.0);
        assert!(matches!(
            sliding.on(&table).all().await,
            Err(StorageError::Unsupported(_))
        ));
        let budgeted = table.clone().locally(3);
        assert_eq!(
            sliding.on(&budgeted).all().await.unwrap(),
            sliding.on(&rows[..]).all().unwrap()
        );
    });
    for (row, value) in rows
        .iter_mut()
        .zip(["79228162514264337593543950335", "1", "-1"])
    {
        row.price = value.parse().unwrap();
    }
    let table = fixture.load(0, &rows).unwrap();
    rt.block_on(async {
        for checked in [
            window().select(|w| w.running_sum(w.price)),
            window().select(|w| w.partition().sum(w.value(q!(|e| e.price)))),
        ] {
            assert!(matches!(
                checked.on(&table).all().await,
                Err(StorageError::Eval(EvalError::ArithmeticOverflow))
            ));
            assert!(matches!(
                checked.on(&table).take(1).count().await,
                Err(StorageError::Eval(EvalError::ArithmeticOverflow))
            ));
        }
    });
}

impl AsyncStoreFixture for Target<'_> {
    type Driver = linqr_sqlx::PostgresDriver<'static>;
    const NAME: &'static str = "linqr-sqlx (postgres)";
    const SIGNED_STORAGE: bool = true;

    fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        self.rt.block_on(future)
    }

    fn seed<T: TckEntity>(
        &self,
        slot: usize,
        rows: &[T],
    ) -> Result<linqr_store::Dataset<'static, Self::Driver, T>, StorageError> {
        self.fixture.load(slot, rows)
    }
}

#[test]
fn postgres_is_certified_across_its_supported_capabilities_and_every_mutant_is_caught() {
    let Some(uri) = discover_uri() else {
        return;
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let target = Target {
        rt: &rt,
        fixture: Fixture::connect(&rt, &uri).unwrap(),
    };
    let report = certify_async(&target).unwrap_or_else(|why| panic!("{why}"));
    let local =
        linqr_conformance::certify_local_async(&target, 256).unwrap_or_else(|why| panic!("{why}"));
    for cap in [
        CapabilityTag::TextPattern,
        CapabilityTag::ExactDecimalDivision,
    ] {
        assert!(local.verified_capabilities.contains(&cap), "{cap:?}");
    }
    matrix::check(&report);
    let expected: Vec<CapabilityTag> = CapabilityTag::ALL
        .iter()
        .copied()
        .filter(|capability| {
            !matches!(
                capability,
                CapabilityTag::TextPattern | CapabilityTag::VectorDistance
            )
        })
        .collect();
    assert_eq!(
        report
            .verified_capabilities
            .iter()
            .copied()
            .collect::<Vec<_>>(),
        expected,
        "{:#?}",
        report.outcomes
    );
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

#[tokio::test(flavor = "current_thread")]
async fn live_pg_database_supports_row_scopes_joins_semi_joins_grouping_rows_and_seek()
-> anyhow::Result<()> {
    let Some(uri) = discover_uri() else {
        return Ok(());
    };
    let pool = sqlx::PgPool::connect(&uri).await?;
    let db = Postgres::pool(&pool);
    let orders_name = next_table_name("orders");
    let lines_name = next_table_name("lines");
    let protected_name = next_table_name("protected_orders");

    let orders_seed = vec![
        LedgerOrder {
            id: 1,
            tenant_id: 10,
            region: "NA-EAST".into(),
            customer: "APPROVED: Acme".into(),
            tier: Tier::Vip,
            tax_rate: Decimal::new(8, 2),
            credit: Some(Decimal::new(500, 2)),
        },
        LedgerOrder {
            id: 2,
            tenant_id: 10,
            region: "EU-WEST".into(),
            customer: "Standard Corp".into(),
            tier: Tier::Standard,
            tax_rate: Decimal::new(20, 2),
            credit: None,
        },
        LedgerOrder {
            id: 3,
            tenant_id: 99,
            region: "NA-EAST".into(),
            customer: "APPROVED: OtherTenant".into(),
            tier: Tier::Vip,
            tax_rate: Decimal::new(8, 2),
            credit: Some(Decimal::new(9000, 2)),
        },
    ];
    let lines_seed = vec![
        LedgerLine {
            id: 101,
            order_id: 1,
            line_no: 1,
            sku: "PRO-GPU".into(),
            qty: Decimal::new(2, 0),
            unit_price: Decimal::new(12550, 2),
            rebate: None,
        },
        LedgerLine {
            id: 102,
            order_id: 1,
            line_no: 2,
            sku: "PRO-NIC".into(),
            qty: Decimal::new(1, 0),
            unit_price: Decimal::new(4900, 2),
            rebate: Some(Decimal::new(500, 2)),
        },
        LedgerLine {
            id: 103,
            order_id: 3,
            line_no: 1,
            sku: "PRO-GPU".into(),
            qty: Decimal::new(10, 0),
            unit_price: Decimal::new(99900, 2),
            rebate: None,
        },
    ];

    let orders = db.create_table_named(&orders_name, &orders_seed).await?;
    let lines = db.create_table_named(&lines_name, &lines_seed).await?;

    // Sealed tenant scope + `Monitor` / `Explain`:
    let tenant_orders = orders.scoped(|o| o.tenant_id == 10);
    let ranked = (&tenant_orders)
        .query(|o| {
            o.customer
                .contains_at_least(["APPROVED", ": ", "unlisted"], 2)
        })
        .order_by(|o| o.id)
        .take(2)
        .select(|o| o.id);
    let evidence = ranked.explain().await?;
    assert_eq!(evidence.engine, "PostgreSQL");
    assert!(
        evidence.scans_table() || evidence.uses_index(),
        "{evidence:?}"
    );
    assert!(!format!("{evidence:?}").contains("APPROVED"));
    assert!(ranked.explain().await?.cache_hit);

    let saved = LedgerOrder::plan()
        .query(|o| o.customer.starts_with("APPROVED"))
        .sum(|o| o.id);
    let bounded = LedgerOrder::plan().query(|o| o.id > 0).exactly(1);
    assert_eq!(
        (&tenant_orders).explain(&bounded).await?.logical,
        bounded.describe()
    );
    let evidence = (&tenant_orders).explain(&saved).await?;
    assert!(evidence.logical.contains("sum(id)"));
    assert!(!format!("{evidence:?}").contains("APPROVED"));

    let expected = (&tenant_orders).ask(&saved).await?;
    let mut observed = None;
    let (val, report) = (&tenant_orders)
        .observe(Monitor::new().on_item(|v, _| observed = Some(*v)))
        .ask(&saved)
        .await?;
    assert_eq!(
        (val, observed, report.progress.yielded),
        (expected, Some(expected), 1)
    );

    let (ids, report) = ranked.measure().all().await?;
    assert_eq!(ids, [1]);
    assert_eq!(report.progress.yielded, 1);
    assert!(report.opened_after <= report.first_row_after.unwrap());
    assert!(report.first_row_after.unwrap() <= report.elapsed);

    // Inner join, left join, and semi-joins (`.with(..)` / `.without(..)`):
    let paired = (&tenant_orders)
        .join(lines.on(|o, l| o.id == l.order_id))
        .select(|o, l| (o.id, l.id));
    assert!(!paired.explain().await?.steps.is_empty());
    assert_eq!(paired.count().await?, 2);

    let left_paired: Vec<(u64, Option<u64>)> = (&tenant_orders)
        .left_join(lines.on(|o, l| o.id == l.order_id))
        .select(|o, l| (o.id, l.id))
        .order_by(|r| (r.0, r.1))
        .all()
        .await?;
    assert_eq!(left_paired, vec![(1, Some(101)), (1, Some(102)), (2, None)]);

    let active_ids: Vec<u64> = (&tenant_orders)
        .with(lines.on(|o, l| o.id == l.order_id))
        .select(|o| o.id)
        .all()
        .await?;
    assert_eq!(active_ids, vec![1]);

    let empty_order_ids: Vec<u64> = (&tenant_orders)
        .without(lines.on(|o, l| o.id == l.order_id))
        .select(|o| o.id)
        .all()
        .await?;
    assert_eq!(empty_order_ids, vec![2]);

    // Projected `.join(..)` -> `.group_by(..)` -> `.select(..)` with Decimal sum:
    let joined_by_region: Vec<(String, u64, Decimal)> = (&tenant_orders)
        .join(
            (&lines)
                .query(|l| l.sku.contains("PRO"))
                .on(|o, l| o.id == l.order_id),
        )
        .select(|o, l| (o.region, l.qty * l.unit_price))
        .group_by(|r| r.0)
        .select(|g| (g.key(), g.count(), g.1.sum()))
        .order_by(|r| r.0)
        .all()
        .await?;
    assert_eq!(
        joined_by_region,
        vec![("NA-EAST".to_owned(), 2, Decimal::new(30000, 2))]
    );

    let joined_gross: Decimal = (&tenant_orders)
        .join(lines.on(|o, l| o.id == l.order_id))
        .sum(|_, l| l.qty * l.unit_price)
        .await?;
    assert_eq!(joined_gross, Decimal::new(300, 0));

    let theta_gross: Decimal = (&tenant_orders)
        .join(lines.on(|o, l| o.id < l.order_id))
        .sum(|_, l| l.qty * l.unit_price)
        .await?;
    let expected_theta_gross: Decimal = (&orders_seed)
        .scoped(|o| o.tenant_id == 10)
        .join(lines_seed.on(|o, l| o.id < l.order_id))
        .sum(|_, l| l.qty * l.unit_price)?;
    assert_eq!(theta_gross, expected_theta_gross);
    assert_eq!(theta_gross, Decimal::new(19980, 0));

    // The same selected total is available to callbacks and pages.
    let mut seen_total = None;
    let mut watched_ids = Vec::new();
    let mon = Monitor::new()
        .on_start(|facts| seen_total = facts.output_total)
        .on_item(|id: &u64, _| watched_ids.push(*id));
    let report = (&tenant_orders)
        .order_by(|o| o.id)
        .select(|o| o.id)
        .with_total()
        .observe(mon)
        .for_each(async |_| {})
        .await?;
    assert_eq!(seen_total, Some(2));
    assert_eq!(report.progress.yielded, 2);
    assert_eq!(watched_ids, vec![1, 2]);

    let events = std::sync::Mutex::new(Vec::new());
    let mut pages = (&tenant_orders)
        .order_by(|o| o.id)
        .select(|o| o.id)
        .observe(
            Monitor::new()
                .on_start(|_| events.lock().unwrap().push(("start", 0)))
                .on_cancel(|p| events.lock().unwrap().push(("cancel", p.yielded))),
        )
        .with_total()
        .chunks(1)?;
    let p1 = pages.next().await?.unwrap();
    assert_eq!(p1, vec![1]);
    assert_eq!(pages.total(), Some(2));
    assert_eq!(pages.position(), 1);
    drop(pages);
    assert_eq!(events.into_inner().unwrap(), [("start", 0), ("cancel", 1)]);

    // Keyset pagination `.seek_after(..)`:
    let seek1 = (&tenant_orders)
        .order_by(|o| o.id)
        .select(|o| o.id)
        .seek_after(None, 1)
        .await?;
    assert_eq!(seek1.items, vec![1]);
    assert!(seek1.has_more);
    let seek2 = (&tenant_orders)
        .order_by(|o| o.id)
        .select(|o| o.id)
        .seek_after(seek1.next_cursor.as_ref(), 1)
        .await?;
    assert_eq!(seek2.items, vec![2]);
    assert!(!seek2.has_more);
    assert!(seek2.next_cursor.is_none());

    // `.under(&permit)` row scope + column-level guard enforcement:
    #[guard]
    #[derive(Queryable, Debug, PartialEq)]
    struct ProtectedOrder {
        id: i64,
        tenant_id: i64,
        #[guard(class = "pii.secret", veil = "zero")]
        secret: String,
    }
    let protected = db
        .create_table_named(
            &protected_name,
            &[
                ProtectedOrder {
                    id: 1,
                    tenant_id: 10,
                    secret: "t10-secret".into(),
                },
                ProtectedOrder {
                    id: 2,
                    tenant_id: 99,
                    secret: "t99-secret".into(),
                },
            ],
        )
        .await?;
    let guard = Guard::allow_unclassified().with(DenySecret);
    let permit = Permit::new(ProtectedOrder::rule(|o| o.tenant_id == 10), guard, false);
    let denied = protected.under(&permit).all().await;
    assert!(matches!(denied, Err(GuardedError::Denied(_))));
    let permitted_ids = protected
        .under(&permit)
        .order_by(|o| o.id)
        .select(|o| o.id)
        .all()
        .await?;
    assert_eq!(permitted_ids, vec![1]);

    // Layered boundary permits deduplicate repeated grants; a separate rule restricts
    // the mandatory row scope into same-entity relationship queries.
    let layered = protected.under(&permit).under(&permit);
    assert!(matches!(
        (&layered).all().await,
        Err(GuardedError::Denied(_))
    ));
    assert_eq!((&layered).select(|o| o.id).all().await?, vec![1]);
    let eligible = protected.under(&ProtectedOrder::rule(|o| o.tenant_id == 10));
    let visible = (&protected)
        .with(eligible.on(|o, e| o.id == e.id))
        .select(|o| o.secret)
        .all()
        .await?;
    assert_eq!(visible, ["t10-secret"]);

    // Cross-database join refusal:
    let pool2 = sqlx::PgPool::connect(&uri).await?;
    let db2 = Postgres::pool(&pool2);
    let foreign_lines = db2.table_named::<LedgerLine>(&lines_name);
    let cross_err: Result<Vec<u64>, StorageError> = (&tenant_orders)
        .join(foreign_lines.on(|o, l| o.id == l.order_id))
        .select(|o, _| o.id)
        .all()
        .await;
    assert!(matches!(
        cross_err.unwrap_err().reason::<SqlxRefusal>(),
        Some(SqlxRefusal::CrossDatabaseJoin)
    ));

    db.drop_table(&orders_name).await?;
    db.drop_table(&lines_name).await?;
    db.drop_table(&protected_name).await?;
    Ok(())
}

#[test]
fn fixtures_keep_table_identity_and_reset_each_input_independently() {
    let Some(uri) = discover_uri() else { return };
    #[derive(Queryable)]
    struct Item {
        id: i64,
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let fixture = Fixture::connect(&rt, &uri).unwrap();
    let left = fixture.load(0, &[Item { id: 1 }]).unwrap();
    let right = fixture.load(1, &[Item { id: 2 }]).unwrap();
    let oid = || {
        rt.block_on(
            sqlx::query_scalar::<_, i64>("SELECT to_regclass($1)::oid::bigint")
                .bind(left.name())
                .fetch_one(left.driver().pool().unwrap()),
        )
        .unwrap()
    };
    let first = oid();
    // Keep one checkout busy, read through another, then retire the
    // original connection. The same two tables must survive both events.
    let pool = fixture.pool().clone();
    let held = rt.block_on(pool.acquire()).unwrap();
    assert_eq!(oid(), first);
    rt.block_on(held.close()).unwrap();
    assert_eq!(oid(), first);
    fixture.load::<Item>(0, &[]).unwrap();
    assert_eq!(oid(), first);
    assert_eq!(
        rt.block_on((&left).query(|i| i.id > 0).count().into_future())
            .unwrap(),
        0
    );
    fixture.load(0, &[Item { id: 3 }]).unwrap();
    assert_eq!(oid(), first);
    assert_eq!(
        rt.block_on((&left).query(|i| i.id == 3).count().into_future())
            .unwrap(),
        1
    );
    assert_eq!(
        rt.block_on((&right).query(|i| i.id == 2).count().into_future())
            .unwrap(),
        1
    );
    drop(fixture);
    for name in [left.name(), right.name()] {
        let gone = rt
            .block_on(
                sqlx::query_scalar::<_, bool>("SELECT to_regclass($1) IS NULL")
                    .bind(name)
                    .fetch_one(&pool),
            )
            .unwrap();
        assert!(gone);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn existing_postgres_types_support_native_rows_and_predicates() -> anyhow::Result<()> {
    let Some(uri) = discover_uri() else {
        return Ok(());
    };
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&uri)
        .await?;
    let db = Postgres::from_pool(pool);
    let pool_ref = db.pool().unwrap();
    #[derive(Debug, PartialEq, Queryable)]
    struct NativeNumbers {
        small: i16,
        number: i32,
        optional: Option<i32>,
        label: String,
    }
    sqlx::query(
        "CREATE TEMP TABLE native_numbers AS SELECT -3::smallint AS small, \
        42::integer AS number, NULL::integer AS optional, 'é☃'::varchar AS label",
    )
    .execute(pool_ref)
    .await?;
    let numbers_tbl = db.table_named::<NativeNumbers>("native_numbers");
    let numbers = &numbers_tbl;
    assert_eq!(
        numbers.query(|r| r.number == 42).all().await?,
        [NativeNumbers {
            small: -3,
            number: 42,
            optional: None,
            label: "é☃".to_owned(),
        }]
    );
    assert_eq!(
        numbers
            .select(|r| (r.label.len(), r.label.chars().count()))
            .all()
            .await?,
        [(5, 2)]
    );

    sqlx::query("SET TIME ZONE 'America/New_York'")
        .execute(pool_ref)
        .await?;
    sqlx::query(
        "CREATE TEMP TABLE native_events (
            id UUID PRIMARY KEY, due DATE NOT NULL, created TIMESTAMPTZ NOT NULL,
            forwarded_to UUID, rescheduled DATE, finished TIMESTAMPTZ
        )",
    )
    .execute(pool_ref)
    .await?;
    sqlx::query(
        "INSERT INTO native_events VALUES
        ('80000000-0000-0000-0000-000000000001', DATE '5000000-01-01',
         TIMESTAMPTZ '2000-01-01 05:30:00.000123+05:30', NULL, NULL, NULL),
        ('00000000-0000-0000-0000-000000000009', DATE '0001-01-01 BC',
         TIMESTAMPTZ '1969-12-31 23:59:59.999999+00', '80000000-0000-0000-0000-000000000001',
         DATE '2000-01-01', TIMESTAMPTZ '1970-01-01 00:00:00.000001+00')",
    )
    .execute(pool_ref)
    .await?;

    #[derive(Debug, PartialEq, Queryable)]
    struct NativeEvent {
        id: Uuid,
        due: Date,
        created: Timestamp,
        forwarded_to: Option<Uuid>,
        rescheduled: Option<Date>,
        finished: Option<Timestamp>,
    }

    let events_tbl = db.table_named::<NativeEvent>("native_events");
    let events = &events_tbl;
    let low = Uuid::from_u128(9);
    let high = Uuid::from_u128((1 << 127) | 1);
    let ancient = Date::from_ymd(0, 1, 1).unwrap();
    let distant = Date::from_ymd(5_000_000, 1, 1).unwrap();
    let pg_epoch = Date::from_ymd(2000, 1, 1).unwrap();
    let before_epoch = Timestamp::from_micros(-1);
    let pg_epoch_plus = Timestamp::from_micros(pg_epoch.start().unwrap().micros() + 123);
    let after_epoch = Timestamp::from_micros(1);
    let seed = [
        NativeEvent {
            id: low,
            due: ancient,
            created: before_epoch,
            forwarded_to: Some(high),
            rescheduled: Some(pg_epoch),
            finished: Some(after_epoch),
        },
        NativeEvent {
            id: high,
            due: distant,
            created: pg_epoch_plus,
            forwarded_to: None,
            rescheduled: None,
            finished: None,
        },
    ];
    assert_eq!(events.order_by(|row| row.id).all().await?, seed);

    let selected = events
        .query(|row| row.id == high && row.due >= distant && row.created <= pg_epoch_plus)
        .select(|row| (row.id, row.due, row.created))
        .all()
        .await?;
    assert_eq!(selected, [(high, distant, pg_epoch_plus)]);

    let bound = events.query(|row| row.id == low).select(q!(|row| (
        if row.id == low { high } else { row.id },
        distant,
        pg_epoch_plus,
    )));
    assert_eq!(bound.all().await?, [(high, distant, pg_epoch_plus)]);

    let included = events.query(q!(|row| {
        row.forwarded_to.is_in([None, Some(high)])
            && row.rescheduled.is_in([None, Some(pg_epoch)])
            && row.finished.is_in([None, Some(after_epoch)])
    }));
    assert_eq!(included.count().await?, 2);
    assert_eq!(
        events
            .query(|row| row.finished.is_in([None]))
            .count()
            .await?,
        1
    );

    let name = next_table_name("generated_native_types");
    let generated_tbl = db.create_table_named(&name, &seed).await?;
    let generated = &generated_tbl;
    assert_eq!(generated.order_by(|row| row.id).all().await?, seed);
    let sql = format!(
        "SELECT pg_typeof(id)::text, pg_typeof(due)::text, pg_typeof(created)::text FROM {name} LIMIT 1"
    );
    let types: (String, String, String) = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .fetch_one(pool_ref)
        .await?;
    assert_eq!(
        types,
        (
            "uuid".into(),
            "date".into(),
            "timestamp with time zone".into()
        )
    );
    let invalid = NativeEvent {
        due: Date::from_days(i32::MAX),
        ..seed[0]
    };
    assert!(matches!(
        db.create_table_named(&name, &[invalid]).await,
        Err(StorageError::Value(_))
    ));
    assert_eq!(generated.order_by(|row| row.id).all().await?, seed);
    db.drop_table(&name).await?;

    sqlx::query(
        "UPDATE native_events SET due = DATE 'infinity', created = TIMESTAMPTZ '-infinity'",
    )
    .execute(pool_ref)
    .await?;
    assert!(matches!(
        events.select(|row| row.due).all().await,
        Err(StorageError::Value(_))
    ));
    assert!(matches!(
        events.select(|row| row.created).all().await,
        Err(StorageError::Value(_))
    ));
    sqlx::query("UPDATE native_events SET created = TIMESTAMPTZ '294276-12-31 23:59:59.999999+00'")
        .execute(pool_ref)
        .await?;
    assert!(matches!(
        events.select(|row| row.created).all().await,
        Err(StorageError::Value(_))
    ));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn cancelling_before_startup_releases_the_pool_waiter() -> anyhow::Result<()> {
    use tokio::time::{Duration, timeout};

    let Some(uri) = discover_uri() else {
        return Ok(());
    };
    let db = Postgres::from_pool(
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&uri)
            .await?,
    );
    let pool = db.pool().unwrap();
    #[derive(Queryable)]
    struct Job {
        id: i64,
    }

    // A sequence records evaluation even when the client no longer reads rows.
    sqlx::query("CREATE TEMP SEQUENCE started")
        .execute(pool)
        .await?;
    sqlx::query("CREATE TEMP VIEW jobs AS SELECT nextval('pg_temp.started') AS id")
        .execute(pool)
        .await?;
    let jobs_tbl = db.table_named::<Job>("jobs");
    let jobs = &jobs_tbl;
    let held = pool.acquire().await?;
    let deadline = Duration::from_millis(20);
    let events = std::sync::Mutex::new(Vec::new());
    let mut blocked = jobs
        .query(|_| true)
        .observe(
            Monitor::new()
                .on_start(|_| events.lock().unwrap().push(("start", 0)))
                .on_cancel(|p| events.lock().unwrap().push(("cancel", p.yielded))),
        )
        .stream();
    assert!(timeout(deadline, blocked.pull(1)).await.is_err());
    drop(blocked);
    assert_eq!(events.into_inner().unwrap(), [("start", 0), ("cancel", 0)]);
    assert!(
        timeout(deadline, jobs.query(|_| true).for_each(async |_| {}),)
            .await
            .is_err()
    );
    tokio::task::yield_now().await;
    drop(held);
    // The pool serves existing waiters first. The first successful read must be #1.
    let mut pages = jobs.select(|j| j.id).with_total().chunks(1)?;
    assert_eq!(pages.next().await?, Some(vec![1]));
    assert_eq!(pages.total(), Some(1));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn integer_arithmetic_and_checked_projection_use_the_logical_input() -> anyhow::Result<()> {
    let Some(uri) = discover_uri() else {
        return Ok(());
    };
    let db = Postgres::from_pool(
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&uri)
            .await?,
    );
    let pool = db.pool().unwrap();
    #[derive(Queryable)]
    struct Line {
        id: i64,
        price: i64,
        qty: i64,
        n: i64,
    }

    sqlx::query(
        "CREATE TEMP TABLE narrow_lines AS SELECT 1 AS id, 50000 AS price, \
        50000 AS qty, 9223372036854775807::bigint AS n UNION ALL SELECT 2, 0, 1, -1",
    )
    .execute(pool)
    .await?;
    let lines_tbl = db.table_named::<Line>("narrow_lines");
    let lines = &lines_tbl;
    assert_eq!(lines.sum(|l| l.price * l.qty).await?, 2_500_000_000);
    assert_eq!(
        lines
            .query(|l| l.id == 1)
            .select(|l| l.price * l.qty)
            .all()
            .await?,
        [2_500_000_000]
    );
    assert_eq!(lines.sum(|l| l.price * 50_000).await?, 2_500_000_000);
    assert!(matches!(
        lines.select(|l| l.n + l.qty).all().await,
        Err(StorageError::Eval(EvalError::ArithmeticOverflow))
    ));
    let p = Line::plan()
        .order_by(|l| (l.n, l.id))
        .take(1)
        .select(|l| l.n + 1);
    let mut pages = p.on(lines).with_total().chunks(1)?;
    assert_eq!(pages.next().await?, Some(vec![0]));
    assert_eq!(pages.total(), Some(1));
    drop(pages);

    let mut values = Vec::new();
    p.on(lines)
        .try_for_each::<StorageError, _>(async |n| {
            values.push(n);
            Ok(())
        })
        .await?;
    assert_eq!(values, [0]);
    Ok(())
}

#[derive(Queryable)]
struct Amount {
    index: i64,
    stock: u64,
    unit: Decimal,
    quantity: Decimal,
    rate: f64,
}

#[test]
fn postgres_checked_children_appear_once_per_operation() -> anyhow::Result<()> {
    use linqr_sqlx::compile_postgres;
    let sizes = [
        compile_postgres(&Amount::plan().select(|r| r.unit * r.quantity))?,
        compile_postgres(&Amount::plan().select(|r| r.unit * r.quantity + r.unit))?,
        compile_postgres(&Amount::plan().select(|r| r.unit * r.quantity + r.unit + r.unit))?,
        compile_postgres(
            &Amount::plan().select(|r| r.unit * r.quantity + r.unit + r.unit + r.unit),
        )?,
    ]
    .map(|stmt| {
        assert_eq!(stmt.sql().matches("\"quantity\"").count(), 1);
        stmt.sql().len()
    });
    eprintln!("Nested decimal SQL bytes {sizes:?}");
    assert_eq!(sizes[3] - sizes[2], sizes[1] - sizes[0]);
    Ok(())
}

#[tokio::test]
async fn checked_values_round_trip_without_replacing_a_table() -> anyhow::Result<()> {
    let Some(uri) = discover_uri() else {
        return Ok(());
    };
    let db = Postgres::connect(&uri).await?;
    let name = next_table_name("amount");
    let rows = [1, 2].map(|index| Amount {
        index,
        stock: 6_000_000_000_000_000_000,
        unit: Decimal::new(125, 2),
        quantity: Decimal::new(2, 0),
        rate: 4.0,
    });
    let table = db.create_table_named(&name, &rows).await?;
    assert!(db.create_table_named::<Amount>(&name, &[]).await.is_err());
    assert_eq!(
        (&table).sum(|r| r.stock).await?,
        12_000_000_000_000_000_000_u64
    );
    let plan = Amount::plan().order_by(|r| r.index).select(|r| {
        (
            r.unit * r.quantity + r.unit + r.unit + r.unit,
            r.stock + r.stock,
            r.stock / 7,
            r.rate / 2.0,
        )
    });
    assert_eq!(plan.on(&table).all().await?, plan.on(&rows).all()?);
    assert_eq!(
        (&table)
            .order_by(|r| r.index)
            .sum(|r| r.unit * r.quantity)
            .await?,
        Decimal::new(5, 0)
    );
    assert!((&table).select(|r| r.stock * 4).all().await.is_err());
    db.drop_table(&name).await?;
    Ok(())
}

#[tokio::test]
async fn postgres_non_c_collation_column_preserves_binary_semantics() -> anyhow::Result<()> {
    let Some(uri) = discover_uri() else {
        return Ok(());
    };
    let db = Postgres::connect(&uri).await?;
    let pool = db.pool().unwrap();
    let table_name = next_table_name("non_c_coll");

    #[derive(Queryable, Clone, Debug, PartialEq, Eq)]
    struct Token {
        id: i64,
        code: String,
        score: i64,
    }

    // Create a table whose `code` column uses a locale collation (`und-x-icu` orders `'a' < 'B'`,
    // opposite to byte/codepoint `COLLATE "C"` where `'B' < 'a'`). Fall back to `en_US.utf8`
    // only if ICU collations are absent.
    let create_icu = format!(
        "CREATE TABLE \"{table_name}\" (id BIGINT NOT NULL, code TEXT COLLATE \"und-x-icu\" NOT NULL, score BIGINT NOT NULL)"
    );
    if sqlx::query(sqlx::AssertSqlSafe(create_icu))
        .execute(pool)
        .await
        .is_err()
    {
        let create_utf8 = format!(
            "CREATE TABLE \"{table_name}\" (id BIGINT NOT NULL, code TEXT COLLATE \"en_US.utf8\" NOT NULL, score BIGINT NOT NULL)"
        );
        if sqlx::query(sqlx::AssertSqlSafe(create_utf8))
            .execute(pool)
            .await
            .is_err()
        {
            // Minimal Alpine/musl PostgreSQL without ICU or locale collations.
            return Ok(());
        }
    }

    let rows = vec![
        Token {
            id: 1,
            code: "b".into(),
            score: 10,
        },
        Token {
            id: 2,
            code: "B".into(),
            score: 20,
        },
        Token {
            id: 3,
            code: "a".into(),
            score: 30,
        },
        Token {
            id: 4,
            code: "A".into(),
            score: 40,
        },
        Token {
            id: 5,
            code: "Ab".into(),
            score: 50,
        },
        Token {
            id: 6,
            code: "aa".into(),
            score: 60,
        },
    ];
    for r in &rows {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO \"{table_name}\" (id, code, score) VALUES ($1, $2, $3)"
        )))
        .bind(r.id)
        .bind(&r.code)
        .bind(r.score)
        .execute(pool)
        .await?;
    }

    let tbl = db.table_named::<Token>(&table_name);

    // 1. Order by `code`: byte-wise `"A" < "Ab" < "B" < "a" < "aa" < "b"` (unlike ICU `'a' < 'A'`).
    let order_plan = Token::plan().order_by(|t| t.code).select(|t| t.code);
    assert_eq!(
        order_plan.on(&tbl).all().await?,
        order_plan.on(&rows).all()?
    );

    // 2. Range comparison `code < "a"` selects uppercase `"A"`, `"Ab"`, `"B"` only.
    let range_plan = Token::plan()
        .query(|t| t.code < "a")
        .order_by(|t| t.id)
        .select(|t| t.id);
    assert_eq!(
        range_plan.on(&tbl).all().await?,
        range_plan.on(&rows).all()?
    );

    // 3. `group_by` and `window_by` preserve exact case-sensitive groups/partitions.
    let grp_plan = Token::plan()
        .group_by(|t| t.code)
        .select(|g| (g.key(), g.score.sum()))
        .order_by(|r| r.0);
    assert_eq!(grp_plan.on(&tbl).all().await?, grp_plan.on(&rows).all()?);

    let win_plan = Token::plan()
        .window()
        .order_by(|t| t.code)
        .select(|w| (w.code, w.row_number(), w.running_sum(w.score)))
        .order_by(|r| r.1);
    assert_eq!(win_plan.on(&tbl).all().await?, win_plan.on(&rows).all()?);

    db.drop_table(&table_name).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_tight_pool_saturation_recovers_after_cancellation() -> anyhow::Result<()> {
    use std::future::Future;
    use std::pin::pin;
    use std::sync::Arc;
    use std::task::{Context, Waker};

    let Some(uri) = discover_uri() else {
        return Ok(());
    };
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&uri)
        .await?;
    let db = Arc::new(Postgres::from_pool(pool));
    let tname = next_table_name("pool_sat");

    #[derive(Queryable, Clone, Debug, PartialEq, Eq)]
    struct BucketRow {
        #[linqr(key)]
        id: i64,
        bucket: i64,
        amount: i64,
    }

    let rows: Vec<BucketRow> = (1..=400)
        .map(|i| BucketRow {
            id: i,
            bucket: i % 16,
            amount: i * 3,
        })
        .collect();
    db.create_table_named(&tname, &rows).await?;

    let mut handles = Vec::new();
    for worker in 0..24usize {
        let db = Arc::clone(&db);
        let tname = tname.clone();
        handles.push(tokio::spawn(async move {
            let tbl = db.table_named::<BucketRow>(tname);
            if worker.is_multiple_of(2) {
                let mut fut = pin!(
                    tbl.window_by(|r| r.bucket)
                        .order_by(|r| r.id)
                        .select(|w| (w.id, w.running_sum(w.amount)))
                        .all()
                );
                for _ in 0..(1 + (worker % 3)) {
                    let ready = {
                        let mut cx = Context::from_waker(Waker::noop());
                        fut.as_mut().poll(&mut cx).is_ready()
                    };
                    if ready {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            } else {
                let count = tbl
                    .query(|r| r.bucket == (worker as i64 % 16))
                    .count()
                    .await
                    .unwrap();
                assert_eq!(count, 25);
            }
        }));
    }
    for h in handles {
        h.await?;
    }

    let tbl = db.table_named::<BucketRow>(&tname);
    assert_eq!(tbl.count().await?, 400);
    db.drop_table(&tname).await?;
    Ok(())
}

#[tokio::test]
async fn pooled_seed_rolls_back_ddl_and_earlier_batches() -> anyhow::Result<()> {
    let Some(uri) = discover_uri() else {
        return Ok(());
    };
    #[derive(Queryable)]
    struct Seed {
        #[linqr(key)]
        id: i64,
    }
    let pool = sqlx::PgPool::connect(&uri).await?;
    let db = Postgres::pool(&pool);
    let name = next_table_name("atomic");
    let mut rows: Vec<_> = (1..=259).map(|id| Seed { id }).collect();
    rows.push(Seed { id: 1 });
    assert!(db.create_table_named(&name, &rows).await.is_err());
    let absent: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NULL")
        .bind(&name)
        .fetch_one(&pool)
        .await?;
    assert!(absent);
    let table = db.create_table_named(&name, &[Seed { id: 0 }]).await?;
    rows[259].id = 0;
    let owned = Postgres::from_pool(pool.clone());
    assert!(owned.insert_named(&name, &rows).await.is_err());
    assert_eq!(table.select(|s| s.id).all().await?, [0]);
    db.drop_table(&name).await?;
    Ok(())
}

#[tokio::test]
async fn postgres_verifies_only_complete_unique_key_terms() -> anyhow::Result<()> {
    use linqr_store::SchemaDrift;
    #[derive(Queryable)]
    struct Item {
        #[linqr(key)]
        id: i64,
        value: i64,
    }
    let Some(uri) = discover_uri() else {
        return Ok(());
    };
    let pool = sqlx::PgPool::connect(&uri).await?;
    let mut tx = pool.begin().await?;
    let name = "key_terms";
    sqlx::raw_sql(
        "CREATE TEMP TABLE key_terms(id bigint NOT NULL, value bigint NOT NULL);
         CREATE UNIQUE INDEX mixed ON key_terms(id, abs(value));
         CREATE UNIQUE INDEX subset ON key_terms(id) WHERE value > 0;",
    )
    .execute(&mut *tx)
    .await?;
    let err = Postgres::tx(&mut tx)
        .table_named::<Item>(name)
        .verify()
        .await
        .unwrap_err();
    assert!(matches!(
        err.reason::<SchemaDrift>(),
        Some(SchemaDrift::MissingUniqueKey { .. })
    ));
    sqlx::raw_sql("CREATE UNIQUE INDEX covering ON key_terms(id) INCLUDE(value)")
        .execute(&mut *tx)
        .await?;
    Postgres::tx(&mut tx)
        .table_named::<Item>(name)
        .verify()
        .await?;
    tx.rollback().await?;
    Ok(())
}
