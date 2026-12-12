//! Live PostgreSQL 17 conformance and end-to-end join, semi-join, grouping, decimal, watch, and
//! paging suite.
//!
//! Discovers PostgreSQL from `LINQR_TEST_POSTGRES_URI` or `127.0.0.1:5432`. Without a reachable
//! server, normal `cargo test` prints `SKIPPED` and passes; `cargo test -p linqr-sqlx --test live_pg -- --include-ignored`
//! enforces that a live server is reachable and certifies all 34/34 capabilities + all 11 mutants.

use linqr::prelude::*;
use linqr::Decimal;
use linqr_conformance::fixture::*;
use linqr_conformance::*;
use linqr_sqlx::live::{discover_uri, LOCAL_URI, URI_ENV};
use linqr_sqlx::{PgDatabase, SqlxRefusal};
use linqr_storage::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

struct SharedPg {
    rt: tokio::runtime::Runtime,
    db: PgDatabase,
}

fn shared_pg() -> Option<&'static SharedPg> {
    static PG: OnceLock<Option<SharedPg>> = OnceLock::new();
    PG.get_or_init(|| {
        let Some(uri) = discover_uri() else {
            eprintln!("SKIPPED: no PostgreSQL at {LOCAL_URI} and {URI_ENV} is not set");
            return None;
        };
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime for live_pg");
        let db = rt
            .block_on(PgDatabase::connect(&uri))
            .unwrap_or_else(|why| panic!("PostgreSQL at {uri} is unusable: {why}"));
        Some(SharedPg { rt, db })
    })
    .as_ref()
}

fn next_table_name(tag: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "_linqr_pg_{}_{}_{}",
        std::process::id(),
        tag,
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

#[derive(Clone)]
struct PgTarget(&'static SharedPg);

impl ConformanceTarget for PgTarget {
    const NAME: &'static str = "linqr-sqlx (postgres)";

    fn execute_rows<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<T>, StorageError> {
        let tbl = next_table_name("r");
        self.0.rt.block_on(async {
            self.0.db.create_table_named(&tbl, seed).await?;
            let res = self.0.db.exec_template_rows(tpl, params, std::slice::from_ref(&tbl)).await;
            let _ = self.0.db.drop_table(&tbl).await;
            res
        })
    }

    fn execute_count<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<usize, StorageError> {
        let tbl = next_table_name("c");
        self.0.rt.block_on(async {
            self.0.db.create_table_named(&tbl, seed).await?;
            let res = self.0.db.exec_template_count(tpl, params, std::slice::from_ref(&tbl)).await;
            let _ = self.0.db.drop_table(&tbl).await;
            res
        })
    }

    fn execute_exists<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<bool, StorageError> {
        let tbl = next_table_name("e");
        self.0.rt.block_on(async {
            self.0.db.create_table_named(&tbl, seed).await?;
            let res = self.0.db.exec_template_exists(tpl, params, std::slice::from_ref(&tbl)).await;
            let _ = self.0.db.drop_table(&tbl).await;
            res
        })
    }

    fn execute_aggregate<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Scalar>, StorageError> {
        let tbl = next_table_name("a");
        self.0.rt.block_on(async {
            self.0.db.create_table_named(&tbl, seed).await?;
            let res = self.0.db.exec_template_aggregate(tpl, params, std::slice::from_ref(&tbl)).await;
            let _ = self.0.db.drop_table(&tbl).await;
            res
        })
    }

    fn execute_projected<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let tbl = next_table_name("p");
        self.0.rt.block_on(async {
            self.0.db.create_table_named(&tbl, seed).await?;
            let res = self.0.db.exec_template_projected(tpl, params, std::slice::from_ref(&tbl)).await;
            let _ = self.0.db.drop_table(&tbl).await;
            res
        })
    }

    fn execute_multi_projected<L: TckEntity, R: TckEntity>(
        &self,
        left_seed: &[L],
        right_seed: &[R],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let left_tbl = next_table_name("ml");
        let right_tbl = next_table_name("mr");
        self.0.rt.block_on(async {
            self.0.db.create_table_named(&left_tbl, left_seed).await?;
            if let Err(e) = self.0.db.create_table_named(&right_tbl, right_seed).await {
                let _ = self.0.db.drop_table(&left_tbl).await;
                return Err(e);
            }
            let slots = relation_slot_count(tpl);
            let mut tables = Vec::with_capacity(slots);
            tables.push(left_tbl.clone());
            for _ in 1..slots {
                tables.push(right_tbl.clone());
            }
            let res = self.0.db.exec_template_projected(tpl, params, &tables).await;
            let _ = self.0.db.drop_table(&left_tbl).await;
            let _ = self.0.db.drop_table(&right_tbl).await;
            res
        })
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
fn postgres_is_certified_across_all_34_capabilities_and_every_mutant_is_caught() {
    let Some(pg) = shared_pg() else { return };
    let report = certify(&PgTarget(pg)).unwrap_or_else(|why| panic!("{why}"));
    let expected: Vec<CapabilityTag> = CapabilityTag::ALL.to_vec();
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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

    // Synchronous `Joined::sum` inside multi-thread tokio test:
    let joined_gross: Decimal = (&tenant_orders)
        .join((&lines).on(|o, l| o.id == l.order_id))
        .sum(|_, l| l.qty * l.unit_price)?;
    assert_eq!(joined_gross, Decimal::new(300, 0));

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
