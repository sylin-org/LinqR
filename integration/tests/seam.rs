//! Cross-engine federated `.seam()` join integration tests spanning `Sqlite`, `JsonDoc`, and `Vec`.

use linqr::prelude::*;
use linqr_jsondoc::JsonDoc;
use linqr_sqlite::Sqlite;

#[derive(Queryable, Clone, Debug, PartialEq, Eq)]
struct Order {
    id: u64,
    tenant_id: u64,
    tier_id: u64,
    region_code: String,
    amount: i64,
}

#[derive(Queryable, Clone, Debug, PartialEq, Eq)]
struct Tier {
    id: u64,
    label: String,
    discount_pct: i64,
}

#[derive(Queryable, Clone, Debug, PartialEq, Eq)]
struct Region {
    code: String,
    active: bool,
    divisor: i64,
    currency: String,
}

#[tokio::test]
async fn three_way_sqlite_vec_jsondoc_seam_join_sync_and_async() -> anyhow::Result<()> {
    // 1. Orders in SQLite.
    let sqlite = Sqlite::in_memory()?;
    let orders_tbl = sqlite.create_table::<Order>()?;
    sqlite.insert(&[
        Order { id: 1, tenant_id: 7, tier_id: 10, region_code: "US".into(), amount: 100 },
        Order { id: 2, tenant_id: 7, tier_id: 20, region_code: "EU".into(), amount: 250 },
        Order { id: 3, tenant_id: 9, tier_id: 10, region_code: "US".into(), amount: 500 },
        Order { id: 4, tenant_id: 7, tier_id: 30, region_code: "AP".into(), amount: 50 },
    ])?;

    // 2. Tiers in an in-memory Vec.
    let tiers = vec![
        Tier { id: 10, label: "Gold".into(), discount_pct: 15 },
        Tier { id: 20, label: "Silver".into(), discount_pct: 5 },
    ];

    // 3. Regions in JsonDoc.
    let jsondoc = JsonDoc::new();
    let regions_coll = jsondoc.collection::<Region>();
    jsondoc.insert(&[
        Region { code: "US".into(), active: true, divisor: 2, currency: "USD".into() },
        Region { code: "EU".into(), active: true, divisor: 5, currency: "EUR".into() },
        // Inactive row with divisor == 0: must never be seen when scoped to `active`.
        Region { code: "AP".into(), active: false, divisor: 0, currency: "JPY".into() },
    ])?;

    // Tenant-scoped SQLite orders joined with Vec tiers and active-scoped JsonDoc regions.
    let scoped_orders = orders_tbl.scoped(|o| o.tenant_id == 7);
    let scoped_regions = regions_coll.scoped(|r| r.active);

    let sync_rows: Vec<(u64, String, String)> = scoped_orders
        .seam()
        .inner_join((&tiers).seam(), |o, t| o.tier_id == t.id)
        .inner_join(scoped_regions.seam(), |o, _t, r| {
            o.region_code == r.code
        })
        .select(|o, t, r| (o.id, t.label, r.currency))
        .order_by(|row| row.0)
        .all()
        .run()?;
    assert_eq!(
        sync_rows,
        vec![
            (1, "Gold".to_owned(), "USD".to_owned()),
            (2, "Silver".to_owned(), "EUR".to_owned()),
        ]
    );

    // Same 3-way join awaited via `.await`.
    let async_rows: Vec<(u64, String, String)> = scoped_orders
        .seam()
        .inner_join((&tiers).seam(), |o, t| o.tier_id == t.id)
        .inner_join(scoped_regions.seam(), |o, _t, r| {
            o.region_code == r.code
        })
        .select(|o, t, r| (o.id, t.label, r.currency))
        .order_by(|row| row.0)
        .all()
        .await?;
    assert_eq!(async_rows, sync_rows);

    // Left join across SQLite + Vec: order 4 has tier_id 30 (no matching Tier -> None).
    let left_rows: Vec<(u64, Option<String>)> = scoped_orders
        .seam()
        .left_join((&tiers).seam(), |o, t| o.tier_id == t.id)
        .select(|o, t| (o.id, t.label))
        .order_by(|row| row.0)
        .all()
        .run()?;
    assert_eq!(
        left_rows,
        vec![
            (1, Some("Gold".to_owned())),
            (2, Some("Silver".to_owned())),
            (4, None),
        ]
    );

    // Scope-oracle soundness: post-join fallible division `10 / r.divisor == 5` must NOT fail
    // on the inactive AP row whose `divisor == 0`, because `scoped_regions` filters it natively.
    let safe_div: Vec<u64> = scoped_orders
        .seam()
        .inner_join(scoped_regions.seam(), |o, r| o.region_code == r.code)
        .query(|_o, r| 10 / r.divisor == 5)
        .select(|o, _r| o.id)
        .all()
        .run()?;
    assert_eq!(safe_div, vec![1]);

    // Pre-join window preservation: taking only the first tier (id == 10, "Gold") before joining
    // excludes order 2 (tier_id == 20).
    let top_tier = (&tiers).order_by(|t| t.id).take(1).seam();
    let windowed_ids: Vec<u64> = scoped_orders
        .seam()
        .inner_join(top_tier, |o, t| o.tier_id == t.id)
        .select(|o, _t| o.id)
        .all()
        .run()?;
    assert_eq!(windowed_ids, vec![1]);

    // Empty left short-circuit + count terminal.
    let empty_count = orders_tbl
        .scoped(|o| o.tenant_id == 999)
        .seam()
        .inner_join((&tiers).seam(), |o, t| o.tier_id == t.id)
        .count()
        .run()?;
    assert_eq!(empty_count, 0);

    Ok(())
}

#[derive(Queryable, Clone, Debug, PartialEq, Eq)]
struct LineItem {
    #[linqr(key)]
    tenant_id: u64,
    #[linqr(key)]
    id: u64,
    order_id: u64,
    qty: i64,
}

#[derive(Queryable, Clone, Debug, PartialEq, Eq)]
struct Refund {
    id: u64,
    tenant_id: u64,
    order_id: u64,
}

#[tokio::test]
async fn seam_phase2_semi_joins_having_composite_pushdown_and_bounded_streaming() -> anyhow::Result<()> {
    let sqlite = Sqlite::in_memory()?;
    let orders_tbl = sqlite.create_table::<Order>()?;
    sqlite.insert(&[
        Order { id: 1, tenant_id: 7, tier_id: 10, region_code: "US".into(), amount: 100 },
        Order { id: 2, tenant_id: 7, tier_id: 20, region_code: "EU".into(), amount: 250 },
        Order { id: 3, tenant_id: 9, tier_id: 10, region_code: "US".into(), amount: 500 },
        Order { id: 4, tenant_id: 7, tier_id: 20, region_code: "US".into(), amount: 50 },
    ])?;

    let jsondoc = JsonDoc::new();
    let lines_coll = jsondoc.collection::<LineItem>();
    jsondoc.insert(&[
        // Tenant 7, Order 1: 2 lines, total qty = 12
        LineItem { tenant_id: 7, id: 101, order_id: 1, qty: 5 },
        LineItem { tenant_id: 7, id: 102, order_id: 1, qty: 7 },
        // Tenant 7, Order 2: 1 line, total qty = 3
        LineItem { tenant_id: 7, id: 103, order_id: 2, qty: 3 },
        // Tenant 9, Order 4 (different tenant! composite join on (tenant_id, order_id) must reject!)
        LineItem { tenant_id: 9, id: 104, order_id: 4, qty: 99 },
    ])?;

    let refunds = vec![Refund { id: 1, tenant_id: 7, order_id: 2 }];
    let tiers = vec![
        Tier { id: 10, label: "Gold".into(), discount_pct: 15 },
        Tier { id: 20, label: "Silver".into(), discount_pct: 5 },
    ];

    let scoped_orders = orders_tbl.scoped(|o| o.tenant_id == 7);
    let scoped_lines = lines_coll.scoped(|l| l.tenant_id == 7);

    // 1. Composite equijoin (`o.tenant_id == l.tenant_id && o.id == l.order_id`) across SQLite + JsonDoc!
    let composite_sync: Vec<(u64, u64, i64)> = orders_tbl
        .seam()
        .inner_join(lines_coll.seam(), |o, l| {
            o.tenant_id == l.tenant_id && o.id == l.order_id
        })
        .query(|o, _l| o.tenant_id == 7)
        .select(|o, l| (o.id, l.id, l.qty))
        .order_by(|r| (r.0, r.1))
        .all()
        .run()?;
    assert_eq!(composite_sync, vec![(1, 101, 5), (1, 102, 7), (2, 103, 3)]);

    // 2. Cross-source `.has`, `.lacks`, `.with`, `.without` + chained `.inner_join` across 3 engines!
    let has_ids: Vec<u64> = scoped_orders
        .seam()
        .has(scoped_lines.seam(), |o, l| o.id == l.order_id)
        .select(|o| o.id)
        .order_by(|id| *id)
        .all()
        .run()?;
    assert_eq!(has_ids, vec![1, 2]);

    let lacks_ids: Vec<u64> = scoped_orders
        .seam()
        .lacks(scoped_lines.seam(), |o, l| o.id == l.order_id)
        .select(|o| o.id)
        .all()
        .run()?;
    assert_eq!(lacks_ids, vec![4]);

    // Chained `.with` (JsonDoc) + `.without` (Vec) + `.inner_join` (Vec) on SQLite orders!
    let settled_with_tier: Vec<(u64, String)> = scoped_orders
        .seam()
        .with(scoped_lines.seam().on(|o, l| o.id == l.order_id))
        .without((&refunds).seam().on(|o, r| o.id == r.order_id))
        .inner_join((&tiers).seam(), |o, t| o.tier_id == t.id)
        .select(|o, t| (o.id, t.label))
        .all()
        .run()?;
    assert_eq!(settled_with_tier, vec![(1, "Gold".to_owned())]);

    // 3. Server-pushed `.having(..)` across `.seam()` and `.seam_async()` + `Query::seam_async()`!
    let multi_line_orders: Vec<u64> = scoped_orders
        .seam()
        .with(
            scoped_lines
                .seam()
                .having(|m| m.at_least(2))
                .on(|o, l| o.id == l.order_id),
        )
        .select(|o| o.id)
        .all()
        .run()?;
    assert_eq!(multi_line_orders, vec![1]);

    let high_qty_async: Vec<u64> = scoped_orders
        .query(|o| o.amount >= 50)
        .seam_async()
        .with(
            scoped_lines
                .seam_async()
                .having(|m| m.sum(|l| l.qty).above(10))
                .on(|o, l| o.id == l.order_id),
        )
        .select(|o| o.id)
        .all()
        .await?;
    assert_eq!(high_qty_async, vec![1]);

    // 4. Bounded-memory chunked `Rows` / `Pages` streaming proof (> 2 * SEAM_IN_BATCH = 1,200 rows):
    // Rows 1..=900 map to region "US" (divisor = 2). Rows 901..=1200 map to region "POISON"
    // (divisor = 0!). Pulling the first 3 rows via `.rows()` or `.pages(2)` must stream ONLY the
    // first 512-row chunk and NEVER evaluate the poison tail chunk!
    let big_sqlite = Sqlite::in_memory()?;
    let big_orders_tbl = big_sqlite.create_table::<Order>()?;
    let big_orders: Vec<Order> = (1..=1200u64)
        .map(|id| Order {
            id,
            tenant_id: 1,
            tier_id: 10,
            region_code: if id <= 900 { "US".into() } else { "POISON".into() },
            amount: 100,
        })
        .collect();
    big_sqlite.insert(&big_orders)?;

    let region_store = JsonDoc::new();
    let region_coll = region_store.collection::<Region>();
    region_store.insert(&[
        Region { code: "US".into(), active: true, divisor: 2, currency: "USD".into() },
        Region { code: "POISON".into(), active: true, divisor: 0, currency: "XXX".into() },
    ])?;

    // Sync `Rows::pull_sync(3)` stops in chunk 0 without touching rows 901..=1200!
    let mut sync_cursor = big_orders_tbl
        .order_by(|o| o.id)
        .seam()
        .inner_join(region_coll.seam(), |o, r| o.region_code == r.code)
        .query(|o, r| o.amount / r.divisor == 50)
        .select(|o, r| (o.id, r.currency))
        .rows();
    let first_three = sync_cursor.pull_sync(3)?.expect("non-empty batch");
    assert_eq!(
        first_three,
        vec![
            (1, "USD".to_owned()),
            (2, "USD".to_owned()),
            (3, "USD".to_owned()),
        ]
    );
    assert_eq!(sync_cursor.position(), 3);
    drop(sync_cursor);

    // Async `Pages::next().await` over `.seam_async()` also streams chunk 0 lazily!
    let mut async_pages = big_orders_tbl
        .order_by(|o| o.id)
        .seam_async()
        .inner_join(region_coll.seam_async(), |o, r| o.region_code == r.code)
        .query(|o, r| o.amount / r.divisor == 50)
        .select(|o, _r| o.id)
        .rows()
        .pages(4);
    let page1 = async_pages.next().await?.expect("first page");
    assert_eq!(page1, vec![1, 2, 3, 4]);
    drop(async_pages);

    Ok(())
}
