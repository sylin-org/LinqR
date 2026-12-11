use linqr::prelude::*;
use linqr_sqlite::{compile_sqlite_where, AsyncSqliteDb, SqliteRefusal, SqliteStore};
use linqr_storage::StorageError;
use std::sync::Arc;

#[derive(Queryable)]
struct Record {
    id: i64,
    tenant: i64,
}

#[tokio::test]
async fn a_detached_scope_gates_reads_and_checked_inserts() -> anyhow::Result<()> {
    let tenant = 42;
    let visible_to = Record::plan().query(|row| row.tenant == tenant);
    let seed = [Record { id: 1, tenant: 99 }, Record { id: 2, tenant }];
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&seed)?));
    let scoped = db.scoped_plan(&visible_to)?;
    let initial: Vec<Record> = scoped.order_by(|row| row.id).take(1).await?;
    assert_eq!(initial[0].id, 2);

    let allowed = Record { id: 3, tenant };
    let denied = Record { id: 4, tenant: 99 };
    assert_eq!(
        linqr::ir::eval_unfused_items(None, &visible_to, vec![&allowed, &denied])?.len(),
        1
    );
    scoped.insert_checked(&allowed)?;
    let err = scoped.insert_checked(&denied).unwrap_err();
    assert!(matches!(err, StorageError::Value(_)));
    assert_eq!(
        err.reason::<SqliteRefusal>(),
        Some(&SqliteRefusal::ScopeViolation)
    );
    let duplicate = scoped.insert_checked(&allowed).unwrap_err();
    assert!(matches!(duplicate, StorageError::Engine(_)));

    let authorized: Vec<Record> = scoped
        .query(|row| row.id == 1)
        .or(|_| true)
        .order_by(|row| row.id)
        .await?;
    assert_eq!(
        authorized.into_iter().map(|row| row.id).collect::<Vec<_>>(),
        [2, 3]
    );
    let all: Vec<Record> = db.order_by(|row| row.id).await?;
    assert_eq!(
        all.into_iter().map(|row| row.id).collect::<Vec<_>>(),
        [1, 2, 3]
    );

    let windowed = visible_to.take(1);
    let unsupported = db
        .scoped_plan(&windowed)
        .err()
        .expect("windowed scope is refused");
    assert_eq!(
        unsupported.reason::<SqliteRefusal>(),
        Some(&SqliteRefusal::ScopePlanShape)
    );
    let unsupported = compile_sqlite_where(&windowed).unwrap_err();
    assert_eq!(
        unsupported.reason::<SqliteRefusal>(),
        Some(&SqliteRefusal::WherePlanShape)
    );
    let checked = Record::plan().query(q!(|row| row.tenant + 1 > 0));
    let unsupported = db
        .scoped_plan(&checked)
        .err()
        .expect("checked arithmetic is refused");
    assert_eq!(
        unsupported.reason::<SqliteRefusal>(),
        Some(&SqliteRefusal::CheckedPredicate)
    );
    Ok(())
}
