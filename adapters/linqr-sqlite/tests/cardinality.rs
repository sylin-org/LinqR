use linqr::prelude::*;
use linqr_sqlite::{
    RelationalDialect, RelationalValue, Sqlite, SqliteCompiler, bind_relational_params,
};
use linqr_store::{Fetch, PlanCompiler, StorageError, lower_to_physical};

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
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Reading>()?;
    db.insert(&rows)?;
    let tenant_tbl = table.scoped(|r| r.tenant == 1u64);
    let tenant = &tenant_tbl;

    let plan = Reading::plan()
        .order_by(|r| r.id)
        .take(4)
        .query(q!(|r| r.active));

    let direct = db
        .blocking()
        .table::<Reading>()
        .scoped(|r| r.tenant == 1u64);
    for n in [0, 1, 2, 3, 4, 5, usize::MAX] {
        let question = plan.exactly(n);
        // Row 1 is outside the scope and row 2 fails the last filter.
        assert_eq!((&direct).ask(&question)?, n == 3);
        assert_eq!(tenant.ask(&question).await?, n == 3);
    }
    assert!((&direct).query(|r| r.active).take(1).exactly(1)?);
    assert!(tenant.query(|r| r.active).take(1).exactly(1).await?);
    assert!(
        !(&direct)
            .order_by(|r| r.id)
            .take(1)
            .query(|r| r.active)
            .exactly(1)?
    );
    assert!(
        tenant
            .order_by(|r| r.id)
            .take(2)
            .query(|r| r.active)
            .exactly(1)
            .await?
    );
    assert!(plan.on(&direct).at_least(2)?);
    assert!(!plan.on(tenant).select(|r| r.active).exactly(1).await?);
    assert!(plan.on(&direct).at_least(0)?);
    assert!(!plan.on(tenant).at_least(usize::MAX).await?);

    let scope = Reading::plan().query(|r| r.tenant == 1u64);
    let (template, params) =
        lower_to_physical(Some(&scope), plan.at_least(2).plan(), Fetch::All).unwrap();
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
