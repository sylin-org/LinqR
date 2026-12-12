//! End-to-end exercise of Epic 06 (ADR 0026: Unified Aggregates and Server-Side Group Pushdown)
//! across all five execution surfaces:
//!   1. `Vec<T>`
//!   2. `&[T]` slices (and `Scoped<&[T]>`)
//!   3. `linqr_stream::Feed` (and `ScopedFeed`)
//!   4. `linqr_sqlite::AsyncSqliteDb` (and `ScopedSqliteDb`)
//!   5. `linqr_mongodb::{MongoCollection, AsyncMongoCollection}` (and `Scoped*`)

use futures_util::Stream;
use linqr::entity::ColumnDef;
use linqr::ir::{AggregateOp, ValueKind};
use linqr::prelude::*;
use linqr_guard::{
    guard, AccessDecision, ColumnUsage, Guard, GuardContributor, GuardSourceExt,
    GuardedCollectionQuery, GuardedError,
};
use linqr_mongodb::{live, AsyncMongoCollection};
use linqr_sqlite::{AsyncSqliteDb, SqliteStore};
use linqr_storage::StorageError;
use linqr_stream::{Feed, FeedError};
use serde::{Deserialize, Serialize};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};

/// Declaration order (`Prospect < Qualified < Proposal < Won`) intentionally disagrees with
/// alphabetical order (`Proposal < Prospect < Qualified < Won`).
#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
enum Stage {
    Prospect,
    Qualified,
    Proposal,
    Won,
}

#[guard]
#[derive(Queryable, Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Deal {
    id: u64,
    tenant_id: u64,
    region: String,
    stage: Stage,
    open: bool,
    amount: i64,
    bonus: Option<i64>,
    rep: Option<String>,
    #[guard(class = "finance.margin")]
    secret_margin: i64,
}

#[derive(Projection, Clone, Debug, PartialEq, Eq)]
struct StageRollup {
    stage: Stage,
    deals: u64,
    revenue: i64,
    lowest: Option<i64>,
    highest: Option<i64>,
}

/// Stream wrapper counting upstream `poll_next` calls so zero-poll refusals are proven directly.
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

fn deals() -> Vec<Deal> {
    // Chosen so every group and filtered subset has power-of-two counts (1, 2, 4, or 8)
    // for exact binary64 averages across all engines without ULP ambiguity.
    vec![
        Deal {
            id: 1,
            tenant_id: 1,
            region: "NA".into(),
            stage: Stage::Won,
            open: false,
            amount: 400,
            bonus: Some(40),
            rep: Some("ana".into()),
            secret_margin: 120,
        },
        Deal {
            id: 2,
            tenant_id: 1,
            region: "NA".into(),
            stage: Stage::Proposal,
            open: true,
            amount: 200,
            bonus: Some(20),
            rep: Some("ana".into()),
            secret_margin: 60,
        },
        Deal {
            id: 3,
            tenant_id: 1,
            region: "EU".into(),
            stage: Stage::Prospect,
            open: true,
            amount: 100,
            bonus: None,
            rep: None,
            secret_margin: 15,
        },
        Deal {
            id: 4,
            tenant_id: 1,
            region: "EU".into(),
            stage: Stage::Qualified,
            open: true,
            amount: 300,
            bonus: Some(60),
            rep: Some("bo".into()),
            secret_margin: 90,
        },
        Deal {
            id: 5,
            tenant_id: 1,
            region: "EU".into(),
            stage: Stage::Proposal,
            open: true,
            amount: 500,
            bonus: None,
            rep: None,
            secret_margin: 150,
        },
        Deal {
            id: 6,
            tenant_id: 2,
            region: "NA".into(),
            stage: Stage::Won,
            open: false,
            amount: 800,
            bonus: Some(80),
            rep: Some("cy".into()),
            secret_margin: 300,
        },
        Deal {
            id: 7,
            tenant_id: 2,
            region: "APAC".into(),
            stage: Stage::Prospect,
            open: true,
            amount: 160,
            bonus: None,
            rep: None,
            secret_margin: 25,
        },
        Deal {
            id: 8,
            tenant_id: 2,
            region: "APAC".into(),
            stage: Stage::Qualified,
            open: true,
            amount: 240,
            bonus: None,
            rep: Some("bo".into()),
            secret_margin: 55,
        },
    ]
}

#[tokio::test]
async fn unified_whole_query_aggregates_agree_across_all_five_surfaces() -> anyhow::Result<()> {
    let data = deals();
    let slice: &[Deal] = &data;
    let sqlite = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&data)?));

    // Tenant 1 open deals: IDs 2 (Proposal, 200, Some(20)), 3 (Prospect, 100, None),
    // 4 (Qualified, 300, Some(60)), 5 (Proposal, 500, None).
    // count = 4, sum(amount) = 1100, min(amount) = Some(100), max(amount) = Some(500),
    // avg(amount) = Some(275.0); bonus non-null = [20, 60] -> sum = 80, avg = Some(40.0).
    // Declaration-order stage extremes: min = Prospect (NOT Proposal!), max = Proposal (NOT Qualified!).
    let open_plan = Deal::plan().query(|d| d.open);
    let expected_five = (4u64, 1100i64, Some(100i64), Some(500i64), Some(275.0f64));
    let expected_stages = (Some(Stage::Prospect), Some(Stage::Proposal));
    let expected_bonus = (4u64, 80i64, Some(20i64), Some(60i64), Some(40.0f64));

    // 1. Vec<Deal>
    let t1_vec: Vec<Deal> = data.iter().filter(|d| d.tenant_id == 1).cloned().collect();
    assert_eq!(t1_vec.apply(&open_plan).sum(|d| d.amount)?, 1100);
    assert_eq!(t1_vec.apply(&open_plan).min(|d| d.stage)?, Some(Stage::Prospect));
    assert_eq!(t1_vec.apply(&open_plan).max(|d| d.stage)?, Some(Stage::Proposal));
    assert_eq!(t1_vec.apply(&open_plan).avg(|d| d.amount)?, Some(275.0));
    assert_eq!(
        t1_vec.apply(&open_plan).summarize(|g| (
            g.count(),
            g.sum(|d| d.amount),
            g.min(|d| d.amount),
            g.max(|d| d.amount),
            g.avg(|d| d.amount),
        ))?,
        expected_five
    );

    // 2. &[Deal] slice & Scoped<&[Deal]> (with `q!` frontend as well)
    let scoped_slice = slice.scoped(|d| d.tenant_id == 1);
    assert_eq!(
        scoped_slice.clone().apply(&open_plan).summarize(|g| (
            g.count(),
            g.sum(q!(|d| d.amount)),
            g.min(q!(|d| d.amount)),
            g.max(q!(|d| d.amount)),
            g.avg(q!(|d| d.amount)),
        ))?,
        expected_five
    );
    assert_eq!(
        scoped_slice
            .clone()
            .apply(&open_plan)
            .summarize(|g| (g.min(|d| d.stage), g.max(|d| d.stage)))?,
        expected_stages
    );
    assert_eq!(
        scoped_slice.apply(&open_plan).summarize(|g| (
            g.count(),
            g.sum(|d| d.bonus),
            g.min(|d| d.bonus),
            g.max(|d| d.bonus),
            g.avg(|d| d.bonus),
        ))?,
        expected_bonus
    );

    // 3. linqr_stream::Feed & ScopedFeed (single-pass O(1) memory fold)
    let (feed, polls) = counting_feed(&data);
    let feed_five = feed
        .scoped(|d| d.tenant_id == 1)
        .apply(&open_plan)
        .summarize(|g| (
            g.count(),
            g.sum(|d| d.amount),
            g.min(|d| d.amount),
            g.max(|d| d.amount),
            g.avg(|d| d.amount),
        ))
        .await
        .unwrap();
    assert_eq!(feed_five, expected_five);
    assert_eq!(polls.load(Ordering::SeqCst), data.len() + 1);

    let (feed2, _) = counting_feed(&data);
    assert_eq!(
        feed2
            .scoped(q!(|d| d.tenant_id == 1))
            .apply(&open_plan)
            .summarize(|g| (g.min(q!(|d| d.stage)), g.max(q!(|d| d.stage))))
            .await
            .unwrap(),
        expected_stages
    );

    // 4. linqr_sqlite::AsyncSqliteDb & ScopedSqliteDb
    let scoped_sql = sqlite.scoped(|d| d.tenant_id == 1);
    assert_eq!(
        scoped_sql
            .apply(&open_plan)
            .summarize(|g| (
                g.count(),
                g.sum(|d| d.amount),
                g.min(|d| d.amount),
                g.max(|d| d.amount),
                g.avg(|d| d.amount),
            ))
            .await?,
        expected_five
    );
    assert_eq!(
        scoped_sql
            .apply(&open_plan)
            .summarize(|g| (g.min(q!(|d| d.stage)), g.max(q!(|d| d.stage))))
            .await?,
        expected_stages
    );
    assert_eq!(
        scoped_sql
            .apply(&open_plan)
            .summarize(|g| (
                g.count(),
                g.sum(|d| d.bonus),
                g.min(|d| d.bonus),
                g.max(|d| d.bonus),
                g.avg(|d| d.bonus),
            ))
            .await?,
        expected_bonus
    );

    // All-null bonus population (APAC deals: IDs 7 & 8 both have bonus = None) and empty population:
    let apac = Deal::plan().query(|d| d.region == "APAC");
    let empty = Deal::plan().query(|d| d.amount < 0);
    let expected_all_null = (2u64, 0i64, None::<i64>, None::<i64>, None::<f64>);
    let expected_empty = (0u64, 0i64, None::<i64>, None::<i64>, None::<f64>);

    for (plan, want) in [(&apac, expected_all_null), (&empty, expected_empty)] {
        assert_eq!(
            data.apply(plan).summarize(|g| (
                g.count(),
                g.sum(|d| d.bonus),
                g.min(|d| d.bonus),
                g.max(|d| d.bonus),
                g.avg(|d| d.bonus),
            ))?,
            want
        );
        assert_eq!(
            slice.apply(plan).summarize(|g| (
                g.count(),
                g.sum(|d| d.bonus),
                g.min(|d| d.bonus),
                g.max(|d| d.bonus),
                g.avg(|d| d.bonus),
            ))?,
            want
        );
        let (f, _) = counting_feed(&data);
        assert_eq!(
            f.apply(plan)
                .summarize(|g| (
                    g.count(),
                    g.sum(|d| d.bonus),
                    g.min(|d| d.bonus),
                    g.max(|d| d.bonus),
                    g.avg(|d| d.bonus),
                ))
                .await
                .unwrap(),
            want
        );
        assert_eq!(
            sqlite
                .apply(plan)
                .summarize(|g| (
                    g.count(),
                    g.sum(|d| d.bonus),
                    g.min(|d| d.bonus),
                    g.max(|d| d.bonus),
                    g.avg(|d| d.bonus),
                ))
                .await?,
            want
        );
    }

    // Checked `i64` overflow across all surfaces (`[i64::MAX, 1, -1]` must not cancel out):
    let mut overflow_rows = vec![
        Deal { id: 1, amount: i64::MAX, ..data[0].clone() },
        Deal { id: 2, amount: 1, ..data[0].clone() },
        Deal { id: 3, amount: -1, ..data[0].clone() },
    ];
    let ordered = Deal::plan().order_by(|d| d.id);
    assert_eq!(
        overflow_rows.apply(&ordered).sum(|d| d.amount),
        Err(EvalError::ArithmeticOverflow)
    );
    assert_eq!(
        (&overflow_rows[..]).apply(&ordered).sum(|d| d.amount),
        Err(EvalError::ArithmeticOverflow)
    );
    // Meanwhile `avg` uses Welford's overflow-safe running mean, succeeding on `[i64::MAX, 1, -1]`:
    let expected_welford = (i64::MAX as f64) / 3.0;
    let slice_avg = (&overflow_rows[..]).apply(&ordered).avg(|d| d.amount)?.unwrap();
    assert!((slice_avg - expected_welford).abs() <= 1e3);
    let (ov_feed, _) = counting_feed(&overflow_rows);
    assert_eq!(
        ov_feed.sum(|d| d.amount).await,
        Err(FeedError::Evaluation(EvalError::ArithmeticOverflow))
    );
    let (ov_feed_avg, _) = counting_feed(&overflow_rows);
    let feed_avg = ov_feed_avg.avg(|d| d.amount).await.unwrap().unwrap();
    assert!((feed_avg - expected_welford).abs() <= 1e3);
    let ov_sql = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&overflow_rows)?));
    assert!(matches!(
        ov_sql.apply(&ordered).sum(|d| d.amount).await,
        Err(StorageError::Eval(EvalError::ArithmeticOverflow))
    ));
    let sql_welford = ov_sql.apply(&ordered).avg(|d| d.amount).await?.unwrap();
    assert!((sql_welford - expected_welford).abs() <= 1e3);

    // 5. Live MongoDB (sync `MongoCollection`, async `AsyncMongoCollection`, and `Scoped*`)
    if let (Some(db), Some(uri)) = (live::database(), live::discover_uri()) {
        let scratch = live::Scratch::seeded(db, &data)?;
        let sync_mongo = &scratch.0;
        let async_mongo =
            AsyncMongoCollection::<Deal>::connect(&uri, db.name(), sync_mongo.collection().name())
                .await?;

        assert_eq!(
            sync_mongo
                .scoped(|d| d.tenant_id == 1)
                .apply(&open_plan)
                .summarize(|g| (
                    g.count(),
                    g.sum(|d| d.amount),
                    g.min(|d| d.amount),
                    g.max(|d| d.amount),
                    g.avg(|d| d.amount),
                ))?,
            expected_five
        );
        assert_eq!(
            async_mongo
                .scoped(q!(|d| d.tenant_id == 1))
                .apply(&open_plan)
                .summarize(|g| (g.min(q!(|d| d.stage)), g.max(q!(|d| d.stage))))
                .await?,
                expected_stages
        );
        assert_eq!(
            async_mongo
                .scoped(|d| d.tenant_id == 1)
                .apply(&open_plan)
                .summarize(|g| (
                    g.count(),
                    g.sum(|d| d.bonus),
                    g.min(|d| d.bonus),
                    g.max(|d| d.bonus),
                    g.avg(|d| d.bonus),
                ))
                .await?,
            expected_bonus
        );
        for (plan, want) in [(&apac, expected_all_null), (&empty, expected_empty)] {
            assert_eq!(
                async_mongo
                    .apply(plan)
                    .summarize(|g| (
                        g.count(),
                        g.sum(|d| d.bonus),
                        g.min(|d| d.bonus),
                        g.max(|d| d.bonus),
                        g.avg(|d| d.bonus),
                    ))
                    .await?,
                want
            );
        }

        let ov_scratch = live::Scratch::seeded(db, &overflow_rows)?;
        assert!(matches!(
            ov_scratch.0.apply(&ordered).sum(|d| d.amount),
            Err(StorageError::Eval(EvalError::ArithmeticOverflow))
        ));
    }
    overflow_rows.clear();
    Ok(())
}

#[tokio::test]
async fn server_group_pushdown_and_feed_refusal_work_across_all_five_surfaces() -> anyhow::Result<()> {
    let data = deals();
    let slice: &[Deal] = &data;
    let sqlite = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&data)?));

    // 1. Single-key group_by into a `#[derive(Projection)]` struct with post-group HAVING + enum order:
    // Stages with >= 2 deals:
    //   Prospect:  IDs 3 (100), 7 (160) -> deals=2, revenue=260, lowest=100, highest=160
    //   Qualified: IDs 4 (300), 8 (240) -> deals=2, revenue=540, lowest=240, highest=300
    //   Proposal:  IDs 2 (200), 5 (500) -> deals=2, revenue=700, lowest=200, highest=500
    //   Won:       IDs 1 (400), 6 (800) -> deals=2, revenue=1200, lowest=400, highest=800
    // HAVING `revenue >= 500` keeps Qualified, Proposal, Won in declaration order!
    let by_stage = Deal::plan()
        .group_by(|d| d.stage)
        .select(|g| StageRollupProj {
            stage: g.key,
            deals: g.count(),
            revenue: g.sum(|d| d.amount),
            lowest: g.min(|d| d.amount),
            highest: g.max(|d| d.amount),
        })
        .query(|r| r.revenue >= 500)
        .order_by(|r| r.stage);

    let expected_stages = vec![
        StageRollup {
            stage: Stage::Qualified,
            deals: 2,
            revenue: 540,
            lowest: Some(240),
            highest: Some(300),
        },
        StageRollup {
            stage: Stage::Proposal,
            deals: 2,
            revenue: 700,
            lowest: Some(200),
            highest: Some(500),
        },
        StageRollup {
            stage: Stage::Won,
            deals: 2,
            revenue: 1200,
            lowest: Some(400),
            highest: Some(800),
        },
    ];

    // Vec & slice (including member-retaining `g.rows()` on in-memory sources):
    assert_eq!(data.apply(&by_stage).to_vec().unwrap(), expected_stages);
    assert_eq!(slice.apply(&by_stage).to_vec().unwrap(), expected_stages);
    assert_eq!(slice.apply(&by_stage).count().unwrap(), 3);
    assert!(slice.apply(&by_stage).exists().unwrap());

    let mem_with_members: Vec<(String, u64, Vec<&Deal>)> = slice
        .query(|d| d.tenant_id == 1)
        .order_by(|d| d.region)
        .group_by(|d| d.region)
        .select(|g| (g.key, g.count(), g.rows()))
        .to_vec()?;
    assert_eq!(mem_with_members.len(), 2);
    assert_eq!((&mem_with_members[0].0[..], mem_with_members[0].1, mem_with_members[0].2.len()), ("EU", 3, 3));
    assert_eq!((&mem_with_members[1].0[..], mem_with_members[1].1, mem_with_members[1].2.len()), ("NA", 2, 2));

    // Feed & ScopedFeed: zero-poll upfront `FeedError::UnsupportedGroup` across every terminal!
    for check in 0..6 {
        let (feed, polls) = counting_feed(&data);
        let err = match check {
            0 => feed.apply(&by_stage).all().await.unwrap_err(),
            1 => feed.apply(&by_stage).one().await.unwrap_err(),
            2 => feed.apply(&by_stage).count().await.unwrap_err(),
            3 => feed.apply(&by_stage).exists().await.unwrap_err(),
            4 => feed.apply(&by_stage).watch().run().await.unwrap_err(),
            _ => match feed
                .scoped(|d| d.tenant_id == 1)
                .apply(&by_stage)
                .paging()
                .pull(2)
                .await
                .unwrap_err()
            {
                linqr::paging::PageError::Source(e) => e,
                other => panic!("expected PageError::Source, got {other:?}"),
            },
        };
        assert_eq!(err, FeedError::UnsupportedGroup);
        assert_eq!(
            polls.load(Ordering::SeqCst),
            0,
            "Feed check {check} must fail upfront before polling the stream"
        );
    }

    // SQLite: rows, count, exists, watch with exact_output_total, and paging:
    let sql_stages: Vec<StageRollup> = sqlite.apply(&by_stage).await?;
    assert_eq!(sql_stages, expected_stages);
    assert_eq!(sqlite.apply(&by_stage).count().await?, 3);
    assert!(sqlite.apply(&by_stage).exists().await?);

    let mut watched_sql = Vec::new();
    let sql_progress = sqlite
        .clone()
        .with_exact_output_total()
        .apply(&by_stage)
        .on_each(|row| watched_sql.push(row))
        .run()
        .await?;
    assert_eq!(sql_progress.facts.output_total, Some(3));
    assert_eq!(sql_progress.yielded, 3);
    assert_eq!(watched_sql, expected_stages);

    let counted_sql = sqlite.clone().with_exact_output_total();
    let mut sql_pager = counted_sql.apply(&by_stage).paging();
    let p1 = sql_pager.pull(2).await?.unwrap();
    assert_eq!(p1.len(), 2);
    assert_eq!(sql_pager.total(), Some(3));
    assert_eq!(sql_pager.position(), 2);
    let p2 = sql_pager.pull(2).await?.unwrap();
    assert_eq!(p2.len(), 1);
    assert_eq!(sql_pager.position(), 3);
    assert!(sql_pager.pull(2).await?.is_none());

    // 2. Nullable key `rep` + composite tuple key `(tenant_id, region)` + `.then(..)` second-level re-grouping:
    // IDs with rep == None (excluding id 7): 3 (100), 5 (500) -> avg 300.0;
    // "ana": [400, 200] -> avg 300.0, "bo": [300, 240] -> avg 270.0, "cy": [800] -> avg 800.0.
    let by_rep_exact = Deal::plan()
        .query(|d| d.id != 7)
        .group_by(q!(|d| d.rep))
        .select(|g| (g.key, g.count(), g.sum(q!(|d| d.amount)), g.avg(q!(|d| d.amount))))
        .order_by(q!(|r| r.0));
    let want_reps = vec![
        (None, 2u64, 600i64, Some(300.0f64)),
        (Some("ana".to_owned()), 2, 600, Some(300.0)),
        (Some("bo".to_owned()), 2, 540, Some(270.0)),
        (Some("cy".to_owned()), 1, 800, Some(800.0)),
    ];
    assert_eq!(data.apply(&by_rep_exact).to_vec().unwrap(), want_reps);
    assert_eq!(slice.apply(&by_rep_exact).to_vec().unwrap(), want_reps);
    let sql_reps: Vec<(Option<String>, u64, i64, Option<f64>)> = sqlite.apply(&by_rep_exact).await?;
    assert_eq!(sql_reps, want_reps);

    // Composite key `(tenant_id, region)` composed via `.then(..)` into a second per-tenant rollup!
    let per_tenant_region = Deal::plan()
        .group_by(|d| (d.tenant_id, d.region))
        .select(|g| (g.key, g.count(), g.sum(|d| d.amount)));
    let per_tenant_totals = <((u64, String), u64, i64)>::plan()
        .group_by(|r| r.0 .0)
        .select(|g| (g.key, g.count(), g.sum(|r| r.2)))
        .order_by(|t| t.0);
    let two_stage_rollup = per_tenant_region.then(&per_tenant_totals);
    // Tenant 1 spans 2 regions (NA, EU), total amount = 400+200+100+300+500 = 1500
    // Tenant 2 spans 2 regions (NA, APAC), total amount = 800+160+240 = 1200
    let want_tenants = vec![(1u64, 2u64, 1500i64), (2u64, 2u64, 1200i64)];
    assert_eq!(data.apply(&two_stage_rollup).to_vec().unwrap(), want_tenants);
    assert_eq!(slice.apply(&two_stage_rollup).to_vec().unwrap(), want_tenants);
    let sql_tenants: Vec<(u64, u64, i64)> = sqlite.apply(&two_stage_rollup).await?;
    assert_eq!(sql_tenants, want_tenants);

    // Mandatory scope (`tenant_id == 1`) sealed ahead of `by_stage`:
    // Tenant 1 stages: Prospect (100), Qualified (300), Proposal (200+500=700), Won (400).
    // HAVING `revenue >= 500` keeps ONLY `Proposal` (deals=2, revenue=700)!
    let want_t1_stages = vec![StageRollup {
        stage: Stage::Proposal,
        deals: 2,
        revenue: 700,
        lowest: Some(200),
        highest: Some(500),
    }];
    assert_eq!(
        slice.scoped(|d| d.tenant_id == 1).apply(&by_stage).to_vec().unwrap(),
        want_t1_stages
    );
    let sql_t1_stages: Vec<StageRollup> = sqlite.scoped(|d| d.tenant_id == 1).apply(&by_stage).await?;
    assert_eq!(sql_t1_stages, want_t1_stages);

    // 5. Live MongoDB (`MongoCollection`, `AsyncMongoCollection`, and `Scoped*`, including watch + paging):
    if let (Some(db), Some(uri)) = (live::database(), live::discover_uri()) {
        let scratch = live::Scratch::seeded(db, &data)?;
        let sync_mongo = &scratch.0;
        let async_mongo =
            AsyncMongoCollection::<Deal>::connect(&uri, db.name(), sync_mongo.collection().name())
                .await?;

        assert_eq!(sync_mongo.apply(&by_stage).to_vec()?, expected_stages);
        assert_eq!(sync_mongo.apply(&by_stage).count()?, 3);
        assert!(sync_mongo.apply(&by_stage).exists()?);
        assert_eq!(sync_mongo.apply(&by_rep_exact).to_vec()?, want_reps);
        assert_eq!(sync_mongo.apply(&two_stage_rollup).to_vec()?, want_tenants);
        assert_eq!(
            sync_mongo
                .scoped(|d| d.tenant_id == 1)
                .apply(&by_stage)
                .to_vec()?,
            want_t1_stages
        );

        let async_stages: Vec<StageRollup> = async_mongo.apply(&by_stage).await?;
        assert_eq!(async_stages, expected_stages);

        let mut watched_mongo = Vec::new();
        let mongo_progress = async_mongo
            .clone()
            .with_exact_output_total()
            .apply(&by_stage)
            .on_each(|row| watched_mongo.push(row))
            .run()
            .await?;
        assert_eq!(mongo_progress.facts.output_total, Some(3));
        assert_eq!(mongo_progress.yielded, 3);
        assert_eq!(watched_mongo, expected_stages);

        let counted_mongo = async_mongo.clone().with_exact_output_total();
        let mut mongo_pager = counted_mongo.apply(&by_stage).paging();
        let mp1 = mongo_pager.pull(2).await?.unwrap();
        assert_eq!(mp1.len(), 2);
        assert_eq!(mongo_pager.total(), Some(3));
        let mp2 = mongo_pager.pull(2).await?.unwrap();
        assert_eq!(mp2.len(), 1);
        assert!(mongo_pager.pull(2).await?.is_none());
    }

    Ok(())
}

struct FinanceAccess;

impl GuardContributor<bool> for FinanceAccess {
    fn check_column(
        &self,
        column: &ColumnDef,
        _usage: ColumnUsage,
        has_finance_role: &bool,
    ) -> AccessDecision {
        if column.note("guard", "class") == Some("finance.margin") {
            if *has_finance_role {
                AccessDecision::Permit
            } else {
                AccessDecision::Deny("finance clearance required".into())
            }
        } else {
            AccessDecision::Abstain
        }
    }
}

#[tokio::test]
async fn guard_inspects_group_slots_and_aggregate_demands() -> anyhow::Result<()> {
    let data = deals();
    let sqlite = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&data)?));
    let guard = Guard::new().with(FinanceAccess);

    // Public rollup touching only `region` and `amount` is permitted without finance clearance:
    let public_rollup = Deal::plan()
        .group_by(|d| d.region)
        .select(|g| (g.key, g.count(), g.sum(|d| d.amount)))
        .order_by(|r| r.0);
    let rows_mem = data
        .guarded(&guard, &false)
        .apply(&public_rollup)
        .to_vec()
        .unwrap();
    let rows_sql: Vec<(String, u64, i64)> = (&sqlite)
        .guarded(&guard, &false)
        .apply(&public_rollup)
        .all()
        .await
        .unwrap();
    assert_eq!(rows_mem, rows_sql);
    assert_eq!(rows_mem.len(), 3);

    // Grouped rollup projecting or filtering on `secret_margin` via a `GroupSlot` is denied without clearance:
    let margin_in_proj = Deal::plan()
        .group_by(|d| d.region)
        .select(|g| (g.key, g.sum(|d| d.secret_margin)));
    let err_proj = data
        .guarded(&guard, &false)
        .apply(&margin_in_proj)
        .to_vec()
        .unwrap_err();
    assert!(matches!(
        err_proj,
        GuardedError::Denied(ref d) if d.field == "secret_margin" && d.usage == ColumnUsage::Project
    ));

    // Even when `secret_margin` is omitted from final `.select(..)` (or queried with `.count()`),
    // referencing `g.sum(|d| d.secret_margin)` in a post-group `HAVING` filter is caught as `ColumnUsage::Filter`!
    let margin_in_having = Deal::plan()
        .group_by(|d| d.region)
        .select(|g| (g.key, g.count(), g.sum(|d| d.secret_margin)))
        .query(|r| r.2 > 100)
        .select(|r| (r.0, r.1));
    let err_having = (&sqlite)
        .guarded(&guard, &false)
        .apply(&margin_in_having)
        .count()
        .await
        .unwrap_err();
    assert!(matches!(
        err_having,
        GuardedError::Denied(ref d) if d.field == "secret_margin" && d.usage == ColumnUsage::Filter
    ));

    // With finance clearance (`true`), the same grouped query succeeds:
    assert_eq!(
        (&sqlite)
            .guarded(&guard, &true)
            .apply(&margin_in_having)
            .count()
            .await
            .unwrap(),
        2
    );

    // Direct `Guard::check_aggregate` validates `AggregateOp`s before running `AggregateSource`:
    let sum_margin = Deal::plan().select(|d| d.secret_margin);
    let ops = [AggregateOp::Sum {
        expr: sum_margin.projections()[0],
        total: ValueKind::I64,
    }];
    let denied = guard.check_aggregate(&sum_margin, &ops, &false).unwrap_err();
    assert_eq!(denied.field, "secret_margin");
    assert_eq!(denied.usage, ColumnUsage::Project);
    guard.check_aggregate(&sum_margin, &ops, &true).unwrap();

    Ok(())
}
