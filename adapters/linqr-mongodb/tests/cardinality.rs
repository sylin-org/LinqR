use linqr::prelude::*;
use linqr_mongodb::{
    live::{database, discover_uri, Scratch},
    AsyncMongoCollection, MongoCompiler,
};
use linqr_storage::{lower_bounded_count, PlanCompiler, StorageError};

#[derive(Queryable)]
struct Reading {
    id: u64,
    tenant: u64,
    active: bool,
}

fn selected() -> Plan<Reading> {
    Reading::plan()
        .order_by(|r| r.id)
        .take(4)
        .query(q!(|r| r.active))
}

#[test]
fn pipeline_limits_final_qualified_rows_before_counting() -> Result<(), StorageError> {
    let scope = Reading::plan().query(|r| r.tenant == 1u64);
    let (template, params) = lower_bounded_count(Some(&scope), &selected(), 2).unwrap();
    let pipeline = MongoCompiler::compile(&template).unwrap().bind(&params)?;
    assert_eq!(pipeline.first().unwrap().keys().next().unwrap(), "$match");
    let original_window = pipeline
        .iter()
        .position(|stage| stage.get_i64("$limit") == Ok(4))
        .unwrap();
    let final_filter = pipeline
        .iter()
        .rposition(|stage| stage.contains_key("$match"))
        .unwrap();
    let probe = pipeline
        .iter()
        .position(|stage| stage.get_i64("$limit") == Ok(2))
        .unwrap();
    assert!(
        original_window < final_filter && final_filter < probe,
        "{pipeline:?}"
    );
    assert!(
        pipeline.last().unwrap().contains_key("$count"),
        "{pipeline:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn live_bounded_count_applies_to_the_final_scoped_selection() -> Result<(), StorageError> {
    let Some(db) = database() else { return Ok(()) };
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
    let scratch = Scratch::seeded(db, &rows)?;
    let tenant = scratch.0.scoped(|r| r.tenant == 1u64);
    let plan = selected();

    assert!(tenant.query(|r| r.active).take(1).is_unique()?);
    assert!(
        !tenant
            .order_by(|r| r.id)
            .take(1)
            .query(|r| r.active)
            .is_unique()?
    );
    assert!(
        tenant
            .order_by(|r| r.id)
            .take(2)
            .query(|r| r.active)
            .is_unique()?
    );
    assert!(tenant.apply(&plan).at_least(2)?);
    assert!(!tenant.apply(&plan).select(|r| r.active).is_unique()?);
    assert!(tenant.apply(&plan).at_least(0)?);
    assert!(!tenant.apply(&plan).at_least(usize::MAX)?);

    let uri = discover_uri().unwrap();
    let client = mongodb::Client::with_uri_str(&uri)
        .await
        .map_err(StorageError::engine)?;
    let async_coll = AsyncMongoCollection::<Reading>::new(
        client
            .database(db.name())
            .collection(scratch.0.collection().name()),
    );
    let async_tenant = async_coll.scoped(|r| r.tenant == 1u64);
    assert!(async_tenant.query(|r| r.active).take(1).is_unique().await?);
    assert!(async_tenant.apply(&plan).at_least(2).await?);
    assert!(!async_tenant.apply(&plan).select(|r| r.active).is_unique().await?);
    Ok(())
}
