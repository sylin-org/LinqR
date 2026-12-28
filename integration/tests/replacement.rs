//! Replacement must validate even the last local value before clearing a binding.
use linqr::prelude::*;
use linqr_store::StorageError;

#[derive(Queryable, Clone, Debug, PartialEq)]
struct Reading {
    value: f64,
}

// Keep each adapter's native write and read timing, including async Mongo.
macro_rules! check {
    (|$rows:ident| $write:expr, $read:expr) => {{
        let seed = [Reading { value: 7.0 }];
        let $rows = &seed[..];
        $write?;
        let mut batch = vec![Reading { value: 2.0 }; 257];
        for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            batch[256].value = invalid;
            let $rows = &batch[..];
            assert!(matches!($write, Err(StorageError::Value(_))));
            assert_eq!($read?, seed);
        }
        batch[256].value = 3.0;
        let $rows = &batch[..];
        $write?;
        assert_eq!($read?.len(), batch.len());
        let $rows: &[Reading] = &[];
        $write?;
        assert!($read?.is_empty());
    }};
}

#[test]
fn local_replacement() -> anyhow::Result<()> {
    let db = linqr_sqlite::Sqlite::in_memory()?.blocking();
    db.create_table_named::<Reading>("samples")?;
    check!(
        |rows| db.replace_rows_named("samples", rows),
        db.dataset_named::<Reading>("samples").all()
    );
    let db = linqr_redb::Redb::in_memory()?;
    check!(
        |rows| db.replace_named("samples", rows),
        db.dataset_named::<Reading>("samples").all()
    );
    let db = linqr_parquet::Parquet::in_memory();
    check!(
        |rows| db.replace_named("samples", rows),
        db.dataset_named::<Reading>("samples").all()
    );
    let db = linqr_jsondoc::JsonDoc::new();
    check!(
        |rows| db.replace_named("samples", rows),
        db.collection_named::<Reading>("samples").all()
    );
    Ok(())
}

#[test]
fn vector_replacement() -> anyhow::Result<()> {
    let Some(uri) = linqr_live::qdrant_uri() else {
        return Ok(());
    };
    let db = linqr_qdrant::Qdrant::connect(uri);
    let name = linqr_live::unique_name("samples");
    db.create_collection_named::<Reading>(&name)?;
    check!(
        |rows| db.replace_named(&name, rows),
        db.collection_named::<Reading>(&name).all()
    );
    db.drop_collection(&name)?;
    Ok(())
}

#[tokio::test]
async fn document_replacement() -> anyhow::Result<()> {
    use linqr_live::mongo;
    let Some(raw) = mongo::database() else {
        return Ok(());
    };
    let sync = linqr_mongodb::MongoSync::from_db(raw.clone());
    let db = linqr_mongodb::Mongo::connect(&mongo::discover_uri().unwrap(), raw.name()).await?;
    let fixture = mongo::Fixture::new(&sync);
    let name = fixture.name();
    check!(
        |rows| sync.replace_ordered_named(name, rows),
        sync.collection_named::<Reading>(name).all()
    );
    check!(
        |rows| db.replace_ordered_named(name, rows).await,
        db.collection_named::<Reading>(name).all().await
    );

    // A server validator can still reject the second document after deletion.
    let validated = mongo::Fixture::new(&sync);
    let name = validated.name();
    db.database()
        .create_collection(name)
        .validator(mongodb::bson::doc! {"value":{"$gt":0}})
        .await?;
    let batch = [Reading { value: 2.0 }, Reading { value: -1.0 }];
    for asynchronous in [false, true] {
        sync.replace_ordered_named(name, &[Reading { value: 7.0 }])?;
        let result = if asynchronous {
            db.replace_ordered_named(name, &batch).await
        } else {
            sync.replace_ordered_named(name, &batch)
        };
        assert!(matches!(result, Err(StorageError::Engine(_))));
        assert_eq!(sync.collection_named::<Reading>(name).all()?, batch[..1]);
    }
    Ok(())
}
