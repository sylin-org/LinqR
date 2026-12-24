use linqr::prelude::*;
use linqr_sqlite::{Sqlite, SqliteStatement};

#[derive(Queryable, Debug, PartialEq)]
struct Record {
    id: i64,
    tenant: i64,
}

#[tokio::test]
async fn a_detached_scope_gates_reads_sync_and_async() -> anyhow::Result<()> {
    let tenant = 42;
    let visible_to = Record::rule(|row| row.tenant == tenant);
    let seed = [
        Record { id: 1, tenant: 99 },
        Record { id: 2, tenant },
        Record { id: 3, tenant },
    ];
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Record>()?;
    db.insert(&seed)?;

    let scoped_tbl = (&table).under(&visible_to);
    let scoped = &scoped_tbl;

    let initial: Vec<Record> = scoped.order_by(|row| row.id).take(1).all().await?;
    assert_eq!(initial, [Record { id: 2, tenant }]);

    // Even `.query(|_| true)` cannot widen the sealed scope.
    let authorized: Vec<Record> = scoped
        .query(|_| true)
        .order_by(|row| row.id)
        .all()
        .await?;
    assert_eq!(
        authorized.into_iter().map(|row| row.id).collect::<Vec<_>>(),
        [2, 3]
    );

    let all: Vec<Record> = (&table).order_by(|row| row.id).all().await?;
    assert_eq!(
        all.into_iter().map(|row| row.id).collect::<Vec<_>>(),
        [1, 2, 3]
    );

    let predicate = SqliteStatement::predicate(&visible_to)?;
    assert_eq!(predicate.values().len(), 1);
    Ok(())
}
