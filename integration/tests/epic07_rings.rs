//! End-to-end exercise across every execution surface and adapter crate:
//!   1. `Vec<T>` & `&[T]` slices (including zero-copy borrowed `.pairs()` and `left_join`)
//!   2. `linqr_stream::Feed` (zero-poll `UnsupportedDistinct` & `UnsupportedJoin`, O(1) `Decimal` sums)
//!   3. `linqr_sqlite::Sqlite` (SQL store + checked `Decimal` UDFs)
//!   4. `linqr_sqlx::Postgres` (SQL store + live PostgreSQL `NUMERIC` & window checks)
//!   5. `linqr_jsondoc::JsonDoc` (document store + JSON pipeline interpreter)
//!   6. `linqr_mongodb::{Mongo, MongoSync}` (document store + live BSON `Decimal128`)
//!   7. `linqr::policy`, `linqr-garde`, `linqr-cedar`, `linqr-wire`, and multi-relation `Guard::join`

use futures_util::Stream;
use linqr::entity::ColumnDef;
use linqr::guard::{
    guard, AccessDecision, ColumnUsage, Guard, GuardContributor, GuardSourceExt, GuardedError,
};
use linqr::policy::{rules, PolicyExt, Validate};
use linqr::prelude::*;
use linqr::Decimal;
use linqr_conformance::fixture::Tier;
use linqr_garde::GardePolicyExt;
use linqr_jsondoc::{compile_cached_jsondoc, JsonDoc};
use linqr_mongodb::{compile_cached_mongo, live as mongo_live, Mongo, MongoSync};
use linqr_sqlite::Sqlite;
use linqr_sqlx::{live as pg_live, Postgres};
use linqr_store::{lower_to_physical, ProjectionShape, Scalar, StorageError, TerminalDemand};
use linqr_stream::{Feed, FeedError};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("valid decimal literal")
}

#[guard]
#[derive(Queryable, Clone, Debug, PartialEq, Eq)]
struct InvoiceOrder {
    id: u64,
    tenant_id: u64,
    region: String,
    customer: String,
    tier: Tier,
    tax_rate: Decimal,
    #[guard(class = "finance.credit")]
    credit: Option<Decimal>,
}

#[rules]
impl InvoiceOrder {
    fn valid_customer(&self) -> bool {
        self.customer.contains(".")
    }

    fn valid_tax_rate(&self) -> bool {
        self.tax_rate >= Decimal::ZERO && self.tax_rate <= Decimal::new(25, 2)
    }
}

#[guard]
#[derive(Queryable, Clone, Debug, PartialEq, Eq)]
struct InvoiceLine {
    id: u64,
    order_id: u64,
    tenant_id: u64,
    sku: String,
    qty: Decimal,
    unit_price: Decimal,
    rebate: Option<Decimal>,
    #[guard(class = "finance.cost")]
    secret_cost: Decimal,
}

#[derive(Queryable, Clone, Debug, PartialEq, Eq)]
struct RefundClaim {
    id: u64,
    order_id: u64,
    tenant_id: u64,
    reason: String,
}

struct CountingStream<T> {
    items: std::vec::IntoIter<T>,
    polls: Arc<AtomicUsize>,
}

impl<T: Unpin> Stream for CountingStream<T> {
    type Item = T;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        this.polls.fetch_add(1, Ordering::SeqCst);
        Poll::Ready(this.items.next())
    }
}

fn counting_feed<T: Clone + Unpin>(rows: &[T]) -> (Feed<CountingStream<T>>, Arc<AtomicUsize>) {
    let polls = Arc::new(AtomicUsize::new(0));
    let stream = CountingStream {
        items: rows.to_vec().into_iter(),
        polls: Arc::clone(&polls),
    };
    (Feed::new(stream), polls)
}

fn sample_orders() -> Vec<InvoiceOrder> {
    vec![
        InvoiceOrder {
            id: 1,
            tenant_id: 1,
            region: "NA".into(),
            customer: "Acme.Corp [US]".into(),
            tier: Tier::Vip,
            tax_rate: dec("0.0825"),
            credit: Some(dec("15.50")),
        },
        InvoiceOrder {
            id: 2,
            tenant_id: 1,
            region: "EU".into(),
            customer: "Globex.EU*".into(),
            tier: Tier::Standard,
            tax_rate: dec("0.2000"),
            credit: None,
        },
        InvoiceOrder {
            id: 3,
            tenant_id: 1,
            region: "NA".into(),
            customer: "Acme.West+Co".into(),
            tier: Tier::Clearance,
            tax_rate: dec("0.0750"),
            credit: Some(dec("5.00")),
        },
        InvoiceOrder {
            id: 4,
            tenant_id: 1,
            region: "NA".into(),
            customer: "Acme.Refunded".into(),
            tier: Tier::Vip,
            tax_rate: dec("0.0825"),
            credit: None,
        },
        InvoiceOrder {
            id: 5,
            tenant_id: 1,
            region: "EU".into(),
            customer: "Empty.Order".into(),
            tier: Tier::Standard,
            tax_rate: dec("0.1900"),
            credit: None,
        },
        InvoiceOrder {
            id: 6,
            tenant_id: 2,
            region: "NA".into(),
            customer: "Acme.OtherTenant".into(),
            tier: Tier::Vip,
            tax_rate: dec("0.0500"),
            credit: Some(dec("999.99")),
        },
    ]
}

fn sample_lines() -> Vec<InvoiceLine> {
    vec![
        InvoiceLine {
            id: 101,
            order_id: 1,
            tenant_id: 1,
            sku: "SKU-GPU.A100".into(),
            qty: dec("2"),
            unit_price: dec("199.95"),
            rebate: Some(dec("10.00")),
            secret_cost: dec("120.00"),
        },
        InvoiceLine {
            id: 102,
            order_id: 1,
            tenant_id: 1,
            sku: "SKU-NVME.2TB".into(),
            qty: dec("3"),
            unit_price: dec("50.25"),
            rebate: None,
            secret_cost: dec("31.10"),
        },
        InvoiceLine {
            id: 103,
            order_id: 2,
            tenant_id: 1,
            sku: "SKU-GPU.H100".into(),
            qty: dec("1"),
            unit_price: dec("450.00"),
            rebate: Some(dec("25.50")),
            secret_cost: dec("300.00"),
        },
        InvoiceLine {
            id: 104,
            order_id: 3,
            tenant_id: 1,
            sku: "SKU-CABLE.OPT".into(),
            qty: dec("4"),
            unit_price: dec("12.50"),
            rebate: None,
            secret_cost: dec("4.00"),
        },
        InvoiceLine {
            id: 105,
            order_id: 4,
            tenant_id: 1,
            sku: "SKU-GPU.B200".into(),
            qty: dec("1"),
            unit_price: dec("800.00"),
            rebate: None,
            secret_cost: dec("550.00"),
        },
        InvoiceLine {
            id: 106,
            order_id: 1,
            tenant_id: 2,
            sku: "SKU-SPOOF".into(),
            qty: dec("99"),
            unit_price: dec("999.00"),
            rebate: None,
            secret_cost: dec("999.00"),
        },
    ]
}

fn sample_refunds() -> Vec<RefundClaim> {
    vec![
        RefundClaim {
            id: 201,
            order_id: 4,
            tenant_id: 1,
            reason: "damaged".into(),
        },
        RefundClaim {
            id: 202,
            order_id: 1,
            tenant_id: 2,
            reason: "other-tenant".into(),
        },
    ]
}

#[test]
fn document_compiler_shares_cached_doc_pipeline_across_jsondoc_and_mongodb() {
    let build = |needle: &'static str, floor: Decimal| {
        InvoiceOrder::plan()
            .query(move |o| o.customer.contains(needle) && o.tax_rate >= floor)
            .select(|o| o.region)
            .distinct()
            .order_by(|r| *r)
    };
    let (tpl_a, _) = lower_to_physical(
        None,
        &build("Acme.", dec("0.05")),
        TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
    )
    .unwrap();
    let (tpl_b, _) = lower_to_physical(
        None,
        &build("Globex*", dec("0.15")),
        TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
    )
    .unwrap();
    assert_eq!(tpl_a, tpl_b);

    let (json_art, _) = compile_cached_jsondoc(&tpl_a).unwrap();
    let (mongo_art, _) = compile_cached_mongo(&tpl_b).unwrap();
    assert!(
        Arc::ptr_eq(&json_art, mongo_art.doc_pipeline_arc()),
        "JsonDocCompiler and MongoCompiler must share linqr_store::doc's ArtifactCache<DocPipeline>"
    );
}

#[tokio::test]
async fn cross_topology_decimal_contains_distinct_semi_joins_and_projected_join_group_agree() {
    let orders = sample_orders();
    let lines = sample_lines();
    let refunds = sample_refunds();
    let order_slice: &[InvoiceOrder] = &orders;
    let line_slice: &[InvoiceLine] = &lines;
    let refund_slice: &[RefundClaim] = &refunds;

    let t1_orders: Vec<InvoiceOrder> = orders
        .query(|o| o.tenant_id == 1)
        .all()
        .run()
        .unwrap()
        .into_iter()
        .cloned()
        .collect();
    let t1_lines: Vec<InvoiceLine> = lines
        .query(|l| l.tenant_id == 1)
        .all()
        .run()
        .unwrap()
        .into_iter()
        .cloned()
        .collect();
    let t1_refunds: Vec<RefundClaim> = refunds
        .query(|r| r.tenant_id == 1)
        .all()
        .run()
        .unwrap()
        .into_iter()
        .cloned()
        .collect();

    let borrowed_pairs: Vec<(&InvoiceOrder, &InvoiceLine)> = order_slice
        .query(|o| o.tenant_id == 1 && o.customer.contains("Acme."))
        .join(
            line_slice
                .query(|l| l.tenant_id == 1 && l.sku.contains("GPU."))
                .on(|o, l| o.id == l.order_id),
        )
        .pairs()
        .run()
        .unwrap();
    assert_eq!(borrowed_pairs.len(), 2);
    assert!(std::ptr::eq(borrowed_pairs[0].0, &orders[0]));
    assert!(std::ptr::eq(borrowed_pairs[0].1, &lines[0]));

    let distinct_plan = InvoiceOrder::plan()
        .query(|o| o.customer.contains("."))
        .select(|o| o.region)
        .distinct()
        .order_by(|r| *r);
    let distinct_plan_q = InvoiceOrder::plan()
        .query(q!(|o| o.customer.contains(".")))
        .select(q!(|o| o.region))
        .distinct()
        .order_by(q!(|r| *r));
    let expected_regions = vec!["EU".to_string(), "NA".to_string()];
    assert_eq!(
        t1_orders.apply(&distinct_plan).all().run().unwrap(),
        expected_regions
    );
    assert_eq!(
        (&t1_orders[..]).apply(&distinct_plan_q).all().run().unwrap(),
        expected_regions
    );

    let expected_settled_ids: Vec<u64> = t1_orders
        .with((&t1_lines).on(|o, l| o.id == l.order_id))
        .without((&t1_refunds).on(|o, r| o.id == r.order_id))
        .order_by(|o| o.id)
        .select(|o| o.id)
        .all()
        .run()
        .unwrap();
    assert_eq!(expected_settled_ids, vec![1, 2, 3]);

    let scoped_order_slice = order_slice.scoped(|o| o.tenant_id == 1);
    let scoped_line_slice = line_slice.scoped(|l| l.tenant_id == 1);
    let scoped_refund_slice = refund_slice.scoped(|r| r.tenant_id == 1);
    assert_eq!(
        scoped_order_slice
            .with(scoped_line_slice.on(|o, l| o.id == l.order_id))
            .without(scoped_refund_slice.on(|o, r| o.id == r.order_id))
            .order_by(|o| o.id)
            .select(|o| o.id)
            .all()
            .run()
            .unwrap(),
        expected_settled_ids
    );

    let zero = Decimal::ZERO;
    let expected_tier_rollup: Vec<(Tier, u64, Decimal)> = t1_orders
        .without((&t1_refunds).on(|o, r| o.id == r.order_id))
        .join((&t1_lines).on(|o, l| o.id == l.order_id))
        .select(move |o, l| (o.tier, l.qty * l.unit_price - l.rebate.unwrap_or(zero)))
        .group_by(|row| row.0)
        .select(|g| (g.key, g.count(), g.sum(|row| row.1)))
        .order_by(|r| r.0)
        .all()
        .run()
        .unwrap();
    assert_eq!(
        expected_tier_rollup,
        vec![
            (Tier::Clearance, 1, dec("50.00")),
            (Tier::Standard, 1, dec("424.50")),
            (Tier::Vip, 2, dec("540.65")),
        ]
    );
    let expected_net_total = dec("1015.15");

    // 2. `linqr_stream::Feed`
    let (feed_distinct, distinct_polls) = counting_feed(&t1_orders);
    let err = feed_distinct.apply(&distinct_plan).all().await.unwrap_err();
    assert_eq!(err, FeedError::UnsupportedDistinct);
    assert_eq!(distinct_polls.load(Ordering::SeqCst), 0);

    let (feed_left, left_polls) = counting_feed(&t1_orders);
    let (feed_right, right_polls) = counting_feed(&t1_lines);
    let join_err = feed_left
        .with(feed_right.on(|o, l| o.id == l.order_id))
        .count()
        .await
        .unwrap_err();
    assert_eq!(join_err, FeedError::UnsupportedJoin);
    assert_eq!(left_polls.load(Ordering::SeqCst), 0);
    assert_eq!(right_polls.load(Ordering::SeqCst), 0);

    let (feed_lines, line_polls) = counting_feed(&t1_lines);
    let feed_summary: (u64, Decimal, Option<Decimal>, Option<Decimal>) = feed_lines
        .query(|l| !l.sku.contains("B200"))
        .summarize(move |g| {
            (
                g.count(),
                g.sum(move |l| l.qty * l.unit_price - l.rebate.unwrap_or(zero)),
                g.min(|l| l.unit_price),
                g.max(|l| l.unit_price),
            )
        })
        .await
        .unwrap();
    assert_eq!(
        feed_summary,
        (
            4,
            expected_net_total,
            Some(dec("12.50")),
            Some(dec("450.00")),
        )
    );
    assert_eq!(line_polls.load(Ordering::SeqCst), t1_lines.len() + 1);

    // 3. `linqr_sqlite::Sqlite`
    let sqlite_db = Sqlite::in_memory().unwrap();
    let sq_orders_raw = sqlite_db.create_table_named::<InvoiceOrder>("orders").unwrap();
    sqlite_db.insert_named("orders", &orders).unwrap();
    let sq_lines_raw = sqlite_db.create_table_named::<InvoiceLine>("lines").unwrap();
    sqlite_db.insert_named("lines", &lines).unwrap();
    let sq_refunds_raw = sqlite_db.create_table_named::<RefundClaim>("refunds").unwrap();
    sqlite_db.insert_named("refunds", &refunds).unwrap();
    let sq_orders_owned = sq_orders_raw.scoped(|o| o.tenant_id == 1);
    let sq_lines_owned = sq_lines_raw.scoped(|l| l.tenant_id == 1);
    let sq_refunds_owned = sq_refunds_raw.scoped(|r| r.tenant_id == 1);
    let sq_orders = &sq_orders_owned;
    let sq_lines = &sq_lines_owned;
    let sq_refunds = &sq_refunds_owned;

    assert_eq!(
        sq_orders.apply(&distinct_plan).all().await.unwrap(),
        expected_regions
    );
    assert_eq!(
        sq_orders
            .with(sq_lines.on(|o, l| o.id == l.order_id))
            .without(sq_refunds.on(|o, r| o.id == r.order_id))
            .order_by(|o| o.id)
            .select(|o| o.id)
            .all()
            .await
            .unwrap(),
        expected_settled_ids
    );
    assert_eq!(
        sq_orders
            .without(sq_refunds.on(|o, r| o.id == r.order_id))
            .join(sq_lines.on(|o, l| o.id == l.order_id))
            .select(move |o, l| (
                o.tier,
                l.qty * l.unit_price - l.rebate.unwrap_or(zero)
            ))
            .group_by(q!(|row| row.0))
            .select(|g| (g.key, g.count(), g.sum(q!(|row| row.1))))
            .order_by(q!(|r| r.0))
            .all()
            .await
            .unwrap(),
        expected_tier_rollup
    );
    assert_eq!(
        sq_orders
            .without(sq_refunds.on(|o, r| o.id == r.order_id))
            .join(sq_lines.on(|o, l| o.id == l.order_id))
            .sum(|_, l| l.qty * l.unit_price - l.rebate.unwrap_or(zero))
            .await
            .unwrap(),
        expected_net_total
    );

    // 4. `linqr_jsondoc::JsonDoc`
    let json_db = JsonDoc::new();
    json_db.replace_named("orders", &orders).unwrap();
    json_db.replace_named("lines", &lines).unwrap();
    json_db.replace_named("refunds", &refunds).unwrap();
    let jd_orders_owned = json_db
        .collection_named::<InvoiceOrder>("orders")
        .scoped(|o| o.tenant_id == 1);
    let jd_lines_owned = json_db
        .collection_named::<InvoiceLine>("lines")
        .scoped(|l| l.tenant_id == 1);
    let jd_refunds_owned = json_db
        .collection_named::<RefundClaim>("refunds")
        .scoped(|r| r.tenant_id == 1);
    let jd_orders = &jd_orders_owned;
    let jd_lines = &jd_lines_owned;
    let jd_refunds = &jd_refunds_owned;

    assert_eq!(
        jd_orders.apply(&distinct_plan_q).all().run().unwrap(),
        expected_regions
    );
    assert_eq!(
        jd_orders
            .with(jd_lines.on(|o, l| o.id == l.order_id))
            .without(jd_refunds.on(|o, r| o.id == r.order_id))
            .order_by(|o| o.id)
            .select(|o| o.id)
            .all()
            .run()
            .unwrap(),
        expected_settled_ids
    );
    assert_eq!(
        jd_orders
            .without(jd_refunds.on(|o, r| o.id == r.order_id))
            .join(jd_lines.on(|o, l| o.id == l.order_id))
            .select(move |o, l| (o.tier, l.qty * l.unit_price - l.rebate.unwrap_or(zero)))
            .group_by(|row| row.0)
            .select(|g| (g.key, g.count(), g.sum(|row| row.1)))
            .order_by(|r| r.0)
            .all()
            .run()
            .unwrap(),
        expected_tier_rollup
    );
    assert_eq!(
        jd_orders
            .without(jd_refunds.on(|o, r| o.id == r.order_id))
            .join(jd_lines.on(|o, l| o.id == l.order_id))
            .sum(|_, l| l.qty * l.unit_price - l.rebate.unwrap_or(zero))
            .run()
            .unwrap(),
        expected_net_total
    );

    // 5. Live PostgreSQL (`linqr_sqlx::Postgres`) when reachable
    if let Some(pg_uri) = pg_live::discover_uri() {
        let pg_db = Postgres::connect(&pg_uri).await.unwrap();
        let prefix = format!("epic07_pg_{}", std::process::id());
        let ord_tbl = format!("{prefix}_orders");
        let lin_tbl = format!("{prefix}_lines");
        let ref_tbl = format!("{prefix}_refunds");

        let pg_orders_raw = pg_db.create_table_named(&ord_tbl, &orders).await.unwrap();
        let pg_lines_raw = pg_db.create_table_named(&lin_tbl, &lines).await.unwrap();
        let pg_refunds_raw = pg_db.create_table_named(&ref_tbl, &refunds).await.unwrap();
        let pg_orders_owned = pg_orders_raw.scoped(|o| o.tenant_id == 1);
        let pg_lines_owned = pg_lines_raw.scoped(|l| l.tenant_id == 1);
        let pg_refunds_owned = pg_refunds_raw.scoped(|r| r.tenant_id == 1);
        let pg_orders = &pg_orders_owned;
        let pg_lines = &pg_lines_owned;
        let pg_refunds = &pg_refunds_owned;

        assert_eq!(
            pg_orders.apply(&distinct_plan).all().await.unwrap(),
            expected_regions
        );
        assert_eq!(
            pg_orders
                .with(pg_lines.on(|o, l| o.id == l.order_id))
                .without(pg_refunds.on(|o, r| o.id == r.order_id))
                .order_by(|o| o.id)
                .select(|o| o.id)
                .all()
                .await
                .unwrap(),
            expected_settled_ids
        );
        assert_eq!(
            pg_orders
                .without(pg_refunds.on(|o, r| o.id == r.order_id))
                .join(pg_lines.on(|o, l| o.id == l.order_id))
                .select(move |o, l| (o.tier, l.qty * l.unit_price - l.rebate.unwrap_or(zero)))
                .group_by(|row| row.0)
                .select(|g| (g.key, g.count(), g.sum(|row| row.1)))
                .order_by(|r| r.0)
                .all()
                .await
                .unwrap(),
            expected_tier_rollup
        );

        let watched_pg = Mutex::new(Vec::new());
        let pg_report = pg_orders
            .without(pg_refunds.on(|o, r| o.id == r.order_id))
            .join(pg_lines.on(|o, l| o.id == l.order_id))
            .select(move |o, l| (o.tier, l.qty * l.unit_price - l.rebate.unwrap_or(zero)))
            .group_by(|row| row.0)
            .select(|g| (g.key, g.count(), g.sum(|row| row.1)))
            .order_by(|r| r.0)
            .rows()
            .monitor(Monitor::new().on_item(|row: &(Tier, u64, Decimal), _| {
                watched_pg.lock().unwrap().push(*row)
            }))
            .try_for_each::<StorageError, _>(async |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(watched_pg.into_inner().unwrap(), expected_tier_rollup);
        assert_eq!(pg_report.progress.yielded, 3);

        pg_db.drop_table(&ord_tbl).await.unwrap();
        pg_db.drop_table(&lin_tbl).await.unwrap();
        pg_db.drop_table(&ref_tbl).await.unwrap();
    }

    // 6. Live MongoDB (`MongoSync` & `Mongo`) when reachable
    if let Some(mongo_uri) = mongo_live::discover_uri() {
        let db_name = format!("linqr_epic07_{}", std::process::id());
        let sync_db = MongoSync::connect(&mongo_uri, &db_name).unwrap();
        sync_db.replace_ordered_named("orders", &orders).unwrap();
        sync_db.replace_ordered_named("lines", &lines).unwrap();
        sync_db.replace_ordered_named("refunds", &refunds).unwrap();

        let m_orders_owned = sync_db
            .collection_named::<InvoiceOrder>("orders")
            .scoped(|o| o.tenant_id == 1);
        let m_lines_owned = sync_db
            .collection_named::<InvoiceLine>("lines")
            .scoped(|l| l.tenant_id == 1);
        let m_refunds_owned = sync_db
            .collection_named::<RefundClaim>("refunds")
            .scoped(|r| r.tenant_id == 1);
        let m_orders = &m_orders_owned;
        let m_lines = &m_lines_owned;
        let m_refunds = &m_refunds_owned;

        assert_eq!(
            m_orders.apply(&distinct_plan).all().run().unwrap(),
            expected_regions
        );
        assert_eq!(m_orders.apply(&distinct_plan).count().run().unwrap(), 2);
        assert!(m_orders.apply(&distinct_plan).exists().run().unwrap());
        assert_eq!(
            m_orders
                .with(m_lines.on(|o, l| o.id == l.order_id))
                .without(m_refunds.on(|o, r| o.id == r.order_id))
                .order_by(|o| o.id)
                .select(|o| o.id)
                .all()
                .run()
                .unwrap(),
            expected_settled_ids
        );
        assert_eq!(
            m_orders
                .without(m_refunds.on(|o, r| o.id == r.order_id))
                .join(m_lines.on(|o, l| o.id == l.order_id))
                .select(move |o, l| (o.tier, l.qty * l.unit_price - l.rebate.unwrap_or(zero)))
                .group_by(|row| row.0)
                .select(|g| (g.key, g.count(), g.sum(|row| row.1)))
                .order_by(|r| r.0)
                .all()
                .run()
                .unwrap(),
            expected_tier_rollup
        );
        assert_eq!(
            m_orders
                .without(m_refunds.on(|o, r| o.id == r.order_id))
                .join(m_lines.on(|o, l| o.id == l.order_id))
                .sum(|_, l| l.qty * l.unit_price - l.rebate.unwrap_or(zero))
                .run()
                .unwrap(),
            expected_net_total
        );

        let async_db = Mongo::connect(&mongo_uri, &db_name).await.unwrap();
        let am_orders_owned = async_db
            .collection_named::<InvoiceOrder>("orders")
            .scoped(|o| o.tenant_id == 1);
        let am_lines_owned = async_db
            .collection_named::<InvoiceLine>("lines")
            .scoped(|l| l.tenant_id == 1);
        let am_refunds_owned = async_db
            .collection_named::<RefundClaim>("refunds")
            .scoped(|r| r.tenant_id == 1);
        let am_orders = &am_orders_owned;
        let am_lines = &am_lines_owned;
        let am_refunds = &am_refunds_owned;

        let mut pages = am_orders
            .without(am_refunds.on(|o, r| o.id == r.order_id))
            .join(am_lines.on(|o, l| o.id == l.order_id))
            .select(move |o, l| (o.tier, l.qty * l.unit_price - l.rebate.unwrap_or(zero)))
            .group_by(|row| row.0)
            .select(|g| (g.key, g.count(), g.sum(|row| row.1)))
            .order_by(|r| r.0)
            .rows();
        assert_eq!(
            pages.pull(2).await.unwrap(),
            Some(expected_tier_rollup[..2].to_vec())
        );
        assert_eq!(
            pages.pull(2).await.unwrap(),
            Some(expected_tier_rollup[2..].to_vec())
        );
        assert_eq!(pages.pull(2).await.unwrap(), None);

        let watched_mongo = Mutex::new(Vec::new());
        let mongo_report = am_orders
            .with(am_lines.on(|o, l| o.id == l.order_id))
            .without(am_refunds.on(|o, r| o.id == r.order_id))
            .order_by(|o| o.id)
            .select(|o| o.id)
            .rows()
            .monitor(Monitor::new().on_item(|id: &u64, _| watched_mongo.lock().unwrap().push(*id)))
            .try_for_each::<StorageError, _>(async |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(watched_mongo.into_inner().unwrap(), expected_settled_ids);
        assert_eq!(mongo_report.progress.facts, RunFacts::output(3));

        async_db.database().drop().await.unwrap();
    }
}

#[derive(Clone, Copy)]
struct Role {
    finance_cleared: bool,
    veil_only: bool,
}

struct FinanceGuard;

impl GuardContributor<Role> for FinanceGuard {
    fn check_column(
        &self,
        column: &ColumnDef,
        usage: ColumnUsage,
        context: &Role,
    ) -> AccessDecision {
        let class = column
            .notes
            .iter()
            .find(|n| n.owner == "guard" && n.key == "class")
            .map(|n| n.value);
        match class {
            Some("finance.cost" | "finance.credit")
                if !context.finance_cleared && !context.veil_only =>
            {
                AccessDecision::Deny(format!(
                    "restricted column `{}` ({usage:?})",
                    column.path.join(".")
                ))
            }
            Some("finance.cost" | "finance.credit") => AccessDecision::Permit,
            _ => AccessDecision::Abstain,
        }
    }

    fn veil_scalar(&self, column: &ColumnDef, value: &Scalar, context: &Role) -> Option<String> {
        let is_finance = column
            .notes
            .iter()
            .any(|n| n.owner == "guard" && n.key == "class" && n.value.starts_with("finance."));
        if is_finance && !context.finance_cleared {
            match value {
                Scalar::Decimal(_) => Some("[REDACTED DECIMAL]".into()),
                _ => None,
            }
        } else {
            None
        }
    }
}

#[tokio::test]
async fn satellites_rules_garde_cedar_and_multi_relation_guard_join_work_together() {
    let orders = sample_orders();
    let lines = sample_lines();

    assert!(orders[0].valid_customer() && orders[0].valid_tax_rate());
    let policy = InvoiceOrder::policy()
        .must("ORD-CUST", "Customer tag must contain '.'", |o| {
            o.valid_customer()
        })
        .unwrap()
        .must("ORD-TAX", "Tax rate must stay within [0, 0.25]", q!(|o| {
            o.valid_tax_rate()
        }))
        .unwrap();
    assert!(orders.clone().validate(&policy).is_ok());

    let bad = InvoiceOrder {
        id: 99,
        tenant_id: 1,
        region: "NA".into(),
        customer: "NoDotName".into(),
        tier: Tier::Standard,
        tax_rate: dec("0.4500"),
        credit: None,
    };
    let garde_err = policy.validate_garde(&bad).unwrap_err();
    let reported_paths: Vec<String> = garde_err
        .iter()
        .map(|(path, _)| path.to_string())
        .collect();
    assert_eq!(reported_paths, vec!["customer", "tax_rate"]);

    let contains_filter =
        InvoiceOrder::filter(|o| o.customer.contains("Acme.") && o.region == "NA");
    let cedar_when = linqr_cedar::emit_when(&contains_filter).unwrap();
    let cedar_rendered = cedar_when.to_string();
    assert!(
        cedar_rendered.contains("like \"*Acme.*\""),
        "{cedar_rendered}"
    );
    assert!(linqr_cedar::emit_when(&policy.compliant_filter()).is_err());

    let order_guard = Guard::for_entity::<InvoiceOrder>().with(FinanceGuard);
    let line_guard = Guard::for_entity::<InvoiceLine>().with(FinanceGuard);
    let joined_guard = order_guard.join(&line_guard);

    let analyst = Role {
        finance_cleared: false,
        veil_only: false,
    };
    let support = Role {
        finance_cleared: false,
        veil_only: true,
    };
    let controller = Role {
        finance_cleared: true,
        veil_only: false,
    };

    let credit_plan = InvoiceOrder::plan().query(|o| o.credit == Some(dec("15.50")));
    let denied_desc = credit_plan.describe_presented(&order_guard.presenter(&analyst));
    assert!(
        denied_desc.contains("[REDACTED]") && !denied_desc.contains("15.50"),
        "{denied_desc}"
    );
    let veiled_desc = credit_plan.describe_presented(&order_guard.presenter(&support));
    assert!(
        veiled_desc.contains("[REDACTED DECIMAL]") && !veiled_desc.contains("15.50"),
        "{veiled_desc}"
    );

    let sqlite_db = Sqlite::in_memory().unwrap();
    let sq_orders_owned = sqlite_db.create_table_named::<InvoiceOrder>("orders").unwrap();
    sqlite_db.insert_named("orders", &orders).unwrap();
    let sq_lines_owned = sqlite_db.create_table_named::<InvoiceLine>("lines").unwrap();
    sqlite_db.insert_named("lines", &lines).unwrap();
    let sq_orders = &sq_orders_owned;
    let sq_lines = &sq_lines_owned;

    let public_rows: Vec<(String, Decimal)> = sq_orders
        .query(|o| o.tenant_id == 1 && o.id == 1)
        .join(sq_lines.query(|l| l.tenant_id == 1).on(|o, l| o.id == l.order_id))
        .select(|o, l| (o.customer, l.qty * l.unit_price))
        .guarded(&joined_guard, &analyst)
        .order_by(|r| r.1)
        .all()
        .await
        .unwrap();
    assert_eq!(
        public_rows,
        vec![
            ("Acme.Corp [US]".into(), dec("150.75")),
            ("Acme.Corp [US]".into(), dec("399.90")),
        ]
    );

    let denied_res = sq_orders
        .join(sq_lines.on(|o, l| o.id == l.order_id))
        .select(|o, l| (o.id, l.secret_cost))
        .guarded(&joined_guard, &analyst)
        .all()
        .await;
    assert!(matches!(denied_res, Err(GuardedError::Denied(_))));

    let denied_sum = sq_lines
        .guarded(&line_guard, &analyst)
        .query(|l| l.tenant_id == 1)
        .sum(|l| l.secret_cost)
        .await;
    assert!(matches!(denied_sum, Err(GuardedError::Denied(_))));

    let allowed_sum = sq_lines
        .guarded(&line_guard, &controller)
        .query(|l| l.tenant_id == 1)
        .sum(|l| l.secret_cost)
        .await
        .unwrap();
    assert_eq!(allowed_sum, dec("1005.10"));

    let json_db = JsonDoc::new();
    json_db.replace_named("orders", &orders).unwrap();
    json_db.replace_named("lines", &lines).unwrap();
    let jd_orders = json_db.collection_named::<InvoiceOrder>("orders");
    let jd_lines = json_db.collection_named::<InvoiceLine>("lines");
    let jd_denied = (&jd_orders)
        .join((&jd_lines).on(|o, l| o.id == l.order_id))
        .select(|_, l| l.secret_cost)
        .guarded(&joined_guard, &analyst)
        .all()
        .run();
    assert!(matches!(jd_denied, Err(GuardedError::Denied(_))));
}
