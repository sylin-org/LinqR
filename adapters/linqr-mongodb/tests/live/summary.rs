use super::*;
use mongodb::event::{command::CommandEvent, EventHandler};
use mongodb::options::ClientOptions;
use std::sync::{Arc, Mutex};

#[test]
fn summaries_execute_one_aggregate_and_match_vec() -> Result<(), StorageError> {
    let Some(uri) = live::discover_uri() else {
        eprintln!("SKIPPED: no MongoDB at {} and {} is not set", live::LOCAL_URI, live::URI_ENV);
        return Ok(());
    };
    let trace = Arc::new(Mutex::new(Vec::new()));
    let commands = trace.clone();
    let mut options = ClientOptions::parse(&uri).run().unwrap();
    options.command_event_handler = Some(EventHandler::callback(move |event| {
        if let CommandEvent::Started(event) = event {
            if matches!(event.command_name.as_str(), "aggregate" | "getMore" | "find" | "count" | "distinct") {
                commands.lock().unwrap().push(event.command_name);
            }
        }
    }));
    let client = mongodb::sync::Client::with_options(options).unwrap();
    let db = client.database(&format!("linqr_test_{}", std::process::id()));
    let rows = catalog();
    let scratch = Scratch::seeded(&db, &rows)?;
    let collection = &scratch.0;
    let tenant = collection.scoped(q!(|p| p.tenant_id == 1));
    trace.lock().unwrap().clear();
    let plan = Product::plan().order_by(q!(|p| p.id)).skip(1).take(2).query(q!(|p| p.price < 1000));
    let actual = tenant.apply(&plan).summarize(|g| (g.count(), g.sum(q!(|p| p.discount))))?;
    let expected = rows.query(|p| p.tenant_id == 1).order_by(|p| p.id).skip(1).take(2)
        .query(|p| p.price < 1000).summarize(|g| (g.count(), g.sum(|p| p.discount))).unwrap();
    assert_eq!(actual, (2, 70));
    assert_eq!(actual, expected);
    assert_eq!(std::mem::take(&mut *trace.lock().unwrap()), ["aggregate"]);

    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let async_summary = runtime.block_on(async {
        let mut options = ClientOptions::parse(&uri).await.map_err(StorageError::engine)?;
        let commands = trace.clone();
        options.command_event_handler = Some(EventHandler::callback(move |event| {
            if let CommandEvent::Started(event) = event {
                if matches!(event.command_name.as_str(), "aggregate" | "getMore" | "find" | "count") {
                    commands.lock().unwrap().push(event.command_name);
                }
            }
        }));
        let client = mongodb::Client::with_options(options).map_err(StorageError::engine)?;
        let source = linqr_mongodb::AsyncMongoCollection::<Product>::new(
            client.database(db.name()).collection(collection.collection().name()),
        );
        source.scoped(|p| p.tenant_id == 1).apply(&plan)
            .summarize(|g| (g.count(), g.sum(|p| p.discount))).await
    })?;
    assert_eq!(async_summary, expected);
    assert_eq!(std::mem::take(&mut *trace.lock().unwrap()), ["aggregate"]);

    let empty = tenant.query(|p| p.price < 0).summarize(|g| (g.count(), g.sum(|p| p.discount)))?;
    assert_eq!(empty, (0, 0));
    assert_eq!(std::mem::take(&mut *trace.lock().unwrap()), ["aggregate"]);

    let extremes = [i64::MAX, 1, -1].into_iter().enumerate()
        .map(|(i, price)| product(i as u64 + 1, 1, "", price, None, None)).collect::<Vec<_>>();
    let scratch = Scratch::seeded(&db, &extremes)?;
    trace.lock().unwrap().clear();
    let actual = scratch.0.order_by(|p| p.id).summarize(|g| (g.count(), g.sum(|p| p.price)));
    let expected = extremes.order_by(|p| p.id).summarize(|g| (g.count(), g.sum(|p| p.price)));
    assert_eq!(expected, Err(EvalError::ArithmeticOverflow));
    assert!(matches!(actual, Err(StorageError::Eval(EvalError::ArithmeticOverflow))));
    assert_eq!(std::mem::take(&mut *trace.lock().unwrap()), ["aggregate"]);

    let divisor = 1;
    let actual = scratch.0.order_by(|p| (p.id, SortDir::Desc))
        .summarize(|g| (g.count(), g.sum(q!(|p| p.price / divisor))))?;
    assert_eq!(actual, (3, i64::MAX));
    assert_eq!(std::mem::take(&mut *trace.lock().unwrap()), ["aggregate"]);
    Ok(())
}
