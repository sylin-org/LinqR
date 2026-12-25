//! Cells another writer stored. A database file holds what any writer put there, so a cell
//! that the reader cannot decode is an error for that query and leaves the handle working.

use linqr::prelude::*;
use linqr_sqlite::Sqlite;
use linqr_store::StorageError;

#[derive(Debug, PartialEq, Queryable)]
struct Note {
    id: i64,
    title: String,
}

#[tokio::test]
async fn a_text_cell_that_is_not_utf8_is_an_error_and_the_handle_keeps_working()
-> Result<(), StorageError> {
    let db = Sqlite::in_memory()?;
    let notes = db.create_table_named::<Note>("notes")?;
    db.insert_named(
        "notes",
        &[Note {
            id: 1,
            title: "fine".into(),
        }],
    )?;
    // SQLite stores these bytes with the text storage class and does not check them.
    db.driver()
        .execute_batch("INSERT INTO notes (id, title) VALUES (2, CAST(x'ff' AS TEXT))")?;

    let direct = db.blocking().table_named::<Note>("notes");
    let healthy = || (&notes).query(|n| n.id == 1).select(|n| n.title);
    let ordered = || (&notes).order_by(|n| n.id).select(|n| n.title);

    // The synchronous path, twice: the first failure must not disable the connection.
    for _ in 0..2 {
        assert!(matches!(
            direct.order_by(|n| n.id).select(|n| n.title).all(),
            Err(StorageError::Engine(_))
        ));
        assert_eq!(
            direct.query(|n| n.id == 1).select(|n| n.title).all()?,
            ["fine"]
        );
    }
    // The worker thread behind `.await`, twice, and a pulled cursor.
    for _ in 0..2 {
        assert!(matches!(
            ordered().all().await,
            Err(StorageError::Engine(_))
        ));
        assert_eq!(healthy().all().await?, ["fine"]);
    }
    let mut pulled = ordered().rows();
    assert_eq!(pulled.next().await.ok().flatten().as_deref(), Some("fine"));
    assert!(pulled.next().await.is_err());
    drop(pulled);
    // The cell is still there for a query that does not read it.
    assert_eq!(direct.count()?, 2);
    assert_eq!((&notes).select(|n| n.id).all().await?.len(), 2);
    Ok(())
}

#[test]
fn a_panic_in_a_callers_own_closure_does_not_disable_the_connection() -> Result<(), StorageError> {
    let db = Sqlite::in_memory()?.blocking();
    let notes = db.create_table_named::<Note>("notes")?;
    db.insert_named(
        "notes",
        &[Note {
            id: 1,
            title: "fine".into(),
        }],
    )?;

    let driver = db.driver().clone();
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = driver.with_connection(|_| panic!("the caller's own bug"));
    }));
    assert!(panicked.is_err());
    assert_eq!((&notes).select(|n| n.title).all()?, ["fine"]);
    Ok(())
}
