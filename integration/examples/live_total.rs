//! Run with `cargo run -p linqr-integration --example live_total`.
//! The application owns rendering and event framing. One subscription supplies both.
use futures_util::{stream, TryStreamExt};
use linqr::prelude::*;
use linqr_sqlite::{AsyncSqliteDb, SqliteStore};
use linqr_stream::Observe;
use std::sync::Arc;

#[derive(Queryable)]
struct Ticket {
    id: i64,
    open: bool,
    points: i64,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let store = SqliteStore::open_in_memory(&Vec::<Ticket>::new())?;
    let db = AsyncSqliteDb::new(Arc::new(store));
    let writer = db.scoped(|t| t.id > 0);
    let points = Ticket::plan().query(|t| t.open).sum(|t| t.points);

    // Simulate two invalidations and one redundant notification. In a service, subscribe
    // to the writer's channel before opening the first read.
    let signals = stream::iter([(), (), ()]);
    let mut answers = db.changes_on(&points, signals);
    let first = answers.try_next().await?.expect("initial answer");
    println!("<output>{first}</output>");
    assert_eq!(first, 0);

    writer.insert_checked(&Ticket {
        id: 1,
        open: true,
        points: 8,
    })?;
    let next = answers.try_next().await?.expect("changed answer");
    assert_eq!(next, 8);
    println!("event: points\ndata: {next}\n");

    writer.insert_checked(&Ticket {
        id: 2,
        open: false,
        points: 20,
    })?;
    assert_eq!(answers.try_next().await?, None);
    Ok(())
}
