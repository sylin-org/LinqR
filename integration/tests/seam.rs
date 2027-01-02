//! Cross-engine federated `locally` join integration tests spanning `Sqlite`, `JsonDoc`, and `Vec`.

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
    let orders_tbl = sqlite.blocking().create_table::<Order>()?;
    sqlite.insert(&[
        Order {
            id: 1,
            tenant_id: 7,
            tier_id: 10,
            region_code: "US".into(),
            amount: 100,
        },
        Order {
            id: 2,
            tenant_id: 7,
            tier_id: 20,
            region_code: "EU".into(),
            amount: 250,
        },
        Order {
            id: 3,
            tenant_id: 9,
            tier_id: 10,
            region_code: "US".into(),
            amount: 500,
        },
        Order {
            id: 4,
            tenant_id: 7,
            tier_id: 30,
            region_code: "AP".into(),
            amount: 50,
        },
    ])?;

    // 2. Tiers in an in-memory Vec.
    let tiers = vec![
        Tier {
            id: 10,
            label: "Gold".into(),
            discount_pct: 15,
        },
        Tier {
            id: 20,
            label: "Silver".into(),
            discount_pct: 5,
        },
    ];

    // 3. Regions in JsonDoc.
    let jsondoc = JsonDoc::new();
    let regions_coll = jsondoc.collection::<Region>();
    jsondoc.insert(&[
        Region {
            code: "US".into(),
            active: true,
            divisor: 2,
            currency: "USD".into(),
        },
        Region {
            code: "EU".into(),
            active: true,
            divisor: 5,
            currency: "EUR".into(),
        },
        // Inactive row with divisor == 0: must never be seen when scoped to `active`.
        Region {
            code: "AP".into(),
            active: false,
            divisor: 0,
            currency: "JPY".into(),
        },
    ])?;

    // Tenant-scoped SQLite orders joined with Vec tiers and active-scoped JsonDoc regions.
    let scoped_orders = orders_tbl.scoped(|o| o.tenant_id == 7);
    let scoped_regions = regions_coll.scoped(|r| r.active);

    let (orders, labels, regions) = locally((&scoped_orders, &tiers, &scoped_regions), 20);
    let sync_rows: Vec<(u64, String, String)> = (&orders)
        .join((&labels).on(|o, t| o.tier_id == t.id))
        .join((&regions).on(|o, _t, r| o.region_code == r.code))
        .select(|o, t, r| (o.id, t.label, r.currency))
        .order_by(|row| row.0)
        .all()?;
    assert_eq!(
        sync_rows,
        vec![
            (1, "Gold".to_owned(), "USD".to_owned()),
            (2, "Silver".to_owned(), "EUR".to_owned()),
        ]
    );

    // Same 3-way join awaited via `.await`.
    let worker = sqlite.table::<Order>().scoped(|o| o.tenant_id == 7);
    let (remote, prices, countries) = locally((&worker, &tiers, &scoped_regions), 20);
    let async_rows: Vec<(u64, String, String)> = remote
        .join(prices.on(|o, t| o.tier_id == t.id))
        .join(countries.on(|o, _t, r| o.region_code == r.code))
        .select(|o, t, r| (o.id, t.label, r.currency))
        .order_by(|row| row.0)
        .all()
        .await?;
    assert_eq!(async_rows, sync_rows);

    // Left join across SQLite + Vec: order 4 has tier_id 30 (no matching Tier -> None).
    let left_rows: Vec<(u64, Option<String>)> = (&orders)
        .left_join((&labels).on(|o, t| o.tier_id == t.id))
        .select(|o, t| (o.id, t.label))
        .order_by(|row| row.0)
        .all()?;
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
    let safe_div: Vec<u64> = (&orders)
        .join((&regions).on(|o, r| o.region_code == r.code))
        .query(|_o, r| 10 / r.divisor == 5)
        .select(|o, _r| o.id)
        .all()?;
    assert_eq!(safe_div, vec![1]);

    // Pre-join window preservation: taking only the first tier (id == 10, "Gold") before joining
    // excludes order 2 (tier_id == 20).
    let (orders, top_tier) = locally((&scoped_orders, tiers.order_by(|t| t.id).take(1)), 20);
    let windowed_ids: Vec<u64> = (&orders)
        .join(top_tier.on(|o, t| o.tier_id == t.id))
        .select(|o, _t| o.id)
        .all()?;
    assert_eq!(windowed_ids, vec![1]);

    // Reverse the inputs to exercise a scoped async driver as the probed branch.
    let (tiers_first, orders_next) = locally((&tiers, &worker), 20);
    let by_tier = tiers_first
        .join(orders_next.on(|t, o| t.id == o.tier_id))
        .select(|t, o| (t.id, o.amount))
        .stream()
        .pull(4)
        .await?;
    assert_eq!(by_tier, Some(vec![(10, 100), (20, 250)]));

    // Empty left short-circuit + count terminal.
    let empty = orders_tbl.scoped(|o| o.tenant_id == 999);
    let (empty, tiers) = locally((&empty, &tiers), 0);
    let empty_count = empty.join(tiers.on(|o, t| o.tier_id == t.id)).count()?;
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
async fn seam_phase2_semi_joins_having_composite_pushdown_and_bounded_streaming()
-> anyhow::Result<()> {
    let sqlite = Sqlite::in_memory()?;
    let orders_tbl = sqlite.blocking().create_table::<Order>()?;
    sqlite.insert(&[
        Order {
            id: 1,
            tenant_id: 7,
            tier_id: 10,
            region_code: "US".into(),
            amount: 100,
        },
        Order {
            id: 2,
            tenant_id: 7,
            tier_id: 20,
            region_code: "EU".into(),
            amount: 250,
        },
        Order {
            id: 3,
            tenant_id: 9,
            tier_id: 10,
            region_code: "US".into(),
            amount: 500,
        },
        Order {
            id: 4,
            tenant_id: 7,
            tier_id: 20,
            region_code: "US".into(),
            amount: 50,
        },
    ])?;

    let jsondoc = JsonDoc::new();
    let lines_coll = jsondoc.collection::<LineItem>();
    jsondoc.insert(&[
        // Tenant 7, Order 1: 2 lines, total qty = 12
        LineItem {
            tenant_id: 7,
            id: 101,
            order_id: 1,
            qty: 5,
        },
        LineItem {
            tenant_id: 7,
            id: 102,
            order_id: 1,
            qty: 7,
        },
        // Tenant 7, Order 2: 1 line, total qty = 3
        LineItem {
            tenant_id: 7,
            id: 103,
            order_id: 2,
            qty: 3,
        },
        // Tenant 9, Order 4 (different tenant! composite join on (tenant_id, order_id) must reject!)
        LineItem {
            tenant_id: 9,
            id: 104,
            order_id: 4,
            qty: 99,
        },
    ])?;

    let refunds = vec![Refund {
        id: 1,
        tenant_id: 7,
        order_id: 2,
    }];
    let tiers = vec![
        Tier {
            id: 10,
            label: "Gold".into(),
            discount_pct: 15,
        },
        Tier {
            id: 20,
            label: "Silver".into(),
            discount_pct: 5,
        },
    ];

    let scoped_orders = orders_tbl.scoped(|o| o.tenant_id == 7);
    let scoped_lines = lines_coll.scoped(|l| l.tenant_id == 7);

    // 1. Composite equijoin (`o.tenant_id == l.tenant_id && o.id == l.order_id`) across SQLite + JsonDoc!
    let (all_orders, all_lines) = locally((&orders_tbl, &lines_coll), 20);
    let composite_sync: Vec<(u64, u64, i64)> = all_orders
        .join(all_lines.on(|o, l| o.tenant_id == l.tenant_id && o.id == l.order_id))
        .query(|o, _l| o.tenant_id == 7)
        .select(|o, l| (o.id, l.id, l.qty))
        .order_by(|r| (r.0, r.1))
        .all()?;
    assert_eq!(composite_sync, vec![(1, 101, 5), (1, 102, 7), (2, 103, 3)]);

    // 2. Cross-source `.with`, `.without` + chained `.join` across 3 engines!
    let (orders, lines, refunds, labels) =
        locally((&scoped_orders, &scoped_lines, &refunds, &tiers), 20);
    let has_ids: Vec<u64> = (&orders)
        .with((&lines).on(|o, l| o.id == l.order_id))
        .select(|o| o.id)
        .order_by(|id| *id)
        .all()?;
    assert_eq!(has_ids, vec![1, 2]);

    let lacks_ids: Vec<u64> = (&orders)
        .without((&lines).on(|o, l| o.id == l.order_id))
        .select(|o| o.id)
        .all()?;
    assert_eq!(lacks_ids, vec![4]);

    // Chained `.with` (JsonDoc) + `.without` (Vec) + `.join` (Vec) on SQLite orders!
    let settled_with_tier: Vec<(u64, String)> = (&orders)
        .with((&lines).on(|o, l| o.id == l.order_id))
        .without(refunds.on(|o, r| o.id == r.order_id))
        .join((&labels).on(|o, t| o.tier_id == t.id))
        .select(|o, t| (o.id, t.label))
        .all()?;
    assert_eq!(settled_with_tier, vec![(1, "Gold".to_owned())]);

    // Both execution modes qualify the same relationship.
    let lines_for = Rel::<Order, LineItem>::new(|o, l| o.id == l.order_id);
    let multi_line_orders: Vec<u64> = (&orders)
        .with(lines_for.on(&lines).at_least(2))
        .select(|o| o.id)
        .all()?;
    assert_eq!(multi_line_orders, vec![1]);

    let worker = sqlite.table::<Order>().scoped(|o| o.tenant_id == 7);
    let (orders, lines) = locally((worker.query(|o| o.amount >= 50), &scoped_lines), 20);
    let high_qty_async: Vec<u64> = orders
        .with(lines_for.on(lines).sum(|l| l.qty).above(10))
        .select(|o| o.id)
        .all()
        .await?;
    assert_eq!(high_qty_async, vec![1]);

    // 4. Bounded-memory chunked `Rows` / `Chunks` streaming proof (> 2 * SEAM_IN_BATCH = 1,200 rows):
    // Rows 1..=900 map to region "US" (divisor = 2). Rows 901..=1200 map to region "POISON"
    // (divisor = 0!). Pulling the first 3 rows via `.stream()` or `.chunks(2)` must stream ONLY the
    // first 512-row chunk and NEVER evaluate the poison tail chunk!
    let big_sqlite = Sqlite::in_memory()?;
    let big_orders_tbl = big_sqlite.blocking().create_table::<Order>()?;
    let big_orders: Vec<Order> = (1..=1200u64)
        .map(|id| Order {
            id,
            tenant_id: 1,
            tier_id: 10,
            region_code: if id <= 900 {
                "US".into()
            } else {
                "POISON".into()
            },
            amount: 100,
        })
        .collect();
    big_sqlite.insert(&big_orders)?;

    let region_store = JsonDoc::new();
    let region_coll = region_store.collection::<Region>();
    region_store.insert(&[
        Region {
            code: "US".into(),
            active: true,
            divisor: 2,
            currency: "USD".into(),
        },
        Region {
            code: "POISON".into(),
            active: true,
            divisor: 0,
            currency: "XXX".into(),
        },
    ])?;

    // Sync `Rows::pull(3)` stops in chunk 0 without touching rows 901..=1200!
    let (orders, regions) = locally((big_orders_tbl.order_by(|o| o.id), &region_coll), 2000);
    let mut sync_cursor = orders
        .join(regions.on(|o, r| o.region_code == r.code))
        .query(|o, r| o.amount / r.divisor == 50)
        .select(|o, r| (o.id, r.currency))
        .stream();
    let first_three = sync_cursor.pull(3)?.expect("non-empty batch");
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

    // Async `Chunks::next().await` on the worker also streams chunk 0 lazily!
    let worker = big_sqlite.table::<Order>();
    let (orders, regions) = locally((worker.order_by(|o| o.id), &region_coll), 2000);
    let mut async_pages = orders
        .join(regions.on(|o, r| o.region_code == r.code))
        .query(|o, r| o.amount / r.divisor == 50)
        .select(|o, _r| o.id)
        .chunks(4)
        .unwrap();
    let page1 = async_pages.next().await?.expect("first page");
    assert_eq!(page1, vec![1, 2, 3, 4]);
    drop(async_pages);

    Ok(())
}

// Drive identical in-memory fixtures through both backend implementations.
// The mixed-source cases above test family selection separately.
macro_rules! branch {
    ($mode:ident, $input:expr) => {
        linqr::seam::LocalInput::<linqr::$mode>::local($input, 10_000)
    };
}

fn region(divisor: i64, active: bool) -> Region {
    Region {
        code: "US".into(),
        active,
        divisor,
        currency: "USD".into(),
    }
}

#[tokio::test]
async fn rejected_last_place_still_exhausts_the_join_window() -> anyhow::Result<()> {
    let left = vec![region(1, false), region(0, true)];
    let right = vec![region(1, true)];
    macro_rules! joined {
        ($mode:ident, $n:expr) => {
            branch!($mode, &left)
                .join(branch!($mode, &right).on(|l, r| l.code == r.code))
                .select(|l, _| (l.divisor, l.active))
                .query(|row| 10 / row.0 == 10)
                .take($n)
                .query(|row| row.1)
        };
    }

    // The first row consumes the only place before the final filter rejects it.
    let expected = (&left)
        .query(|r| 10 / r.divisor == 10)
        .take(1)
        .query(|r| r.active)
        .select(|r| (r.divisor, r.active))
        .all()?;
    assert!(expected.is_empty());
    assert_eq!(joined!(SyncAdapter, 1).count()?, 0);
    assert_eq!(joined!(AsyncAdapter, 1).all().await?, expected);
    assert_eq!(joined!(SyncAdapter, 1).all()?, expected);
    assert_eq!(joined!(SyncAdapter, 1).stream().pull(2)?, None);
    assert_eq!(joined!(AsyncAdapter, 1).stream().pull(2).await?, None);

    // Widening the window makes the second row's error observable.
    assert!(matches!(
        joined!(SyncAdapter, 2).all(),
        Err(SeamError::Eval(EvalError::DivisionByZero))
    ));
    assert!(matches!(
        joined!(AsyncAdapter, 2).stream().pull(2).await,
        Err(PageError::Source(SeamError::Eval(
            EvalError::DivisionByZero
        )))
    ));
    Ok(())
}

#[tokio::test]
async fn join_windows_span_chunks_and_drain_accepted_rows() -> anyhow::Result<()> {
    let n = linqr::seam::SEAM_IN_BATCH;
    let mut left = vec![region(1, true); n + 3];
    left[n].divisor = 2;
    left[n + 1].active = false;
    left[n + 2].divisor = 0;
    let right = vec![region(1, true)];
    macro_rules! joined {
        ($mode:ident) => {
            branch!($mode, &left)
                .join(branch!($mode, &right).on(|l, r| l.code == r.code))
                .select(|l, _| (l.divisor, l.active))
                .query(|row| 10 / row.0 > 0)
                .skip(n - 1)
                .take(3)
                .query(|row| row.1)
        };
    }
    let mut sync = joined!(SyncAdapter).stream();
    let mut pages = joined!(AsyncAdapter).chunks(1).unwrap();
    for divisor in [1, 2] {
        let expected = Some(vec![(divisor, true)]);
        assert_eq!(sync.pull(1)?, expected);
        assert_eq!(pages.next().await?, expected);
    }
    assert_eq!(sync.pull(1)?, None);
    assert_eq!(pages.next().await?, None);
    Ok(())
}

#[tokio::test]
async fn exhausted_semi_join_does_not_pull_another_chunk() -> anyhow::Result<()> {
    let n = linqr::seam::SEAM_IN_BATCH;
    let mut left = vec![region(1, false); n];
    left.push(region(0, true));
    let right = vec![region(1, true)];
    // Put the division on the source. Even fetching the next chunk would fail.
    macro_rules! joined {
        ($mode:ident) => {
            branch!($mode, left.query(|l| 10 / l.divisor == 10))
                .with(branch!($mode, &right).on(|l, r| l.code == r.code))
                .take(n)
                .query(|l| l.active)
                .join(branch!($mode, &right).on(|l, r| l.code == r.code))
                .select(|l, _| l.divisor)
                .stream()
        };
    }
    assert_eq!(joined!(SyncAdapter).pull(1)?, None);
    assert_eq!(joined!(AsyncAdapter).pull(1).await?, None);
    Ok(())
}

#[tokio::test]
async fn join_windows_restart_after_sort_and_group_boundaries() -> anyhow::Result<()> {
    // Sorting the first four rows puts 6 first. Skipping it leaves group totals
    // of 4 (inactive) and 3 (active). Sorting before the take would divide by zero.
    let left = vec![
        region(1, true),
        region(2, true),
        region(4, false),
        region(6, true),
        region(0, false),
    ];
    let right = vec![region(1, true)];
    macro_rules! grouped {
        ($mode:ident) => {
            branch!($mode, &left)
                .join(branch!($mode, &right).on(|l, r| l.code == r.code))
                .select(|l, _| (l.divisor, l.active))
                .take(4)
                .order_by(|row| 12 / row.0)
                .skip(1)
                .group_by(|row| row.1)
                .select(|g| (g.key(), g.0.sum()))
                .order_by(|row| row.1)
                .take(1)
        };
    }
    let expected = vec![(true, 3)];
    assert_eq!(grouped!(SyncAdapter).all()?, expected);
    assert_eq!(
        grouped!(AsyncAdapter).stream().pull(2).await?,
        Some(expected)
    );
    Ok(())
}

// Field demand includes join-only keys and filters. Reading the unrelated
// non-finite column would fail before the result could be projected.
#[derive(Clone, Queryable)]
struct Quote {
    tenant: i64,
    symbol: String,
    price: i64,
    unused: f64,
}

fn quote(tenant: i64, symbol: &str, price: i64) -> Quote {
    Quote {
        tenant,
        symbol: symbol.into(),
        price,
        unused: f64::NAN,
    }
}

#[tokio::test]
async fn windowed_right_preserves_duplicates_and_null_padding_across_chunks() -> anyhow::Result<()>
{
    let n = linqr::seam::SEAM_IN_BATCH;
    let mut left = vec![quote(1, "A", 1); n];
    left.extend([quote(2, "A", 2), quote(1, "B", 3), quote(1, "A", 4)]);
    let right = vec![
        quote(1, "A", 20),
        quote(1, "A", 10),
        quote(2, "A", 30),
        quote(1, "B", 40),
    ];
    macro_rules! joined {
        ($mode:ident) => {
            branch!($mode, &left)
                .left_join(
                    branch!($mode, (&right).take(3))
                        .on(|l, r| l.tenant == r.tenant && l.symbol == r.symbol),
                )
                .select(|l, r| (l.price, r.price))
        };
    }
    let mut expected = [(1, Some(20)), (1, Some(10))].repeat(n);
    expected.extend([(2, Some(30)), (3, None), (4, Some(20)), (4, Some(10))]);
    assert_eq!(joined!(SyncAdapter).all()?, expected);
    assert_eq!(joined!(AsyncAdapter).all().await?, expected);
    assert_eq!(
        joined!(SyncAdapter)
            .stream()
            .pull(expected.len() + 1)?
            .unwrap(),
        expected
    );
    assert_eq!(
        joined!(AsyncAdapter)
            .stream()
            .pull(expected.len() + 1)
            .await?
            .unwrap(),
        expected
    );
    Ok(())
}

#[tokio::test]
async fn composite_probes_match_whole_keys_and_preserve_input_order() -> anyhow::Result<()> {
    let n = linqr::seam::SEAM_IN_BATCH;
    let left = (0..=n)
        .map(|i| quote(i as i64, if i == 1 || i == n { "B" } else { "A" }, 1))
        .collect::<Vec<_>>();
    let right = vec![
        quote(n as i64, "B", 3),
        quote(0, "A", 1),
        quote(0, "B", 99),
        quote(0, "A", 2),
        quote(n as i64, "A", 99),
    ];
    macro_rules! joined {
        ($mode:ident) => {
            branch!($mode, &left)
                .join(
                    branch!($mode, &right).on(|l, r| l.tenant == r.tenant && l.symbol == r.symbol),
                )
                .select(|_, r| r.price)
        };
    }
    assert_eq!(joined!(SyncAdapter).all()?, [1, 2, 3]);
    assert_eq!(
        joined!(AsyncAdapter).stream().pull(5).await?,
        Some(vec![1, 2, 3])
    );
    assert_eq!(
        branch!(SyncAdapter, &left)
            .with(
                branch!(SyncAdapter, &right)
                    .on(|l, r| l.tenant == r.tenant && l.symbol == r.symbol)
            )
            .select(|l| l.tenant)
            .all()?,
        [0, n as i64]
    );
    assert_eq!(
        branch!(AsyncAdapter, &left)
            .without(
                branch!(AsyncAdapter, &right)
                    .on(|l, r| l.tenant == r.tenant && l.symbol == r.symbol)
            )
            .select(|l| l.tenant)
            .count()
            .await?,
        n - 1
    );
    Ok(())
}

#[tokio::test]
async fn predicate_joins_evaluate_pairs_in_order_and_semi_joins_stop_on_a_match()
-> anyhow::Result<()> {
    let left = vec![quote(1, "A", 12), quote(2, "B", 6)];
    let right = vec![quote(3, "A", 2), quote(4, "C", 3)];
    macro_rules! joined {
        ($mode:ident) => {
            branch!($mode, &left)
                .left_join(branch!($mode, &right).on(|l, r| l.price / r.price > 3))
                .select(|l, r| (l.tenant, r.tenant))
        };
    }
    let expected = vec![(1, Some(3)), (1, Some(4)), (2, None)];
    assert_eq!(
        joined!(SyncAdapter).stream().pull(4)?,
        Some(expected.clone())
    );
    assert_eq!(joined!(AsyncAdapter).all().await?, expected);
    let right = vec![quote(3, "A", 2), quote(4, "C", 0)];
    assert_eq!(
        branch!(AsyncAdapter, &left)
            .with(branch!(AsyncAdapter, &right).on(|l, r| l.price / r.price > 1))
            .select(|l| l.tenant)
            .all()
            .await?,
        [1, 2]
    );
    assert!(matches!(
        branch!(SyncAdapter, &left)
            .join(branch!(SyncAdapter, &right).on(|l, r| l.price / r.price > 1))
            .select(|l, _| l.tenant)
            .all(),
        Err(SeamError::Eval(EvalError::DivisionByZero))
    ));
    Ok(())
}

#[tokio::test]
async fn federated_reductions_preserve_checked_projection_demand() -> anyhow::Result<()> {
    let left = vec![quote(1, "A", 12), quote(1, "B", 6)];
    let right = vec![quote(1, "A", 2), quote(1, "B", 0)];
    macro_rules! joined {
        ($mode:ident) => {
            branch!($mode, &left)
                .join(branch!($mode, &right).on(|l, r| l.symbol == r.symbol))
                .select(|l, r| (l.price, l.price / r.price))
        };
    }
    assert!(joined!(SyncAdapter).at_least(1)?);
    assert!(joined!(AsyncAdapter).exists().await?);
    assert_eq!(joined!(SyncAdapter).take(1).sum(|r| r.0)?, 12);
    assert!(matches!(
        joined!(AsyncAdapter).at_least(2).await,
        Err(SeamError::Eval(EvalError::DivisionByZero))
    ));
    assert!(matches!(
        joined!(SyncAdapter).count(),
        Err(SeamError::Eval(EvalError::DivisionByZero))
    ));
    assert!(matches!(
        joined!(AsyncAdapter).sum(|r| r.0).await,
        Err(SeamError::Eval(EvalError::DivisionByZero))
    ));
    Ok(())
}

#[tokio::test]
async fn federated_float_keys_use_numeric_equality_and_checked_values() -> anyhow::Result<()> {
    let left = vec![-0.0_f64, 2.0];
    let right = vec![0.0_f64, -0.0];
    let matched = branch!(AsyncAdapter, &left)
        .join(branch!(AsyncAdapter, &right).on(|l, r| *l == *r))
        .select(|l, _| *l)
        .all()
        .await?;
    assert_eq!(matched, [0.0, 0.0]);
    assert_eq!(
        branch!(SyncAdapter, &left)
            .without(branch!(SyncAdapter, &right).on(|l, r| *l == *r))
            .all()?,
        [2.0]
    );

    let invalid = vec![f64::NAN];
    assert!(
        branch!(SyncAdapter, &left)
            .join(branch!(SyncAdapter, (&invalid).take(1)).on(|l, r| *l == *r))
            .select(|l, _| *l)
            .all()
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn a_semi_join_window_precedes_an_outer_probe() -> anyhow::Result<()> {
    let left = vec![quote(1, "B", 10)];
    let right = vec![quote(1, "A", 1), quote(1, "B", 2)];
    let eligible = vec![quote(1, "A", 0), quote(1, "B", 0)];
    macro_rules! joined {
        ($mode:ident) => {
            branch!($mode, &left)
                .left_join(
                    branch!($mode, &right)
                        .with(branch!($mode, &eligible).on(|r, e| r.symbol == e.symbol))
                        .take(1)
                        .on(|l, r| l.symbol == r.symbol),
                )
                .select(|_, r| r.price)
        };
    }
    assert_eq!(joined!(SyncAdapter).all()?, [None]);
    assert_eq!(
        joined!(AsyncAdapter).stream().pull(2).await?,
        Some(vec![None])
    );
    Ok(())
}

#[tokio::test]
async fn local_limits_count_native_rows_across_sources_and_reset_each_run() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Tier>()?;
    db.insert(&[
        Tier {
            id: 1,
            label: "open".into(),
            discount_pct: 2,
        },
        Tier {
            id: 2,
            label: "hidden".into(),
            discount_pct: 0,
        },
    ])?;
    let visible = table.scoped(|t| t.id == 1);
    let ids = vec![1_u64, 1, 2];
    // Three left rows plus one permitted right row. The hidden row
    // neither spends budget nor reaches the fallible post-join predicate.
    let (left, right) = locally((&ids, &visible), 4);
    for _ in 0..2 {
        let answer = (&left)
            .join((&right).on(|id, t| *id == t.id))
            .query(|_, t| 10 / t.discount_pct > 0)
            .count()
            .await?;
        assert_eq!(answer, 2);
    }
    let (left, right) = locally((&ids, &visible), 3);
    assert!(matches!(
        left.join(right.on(|id, t| *id == t.id)).count().await,
        Err(SeamError::RowLimit { limit: 3 })
    ));
    let direct = db.blocking().table::<Tier>();
    let (left, right) = locally((&ids, &direct), 4);
    assert!(matches!(
        left.with(right.on(|id, t| *id == t.id))
            .select(|id| *id)
            .all(),
        Err(SeamError::RowLimit { limit: 4 })
    ));
    Ok(())
}

#[tokio::test]
async fn repeated_probes_spend_the_same_cursor_budget() -> anyhow::Result<()> {
    let n = linqr::seam::SEAM_IN_BATCH;
    let ids = vec![1_i64; n + 1];
    let keys = vec![1_i64];
    let (left, right) = locally((&ids, &keys), n + 2);
    // The batch path probes the one key once. A cursor probes it twice.
    assert_eq!((&left).join((&right).on(|l, r| *l == *r)).count()?, n + 1);
    let mut rows = left
        .join(right.on(|l, r| *l == *r))
        .select(|l, _| *l)
        .stream();
    assert_eq!(rows.pull(n)?.unwrap().len(), n);
    assert!(
        matches!(rows.pull(1), Err(PageError::Source(SeamError::RowLimit { limit })) if limit == n + 2)
    );

    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Tier>()?;
    db.insert(&[Tier {
        id: 1,
        label: "one".into(),
        discount_pct: 0,
    }])?;
    let ids = vec![1_u64; n + 1];
    let (left, right) = locally((&ids, &table), n + 2);
    let mut rows = left
        .join(right.on(|l, r| *l == r.id))
        .select(|l, _| *l)
        .stream();
    assert_eq!(rows.pull(n).await?.unwrap().len(), n);
    assert!(
        matches!(rows.pull(1).await, Err(PageError::Source(SeamError::RowLimit { limit })) if limit == n + 2)
    );
    Ok(())
}

#[test]
fn local_limits_apply_before_expansion_and_cannot_be_relaxed_by_rebinding() -> anyhow::Result<()> {
    let ids = vec![1_i64; 3];
    let (a, b) = locally((&ids, &ids), 6);
    assert_eq!((&a).join((&b).on(|x, y| *x == *y)).count()?, 9);

    let (strict, _) = locally((&ids, &ids), 5);
    for (left, right) in [(&strict, &b), (&a, &strict)] {
        assert!(matches!(
            left.join(right.on(|x, y| *x == *y)).count(),
            Err(SeamError::RowLimit { limit: 5 })
        ));
    }

    // A failed run does not exhaust the next independent execution.
    assert_eq!(a.join(b.on(|x, y| *x == *y)).count()?, 9);
    Ok(())
}

#[tokio::test]
async fn bounded_local_terminals_and_send_cursors_share_a_tight_budget() -> anyhow::Result<()> {
    fn assert_send<T: Send>(_: &T) {}
    tokio::spawn(async {
        let db = Sqlite::in_memory()?;
        let worker = db.create_table::<Tier>()?;
        db.insert(&[Tier {
            id: 1,
            label: "one".into(),
            discount_pct: 1,
        }])?;
        let direct = db.blocking().table::<Tier>();
        let ids = vec![1_u64; 20];
        // One left row and its single match. A second pull would exceed the budget.
        {
            let (left, right) = locally((&ids, &direct), 2);
            let sync = || {
                (&left)
                    .join((&right).on(|l, r| *l == r.id))
                    .select(|l, _| *l)
            };
            assert_eq!(sync().first()?, Some(1));
            assert_eq!(sync().take(1).all()?, [1]);
            assert!(sync().exists()?);
            assert!(sync().at_least(1)?);
            assert!(sync().take(0).all()?.is_empty());
        }

        let (left, right) = locally((&ids, &worker), 2);
        let selected = || {
            (&left)
                .join((&right).on(|l, r| *l == r.id))
                .select(|l, _| *l)
        };
        assert_eq!(selected().first().await?, Some(1));
        assert_eq!(selected().take(1).all().await?, [1]);
        assert!(selected().exists().await?);
        assert!(selected().at_least(1).await?);
        assert!(selected().take(0).all().await?.is_empty());
        assert!(matches!(
            selected().order_by(|n| *n).first().await,
            Err(SeamError::RowLimit { limit: 2 })
        ));
        assert!(matches!(
            selected().all().await,
            Err(SeamError::RowLimit { limit: 2 })
        ));
        let mut rows = selected().take(1).stream();
        assert_send(&rows);
        assert_eq!(rows.next().await?, Some(1));
        let mut pages = selected().take(1).chunks(1)?;
        assert_send(&pages);
        assert_eq!(pages.next().await?, Some(vec![1]));
        anyhow::Ok(())
    })
    .await?
}

#[tokio::test]
async fn every_borrowed_collection_can_supply_a_local_branch() -> anyhow::Result<()> {
    use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Tier>()?;
    db.insert(&[Tier {
        id: 1,
        label: "one".into(),
        discount_pct: 1,
    }])?;
    let keys = [1_u64, 3];
    macro_rules! check {
        ($collection:expr) => {{
            let input = $collection;
            let (left, right) = locally((&input, &keys), 4);
            assert_eq!(left.join(right.on(|a, b| *a == *b)).count()?, 1);
            let (left, right) = locally((&input, &table), 4);
            let mut rows = left
                .join(right.on(|a, b| *a == b.id))
                .select(|a, _| *a)
                .stream();
            assert_eq!(rows.next().await?, Some(1));
            assert!(rows.next().await?.is_none());
        }};
    }
    check!([1_u64, 2]);
    check!(VecDeque::from([1_u64, 2]));
    check!(BTreeSet::from([1_u64, 2]));
    check!(HashSet::from([1_u64, 2]));
    check!(BTreeMap::from([("one", 1_u64), ("two", 2)]));
    check!(HashMap::from([("one", 1_u64), ("two", 2)]));
    let scoped = keys.under(&u64::rule(|id| *id == 3));
    let (left, right) = locally((&scoped, &table), 4);
    assert!(!left.join(right.on(|a, b| *a == b.id)).exists().await?);
    Ok(())
}
