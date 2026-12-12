use linqr::prelude::*;
use linqr_mongodb::{live, MongoDatabase};
use linqr_storage::StorageError;
use mongodb::bson::{Bson, Document};
use mongodb::event::{command::CommandEvent, EventHandler};
use mongodb::options::ClientOptions;
use std::sync::{Arc, Mutex};

#[derive(Queryable)]
struct Order {
    id: i64,
    tenant: i64,
}

#[derive(Queryable)]
struct Invoice {
    order_id: i64,
    tenant: i64,
}

#[test]
fn relationship_filters_use_one_aggregate_and_keep_both_scopes() -> Result<(), StorageError> {
    let Some(uri) = live::discover_uri() else {
        eprintln!(
            "SKIPPED: no MongoDB at {} and {} is not set",
            live::LOCAL_URI,
            live::URI_ENV
        );
        return Ok(());
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut options = runtime
        .block_on(async { ClientOptions::parse(&uri).await })
        .unwrap();
    let reads = Arc::new(Mutex::new(Vec::new()));
    let commands = Arc::clone(&reads);
    options.command_event_handler = Some(EventHandler::callback(move |event| {
        let CommandEvent::Started(event) = event else {
            return;
        };
        if matches!(
            event.command_name.as_str(),
            "aggregate" | "find" | "count" | "getMore"
        ) {
            commands
                .lock()
                .unwrap()
                .push((event.command_name, event.command));
        }
    }));
    let client = mongodb::sync::Client::with_options(options).unwrap();
    let db = client.database(&format!("linqr_test_{}", std::process::id()));
    let database = MongoDatabase::new(db.clone());
    let orders = database.collection::<Order>("relationship_orders");
    let invoices = database.collection::<Invoice>("relationship_invoices");
    let order_rows = vec![
        Order { id: 3, tenant: 2 },
        Order { id: 1, tenant: 1 },
        Order { id: 2, tenant: 1 },
        Order { id: 1, tenant: 1 },
        Order { id: 3, tenant: 1 },
    ];
    let invoice_rows = vec![
        Invoice {
            order_id: 3,
            tenant: 2,
        },
        Invoice {
            order_id: 1,
            tenant: 1,
        },
        Invoice {
            order_id: 1,
            tenant: 1,
        },
        Invoice {
            order_id: 1,
            tenant: 1,
        },
        Invoice {
            order_id: 2,
            tenant: 1,
        },
    ];
    orders.insert_ordered(&order_rows)?;
    invoices.insert_ordered(&invoice_rows)?;
    reads.lock().unwrap().clear();

    let visible_orders = orders.scoped(|o| o.tenant == 1);
    let visible_invoices = invoices.scoped(|i| i.tenant == 1);
    let present = visible_orders
        .take(4)
        .with(visible_invoices.take(4).on(|o, i| o.id == i.order_id))
        .skip(1)
        .select(q!(|o| o.id))
        .to_vec()?;
    let reference = order_rows
        .query(|o| o.tenant == 1)
        .take(4)
        .with(
            invoice_rows
                .query(|i| i.tenant == 1)
                .take(4)
                .on(|o, i| o.id == i.order_id),
        )
        .skip(1)
        .select(q!(|o| o.id))
        .to_vec()?;
    assert_eq!(present, reference);
    assert_eq!(present, [2, 1]);

    let absent = visible_orders
        .take(4)
        .without(visible_invoices.take(4).on(|o, i| o.id == i.order_id))
        .to_vec()?;
    assert_eq!(
        absent.iter().map(|o| (o.id, o.tenant)).collect::<Vec<_>>(),
        [(3, 1)]
    );

    let commands = std::mem::take(&mut *reads.lock().unwrap());
    assert_eq!(commands.len(), 2);
    for (name, command) in commands {
        assert_eq!(name, "aggregate");
        assert_eq!(
            command
                .get_document("collation")
                .unwrap()
                .get_str("locale")
                .unwrap(),
            "simple"
        );
        let pipeline = command.get_array("pipeline").unwrap();
        let stages = |pipeline: &[Bson]| {
            pipeline
                .iter()
                .map(|stage| {
                    stage
                        .as_document()
                        .unwrap()
                        .keys()
                        .next()
                        .unwrap()
                        .to_owned()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            stages(pipeline)[..6],
            [
                "$match",
                "$sort",
                "$limit",
                "$replaceWith",
                "$lookup",
                "$match"
            ]
        );
        let lookup = pipeline[4]
            .as_document()
            .unwrap()
            .get_document("$lookup")
            .unwrap();
        let foreign = lookup.get_array("pipeline").unwrap();
        assert_eq!(
            stages(foreign),
            ["$match", "$sort", "$limit", "$match", "$limit", "$project"]
        );
    }

    let other_binding = MongoDatabase::new(db);
    let unrelated = other_binding.collection::<Invoice>("relationship_invoices");
    assert!(matches!(
        visible_orders
            .with(unrelated.on(|o, i| o.id == i.order_id))
            .to_vec(),
        Err(StorageError::Unsupported(_))
    ));
    assert!(reads.lock().unwrap().is_empty());
    mongo_drop(orders.collection());
    mongo_drop(invoices.collection());
    Ok(())
}

fn mongo_drop(collection: &mongodb::sync::Collection<Document>) {
    collection.drop().run().unwrap();
}

#[test]
fn relationship_text_keys_use_exact_equality() -> Result<(), StorageError> {
    #[derive(Queryable)]
    struct Row {
        code: String,
    }
    let Some(db) = live::database() else {
        return Ok(());
    };
    let name = "relationship_collated";
    let collation = mongodb::options::Collation::builder()
        .locale("en")
        .strength(mongodb::options::CollationStrength::Secondary)
        .build();
    db.create_collection(name)
        .collation(collation)
        .run()
        .unwrap();
    let database = MongoDatabase::new(db.clone());
    let left = database.collection::<Row>(name);
    let right = database.collection::<Row>("relationship_codes");
    left.insert_ordered(&[Row { code: "Ada".into() }])?;
    right.insert_ordered(&[Row { code: "ada".into() }])?;
    assert!(left
        .with((&right).on(|l, r| l.code == r.code))
        .to_vec()?
        .is_empty());
    assert_eq!(
        left.without((&right).on(|l, r| l.code == r.code))
            .to_vec()?
            .len(),
        1
    );
    mongo_drop(left.collection());
    mongo_drop(right.collection());
    Ok(())
}
