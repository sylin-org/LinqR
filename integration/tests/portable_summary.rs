use linqr::prelude::*;
use linqr_live::mongo as live;
use linqr_mongodb::{Mongo};
use linqr_sqlite::Sqlite;
use linqr_store::StorageError;
use std::future::IntoFuture;

#[derive(Queryable)]
struct Ticket {
    id: i64,
    open: bool,
    points: Option<i64>,
}

#[tokio::test(flavor = "current_thread")]
async fn open_ticket_summary_is_portable() -> anyhow::Result<()> {
    let rows = vec![
        Ticket {
            id: 1,
            open: false,
            points: Some(100),
        },
        Ticket {
            id: 2,
            open: true,
            points: None,
        },
        Ticket {
            id: 3,
            open: true,
            points: Some(8),
        },
        Ticket {
            id: 4,
            open: true,
            points: Some(i64::MAX),
        },
        Ticket {
            id: 5,
            open: true,
            points: Some(1),
        },
        Ticket {
            id: 6,
            open: true,
            points: Some(-1),
        },
        Ticket {
            id: 7,
            open: false,
            points: None,
        },
    ];
    let backlog = Ticket::plan().query(|t| t.open).order_by(|t| t.id);
    let sqlite_db = Sqlite::in_memory()?;
    let sqlite_owned = sqlite_db.create_table::<Ticket>()?;
    sqlite_db.insert(&rows)?;
    let sqlite = &sqlite_owned;

    let cases = [
        (backlog.clone().take(2), (2, 8)),
        (backlog.clone().take(1), (1, 0)),
        (backlog.clone().take(0), (0, 0)),
        (backlog.clone().skip(4).take(2).query(|t| t.id > 5), (1, -1)),
        // Associative multiset `i64` sum: `[i64::MAX, 1, -1]` cancels to `i64::MAX`!
        (backlog.clone().skip(2), (3, i64::MAX)),
    ];
    for (plan, expected) in &cases {
        assert_eq!(
            rows.apply(plan)
                .summarize(|g| (g.count(), g.sum(|t| t.points)))
                .run()?,
            *expected
        );
        assert_eq!(
            sqlite
                .apply(plan)
                .summarize(|g| (g.count(), g.sum(|t| t.points)))
                .await?,
            *expected
        );
    }
    let true_overflow = backlog.clone().skip(2).take(2);
    assert!(matches!(
        sqlite
            .apply(&true_overflow)
            .summarize(|g| (g.count(), g.sum(|t| t.points)))
            .await,
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    assert_eq!(
        (&sqlite.scoped(|t| t.id < 4))
            .apply(&backlog)
            .summarize(|g| (g.count(), g.sum(q!(|t| t.points))))
            .await?,
        (2, 8)
    );

    let (Some(db), Some(uri)) = (live::database(), live::discover_uri()) else {
        eprintln!("SKIPPED: MongoDB portion requires a live server");
        return Ok(());
    };
    let scratch = live::Scratch::seeded(db, &rows)?;
    let mongo_db = Mongo::connect(&uri, db.name()).await?;
    let mongo_owned = mongo_db.collection_named::<Ticket>(scratch.0.name());
    let mongo = &mongo_owned;
    for (plan, expected) in cases {
        assert_eq!(
            mongo
                .apply(&plan)
                .summarize(|g| (g.count(), g.sum(|t| t.points)))
                .await?,
            expected
        );
    }
    assert!(matches!(
        mongo
            .apply(&true_overflow)
            .summarize(|g| (g.count(), g.sum(|t| t.points)))
            .await,
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    assert_eq!(
        (&mongo.scoped(|t| t.id < 4))
            .apply(&backlog)
            .summarize(|g| (g.count(), g.sum(q!(|t| t.points))))
            .await?,
        (2, 8)
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn mongo_summary_yields_while_waiting_for_server_handshake() -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let uri = format!(
        "mongodb://{}/?directConnection=true&serverSelectionTimeoutMS=5000",
        listener.local_addr()?
    );
    let mongo_db = Mongo::connect(&uri, "linqr").await?;
    let coll_owned = mongo_db.collection_named::<Ticket>("tickets");
    let coll = &coll_owned;
    let plan = Ticket::plan().query(|t| t.open);
    let result = coll
        .apply(&plan)
        .summarize(|g| (g.count(), g.sum(|t| t.points)))
        .into_future();
    tokio::pin!(result);
    tokio::select! {
        biased;
        answer = &mut result => anyhow::bail!("summary finished before the server answered: {answer:?}"),
        incoming = tokio::time::timeout(std::time::Duration::from_secs(2), listener.accept()) => {
            let (_socket, _) = incoming??;
            tokio::task::yield_now().await;
        }
    }
    Ok(())
}
