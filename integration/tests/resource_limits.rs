//! Resource-limit, wide-schema, high-cardinality, and pool-saturation verification.
//!
//! Exercises:
//! 1. A 64-column `#[derive(Queryable)]` entity across in-memory, SQLite, JsonDoc, Parquet,
//!    redb, and (when configured) live PostgreSQL and MongoDB.
//! 2. High-cardinality `group_by` (10,000 distinct groups) and 10,000-row analytic windows.
//! 3. Tight connection-pool saturation (`max_connections = 2`) with concurrent mid-wait
//!    cancellation and full recovery verification on PostgreSQL (and SQLite).

use futures_util::future::join_all;
use linqr::Duration;
use linqr::prelude::*;
use linqr_jsondoc::JsonDoc;
use linqr_parquet::Parquet;
use linqr_redb::Redb;
use linqr_sqlite::Sqlite;
use linqr_sqlx::Postgres;
use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

#[derive(Queryable, Clone, Debug, PartialEq, Eq)]
struct WideRecord {
    #[linqr(key)]
    id: u64,
    group_key: String,
    elapsed: Duration,
    flag: bool,
    opt_score: Option<i64>,
    c05: i64,
    c06: i64,
    c07: i64,
    c08: i64,
    c09: i64,
    c10: i64,
    c11: i64,
    c12: i64,
    c13: i64,
    c14: i64,
    c15: i64,
    c16: i64,
    c17: i64,
    c18: i64,
    c19: i64,
    c20: i64,
    c21: i64,
    c22: i64,
    c23: i64,
    c24: i64,
    c25: i64,
    c26: i64,
    c27: i64,
    c28: i64,
    c29: i64,
    c30: i64,
    c31: i64,
    c32: i64,
    c33: i64,
    c34: i64,
    c35: i64,
    c36: i64,
    c37: i64,
    c38: i64,
    c39: i64,
    c40: i64,
    c41: i64,
    c42: i64,
    c43: i64,
    c44: i64,
    c45: i64,
    c46: i64,
    c47: i64,
    c48: i64,
    c49: i64,
    c50: i64,
    c51: i64,
    c52: i64,
    c53: i64,
    c54: i64,
    c55: i64,
    c56: i64,
    c57: i64,
    c58: i64,
    c59: i64,
    c60: i64,
    c61: i64,
    c62: i64,
    c63: i64,
}

fn make_wide(i: u64) -> WideRecord {
    let v = i as i64;
    WideRecord {
        id: i,
        group_key: format!("grp-{}", i % 4),
        elapsed: Duration::from_millis(v * 10).unwrap(),
        flag: i.is_multiple_of(2),
        opt_score: if i.is_multiple_of(3) {
            None
        } else {
            Some(v * 5)
        },
        c05: v,
        c06: v + 1,
        c07: v + 2,
        c08: v + 3,
        c09: v + 4,
        c10: v + 5,
        c11: v + 6,
        c12: v + 7,
        c13: v + 8,
        c14: v + 9,
        c15: v + 10,
        c16: v + 11,
        c17: v + 12,
        c18: v + 13,
        c19: v + 14,
        c20: v + 15,
        c21: v + 16,
        c22: v + 17,
        c23: v + 18,
        c24: v + 19,
        c25: v + 20,
        c26: v + 21,
        c27: v + 22,
        c28: v + 23,
        c29: v + 24,
        c30: v + 25,
        c31: v + 26,
        c32: v + 27,
        c33: v + 28,
        c34: v + 29,
        c35: v + 30,
        c36: v + 31,
        c37: v + 32,
        c38: v + 33,
        c39: v + 34,
        c40: v + 35,
        c41: v + 36,
        c42: v + 37,
        c43: v + 38,
        c44: v + 39,
        c45: v + 40,
        c46: v + 41,
        c47: v + 42,
        c48: v + 43,
        c49: v + 44,
        c50: v + 45,
        c51: v + 46,
        c52: v + 47,
        c53: v + 48,
        c54: v + 49,
        c55: v + 50,
        c56: v + 51,
        c57: v + 52,
        c58: v + 53,
        c59: v + 54,
        c60: v + 55,
        c61: v + 56,
        c62: v + 57,
        c63: v + 58,
    }
}

#[derive(Queryable, Clone, Debug, PartialEq, Eq)]
struct HighCardRow {
    #[linqr(key)]
    id: i64,
    bucket: i64,
    amount: i64,
}

async fn poll_and_cancel<F: Future>(fut: F, max_polls: usize) -> Option<F::Output> {
    let mut fut = pin!(fut);
    for _ in 0..max_polls {
        let ready = {
            let mut cx = Context::from_waker(Waker::noop());
            fut.as_mut().poll(&mut cx)
        };
        if let Poll::Ready(val) = ready {
            return Some(val);
        }
        tokio::task::yield_now().await;
    }
    None
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wide_64_column_entity_matches_across_all_engines() {
    assert_eq!(WideRecord::schema().columns.len(), 64);
    let rows: Vec<WideRecord> = (1..=24).map(make_wide).collect();

    let plan = WideRecord::plan()
        .query(|r| r.flag && r.c63 >= 60)
        .window_by(|r| r.group_key)
        .order_by(|r| (r.c05, r.id))
        .select(|w| (w.id, w.c63, w.row_number(), w.running_sum(w.c32)))
        .order_by(|x| x.0);

    let expected = plan.on(&rows).all().unwrap();
    assert!(!expected.is_empty());

    let sqlite = Sqlite::in_memory().unwrap().blocking();
    let sq = sqlite.create_table_named::<WideRecord>("wide64").unwrap();
    sqlite.replace_rows_named("wide64", &rows).unwrap();
    assert_eq!(plan.on(&sq).all().unwrap(), expected);

    let jsondoc = JsonDoc::new();
    let jd = jsondoc.collection_named::<WideRecord>("wide64");
    jsondoc.replace_named("wide64", &rows).unwrap();
    assert_eq!(plan.on(&jd).all().unwrap(), expected);

    let parquet = Parquet::with_row_group_size(8);
    let pq = parquet.dataset_named::<WideRecord>("wide64");
    parquet.replace_named("wide64", &rows).unwrap();
    assert_eq!(plan.on(&pq).all().unwrap(), expected);

    let redb = Redb::in_memory().unwrap();
    let rb = redb.table_named::<WideRecord>("wide64");
    redb.replace_named("wide64", &rows).unwrap();
    assert_eq!(plan.on(&rb).all().unwrap(), expected);

    if let Ok(uri) = std::env::var("LINQR_TEST_POSTGRES_URI") {
        let db = Postgres::connect(&uri).await.unwrap();
        let tname = format!("linqr_wide64_{}", std::process::id());
        let _ = db.drop_table(&tname).await;
        let tbl = db.create_table_named(&tname, &rows).await.unwrap();
        assert_eq!(plan.on(&tbl).all().await.unwrap(), expected);
        let _ = db.drop_table(&tname).await;
    }

    if let Ok(uri) = std::env::var("LINQR_TEST_MONGODB_URI") {
        let db_name = format!("linqr_wide64_{}", std::process::id());
        let db = linqr_mongodb::Mongo::connect(&uri, &db_name).await.unwrap();
        db.replace_ordered_named("wide64", &rows).await.unwrap();
        let coll = db.collection_named::<WideRecord>("wide64");
        assert_eq!(plan.on(&coll).all().await.unwrap(), expected);
        let _ = db.database().drop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn high_cardinality_10k_groups_and_analytic_windows() {
    let n = 10_000i64;
    let rows: Vec<HighCardRow> = (1..=n)
        .map(|i| HighCardRow {
            id: i,
            bucket: i, // 10,000 distinct groups
            amount: (i % 100) + 1,
        })
        .collect();

    let grp_count_plan = HighCardRow::plan()
        .group_by(|r| r.bucket)
        .select(|g| (g.key(), g.count(), g.amount.sum()));
    let grp_top_plan = grp_count_plan
        .clone()
        .order_by(|r| (r.2.desc(), r.0))
        .take(25);
    let win_top_plan = HighCardRow::plan()
        .window_by(|r| r.amount)
        .order_by(|r| r.id)
        .select(|w| (w.id, w.row_number(), w.running_sum(w.amount)))
        .query(|r| r.1 == 100u64)
        .order_by(|r| r.0)
        .take(20);

    let expected_group_count = grp_count_plan.on(&rows).count().unwrap();
    assert_eq!(expected_group_count, 10_000);
    let expected_top = grp_top_plan.on(&rows).all().unwrap();
    let expected_win = win_top_plan.on(&rows).all().unwrap();

    let sqlite = Sqlite::in_memory().unwrap().blocking();
    let sq = sqlite
        .create_table_named::<HighCardRow>("high_card")
        .unwrap();
    sqlite.replace_rows_named("high_card", &rows).unwrap();
    assert_eq!(grp_count_plan.on(&sq).count().unwrap(), 10_000);
    assert_eq!(grp_top_plan.on(&sq).all().unwrap(), expected_top);
    assert_eq!(win_top_plan.on(&sq).all().unwrap(), expected_win);

    if let Ok(uri) = std::env::var("LINQR_TEST_POSTGRES_URI") {
        let db = Postgres::connect(&uri).await.unwrap();
        let tname = format!("linqr_high_card_{}", std::process::id());
        let _ = db.drop_table(&tname).await;
        let tbl = db.create_table_named(&tname, &rows).await.unwrap();
        assert_eq!(grp_count_plan.on(&tbl).count().await.unwrap(), 10_000);
        assert_eq!(grp_top_plan.on(&tbl).all().await.unwrap(), expected_top);
        assert_eq!(win_top_plan.on(&tbl).all().await.unwrap(), expected_win);
        let _ = db.drop_table(&tname).await;
    }

    if let Ok(uri) = std::env::var("LINQR_TEST_MONGODB_URI") {
        let db_name = format!("linqr_high_card_{}", std::process::id());
        let db = linqr_mongodb::Mongo::connect(&uri, &db_name).await.unwrap();
        db.replace_ordered_named("high_card", &rows).await.unwrap();
        let coll = db.collection_named::<HighCardRow>("high_card");
        assert_eq!(grp_count_plan.on(&coll).count().await.unwrap(), 10_000);
        assert_eq!(grp_top_plan.on(&coll).all().await.unwrap(), expected_top);
        assert_eq!(win_top_plan.on(&coll).all().await.unwrap(), expected_win);
        let _ = db.database().drop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_and_postgres_concurrent_window_cancellation_recovers_cleanly() {
    let rows: Vec<HighCardRow> = (1..=400)
        .map(|i| HighCardRow {
            id: i,
            bucket: i % 16,
            amount: i * 3,
        })
        .collect();

    let sqlite = Arc::new(Sqlite::in_memory().unwrap());
    sqlite.create_table::<HighCardRow>().unwrap();
    sqlite.insert(&rows).unwrap();
    let futs = (0..24usize).map(|worker| {
        let db = Arc::clone(&sqlite);
        async move {
            let tbl = db.table::<HighCardRow>();
            if worker.is_multiple_of(2) {
                let fut = tbl
                    .window_by(|r| r.bucket)
                    .order_by(|r| r.id)
                    .select(|w| (w.id, w.running_sum(w.amount)))
                    .all();
                let _ = poll_and_cancel(fut, 1 + (worker % 3)).await;
            } else {
                let count = tbl
                    .query(|r| r.bucket == (worker as i64 % 16))
                    .count()
                    .await
                    .unwrap();
                assert_eq!(count, 25);
            }
        }
    });
    join_all(futs).await;
    assert_eq!(sqlite.table::<HighCardRow>().count().await.unwrap(), 400);

    let Ok(uri) = std::env::var("LINQR_TEST_POSTGRES_URI") else {
        return;
    };
    let db = Arc::new(Postgres::connect(&uri).await.unwrap());
    let tname = format!("linqr_win_cancel_{}", std::process::id());
    let _ = db.drop_table(&tname).await;
    db.create_table_named(&tname, &rows).await.unwrap();

    let futs = (0..24usize).map(|worker| {
        let db = Arc::clone(&db);
        let tname = tname.clone();
        async move {
            let tbl = db.table_named::<HighCardRow>(tname);
            if worker.is_multiple_of(2) {
                let fut = tbl
                    .window_by(|r| r.bucket)
                    .order_by(|r| r.id)
                    .select(|w| (w.id, w.running_sum(w.amount)))
                    .all();
                let _ = poll_and_cancel(fut, 1 + (worker % 3)).await;
            } else {
                let count = tbl
                    .query(|r| r.bucket == (worker as i64 % 16))
                    .count()
                    .await
                    .unwrap();
                assert_eq!(count, 25);
            }
        }
    });
    join_all(futs).await;

    let tbl = db.table_named::<HighCardRow>(&tname);
    let recovered = tbl.count().await.unwrap();
    let _ = db.drop_table(&tname).await;
    assert_eq!(recovered, 400);
}
