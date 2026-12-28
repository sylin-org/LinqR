//! The same managed binding must be admitted for preview and every read shape.
use linqr::prelude::*;
use linqr_parquet::Parquet;
use linqr_redb::Redb;
use linqr_sqlite::Sqlite;
use linqr_store::{Db, ExecutionPlan, StorageError, SyncDriver};

#[derive(Queryable, Debug, PartialEq)]
struct Stored {
    id: i64,
    value: i64,
}

#[derive(Queryable)]
struct Narrow {
    id: i64,
    value: i32,
}

fn refused<T>(result: Result<T, StorageError>) {
    assert!(matches!(result, Err(e) if e.is_refusal()));
}

fn check<D: SyncDriver<Explanation = Result<ExecutionPlan, StorageError>>>(
    db: &Db<'static, D>,
) -> anyhow::Result<()> {
    let left = db.dataset_named::<Stored>("left_side");
    let sealed = left.scoped(|r| r.id == 739421);
    let plan = sealed.select(|r| r.id).explain()?;
    assert!(!format!("{plan:?}").contains("739421"));
    for name in ["populated", "empty"] {
        // A projection of the compatible key cannot bypass the descriptor.
        let bad = db.dataset_named::<Narrow>(name);
        let filtered = || bad.query(|r| r.id == 99).select(|r| r.id);
        refused(filtered().explain());
        refused(filtered().all());
        refused(bad.query(q!(|r| r.id == 99)).count());
        refused(bad.exists());
        refused(bad.take(0).select(|r| r.id).all());
        refused(bad.sum(|r| r.id));
        let joined = || {
            (&sealed)
                .join(bad.on(|a, b| a.id == b.id))
                .select(|a, _| a.id)
        };
        refused(joined().explain());
        refused(joined().all());
    }
    Ok(())
}

#[tokio::test]
async fn sqlite_checks_both_execution_families() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?;
    for name in ["left_side", "populated", "empty"] {
        db.create_table_named::<Stored>(name)?;
        if name != "empty" {
            db.insert_named(name, &[Stored { id: 1, value: 2 }])?;
        }
    }
    check(&db.blocking())?;
    let bad = db.dataset_named::<Narrow>("populated");
    let query = || bad.query(q!(|r| r.id == 99)).select(|r| r.id);
    refused(query().explain().await);
    refused(query().all().await);
    refused(bad.count().await);
    refused(bad.exists().await);
    assert_eq!(db.dataset_named::<Stored>("populated").count().await?, 1);
    Ok(())
}

#[test]
fn managed_scans_validate_all_bindings_before_acquisition() -> anyhow::Result<()> {
    let parquet = Parquet::in_memory();
    let redb = Redb::in_memory()?;
    let seed = [Stored { id: 1, value: 2 }];
    for name in ["left_side", "populated", "empty"] {
        let rows = if name == "empty" {
            &seed[..0]
        } else {
            &seed[..]
        };
        parquet.replace_named(name, rows)?;
        redb.replace_named(name, rows)?;
    }
    parquet.register_record_batches::<Stored>(
        "left_side",
        vec![linqr_parquet::codec::entities_to_record_batch(&seed)?],
    );
    check(&parquet)?;
    assert_eq!(parquet.scan_stats(), Default::default());
    check(&redb)?;
    assert_eq!(redb.scan_stats(), Default::default());
    assert!(redb.dataset_named::<Stored>("missing").all()?.is_empty());
    assert!(parquet.dataset_named::<Stored>("missing").all()?.is_empty());
    assert_eq!(redb.dataset_named::<Stored>("populated").all()?, seed);
    assert_eq!(parquet.dataset_named::<Stored>("populated").all()?, seed);
    Ok(())
}
