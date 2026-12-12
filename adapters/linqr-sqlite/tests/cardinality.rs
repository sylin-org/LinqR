use linqr::prelude::*;
use linqr_sqlite::{bind_relational_params, AsyncSqliteDb, RelationalDialect, RelationalValue, SqliteCompiler, SqliteStore};
use linqr_storage::{lower_bounded_count, PlanCompiler, StorageError};
use std::sync::Arc;

#[derive(Queryable)]
struct Reading {
    id: u64,
    tenant: u64,
    active: bool,
}

#[tokio::test]
async fn bounded_count_applies_to_the_final_scoped_selection() -> Result<(), StorageError> {
    let rows = [
        Reading {
            id: 1,
            tenant: 2,
            active: true,
        },
        Reading {
            id: 2,
            tenant: 1,
            active: false,
        },
        Reading {
            id: 3,
            tenant: 1,
            active: true,
        },
        Reading {
            id: 4,
            tenant: 1,
            active: true,
        },
        Reading {
            id: 5,
            tenant: 1,
            active: true,
        },
    ];
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&rows)?));
    let tenant = db.scoped(|r| r.tenant == 1u64);
    let plan = Reading::plan()
        .order_by(|r| r.id)
        .take(4)
        .query(q!(|r| r.active));

    assert!(tenant.query(|r| r.active).take(1).is_unique().await?);
    assert!(
        !tenant
            .order_by(|r| r.id)
            .take(1)
            .query(|r| r.active)
            .is_unique()
            .await?
    );
    assert!(
        tenant
            .order_by(|r| r.id)
            .take(2)
            .query(|r| r.active)
            .is_unique()
            .await?
    );
    assert!(tenant.apply(&plan).at_least(2).await?);
    assert!(!tenant.apply(&plan).select(|r| r.active).is_unique().await?);
    assert!(tenant.apply(&plan).at_least(0).await?);
    assert!(!tenant.apply(&plan).at_least(usize::MAX).await?);

    let scope = Reading::plan().query(|r| r.tenant == 1u64);
    let (template, params) = lower_bounded_count(Some(&scope), &plan, 2).unwrap();
    let artifact = SqliteCompiler::compile(&template).unwrap();
    let values = bind_relational_params(&artifact.binds, &params, RelationalDialect::SqliteChecked)
        .unwrap();
    assert_eq!(values, [RelationalValue::I64(1), RelationalValue::I64(4), RelationalValue::I64(2)]);
    let sql = artifact.sql;
    let original_window = sql.find("LIMIT ?2").unwrap();
    let final_filter = sql.rfind("WHERE").unwrap();
    let probe = sql.rfind("LIMIT ?3").unwrap();
    assert!(
        original_window < final_filter && final_filter < probe,
        "{sql}"
    );
    assert!(
        sql.starts_with("SELECT COUNT(*) FROM (SELECT 1 FROM"),
        "{sql}"
    );
    Ok(())
}
