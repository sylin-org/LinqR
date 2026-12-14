use linqr::prelude::*;
use linqr_live::mongo::{database, discover_uri, Scratch};
use linqr_mongodb::{
    Mongo, MongoCompiler,
};
use linqr_store::{lower_to_physical, Fetch, PlanCompiler, StorageError};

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
    let (template, params) = lower_to_physical(Some(&scope), selected().at_least(2).plan(), Fetch::All).unwrap();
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
    let Some(sync_db) = database() else {
        return Ok(());
    };
    let rows = [
        Reading { id: 1, tenant: 2, active: true },
        Reading { id: 2, tenant: 1, active: false },
        Reading { id: 3, tenant: 1, active: true },
        Reading { id: 4, tenant: 1, active: true },
        Reading { id: 5, tenant: 1, active: true },
    ];
    let scratch = Scratch::seeded(sync_db, &rows)?;
    let sync_tenant_owned = (&scratch.0).scoped(|r| r.tenant == 1u64);
    let sync_tenant = &sync_tenant_owned;

    let plan = selected();
    assert!(sync_tenant.query(|r| r.active).take(1).is_unique().run()?);
    assert!(!sync_tenant.order_by(|r| r.id).take(1).query(|r| r.active).is_unique().run()?);
    assert!(sync_tenant.apply(&plan).at_least(2).run()?);
    assert!(sync_tenant.apply(&plan).at_least(0).run()?);
    assert!(!sync_tenant.apply(&plan).at_least(usize::MAX).run()?);

    let uri = discover_uri().unwrap();
    let async_db = Mongo::connect(&uri, sync_db.name()).await?;
    let async_coll = async_db.collection_named::<Reading>(scratch.0.name());
    let async_tenant_owned = async_coll.scoped(|r| r.tenant == 1u64);
    let async_tenant = &async_tenant_owned;

    assert!(async_tenant.query(|r| r.active).take(1).is_unique().await?);
    assert!(async_tenant.apply(&plan).at_least(2).await?);
    assert!(!async_tenant.apply(&plan).select(|r| r.active).is_unique().await?);
    Ok(())
}
