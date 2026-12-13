use linqr::prelude::*;
use linqr_sqlite::{compile_sqlite_where, Sqlite, SqliteRefusal};

#[derive(Queryable, Debug, PartialEq)]
struct Record {
    id: i64,
    tenant: i64,
}

#[tokio::test]
async fn a_detached_scope_gates_reads_sync_and_async() -> anyhow::Result<()> {
    let tenant = 42;
    let visible_to = Record::plan().query(|row| row.tenant == tenant);
    let seed = [
        Record { id: 1, tenant: 99 },
        Record { id: 2, tenant },
        Record { id: 3, tenant },
    ];
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Record>()?;
    db.insert(&seed)?;

    let scoped_tbl = (&table).try_scoped_plan(&visible_to)?;
    let scoped = &scoped_tbl;

    let initial: Vec<Record> = scoped.order_by(|row| row.id).take(1).all().run()?;
    assert_eq!(initial, [Record { id: 2, tenant }]);

    // Even `.or(|_| true)` cannot widen the sealed scope.
    let authorized: Vec<Record> = scoped
        .query(|row| row.id == 1)
        .or(|_| true)
        .order_by(|row| row.id)
        .all()
        .await?;
    assert_eq!(
        authorized.into_iter().map(|row| row.id).collect::<Vec<_>>(),
        [2, 3]
    );

    let all: Vec<Record> = (&table).order_by(|row| row.id).all().run()?;
    assert_eq!(
        all.into_iter().map(|row| row.id).collect::<Vec<_>>(),
        [1, 2, 3]
    );

    let windowed = visible_to.take(1);
    assert!(table.try_scoped_plan(&windowed).is_err());
    let unsupported = compile_sqlite_where(&windowed).unwrap_err();
    assert_eq!(
        unsupported.reason::<SqliteRefusal>(),
        Some(&SqliteRefusal::WherePlanShape)
    );
    Ok(())
}
