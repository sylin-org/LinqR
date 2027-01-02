//! Dedicated two-shard fixture provided by scripts/check-shards.py.
use linqr::prelude::*;
use linqr_live::mongo::Fixture;
use linqr_mongodb::{Mongo, MongoSync};
use linqr_store::StorageError;
use mongodb::bson::{Document, doc};

#[derive(Queryable)]
struct Parcel {
    #[linqr(key)]
    id: i64,
    depot: i64,
    label: String,
}

#[test]
#[ignore = "run scripts/check-shards.py to provision two MongoDB shards"]
fn ordered_pages_and_scoped_completion_across_shards() -> anyhow::Result<()> {
    let uri = std::env::var("LINQR_TEST_SHARDED_MONGODB_URI")?;
    let router = mongodb::sync::Client::with_uri_str(&uri)?;
    let raw = router.database(&linqr_live::unique_name("parcels"));
    let db = MongoSync::from_db(raw.clone());
    let fixture = Fixture::new(&db);
    let name = format!("{}.{}", raw.name(), fixture.name());
    router
        .database("admin")
        .run_command(doc! {
            "shardCollection": &name, "key": { "id": "hashed" }
        })
        .run()?;
    let catalog = router
        .database("config")
        .collection::<Document>("collections");
    let identity = || -> anyhow::Result<_> {
        let entry = catalog.find_one(doc! { "_id": &name }).run()?.unwrap();
        Ok(entry.get("uuid").unwrap().clone())
    };
    let uuid = identity()?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let client = rt.block_on(mongodb::Client::with_uri_str(&uri))?;
    let async_db = Mongo::from_db(client.database(raw.name()));
    let remote = async_db.collection_named::<Parcel>(fixture.name());
    for start in [0, 256] {
        let data: Vec<_> = (start..start + 256)
            .map(|id| Parcel {
                id,
                depot: id % 2,
                label: if id % 4 == 0 { "ready" } else { "hold" }.into(),
            })
            .collect();
        let table = fixture.load(&data)?;
        assert_eq!(identity()?, uuid);
        // An unsharded collection behind mongos cannot satisfy this witness.
        let populated = db
            .raw_collection(fixture.name())
            .aggregate([
                doc! { "$collStats": { "count": {} } },
                doc! { "$match": { "count": { "$gt": 0 } } },
                doc! { "$group": { "_id": "$shard" } },
            ])
            .run()?
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(populated.len(), 2, "{populated:?}");
        let depot = (&table).scoped(|p| p.depot == 0);
        let ordered = Parcel::plan().order_by(|p| p.id).select(|p| p.id);
        let first = ordered.on(&depot).page(31).run()?;
        let rest = ordered
            .on(&depot)
            .page(128)
            .after(first.next.as_ref())
            .run()?;
        assert!(first.has_more && !rest.has_more);
        let ids: Vec<_> = first.items.into_iter().chain(rest.items).collect();
        assert_eq!(ids, (start..start + 256).step_by(2).collect::<Vec<_>>());
        let ready = Parcel::plan()
            .query(q!(|p| p.label.matches_pattern("r*", None)))
            .order_by(q!(|p| p.id))
            .select(|p| p.id);
        assert!(matches!(
            ready.on(&depot).all(),
            Err(StorageError::Unsupported(_))
        ));
        let expected: Vec<_> = (start..start + 256).step_by(4).collect();
        let (actual, report) = ready.on(&depot.locally(128)).measure().all()?;
        assert_eq!(actual, expected);
        assert_eq!(
            (report.progress.seen, report.progress.yielded),
            (Some(128), 64)
        );
        rt.block_on(async {
            let scoped = (&remote).scoped(|p| p.depot == 0);
            assert_eq!(
                ready.on(&scoped.locally(128)).all().await.unwrap(),
                expected
            );
            assert!(matches!(
                ready.on(&scoped.locally(127)).count().await,
                Err(StorageError::Unsupported(_))
            ));
        });
    }
    drop(remote);
    drop(async_db);
    rt.block_on(async { client.shutdown().await });
    Ok(())
}
