use linqr::prelude::*;
use linqr_sqlite::{
    bind_relational_params, RelationalDialect, RelationalValue, Sqlite, SqliteCompiler,
};
use linqr_store::{lower_to_physical, Fetch, PlanCompiler, StorageError};

#[derive(Queryable)]
struct Reading {
    id: u64,
    tenant: u64,
    active: bool,
}

#[tokio::test]
async fn bounded_count_applies_to_the_final_scoped_selection() -> Result<(), StorageError> {
    let rows = [
        Reading { id: 1, tenant: 2, active: true },
        Reading { id: 2, tenant: 1, active: false },
        Reading { id: 3, tenant: 1, active: true },
        Reading { id: 4, tenant: 1, active: true },
        Reading { id: 5, tenant: 1, active: true },
    ];
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Reading>()?;
    db.insert(&rows)?;
    let tenant_tbl = table.scoped(|r| r.tenant == 1u64);
    let tenant = &tenant_tbl;

    let plan = Reading::plan()
        .order_by(|r| r.id)
        .take(4)
        .query(q!(|r| r.active));

    // AsyncAdapter: both `.run()` and `.await` agree.
    assert!(tenant.query(|r| r.active).take(1).is_unique().run()?);
    assert!(tenant.query(|r| r.active).take(1).is_unique().await?);
    assert!(!tenant.order_by(|r| r.id).take(1).query(|r| r.active).is_unique().run()?);
    assert!(tenant.order_by(|r| r.id).take(2).query(|r| r.active).is_unique().await?);
    assert!(tenant.apply(&plan).at_least(2).run()?);
    assert!(!tenant.apply(&plan).select(|r| r.active).is_unique().await?);
    assert!(tenant.apply(&plan).at_least(0).run()?);
    assert!(!tenant.apply(&plan).at_least(usize::MAX).await?);

    let scope = Reading::plan().query(|r| r.tenant == 1u64);
    let (template, params) = lower_to_physical(Some(&scope), plan.at_least(2).plan(), Fetch::All).unwrap();
    let artifact = SqliteCompiler::compile(&template).unwrap();
    let values =
        bind_relational_params(&artifact.binds, &params, RelationalDialect::SqliteChecked).unwrap();
    assert_eq!(
        values,
        [
            RelationalValue::I64(1),
            RelationalValue::I64(4),
            RelationalValue::I64(2),
        ]
    );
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
