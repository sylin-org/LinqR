//! Live PostgreSQL conformance and end-to-end join, semi-join, grouping, decimal, permit,
//! keyset seek, rows/pages cursor, and monitor suite.
//!
//! Discovers PostgreSQL from `LINQR_TEST_POSTGRES_URI` or `127.0.0.1:5432`. Without a reachable
//! server, normal `cargo test` prints `SKIPPED` and passes; `cargo test -p linqr-sqlx --test live_pg -- --include-ignored`
//! enforces that a live server is reachable and certifies the supported capabilities.

use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, GuardedError, Permit};
use linqr::ir::ColumnDef;
use linqr::prelude::*;
use linqr::Decimal;
use linqr_conformance::fixture::*;
use linqr_conformance::*;
use linqr_sqlx::live::{discover_uri, Fixture, LOCAL_URI, URI_ENV};
use linqr_sqlx::{PhysicalTemplate, Postgres, SqlxRefusal, StorageError};
use std::future::IntoFuture;
use std::sync::atomic::{AtomicU64, Ordering};

fn next_table_name(tag: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "_linqr_pg_{}_{}_{}",
        std::process::id(),
        tag,
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

struct PgTarget<'a> {
    rt: &'a tokio::runtime::Runtime,
    fixture: Fixture<'a>,
}

impl ConformanceTarget for PgTarget<'_> {
    const NAME: &'static str = "linqr-sqlx (postgres)";

    fn execute_rows<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<T>, StorageError> {
        let table = self.fixture.load(0, seed)?;
        self.rt.block_on(table.driver().exec_template_rows(
            tpl,
            params,
            &[table.name().to_owned()],
        ))
    }

    fn execute_count<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<usize, StorageError> {
        let table = self.fixture.load(0, seed)?;
        self.rt.block_on(table.driver().exec_template_count(
            tpl,
            params,
            &[table.name().to_owned()],
        ))
    }

    fn execute_exists<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<bool, StorageError> {
        let table = self.fixture.load(0, seed)?;
        self.rt.block_on(table.driver().exec_template_exists(
            tpl,
            params,
            &[table.name().to_owned()],
        ))
    }

    fn execute_aggregate<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Scalar>, StorageError> {
        let table = self.fixture.load(0, seed)?;
        self.rt.block_on(table.driver().exec_template_aggregate(
            tpl,
            params,
            &[table.name().to_owned()],
        ))
    }

    fn execute_projected<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let table = self.fixture.load(0, seed)?;
        self.rt.block_on(table.driver().exec_template_projected(
            tpl,
            params,
            &[table.name().to_owned()],
        ))
    }

    fn execute_multi_projected<L: TckEntity, R: TckEntity>(
        &self,
        left_seed: &[L],
        right_seed: &[R],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let left = self.fixture.load(0, left_seed)?;
        let right = self.fixture.load(1, right_seed)?;
        let mut tables = vec![right.name().to_owned(); relation_slot_count(tpl)];
        tables[0] = left.name().to_owned();
        self.rt.block_on(
            left.driver()
                .exec_template_projected(tpl, params, &tables),
        )
    }
}

#[test]
#[ignore = "fails when no PostgreSQL server is reachable; run with --include-ignored to enforce the live suite"]
fn a_postgresql_server_is_reachable() {
    let uri = discover_uri()
        .unwrap_or_else(|| panic!("no PostgreSQL at {LOCAL_URI} and {URI_ENV} is not set"));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(Postgres::connect(&uri))
        .unwrap_or_else(|why| panic!("PostgreSQL is unusable: {why}"));
}

#[test]
fn postgres_is_certified_across_its_supported_capabilities_and_every_mutant_is_caught() {
    let Some(uri) = discover_uri() else {
        eprintln!("SKIPPED: no PostgreSQL at {LOCAL_URI} and {URI_ENV} is not set");
        return;
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let target = PgTarget {
        rt: &rt,
        fixture: Fixture::connect(&rt, &uri).unwrap(),
    };
    let report = certify(&target).unwrap_or_else(|why| panic!("{why}"));
    let expected: Vec<CapabilityTag> = CapabilityTag::ALL
        .iter()
        .copied()
        .filter(|capability| {
            !matches!(
                capability,
                CapabilityTag::ExactDecimalDivision | CapabilityTag::TextPattern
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
async fn live_pg_database_supports_scoped_permits_joins_semi_joins_grouping_rows_and_seek(
) -> anyhow::Result<()> {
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

    // Sealed tenant scope + Step 4 `Exec` / `Monitor` / `Explain`:
    let tenant_orders = orders.scoped(|o| o.tenant_id == 10);
    let ranked = (&tenant_orders)
        .query(|o| o.customer.contains_at_least(["APPROVED", ": ", "unlisted"], 2))
        .order_by(|o| o.id)
        .take(2)
        .select(|o| o.id);
    let evidence = ranked.explain().await?;
    assert_eq!(evidence.engine, "PostgreSQL");
    assert!(evidence.scans_table() || evidence.uses_index(), "{evidence:?}");
    assert!(!format!("{evidence:?}").contains("APPROVED"));
    assert!(ranked.explain().await?.cache_hit);

    let saved = LedgerOrder::plan()
        .query(|o| o.customer.starts_with("APPROVED"))
        .sum(|o| o.id);
    let bounded = LedgerOrder::plan().query(|o| o.id > 0).is_unique();
    assert_eq!(
        (&tenant_orders).explain(&bounded).await?.logical,
        bounded.describe()
    );
    let evidence = (&tenant_orders).explain(&saved).await?;
    assert!(evidence.logical.contains("sum(id)"));
    assert!(!format!("{evidence:?}").contains("APPROVED"));

    let expected = (&tenant_orders).exec(&saved).await?;
    let mut observed = None;
    let (val, report) = (&tenant_orders)
        .exec(&saved)
        .with_monitor(|m| m.on_item(|v, _| observed = Some(*v)))
        .report()
        .await?;
    assert_eq!((val, observed, report.progress.yielded), (expected, Some(expected), 1));

    let (ids, report) = ranked
        .all()
        .report()
        .await?;
    assert_eq!(ids, [1]);
    assert_eq!(report.progress.yielded, 1);
    assert!(report.opened_after <= report.first_row_after.unwrap());
    assert!(report.first_row_after.unwrap() <= report.elapsed);

    // Inner join, left join, and semi-joins (`.has(..)` / `.lacks(..)`):
    let paired = (&tenant_orders)
        .inner_join(&lines, |o, l| o.id == l.order_id)
        .select(|o, l| (o.id, l.id));
    assert!(!paired.explain().await?.steps.is_empty());
    assert_eq!(paired.count().await?, 2);

    let left_paired: Vec<(u64, Option<u64>)> = (&tenant_orders)
        .left_join(&lines, |o, l| o.id == l.order_id)
        .select(|o, l| (o.id, l.id))
        .order_by(|r| (r.0, r.1))
        .all()
        .await?;
    assert_eq!(left_paired, vec![(1, Some(101)), (1, Some(102)), (2, None)]);

    let active_ids: Vec<u64> = (&tenant_orders)
        .has(&lines, |o, l| o.id == l.order_id)
        .select(|o| o.id)
        .all()
        .await?;
    assert_eq!(active_ids, vec![1]);

    let empty_order_ids: Vec<u64> = (&tenant_orders)
        .lacks(&lines, |o, l| o.id == l.order_id)
        .select(|o| o.id)
        .all()
        .await?;
    assert_eq!(empty_order_ids, vec![2]);

    // Projected `.inner_join(..)` -> `.group_by(..)` -> `.select(..)` with Decimal sum:
    let joined_by_region: Vec<(String, u64, Decimal)> = (&tenant_orders)
        .inner_join((&lines).query(|l| l.sku.contains("PRO")), |o, l| {
            o.id == l.order_id
        })
        .select(|o, l| (o.region, l.qty * l.unit_price))
        .group_by(|r| r.0)
        .select(|g| (g.key, g.count(), g.sum(|r| r.1)))
        .order_by(|r| r.0)
        .all()
        .await?;
    assert_eq!(
        joined_by_region,
        vec![("NA-EAST".to_owned(), 2, Decimal::new(30000, 2))]
    );

    let joined_gross: Decimal = (&tenant_orders)
        .inner_join(&lines, |o, l| o.id == l.order_id)
        .sum(|_, l| l.qty * l.unit_price)
        .await?;
    assert_eq!(joined_gross, Decimal::new(300, 0));

    let invalid = (&tenant_orders)
        .inner_join(&lines, |o, l| o.id < l.order_id)
        .sum(|_, l| l.qty * l.unit_price)
        .await;
    assert!(matches!(
        invalid,
        Err(StorageError::Eval(EvalError::UnsupportedJoin(_)))
    ));

    // Step 4 `.rows()` + `.monitor(..)` + `.pages(n)`:
    let mut seen_total = None;
    let mut watched_ids = Vec::new();
    let mon = Monitor::new()
        .on_start(|facts| seen_total = facts.output_total)
        .on_item(|id: &u64, _| watched_ids.push(*id));
    let report = (&tenant_orders)
        .order_by(|o| o.id)
        .select(|o| o.id)
        .rows()
        .monitor(mon)
        .try_for_each::<StorageError, _>(async |_id| Ok(()))
        .await?;
    assert_eq!(seen_total, Some(2));
    assert_eq!(report.progress.yielded, 2);
    assert_eq!(watched_ids, vec![1, 2]);

    let events = std::sync::Mutex::new(Vec::new());
    let mut pages = (&tenant_orders)
        .order_by(|o| o.id)
        .select(|o| o.id)
        .rows()
        .monitor(Monitor::new()
            .on_start(|_| events.lock().unwrap().push(("start", 0)))
            .on_cancel(|p| events.lock().unwrap().push(("cancel", p.yielded))))
        .pages(1);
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

    // `.permit(&permit)` row scope + column-level guard enforcement:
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
    let guard = Guard::new().with(DenySecret);
    let permit = Permit::new(ProtectedOrder::filter(|o| o.tenant_id == 10), guard, false);
    let denied = protected.permit(&permit).all().await;
    assert!(matches!(denied, Err(GuardedError::Denied(_))));
    let permitted_ids = protected
        .permit(&permit)
        .order_by(|o| o.id)
        .pluck(|o| o.id)
        .await?;
    assert_eq!(permitted_ids, vec![1]);

    // Layered boundary permits deduplicate repeated grants; `scoped_permit` lifts
    // the mandatory row scope into same-entity relationship queries.
    let layered = protected.permit(&permit).permit(&permit);
    assert!(matches!((&layered).all().await, Err(GuardedError::Denied(_))));
    assert_eq!((&layered).pluck(|o| o.id).await?, vec![1]);
    let eligible = protected.scoped_permit(&permit);
    let visible = (&protected)
        .has(&eligible, |o, e| o.id == e.id)
        .select(|o| o.secret)
        .all()
        .await?;
    assert_eq!(visible, ["t10-secret"]);

    // Cross-database join refusal:
    let pool2 = sqlx::PgPool::connect(&uri).await?;
    let db2 = Postgres::pool(&pool2);
    let foreign_lines = db2.table_named::<LedgerLine>(&lines_name);
    let cross_err: Result<Vec<u64>, StorageError> = (&tenant_orders)
        .inner_join(&foreign_lines, |o, l| o.id == l.order_id)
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
    fixture.load::<Item>(0, &[]).unwrap();
    assert_eq!(oid(), first);
    assert_eq!(rt.block_on((&left).query(|i| i.id > 0).count().into_future()).unwrap(), 0);
    fixture.load(0, &[Item { id: 3 }]).unwrap();
    assert_eq!(oid(), first);
    assert_eq!(rt.block_on((&left).query(|i| i.id == 3).count().into_future()).unwrap(), 1);
    assert_eq!(rt.block_on((&right).query(|i| i.id == 2).count().into_future()).unwrap(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn existing_postgres_types_support_native_rows_and_predicates() -> anyhow::Result<()> {
    let Some(uri) = discover_uri() else {
        eprintln!("SKIPPED: no PostgreSQL at {LOCAL_URI} and {URI_ENV} is not set");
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
    let pg_epoch_plus = Timestamp::from_micros(pg_epoch.start().micros() + 123);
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
    let types: (String, String, String) = sqlx::query_as(&sql).fetch_one(pool_ref).await?;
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
    use tokio::time::{timeout, Duration};

    let Some(uri) = discover_uri() else { return Ok(()); };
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
    sqlx::query("CREATE TEMP SEQUENCE started").execute(pool).await?;
    sqlx::query("CREATE TEMP VIEW jobs AS SELECT nextval('pg_temp.started') AS id")
        .execute(pool)
        .await?;
    let jobs_tbl = db.table_named::<Job>("jobs");
    let jobs = &jobs_tbl;
    let held = pool.acquire().await?;
    let deadline = Duration::from_millis(20);
    let events = std::sync::Mutex::new(Vec::new());
    let mut blocked = jobs.query(|_| true).rows().monitor(Monitor::new()
        .on_start(|_| events.lock().unwrap().push(("start", 0)))
        .on_cancel(|p| events.lock().unwrap().push(("cancel", p.yielded))));
    assert!(timeout(deadline, blocked.pull(1)).await.is_err());
    drop(blocked);
    assert_eq!(events.into_inner().unwrap(), [("start", 0), ("cancel", 0)]);
    assert!(timeout(
        deadline,
        jobs.query(|_| true)
            .rows()
            .try_for_each::<StorageError, _>(async |_| Ok(())),
    )
    .await
    .is_err());
    tokio::task::yield_now().await;
    drop(held);
    // The pool serves existing waiters first. The first successful read must be #1.
    let mut pages = jobs.select(|j| j.id).rows().pages(1);
    assert_eq!(pages.next().await?, Some(vec![1]));
    assert_eq!(pages.total(), Some(1));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn integer_arithmetic_and_checked_projection_use_the_logical_input() -> anyhow::Result<()> {
    let Some(uri) = discover_uri() else { return Ok(()); };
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
    let mut pages = (&lines).apply(&p).rows().pages(1);
    assert_eq!(pages.next().await?, Some(vec![0]));
    assert_eq!(pages.total(), Some(1));
    drop(pages);

    let mut values = Vec::new();
    (&lines)
        .apply(&p)
        .rows()
        .try_for_each::<StorageError, _>(async |n| {
            values.push(n);
            Ok(())
        })
        .await?;
    assert_eq!(values, [0]);
    Ok(())
}
