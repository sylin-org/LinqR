use linqr::prelude::*;
use linqr_live::mongo as live;
use linqr_mongodb::{Mongo};
use linqr_sqlite::Sqlite;
use std::collections::HashSet;
use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Queryable)]
struct Ticket {
    id: i64,
    open: bool,
    points: i64,
}

#[derive(Queryable)]
struct Invoice {
    ticket_id: i64,
}

fn tickets(n: i64) -> Vec<Ticket> {
    (0..n)
        .map(|id| Ticket {
            id,
            open: id % 2 == 0,
            points: id % 17 + 1,
        })
        .collect()
}

fn measure<T: PartialEq + std::fmt::Debug>(label: &str, expected: T, mut run: impl FnMut() -> T) {
    assert_eq!(black_box(run()), expected, "{label}");
    let mut repeats = 1;
    loop {
        let start = Instant::now();
        for _ in 0..repeats {
            black_box(run());
        }
        if start.elapsed() >= Duration::from_millis(40) {
            break;
        }
        repeats *= 2;
    }
    let mut samples = [0.0; 7];
    for sample in &mut samples {
        let start = Instant::now();
        for _ in 0..repeats {
            black_box(run());
        }
        *sample = start.elapsed().as_secs_f64() * 1e6 / f64::from(repeats);
    }
    samples.sort_by(f64::total_cmp);
    println!(
        "{label:38} {:12.3} us  [{:.3}, {:.3}]",
        samples[3], samples[1], samples[5]
    );
}

fn local() {
    let rows = tickets(100_000);
    let open = Ticket::plan().query(|t| t.open);
    let none = Ticket::plan().query(q!(|t| t.points < 0));
    let (count, total) = rows
        .iter()
        .filter(|t| t.open)
        .fold((0, 0i64), |(n, sum), t| {
            (n + 1, sum.checked_add(t.points).unwrap())
        });

    println!("Vec: 100,000 tickets, 50,000 open");
    measure("Rust at least two, early", true, || {
        black_box(&rows).iter().filter(|t| t.open).nth(1).is_some()
    });
    measure("LinqR at_least(2), early", true, || {
        black_box(&rows).apply(&open).at_least(2).run().unwrap()
    });
    measure("LinqR is_unique, early duplicate", false, || {
        black_box(&rows).apply(&open).is_unique().run().unwrap()
    });
    measure("LinqR exists, early", true, || {
        black_box(&rows).apply(&open).exists().run().unwrap()
    });
    measure("Rust at least two, miss", false, || {
        let limit = black_box(0);
        black_box(&rows)
            .iter()
            .filter(|t| t.points < limit)
            .nth(1)
            .is_some()
    });
    measure("LinqR at_least(2), miss", false, || {
        black_box(&rows).apply(&none).at_least(2).run().unwrap()
    });
    measure("LinqR exists, miss", false, || {
        black_box(&rows).apply(&none).exists().run().unwrap()
    });
    measure("Rust fused checked summary", (count, total), || {
        black_box(&rows)
            .iter()
            .filter(|t| t.open)
            .fold((0, 0i64), |(n, sum), t| {
                (n + 1, sum.checked_add(t.points).unwrap())
            })
    });
    measure("LinqR separate count and sum", (count, total), || {
        let rows = black_box(&rows);
        (
            rows.apply(&open).count().run().unwrap() as u64,
            rows.apply(&open).sum(|t| t.points).run().unwrap(),
        )
    });
    measure("LinqR summarize", (count, total), || {
        black_box(&rows)
            .apply(&open)
            .summarize(|g| (g.count(), g.sum(|t| t.points)))
            .run()
            .unwrap()
    });
    let rate = black_box(3);
    let scaled = |t: &ProxyOf<Ticket>| t.points * rate;
    measure("Rust checked scalar sum", total * rate, || {
        black_box(&rows)
            .iter()
            .filter(|t| t.open)
            .fold(0i64, |sum, t| {
                sum.checked_add(t.points.checked_mul(rate).unwrap())
                    .unwrap()
            })
    });
    measure("LinqR named scalar checked sum", total * rate, || {
        black_box(&rows).apply(&open).sum(&scaled).run().unwrap()
    });
    measure("LinqR inline scalar checked sum", total * rate, || {
        black_box(&rows)
            .apply(&open)
            .sum(|t| t.points * rate)
            .run()
            .unwrap()
    });

    let ids = open.clone().select(|t| t.id);
    let expected: Vec<_> = rows.iter().filter(|t| t.open).map(|t| t.id).collect();
    measure("Rust first 20 IDs", expected[..20].to_vec(), || {
        black_box(&rows)
            .iter()
            .filter(|t| t.open)
            .map(|t| t.id)
            .take(20)
            .collect()
    });
    measure("LinqR first 20 via take", expected[..20].to_vec(), || {
        black_box(&rows).apply(&ids).take(20).all().run().unwrap()
    });
    measure("LinqR first pull of 20", expected[..20].to_vec(), || {
        black_box(&rows)
            .apply(&ids)
            .rows()
            .pull_sync(20)
            .unwrap()
            .unwrap()
    });
    let expected_sum = expected.iter().sum::<i64>();
    measure("Rust full traversal in pages of 256", expected_sum, || {
        let mut items = black_box(&rows).iter().filter(|t| t.open).map(|t| t.id);
        let mut sum = 0;
        loop {
            let page: Vec<_> = items.by_ref().take(256).collect();
            if page.is_empty() {
                return sum;
            }
            sum += page.iter().sum::<i64>();
        }
    });
    measure("LinqR rows full traversal", expected_sum, || {
        let mut sum = 0;
        black_box(&rows)
            .apply(&ids)
            .rows()
            .try_for_each_sync::<EvalError, _>(|id| {
                sum += id;
                Ok(())
            })
            .unwrap();
        sum
    });
    measure("LinqR full traversal in pages of 256", expected_sum, || {
        let mut pages = black_box(&rows).apply(&ids).rows().pages(256);
        let mut sum = 0;
        while let Some(page) = pages.next_sync().unwrap() {
            sum += page.iter().sum::<i64>();
        }
        sum
    });

    relationships(&rows);
}

fn relationships(rows: &Vec<Ticket>) {
    let open = Ticket::plan().query(|t| t.open);
    let invoices: Vec<_> = (0..100_000)
        .step_by(4)
        .flat_map(|ticket_id| [Invoice { ticket_id }, Invoice { ticket_id }])
        .collect();
    measure("Rust without via fresh HashSet", 25_000usize, || {
        let related: HashSet<_> = black_box(&invoices).iter().map(|i| i.ticket_id).collect();
        black_box(&rows)
            .iter()
            .filter(|t| t.open && !related.contains(&t.id))
            .count()
    });
    measure("LinqR without, then count", 25_000usize, || {
        black_box(rows)
            .apply(&open)
            .without(black_box(&invoices).on(|t, i| t.id == i.ticket_id))
            .count()
            .run()
            .unwrap()
    });
    measure("LinqR indexed without, first", 25_000usize, || {
        let right = black_box(&invoices).indexed();
        black_box(rows)
            .apply(&open)
            .without(right.on(|t, i| t.id == i.ticket_id))
            .count()
            .run()
            .unwrap()
    });
    measure("Rust with via fresh HashSet", 25_000usize, || {
        let keys: HashSet<_> = black_box(&invoices).iter().map(|i| i.ticket_id).collect();
        black_box(rows)
            .iter()
            .filter(|t| t.open && keys.contains(&t.id))
            .count()
    });
    measure("LinqR indexed with, first", 25_000usize, || {
        let right = black_box(&invoices).indexed();
        black_box(rows)
            .apply(&open)
            .with(right.on(|t, i| t.id == i.ticket_id))
            .count()
            .run()
            .unwrap()
    });

    let rust_index: HashSet<_> = invoices.iter().map(|i| i.ticket_id).collect();
    let indexed = invoices.indexed();
    assert_eq!(
        rows.apply(&open)
            .with(indexed.on(|t, i| t.id == i.ticket_id))
            .count()
            .run()
            .unwrap(),
        25_000
    );
    for (name, present) in [("without", false), ("with", true)] {
        measure(&format!("Rust {name}, reused index"), 25_000usize, || {
            let keys = black_box(&rust_index);
            black_box(rows)
                .iter()
                .filter(|t| t.open && keys.contains(&t.id) == present)
                .count()
        });
        measure(&format!("LinqR {name}, reused index"), 25_000usize, || {
            let query = black_box(rows).apply(&open);
            if present {
                query
                    .with(indexed.on(|t, i| t.id == i.ticket_id))
                    .count()
                    .run()
                    .unwrap()
            } else {
                query
                    .without(indexed.on(|t, i| t.id == i.ticket_id))
                    .count()
                    .run()
                    .unwrap()
            }
        });
    }
    measure("Rust five queries incl. index build", 125_000usize, || {
        let keys: HashSet<_> = black_box(&invoices).iter().map(|i| i.ticket_id).collect();
        (0..5)
            .map(|repeat| {
                let keys = black_box(&keys);
                black_box(rows)
                    .iter()
                    .filter(|t| t.open && keys.contains(&t.id) == (repeat % 2 == 0))
                    .count()
            })
            .sum()
    });
    measure("LinqR five queries incl. index build", 125_000usize, || {
        let indexed = black_box(&invoices).indexed();
        (0..5)
            .map(|repeat| {
                let query = black_box(rows).apply(&open);
                if repeat % 2 == 0 {
                    query
                        .with(indexed.on(|t, i| t.id == i.ticket_id))
                        .count()
                        .run()
                        .unwrap()
                } else {
                    query
                        .without(indexed.on(|t, i| t.id == i.ticket_id))
                        .count()
                        .run()
                        .unwrap()
                }
            })
            .sum()
    });
}

macro_rules! database_pages {
    ($name:literal, $dataset:expr, $runtime:expr, $ids:expr, $sum:expr) => {{
        let source = &$dataset;
        measure(&format!("{} first 20", $name), 20, || {
            $runtime.block_on(async {
                let mut pages = source.apply(&$ids).rows().pages(20);
                pages.next().await.unwrap().unwrap().len()
            })
        });
        measure(&format!("{} all pages of 256", $name), $sum, || {
            $runtime.block_on(async {
                let mut pages = source.apply(&$ids).rows().pages(256);
                let mut sum = 0;
                while let Some(rows) = pages.next().await.unwrap() {
                    sum += rows.iter().sum::<i64>();
                }
                sum
            })
        });
        measure(concat!($name, " rows all"), $sum, || {
            $runtime.block_on(async {
                let mut sum = 0;
                let mut cursor = source.apply(&$ids).rows();
                while let Some(id) = cursor.next().await.unwrap() {
                    sum += id;
                }
                sum
            })
        });
    }};
}

fn databases() -> anyhow::Result<()> {
    let rows = tickets(10_000);
    let ids = Ticket::plan()
        .query(|t| t.open)
        .order_by(|t| t.id)
        .select(|t| t.id);
    let sum = rows.iter().filter(|t| t.open).map(|t| t.id).sum::<i64>();
    let runtime = tokio::runtime::Runtime::new()?;
    let sqlite_db = Sqlite::in_memory()?;
    let sql = sqlite_db.create_table::<Ticket>()?;
    sqlite_db.insert(&rows)?;
    println!("Databases: 10,000 tickets, 5,000 open, sorted by ID");
    database_pages!("SQLite", sql, runtime, ids, sum);
    let (Some(db), Some(uri)) = (live::database(), live::discover_uri()) else {
        anyhow::bail!("a live MongoDB server is required for the database benchmark");
    };
    let scratch = live::Scratch::seeded(db, &rows)?;
    let mongo_db = runtime.block_on(Mongo::connect(&uri, db.name()))?;
    let mongo = mongo_db.collection_named::<Ticket>(scratch.0.name());
    database_pages!("MongoDB", mongo, runtime, ids, sum);

    let collection = &scratch.0;
    let open = Ticket::plan().query(|t| t.open);
    let points: i64 = rows.iter().filter(|t| t.open).map(|t| t.points).sum();
    measure("MongoDB separate count and sum", (5_000, points), || {
        let count = collection.apply(&open).count().run().unwrap() as u64;
        let sum = collection.apply(&open).sum(|t| t.points).run().unwrap();
        (count, sum)
    });
    measure("MongoDB summarize", (5_000, points), || {
        collection
            .apply(&open)
            .summarize(|g| (g.count(), g.sum(|t| t.points)))
            .run()
            .unwrap()
    });
    measure("MongoDB bounded at_least(2)", true, || {
        collection.apply(&open).at_least(2).run().unwrap()
    });
    measure("MongoDB exact count >= 2", true, || {
        collection.apply(&open).count().run().unwrap() >= 2
    });
    Ok(())
}

fn portable_summary() -> anyhow::Result<()> {
    use mongodb::bson::{doc, Bson, Document};
    use std::sync::Mutex;

    let rows = tickets(10_000);
    let backlog = Ticket::plan().query(|t| t.open);
    let native = || {
        black_box(&rows)
            .iter()
            .filter(|t| t.open)
            .fold((0, 0i64), |(n, sum), t| {
                (n + 1, sum.checked_add(t.points).unwrap())
            })
    };
    let expected = native();
    println!("Portable summary: 10,000 tickets, 5,000 open, median microseconds per call");
    measure("Vec handwritten checked fold", expected, native);
    measure("Vec LinqR", expected, || {
        black_box(&rows)
            .apply(&backlog)
            .summarize(|g| (g.count(), g.sum(|t| t.points)))
            .run()
            .unwrap()
    });

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let sqlite_db = Sqlite::in_memory()?;
    let sqlite_owned = sqlite_db.create_table::<Ticket>()?;
    sqlite_db.insert(&rows)?;
    let sqlite = &sqlite_owned;

    let mut conn = rusqlite::Connection::open_in_memory()?;
    conn.execute_batch("CREATE TABLE tickets(id INTEGER, open INTEGER, points INTEGER)")?;
    let tx = conn.transaction()?;
    {
        let mut insert = tx.prepare("INSERT INTO tickets VALUES (?, ?, ?)")?;
        for t in &rows {
            insert.execute((t.id, t.open, t.points))?;
        }
    }
    tx.commit()?;
    let direct = Arc::new(Mutex::new(conn));
    measure("SQLite handwritten SQL", expected, || {
        let direct = Arc::clone(&direct);
        runtime.block_on(async {
            tokio::task::spawn_blocking(move || {
                direct
                    .lock()
                    .unwrap()
                    .query_row(
                        "SELECT COUNT(*), COALESCE(SUM(points ORDER BY rowid), 0) FROM tickets WHERE open",
                        [],
                        // SQLite integers are signed, and a count is never negative.
                        |row| Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)?)),
                    )
                    .unwrap()
            })
            .await
            .unwrap()
        })
    });
    measure("SQLite LinqR async", expected, || {
        runtime
            .block_on(async {
                sqlite
                    .apply(&backlog)
                    .summarize(|g| (g.count(), g.sum(|t| t.points)))
                    .await
            })
            .unwrap()
    });

    let (Some(db), Some(uri)) = (live::database(), live::discover_uri()) else {
        anyhow::bail!("a live MongoDB server is required for the database benchmark");
    };
    let scratch = live::Scratch::seeded(db, &rows)?;
    let mongo_db = runtime.block_on(Mongo::connect(&uri, db.name()))?;
    let mongo_owned = mongo_db.collection_named::<Ticket>(scratch.0.name());
    let mongo = &mongo_owned;
    let raw_async_coll = mongo_db.database().collection::<Document>(scratch.0.name());

    let manual_pipeline = || {
        vec![
            doc! { "$match": { "open": true } },
            doc! { "$project": { "v": { "$toDecimal": "$points" } } },
            doc! { "$setWindowFields": { "sortBy": { "_id": 1 },
                "output": { "prefix": { "$sum": "$v",
                    "window": { "documents": [Bson::from("unbounded"), Bson::from("current")] } } } } },
            doc! { "$group": { "_id": Bson::Null, "count": { "$sum": 1i64 },
                "n": { "$sum": "$v" }, "lo": { "$min": "$prefix" }, "hi": { "$max": "$prefix" } } },
            doc! { "$project": { "_id": 0, "count": 1, "n": { "$cond": [
                doc! { "$and": [doc! { "$gte": ["$lo", i64::MIN] }, doc! { "$lte": ["$hi", i64::MAX] }] },
                doc! { "$toLong": "$n" },
                doc! { "$toLong": { "$concat": ["sum overflow: ", { "$type": "$_id" }] } },
            ] } } },
        ]
    };
    measure("MongoDB handwritten aggregation", expected, || {
        runtime.block_on(async {
            let mut cursor = raw_async_coll.aggregate(manual_pipeline()).await.unwrap();
            assert!(cursor.advance().await.unwrap());
            let row = cursor.deserialize_current().unwrap();
            (row.get_i64("count").unwrap() as u64, row.get_i64("n").unwrap())
        })
    });
    measure("MongoDB LinqR async", expected, || {
        runtime
            .block_on(async {
                mongo
                    .apply(&backlog)
                    .summarize(|g| (g.count(), g.sum(|t| t.points)))
                    .await
            })
            .unwrap()
    });
    Ok(())
}

fn main() -> anyhow::Result<()> {
    println!("Median and second/second-last batch means (7 samples)");
    if std::env::args().any(|arg| arg == "--portable-summary") {
        return portable_summary();
    }
    if std::env::args().any(|arg| arg == "--relationships-only") {
        println!("Relationships: 100,000 tickets, 50,000 open, 50,000 invoices");
        relationships(&tickets(100_000));
        return Ok(());
    }
    let databases_only = std::env::args().any(|arg| arg == "--databases-only");
    if !databases_only {
        local();
    }
    if databases_only || std::env::args().any(|arg| arg == "--databases") {
        databases()?;
    }
    Ok(())
}
