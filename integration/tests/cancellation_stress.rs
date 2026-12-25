//! Concurrent mid-stream cancellation and pool-recovery stress tests.
//!
//! Spawns 48 concurrent tasks pulling paged/streaming rows and dropping cursors
//! and futures mid-flight at staggered poll counts, then verifies clean resource
//! recovery and exact results on subsequent queries.
//!
//! Runs against `Sqlite` unconditionally, and against live `Postgres`, `MongoDB`,
//! and `Qdrant` when their `LINQR_TEST_*_URI` environment variables are set.

use futures_util::future::join_all;
use linqr::prelude::*;
use linqr_qdrant::Qdrant;
use linqr_sqlite::Sqlite;
use linqr_sqlx::Postgres;
use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

#[derive(Queryable, Clone, Debug, PartialEq, Eq)]
struct StressRow {
    #[linqr(key)]
    id: i64,
    group_id: i64,
    label: String,
}

fn seed_rows(n: i64) -> Vec<StressRow> {
    (1..=n)
        .map(|i| StressRow {
            id: i,
            group_id: i % 8,
            label: format!("row-{i:04}"),
        })
        .collect()
}

/// Polls a future up to `max_polls` times, then drops it even if still `Pending`.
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
async fn sqlite_concurrent_cancellation_recovers_cleanly() {
    let rows = seed_rows(200);
    let sqlite = Arc::new(Sqlite::in_memory().unwrap());
    sqlite.create_table::<StressRow>().unwrap();
    sqlite.insert(&rows).unwrap();

    // Run 48 interleaved concurrent workers cancelling cursors, pages, and in-flight queries.
    let futs = (0..48usize).map(|worker| {
        let db = Arc::clone(&sqlite);
        async move {
            let table = db.table::<StressRow>();
            match worker % 4 {
                0 => {
                    let mut cursor = table.order_by(|r| r.id).rows();
                    let _ = cursor.next().await;
                    drop(cursor);
                }
                1 => {
                    let mut pages = table.order_by(|r| r.id).pages(7).unwrap();
                    let _ = pages.next().await;
                    drop(pages);
                }
                2 => {
                    let fut = table.query(|r| r.group_id == (worker as i64 % 8)).all();
                    let _ = poll_and_cancel(fut, 1 + (worker % 3)).await;
                }
                _ => {
                    let count = table
                        .query(|r| r.group_id == (worker as i64 % 8))
                        .count()
                        .await
                        .unwrap();
                    assert_eq!(count, 25);
                }
            }
        }
    });
    join_all(futs).await;

    // Also verify true multi-thread parallel spawning across OS threads.
    let mut thread_handles = Vec::new();
    for worker in 0..16usize {
        let db = Arc::clone(&sqlite);
        thread_handles.push(tokio::spawn(async move {
            let table = db.table::<StressRow>();
            let count = table
                .query(|r| r.group_id == (worker as i64 % 8))
                .count()
                .await
                .unwrap();
            assert_eq!(count, 25);
        }));
    }
    for h in thread_handles {
        h.await.unwrap();
    }

    let table = sqlite.table::<StressRow>();
    let recovered = table.order_by(|r| r.id).all().await.unwrap();
    assert_eq!(recovered, rows);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_postgres_concurrent_cancellation_recovers_cleanly() {
    let Ok(uri) = std::env::var("LINQR_TEST_POSTGRES_URI") else {
        return;
    };
    let db = Arc::new(Postgres::connect(&uri).await.unwrap());
    let table_name = format!("linqr_cancel_stress_{}", std::process::id());
    let rows = seed_rows(120);
    let _ = db.drop_table(&table_name).await;
    db.create_table_named::<StressRow>(&table_name, &rows)
        .await
        .unwrap();

    let futs = (0..32usize).map(|worker| {
        let db = Arc::clone(&db);
        let tname = table_name.clone();
        async move {
            let tbl = db.table_named::<StressRow>(tname);
            match worker % 3 {
                0 => {
                    let mut cursor = tbl.order_by(|r| r.id).rows();
                    let _ = cursor.next().await;
                    drop(cursor);
                }
                1 => {
                    let fut = tbl.query(|r| r.group_id == (worker as i64 % 8)).all();
                    let _ = poll_and_cancel(fut, 1 + (worker % 2)).await;
                }
                _ => {
                    let count = tbl.count().await.unwrap();
                    assert_eq!(count, 120);
                }
            }
        }
    });
    join_all(futs).await;

    let tbl = db.table_named::<StressRow>(&table_name);
    let recovered = tbl.order_by(|r| r.id).all().await.unwrap();
    let _ = db.drop_table(&table_name).await;
    assert_eq!(recovered, rows);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_mongodb_concurrent_cancellation_recovers_cleanly() {
    let Ok(uri) = std::env::var("LINQR_TEST_MONGODB_URI") else {
        return;
    };
    let client = mongodb::Client::with_uri_str(&uri).await.unwrap();
    let db = client.database("linqr_cancel_stress");
    let coll_name = format!("stress_rows_{}", std::process::id());
    let raw_coll = db.collection::<mongodb::bson::Document>(&coll_name);
    let _ = raw_coll.drop().await;

    let rows = seed_rows(120);
    let docs: Vec<_> = rows
        .iter()
        .map(|r| mongodb::bson::doc! { "id": r.id, "group_id": r.group_id, "label": &r.label })
        .collect();
    raw_coll.insert_many(docs).await.unwrap();

    let db = Arc::new(db);
    let futs = (0..32usize).map(|worker| {
        let db = Arc::clone(&db);
        let cname = coll_name.clone();
        async move {
            let mongo = linqr_mongodb::Mongo::db(&db);
            let coll = mongo.collection_named::<StressRow>(cname);
            match worker % 3 {
                0 => {
                    let mut cursor = coll.order_by(|r| r.id).rows();
                    let _ = cursor.next().await;
                    drop(cursor);
                }
                1 => {
                    let fut = coll.query(|r| r.group_id == (worker as i64 % 8)).all();
                    let _ = poll_and_cancel(fut, 1 + (worker % 2)).await;
                }
                _ => {
                    let count = coll.count().await.unwrap();
                    assert_eq!(count, 120);
                }
            }
        }
    });
    join_all(futs).await;

    let mongo = linqr_mongodb::Mongo::db(&db);
    let coll = mongo.collection_named::<StressRow>(&coll_name);
    let recovered = coll.order_by(|r| r.id).all().await.unwrap();
    let _ = raw_coll.drop().await;
    assert_eq!(recovered, rows);
}

#[test]
fn live_qdrant_concurrent_cursor_drop_recovers_cleanly() {
    let Ok(uri) = std::env::var("LINQR_TEST_QDRANT_URI") else {
        return;
    };
    let db = Arc::new(Qdrant::connect(uri));
    let coll_name = format!("linqr_cancel_stress_{}", std::process::id());
    let _ = db.drop_collection(&coll_name);
    db.create_collection_named::<StressRow>(&coll_name).unwrap();

    let rows = seed_rows(64);
    db.insert_named(&coll_name, &rows).unwrap();

    let handles: Vec<_> = (0..16usize)
        .map(|worker| {
            let db = Arc::clone(&db);
            let cname = coll_name.clone();
            std::thread::spawn(move || {
                let coll = db.collection_named::<StressRow>(cname);
                if worker.is_multiple_of(2) {
                    let mut cursor = coll.order_by(|r| r.id).rows();
                    let _ = cursor.next();
                    drop(cursor);
                } else {
                    assert_eq!(coll.count().unwrap(), 64);
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }

    let coll = db.collection_named::<StressRow>(&coll_name);
    let recovered = coll.order_by(|r| r.id).all().unwrap();
    let _ = db.drop_collection(&coll_name);
    assert_eq!(recovered, rows);
}
