//! Live PostgreSQL 17 conformance and end-to-end join, semi-join, grouping, decimal, watch, and
//! paging suite.
//!
//! Discovers PostgreSQL from `LINQR_TEST_POSTGRES_URI` or `127.0.0.1:5432`. Without a reachable
//! server, normal `cargo test` prints `SKIPPED` and passes; `cargo test -p linqr-sqlx --test live_pg -- --include-ignored`
//! enforces that a live server is reachable and certifies the supported capabilities.

use linqr::prelude::*;
use linqr::Decimal;
use linqr_conformance::fixture::*;
use linqr_conformance::*;
use linqr_sqlx::live::{discover_uri, Fixture, LOCAL_URI, URI_ENV};
use linqr_sqlx::{PgDatabase, SqlxRefusal};
use linqr_storage::*;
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
        self.rt.block_on(table.database().exec_template_rows(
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
        self.rt.block_on(table.database().exec_template_count(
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
        self.rt.block_on(table.database().exec_template_exists(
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
        self.rt.block_on(table.database().exec_template_aggregate(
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
        self.rt.block_on(table.database().exec_template_projected(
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
            left.database()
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
    rt.block_on(PgDatabase::connect(&uri))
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
    let expected: Vec<CapabilityTag> = CapabilityTag::ALL.iter().copied()
        .filter(|capability| !matches!(capability, CapabilityTag::ExactDecimalDivision | CapabilityTag::TextPattern))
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

#[tokio::test(flavor = "current_thread")]
async fn live_pg_database_supports_scoped_joins_semi_joins_decimal_grouping_watch_and_paging(
) -> anyhow::Result<()> {
    let Some(uri) = discover_uri() else {
        return Ok(());
    };
    let db = PgDatabase::connect(&uri).await?;
    let orders_name = next_table_name("orders");
    let lines_name = next_table_name("lines");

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

    // Sealed tenant scope + semi-join `.with(..)` & `.without(..)`:
    let tenant_orders = orders.scoped(|o| o.tenant_id == 10);
    let ranked = (&tenant_orders)
        .query(|o| o.customer.contains_at_least(["APPROVED", ": ", "unlisted"], 2))
        .order_by(|o| o.id).take(2).select(|o| o.id);
    let evidence = ranked.explain().await?;
    assert_eq!(evidence.engine, "PostgreSQL");
    assert!(evidence.scans_table() || evidence.uses_index(), "{evidence:?}");
    assert!(!format!("{evidence:?}").contains("APPROVED"));
    assert!(ranked.explain().await?.cache_hit);
    let saved = LedgerOrder::plan().query(|o| o.customer.starts_with("APPROVED")).sum(|o| o.id);
    let bounded = LedgerOrder::plan().query(|o| o.id > 0).is_unique();
    assert_eq!((&tenant_orders).explain(&bounded).await?.logical, bounded.describe());
    let evidence = (&tenant_orders).explain(&saved).await?;
    assert!(evidence.logical.contains("sum(id)"));
    assert!(!format!("{evidence:?}").contains("APPROVED"));
    let expected = (&tenant_orders).run(&saved).await?;
    let mut observed = None;
    let delivery = (&tenant_orders).observe(&saved).on_each(|v| observed = Some(v)).await?;
    assert_eq!((observed, delivery.yielded), (Some(expected), 1));
    let mut report = None;
    let ids = ranked.on_finish(|r| report = Some(r)).all().await?;
    assert_eq!(ids, [1]);
    let report = report.unwrap();
    assert_eq!(report.progress.yielded, 1);
    assert!(report.opened_after <= report.first_row_after.unwrap());
    assert!(report.first_row_after.unwrap() <= report.elapsed);

    let paired = (&tenant_orders)
        .join((&lines).on(|o, l| o.id == l.order_id))
        .select(|o, l| (o.id, l.id));
    assert!(!paired.explain().await?.steps.is_empty());
    assert_eq!(paired.count().await?, 2);

    let active_ids: Vec<u64> = (&tenant_orders)
        .with((&lines).on(|o, l| o.id == l.order_id))
        .select(|o| o.id)
        .await?;
    assert_eq!(active_ids, vec![1]);

    let empty_order_ids: Vec<u64> = (&tenant_orders)
        .without((&lines).on(|o, l| o.id == l.order_id))
        .select(|o| o.id)
        .await?;
    assert_eq!(empty_order_ids, vec![2]);

    // Projected `.join(..)` -> `.group_by(..)` -> `.select(..)` with Decimal sum, `.contains(..)`,
    // watch with exact output total, and paging:
    let joined_by_region: Vec<(String, u64, Decimal)> = (&tenant_orders)
        .join((&lines).query(|l| l.sku.contains("PRO")).on(|o, l| o.id == l.order_id))
        .select(|o, l| (o.region, l.qty * l.unit_price))
        .group_by(|r| r.0)
        .select(|g| (g.key, g.count(), g.sum(|r| r.1)))
        .order_by(|r| r.0)
        .await?;
    assert_eq!(
        joined_by_region,
        vec![("NA-EAST".to_owned(), 2, Decimal::new(30000, 2))]
    );

    let joined_gross: Decimal = (&tenant_orders)
        .join((&lines).on(|o, l| o.id == l.order_id))
        .sum(|_, l| l.qty * l.unit_price)
        .await?;
    assert_eq!(joined_gross, Decimal::new(300, 0));

    let invalid = (&tenant_orders)
        .join((&lines).on(|o, l| o.id < l.order_id))
        .sum(|_, l| l.qty * l.unit_price)
        .await;
    assert!(matches!(
        invalid,
        Err(StorageError::Eval(EvalError::UnsupportedJoin(_)))
    ));

    // Watched execution with exact output total + async pager:
    let counted_orders = tenant_orders.clone().with_exact_output_total();
    let mut seen_total = None;
    let mut watched_ids = Vec::new();
    let progress = (&counted_orders)
        .order_by(|o| o.id)
        .select(|o| o.id)
        .watch()
        .on_start(|facts| seen_total = facts.output_total)
        .on_each(|id| watched_ids.push(id))
        .await?;
    assert_eq!(seen_total, Some(2));
    assert_eq!(progress.yielded, 2);
    assert_eq!(watched_ids, vec![1, 2]);

    let mut pager = (&counted_orders).order_by(|o| o.id).select(|o| o.id).paging();
    let p1 = pager.pull(1).await?.unwrap();
    assert_eq!(p1, vec![1]);
    assert_eq!(pager.total(), Some(2));
    drop(pager);

    // Cross-database join refusal:
    let db2 = PgDatabase::connect(&uri).await?;
    let foreign_lines = db2.table_named::<LedgerLine>(&lines_name);
    let cross_err: Result<Vec<u64>, StorageError> = (&tenant_orders)
        .join((&foreign_lines).on(|o, l| o.id == l.order_id))
        .select(|o, _| o.id)
        .await;
    assert!(matches!(
        cross_err.unwrap_err().reason::<SqlxRefusal>(),
        Some(SqlxRefusal::CrossDatabaseJoin)
    ));

    db.drop_table(&orders_name).await?;
    db.drop_table(&lines_name).await?;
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
                .fetch_one(left.database().pool()),
        )
        .unwrap()
    };
    let first = oid();
    fixture.load::<Item>(0, &[]).unwrap();
    assert_eq!(oid(), first);
    assert_eq!(rt.block_on(left.query(|i| i.id > 0).count()).unwrap(), 0);
    fixture.load(0, &[Item { id: 3 }]).unwrap();
    assert_eq!(oid(), first);
    assert_eq!(rt.block_on(left.query(|i| i.id == 3).count()).unwrap(), 1);
    assert_eq!(rt.block_on(right.query(|i| i.id == 2).count()).unwrap(), 1);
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
    let db = PgDatabase::new(pool);
    #[derive(Debug, PartialEq, Queryable)]
    struct NativeNumbers {
        small: i16,
        number: i32,
        optional: Option<i32>,
        label: String,
    }
    sqlx::query("CREATE TEMP TABLE native_numbers AS SELECT -3::smallint AS small, \
        42::integer AS number, NULL::integer AS optional, 'é☃'::varchar AS label")
        .execute(db.pool()).await?;
    let numbers = db.table_named::<NativeNumbers>("native_numbers");
    assert_eq!(numbers.query(|r| r.number == 42).all().await?, [NativeNumbers {
        small: -3, number: 42, optional: None, label: "é☃".to_owned(),
    }]);
    assert_eq!(numbers.select(|r| (r.label.len(), r.label.chars().count())).all().await?, [(5, 2)]);

    sqlx::query("SET TIME ZONE 'America/New_York'")
        .execute(db.pool())
        .await?;
    sqlx::query(
        "CREATE TEMP TABLE native_events (
            id UUID PRIMARY KEY, due DATE NOT NULL, created TIMESTAMPTZ NOT NULL,
            forwarded_to UUID, rescheduled DATE, finished TIMESTAMPTZ
        )",
    )
    .execute(db.pool())
    .await?;
    sqlx::query(
        "INSERT INTO native_events VALUES
        ('80000000-0000-0000-0000-000000000001', DATE '5000000-01-01',
         TIMESTAMPTZ '2000-01-01 05:30:00.000123+05:30', NULL, NULL, NULL),
        ('00000000-0000-0000-0000-000000000009', DATE '0001-01-01 BC',
         TIMESTAMPTZ '1969-12-31 23:59:59.999999+00', '80000000-0000-0000-0000-000000000001',
         DATE '2000-01-01', TIMESTAMPTZ '1970-01-01 00:00:00.000001+00')",
    )
    .execute(db.pool())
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

    let events = db.table_named::<NativeEvent>("native_events");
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
    let generated = db.create_table_named(&name, &seed).await?;
    assert_eq!(generated.order_by(|row| row.id).all().await?, seed);
    let sql = format!("SELECT pg_typeof(id)::text, pg_typeof(due)::text, pg_typeof(created)::text FROM {name} LIMIT 1");
    let types: (String, String, String) = sqlx::query_as(&sql).fetch_one(db.pool()).await?;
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
    .execute(db.pool())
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
        .execute(db.pool())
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
    let db = PgDatabase::new(sqlx::postgres::PgPoolOptions::new()
        .max_connections(1).connect(&uri).await?);
    #[derive(Queryable)]
    struct Job { id: i64 }

    // A sequence records evaluation even when the client no longer reads rows.
    sqlx::query("CREATE TEMP SEQUENCE started").execute(db.pool()).await?;
    sqlx::query("CREATE TEMP VIEW jobs AS SELECT nextval('pg_temp.started') AS id")
        .execute(db.pool()).await?;
    let jobs = db.table_named::<Job>("jobs");
    let counted = jobs.clone().with_exact_output_total();
    let held = db.pool().acquire().await?;
    for source in [&jobs, &counted] {
        let deadline = Duration::from_millis(20);
        assert!(timeout(deadline, source.query(|_| true).paging().pull(1)).await.is_err());
        assert!(timeout(deadline, source.query(|_| true).on_each(|_| {}).run()).await.is_err());
    }
    tokio::task::yield_now().await;
    drop(held);
    // The pool serves existing waiters first. The first successful read must be #1.
    let mut pager = counted.select(|j| j.id).paging();
    assert_eq!(pager.pull(1).await?, Some(vec![1]));
    assert_eq!(pager.total(), Some(1));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn integer_arithmetic_and_checked_projection_use_the_logical_input() -> anyhow::Result<()> {
    let Some(uri) = discover_uri() else { return Ok(()); };
    let db = PgDatabase::new(sqlx::postgres::PgPoolOptions::new()
        .max_connections(1).connect(&uri).await?);
    #[derive(Queryable)]
    struct Line { id: i64, price: i64, qty: i64, n: i64 }

    sqlx::query("CREATE TEMP TABLE narrow_lines AS SELECT 1 AS id, 50000 AS price, \
        50000 AS qty, 9223372036854775807::bigint AS n UNION ALL SELECT 2, 0, 1, -1")
        .execute(db.pool()).await?;
    let lines = db.table_named::<Line>("narrow_lines");
    assert_eq!(lines.sum(|l| l.price * l.qty).await?, 2_500_000_000);
    assert_eq!(lines.query(|l| l.id == 1).select(|l| l.price * l.qty).all().await?, [2_500_000_000]);
    assert_eq!(lines.sum(|l| l.price * 50_000).await?, 2_500_000_000);
    assert!(matches!(lines.select(|l| l.n + l.qty).all().await,
        Err(StorageError::Eval(EvalError::ArithmeticOverflow))));
    let p = Line::plan().order_by(|l| (l.n, l.id)).take(1).select(|l| l.n + 1);
    let counted = lines.clone().with_exact_output_total();
    for (source, total) in [(&lines, None), (&counted, Some(1))] {
        let mut page = source.apply(&p).paging();
        assert_eq!(page.pull(1).await?, Some(vec![0]));
        assert_eq!(page.total(), total);
        drop(page);
        let mut values = Vec::new();
        source.apply(&p).on_each(|n| values.push(n)).run().await?;
        assert_eq!(values, [0]);
    }
    Ok(())
}
