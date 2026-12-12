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
        .unwrap_or_else(|why| panic!("PostgreSQL at {uri} is unusable: {why}"));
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
