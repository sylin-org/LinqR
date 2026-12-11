use linqr::prelude::*;
use linqr::watch::RunFacts;
use linqr_mongodb::{live, to_document, AsyncMongoCollection};
use mongodb::bson::{doc, Bson, Document};
use mongodb::event::{command::CommandEvent, EventHandler};
use mongodb::options::ClientOptions;
use std::future::Future;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};

#[derive(Queryable)]
struct Product {
    id: i64,
    tenant: i64,
    score: i64,
    row: String,
    total: i64,
}

#[derive(Debug, PartialEq, Eq)]
enum Event {
    Aggregate { batch_of_one: bool, counted: bool },
    GetMore,
    OtherRead,
    Start(RunFacts),
    Row,
    Percent(u8),
}

fn require_send<F: Future + Send>(future: F) -> F {
    future
}

#[tokio::test(flavor = "current_thread")]
async fn watched_queries_dispatch_real_cursor_batches() -> Result<(), Box<dyn std::error::Error>> {
    let Some(uri) = live::discover_uri() else {
        eprintln!(
            "SKIPPED: no MongoDB at {} and {} is not set",
            live::LOCAL_URI,
            live::URI_ENV
        );
        return Ok(());
    };
    let trace = Arc::new(Mutex::new(Vec::new()));
    let commands = trace.clone();
    let mut options = ClientOptions::parse(&uri).await.unwrap();
    options.command_event_handler = Some(EventHandler::callback(move |event| {
        let CommandEvent::Started(event) = event else {
            return;
        };
        let entry = match event.command_name.as_str() {
            "aggregate" => {
                let cursor = event.command.get_document("cursor").unwrap();
                let batch_of_one = matches!(
                    cursor.get("batchSize"),
                    Some(Bson::Int32(1) | Bson::Int64(1))
                );
                let counted = event
                    .command
                    .get_array("pipeline")
                    .unwrap()
                    .iter()
                    .any(|stage| {
                        stage
                            .as_document()
                            .unwrap()
                            .contains_key("$setWindowFields")
                    });
                Event::Aggregate {
                    batch_of_one,
                    counted,
                }
            }
            "getMore" => Event::GetMore,
            "find" | "count" => Event::OtherRead,
            _ => return,
        };
        commands.lock().unwrap().push(entry);
    }));

    let client = mongodb::Client::with_options(options).unwrap();
    let raw = client
        .database(&format!("linqr_test_{}", std::process::id()))
        .collection::<Document>("watch");
    let docs = [21, 12, 25, 13, 24, 15, 26, 17]
        .into_iter()
        .enumerate()
        .map(|(i, score)| {
            let id = i as i64 + 1;
            let row = Product {
                id,
                tenant: if id == 3 { 2 } else { 1 },
                score,
                row: format!("row {id}"),
                total: 777,
            };
            to_document(&row)
        })
        .collect::<Result<Vec<_>, _>>()?;
    raw.insert_many(docs).await.unwrap();
    let source = AsyncMongoCollection::<Product>::new(raw.clone());
    let scope = source
        .scoped(q!(|p| p.tenant == 1))
        .with_batch_size(NonZeroU32::new(1).unwrap());
    let plan = Product::plan()
        .order_by(|p| p.id.desc())
        .take(6)
        .query(|p| p.score > 12)
        .order_by(q!(|p| p.score / 10))
        .skip(1)
        .take(4)
        .select(q!(|p| (p.id, p.score * 2)));

    for counted in [false, true] {
        let scope = if counted {
            scope.clone().with_exact_output_total()
        } else {
            scope.clone()
        };
        let facts = if counted {
            RunFacts::output(4)
        } else {
            RunFacts::unknown()
        }
        .with_batch_size(1);
        let mut rows = Vec::new();
        let future = require_send(
            scope
                .apply(&plan)
                .on_start(|facts| trace.lock().unwrap().push(Event::Start(facts)))
                .on_each(|row| {
                    rows.push(row);
                    trace.lock().unwrap().push(Event::Row);
                })
                .on_percent(|percent| trace.lock().unwrap().push(Event::Percent(percent)))
                .run(),
        );
        assert!(trace.lock().unwrap().is_empty());
        let progress = future.await?;
        assert_eq!(rows, [(6, 30), (4, 26), (7, 52), (5, 48)]);
        assert_eq!(
            (progress.facts, progress.seen, progress.yielded),
            (facts, None, 4)
        );
        assert_eq!(progress.percent(), counted.then_some(100));

        let trace = std::mem::take(&mut *trace.lock().unwrap());
        assert_eq!(
            trace[0],
            Event::Aggregate {
                batch_of_one: true,
                counted
            }
        );
        assert_eq!(trace[1], Event::Start(facts));
        assert_eq!(
            trace
                .iter()
                .filter(|e| matches!(e, Event::Aggregate { .. }))
                .count(),
            1
        );
        assert!(!trace.contains(&Event::OtherRead));
        let first_get_more = trace.iter().position(|e| *e == Event::GetMore).unwrap();
        assert_eq!(
            trace[..first_get_more]
                .iter()
                .filter(|e| **e == Event::Row)
                .count(),
            1
        );
        let percents = trace
            .iter()
            .filter_map(|event| match event {
                Event::Percent(percent) => Some(*percent),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            percents,
            if counted {
                &[0, 25, 50, 75, 100][..]
            } else {
                &[]
            }
        );
    }

    for counted in [false, true] {
        let source = if counted {
            scope.clone().with_exact_output_total()
        } else {
            scope.clone()
        };
        let mut pages = source.apply(&plan).paging();
        assert_eq!(
            (pages.position(), pages.total(), pages.percent()),
            (0, None, None)
        );
        assert_eq!(pages.pull(3).await?, Some(vec![(6, 30), (4, 26), (7, 52)]));
        assert_eq!(
            (pages.position(), pages.total(), pages.percent()),
            (3, counted.then_some(4), counted.then_some(75))
        );
        assert_eq!(pages.pull(2).await?, Some(vec![(5, 48)]));
        assert_eq!(pages.pull(2).await?, None);
        assert_eq!(
            (pages.position(), pages.total(), pages.percent()),
            (4, counted.then_some(4), counted.then_some(100))
        );
        let events = std::mem::take(&mut *trace.lock().unwrap());
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::Aggregate { .. }))
                .count(),
            1
        );
        assert!(events.contains(&Event::GetMore));
    }

    raw.update_one(doc! { "id": 5i64 }, doc! { "$set": { "score": 12i64 } })
        .await
        .unwrap();
    let mut rows = Vec::new();
    let updated = scope
        .clone()
        .with_exact_output_total()
        .apply(&plan)
        .on_each(|row| rows.push(row))
        .await?;
    assert_eq!(rows, [(6, 30), (4, 26), (7, 52)]);
    assert_eq!(updated.facts, RunFacts::output(3).with_batch_size(1));

    // Whole entities keep fields with the same names as the adapter's metadata envelope.
    let exact = source.clone().with_exact_output_total();
    let mut payloads = Vec::new();
    let one = exact
        .query(|p| p.id == 1)
        .on_each(|p| payloads.push((p.row, p.total)))
        .await?;
    assert_eq!(payloads, [("row 1".to_owned(), 777)]);
    assert_eq!(one.facts, RunFacts::output(1));

    let mut percents = Vec::new();
    let mut start = None;
    let empty = exact
        .take(0)
        .on_start(|facts| start = Some(facts))
        .on_each(|_| panic!("empty query yielded a row"))
        .on_percent(|percent| percents.push(percent))
        .await?;
    assert_eq!(start, Some(RunFacts::output(0)));
    assert_eq!(percents, [0, 100]);
    assert_eq!((empty.yielded, empty.percent()), (0, Some(100)));

    let empty = scope
        .query(|p| p.score > 100)
        .on_each(|_| panic!("empty query yielded a row"))
        .on_percent(|_| panic!("unknown total reported a percentage"))
        .await?;
    assert_eq!(empty.facts, RunFacts::unknown().with_batch_size(1));
    assert_eq!(
        (empty.seen, empty.yielded, empty.percent()),
        (None, 0, None)
    );

    // Native async terminals (`.all()`, `.one()`, `.count()`, `.exists()`, `.at_least()`, `.is_unique()`, `.sum()`)
    // and tapped `.on_percent(..).all().await?` on `ScopedAsyncMongoCollection`:
    let planned_rows: Vec<(i64, i64)> = scope.apply(&plan).all().await?;
    assert_eq!(planned_rows, vec![(6, 30), (4, 26), (7, 52)]);
    let first_pair: Option<(i64, i64)> = scope.apply(&plan).one().await?;
    assert_eq!(first_pair, Some((6, 30)));
    assert_eq!(scope.apply(&plan).count().await?, 3);
    assert!(scope.query(|p| p.id == 6).exists().await?);
    assert!(scope.apply(&plan).at_least(3).await?);
    assert!(!scope.apply(&plan).at_least(4).await?);
    assert!(scope.query(|p| p.id == 6).is_unique().await?);
    assert_eq!(
        scope.query(|p| p.score >= 13).sum(|p| p.score).await?,
        21 + 13 + 15 + 26 + 17
    );

    let mut tapped_percents = Vec::new();
    let mut tapped_ids = Vec::new();
    let materialized: Vec<(i64, i64)> = scope
        .clone()
        .with_exact_output_total()
        .apply(&plan)
        .on_percent(|pct| tapped_percents.push(pct))
        .on_tap(|pair| tapped_ids.push(pair.0))
        .all()
        .await?;
    assert_eq!(materialized, vec![(6, 30), (4, 26), (7, 52)]);
    assert_eq!(tapped_ids, vec![6, 4, 7]);
    assert_eq!(tapped_percents, vec![0, 33, 66, 100]);

    raw.drop().await.unwrap();
    Ok(())
}
