//! Compare the same checked sum and early-match search against OpenTickets.cs.
use linqr::prelude::*;
use std::hint::black_box;
use std::time::Instant;

#[derive(Queryable)]
#[repr(C)]
struct Ticket {
    points: i64,
    open: bool,
}

fn measure(label: &str, repeats: usize, expected: i64, mut run: impl FnMut() -> i64) {
    let warm = Instant::now();
    while warm.elapsed().as_secs_f64() < 1.0 {
        assert_eq!(black_box(run()), expected);
    }
    let mut samples = Vec::new();
    for trial in 0..9 {
        let start = Instant::now();
        for _ in 0..repeats {
            assert_eq!(black_box(run()), expected);
        }
        if trial >= 2 {
            samples.push(start.elapsed().as_secs_f64() * 1e6 / repeats as f64);
        }
    }
    samples.sort_by(f64::total_cmp);
    println!("{label}: {:.4} us (median of 7 batches)", samples[3]);
}

fn tickets(n: usize) -> Vec<Ticket> {
    (0..n)
        .map(|i| Ticket {
            points: (i * 7 % 17) as i64,
            open: i * 17 % 31 < 16,
        })
        .collect()
}

fn plan_reuse() {
    let mut tickets = tickets(100_000);
    let threshold = black_box(0i64);
    let filter = Ticket::plan().query(|t| t.points < threshold);
    let search = filter.clone().exists();
    for (name, first_points, expected, reps) in [("first", -1, 1, 100_000), ("miss", 0, 0, 100)] {
        tickets[0].points = first_points;
        println!("Search {name}");
        measure("Rust any", reps, expected, || {
            i64::from(black_box(&tickets).iter().any(|t| t.points < threshold))
        });
        measure("LinqR plain", reps, expected, || {
            i64::from(
                black_box(&tickets)
                    .query(|t| t.points < threshold)
                    .exists()
                    .run()
                    .unwrap(),
            )
        });
        measure("LinqR q!", reps, expected, || {
            i64::from(
                black_box(&tickets)
                    .query(q!(|t| t.points < threshold))
                    .exists()
                    .run()
                    .unwrap(),
            )
        });
        measure("LinqR saved", reps, expected, || {
            i64::from(black_box(&tickets).apply(&filter).exists().run().unwrap())
        });
        measure("LinqR saved question", reps, expected, || {
            i64::from(black_box(&tickets).ask(&search).run().unwrap())
        });
    }

    println!("Sum open");
    let open = Ticket::plan().query(|t| t.open);
    let total = 412_899;
    // Match LinqR's final range check even on cancelling intermediate sums.
    measure("Rust wide iterator", 50, total, || {
        let sum = black_box(&tickets)
            .iter()
            .filter(|t| t.open)
            .map(|t| i128::from(t.points))
            .sum::<i128>();
        i64::try_from(sum).unwrap()
    });
    measure("LinqR plain", 50, total, || {
        black_box(&tickets)
            .query(|t| t.open)
            .sum(|t| t.points)
            .run()
            .unwrap()
    });
    measure("LinqR q!", 50, total, || {
        black_box(&tickets)
            .query(q!(|t| t.open))
            .sum(q!(|t| t.points))
            .run()
            .unwrap()
    });
    measure("LinqR saved", 50, total, || {
        black_box(&tickets)
            .apply(&open)
            .sum(|t| t.points)
            .run()
            .unwrap()
    });
}

fn hit_positions() {
    let n = 100_000;
    let mut tickets: Vec<_> = (0..n).map(|_| Ticket { points: 1, open: false }).collect();
    let threshold = black_box(0i64);
    let filter = Ticket::plan().query(|t| t.points < threshold);
    for (name, hit) in [
        ("first", Some(0)),
        ("middle", Some(n / 2)),
        ("last", Some(n - 1)),
        ("miss", None),
    ] {
        if let Some(i) = hit {
            tickets[i].points = -1;
        }
        println!("Hit position {name}");
        let reps = if hit == Some(0) { 10_000 } else { 100 };
        let expected = i64::from(hit.is_some());
        measure("Rust any", reps, expected, || {
            i64::from(black_box(&tickets).iter().any(|t| t.points < threshold))
        });
        measure("LinqR query and exists", reps, expected, || {
            i64::from(
                black_box(&tickets)
                    .query(|t| t.points < threshold)
                    .exists()
                    .run()
                    .unwrap(),
            )
        });
        measure("LinqR saved filter and exists", reps, expected, || {
            i64::from(black_box(&tickets).apply(&filter).exists().run().unwrap())
        });
        if let Some(i) = hit {
            tickets[i].points = 1;
        }
    }

    tickets[0].open = true;
    tickets[1] = Ticket {
        open: true,
        points: 0,
    };
    let accepted = Ticket::plan().query(|t| t.open).query(|t| 10 / t.points > 0);
    for size in [2, n] {
        let rows = &tickets[..size];
        assert_eq!(rows.apply(&accepted).count().run(), Err(EvalError::DivisionByZero));
        println!("Checked first match, {size} tickets");
        measure("Rust any", 10_000, 1, || {
            i64::from(black_box(rows).iter().any(|t| t.open && 10 / t.points > 0))
        });
        measure("LinqR query and exists", 10_000, 1, || {
            i64::from(
                black_box(rows)
                    .query(|t| t.open)
                    .query(|t| 10 / t.points > 0)
                    .exists()
                    .run()
                    .unwrap(),
            )
        });
        measure("LinqR saved filter and exists", 10_000, 1, || {
            i64::from(black_box(rows).apply(&accepted).exists().run().unwrap())
        });
    }
}

fn density() {
    let mut rows = tickets(100_000);
    let total = Ticket::plan().query(|t| t.open).sum(|t| t.points);
    for percent in [0, 1, 10, 25, 50, 90, 100] {
        for (i, row) in rows.iter_mut().enumerate() {
            row.open = (i * 7919) % 100 < percent;
        }
        let native = || {
            let sum: i128 = black_box(&rows)
                .iter()
                .filter(|r| r.open)
                .map(|r| i128::from(r.points))
                .sum();
            i64::try_from(sum).unwrap()
        };
        let expected = native();
        println!("Open {percent}%");
        measure("Rust wide iterator", 50, expected, native);
        measure("LinqR saved question", 50, expected, || {
            black_box(&rows).ask(&total).run().unwrap()
        });
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().any(|arg| arg == "--polling") {
        return polling();
    }
    if std::env::args().any(|arg| arg == "--density") {
        density();
        return Ok(());
    }
    if std::env::args().any(|arg| arg == "--local-pipeline") {
        return local_pipeline();
    }
    if std::env::args().any(|arg| arg == "--questions") {
        questions();
        return Ok(());
    }
    if std::env::args().any(|arg| arg == "--plan-reuse") {
        plan_reuse();
        return Ok(());
    }
    if std::env::args().any(|arg| arg == "--query-setup") {
        let threshold = black_box(0i64);
        measure("Capture boolean field", 10_000, 1, || {
            i64::from(
                black_box(Ticket::plan().query(|t| t.open))
                    .capture_error()
                    .is_none(),
            )
        });
        measure("Capture integer comparison", 10_000, 1, || {
            i64::from(
                black_box(Ticket::plan().query(|t| t.points < threshold))
                    .capture_error()
                    .is_none(),
            )
        });
        measure("Capture compound predicate", 10_000, 1, || {
            i64::from(
                black_box(Ticket::plan().query(|t| t.open && t.points < threshold))
                    .capture_error()
                    .is_none(),
            )
        });
        return Ok(());
    }
    if std::env::args().any(|arg| arg == "--hit-positions") {
        hit_positions();
        return Ok(());
    }
    for n in [100, 100_000] {
        let tickets = tickets(n);
        let reps = if n == 100 { 10_000 } else { 20 };
        let expected = tickets.iter().filter(|t| t.open).map(|t| t.points).sum();
        println!("{n} tickets, expected {expected}");
        measure("Rust checked iterator", reps, expected, || {
            black_box(&tickets)
                .iter()
                .filter(|t| t.open)
                .try_fold(0i64, |n, t| n.checked_add(t.points))
                .unwrap()
        });
        measure("LinqR query and sum", reps, expected, || {
            black_box(&tickets)
                .query(|t| t.open)
                .sum(|t| t.points)
                .run()
                .unwrap()
        });
        measure("LinqR q! query and sum", reps, expected, || {
            black_box(&tickets)
                .query(q!(|t| t.open))
                .sum(q!(|t| t.points))
                .run()
                .unwrap()
        });
        let threshold = 8;
        let qualifying = || tickets.iter().filter(|t| t.open && t.points >= threshold);
        let expected_count = qualifying().count() as i64;
        let expected_total = qualifying()
            .try_fold(0i64, |n, t| n.checked_add(t.points))
            .unwrap();
        measure("Rust compound filter and sum", reps, expected_total, || {
            black_box(&tickets)
                .iter()
                .filter(|t| t.open && t.points >= threshold)
                .try_fold(0i64, |n, t| n.checked_add(t.points))
                .unwrap()
        });
        measure("LinqR compound filter and sum", reps, expected_total, || {
            black_box(&tickets)
                .query(|t| t.open && t.points >= threshold)
                .sum(|t| t.points)
                .run()
                .unwrap()
        });
        measure("Rust compound filter and count", reps, expected_count, || {
            black_box(&tickets)
                .iter()
                .filter(|t| t.open && t.points >= threshold)
                .count() as i64
        });
        measure("LinqR compound filter and count", reps, expected_count, || {
            black_box(&tickets)
                .query(|t| t.open && t.points >= threshold)
                .count()
                .run()
                .unwrap() as i64
        });
        let open_filter = Ticket::plan().query(|t| t.open);
        measure("LinqR saved filter and sum", reps, expected, || {
            black_box(&tickets)
                .apply(&open_filter)
                .sum(|t| t.points)
                .run()
                .unwrap()
        });
        measure("Rust any, first row matches", 100_000, 1, || {
            black_box(&tickets).iter().any(|t| t.open) as i64
        });
        measure("LinqR exists, first row matches", reps, 1, || {
            black_box(&tickets).query(|t| t.open).exists().run().unwrap() as i64
        });
        measure("Rust any, no negative points", reps, 0, || {
            black_box(&tickets).iter().any(|t| t.points < 0) as i64
        });
        measure("LinqR exists, no negative points", reps, 0, || {
            black_box(&tickets)
                .query(|t| t.points < 0)
                .exists()
                .run()
                .unwrap() as i64
        });
        let negative = Ticket::plan().query(|t| t.points < 0);
        measure("LinqR saved filter exists, no negative points", reps, 0, || {
            black_box(&tickets).apply(&negative).exists().run().unwrap() as i64
        });
        let [linqr::ir::LogicalStage::Filter(id)] = negative.stages() else {
            unreachable!()
        };
        measure(
            "Rust iterator with LinqR interpreter, no negative points",
            reps,
            0,
            || {
                let arena = black_box(negative.arena());
                black_box(&tickets).iter().any(|t| {
                    linqr::ir::eval_expr(arena.nodes(), arena.params(), *id, t).unwrap()
                        == Scalar::Bool(true)
                }) as i64
            },
        );
        if n == 100_000 && std::env::args().any(|arg| arg == "--mongo") {
            use linqr_live::mongo::{database, Scratch};
            use linqr_mongodb::MongoCompiler;
            use linqr_store::{lower_to_physical, PlanCompiler, Fetch};
            use mongodb::bson::{doc, Document};
            let db = database().ok_or("MongoDB unavailable")?;
            let scratch = Scratch::seeded(db, &tickets)?;
            let c = &scratch.0;
            let raw_coll = db.collection::<Document>(c.name());
            measure("MongoDB checked LinqR sum", 3, expected, || {
                c.query(|t| t.open).sum(|t| t.points).run().unwrap()
            });
            let selected = Ticket::plan().query(|t| t.open).sum(|t| t.points);
            let (template, params) = lower_to_physical(None, selected.plan(), Fetch::All).unwrap();
            let pipeline = MongoCompiler::compile(&template)?.bind(&params)?;
            measure("MongoDB same checked pipeline via driver", 3, expected, || {
                raw_coll
                    .aggregate(pipeline.clone())
                    .run()
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .get_i64("c0")
                    .unwrap()
            });
            let explain = db
                .run_command(doc! {
                    "explain": { "aggregate": c.name(), "pipeline": pipeline, "cursor": {} },
                    "verbosity": "executionStats"
                })
                .run()?;
            if let Ok(stages) = explain.get_array("stages") {
                if let Some(stats) = stages
                    .iter()
                    .filter_map(|s| s.as_document())
                    .find_map(|s| s.get_document("$cursor").ok())
                    .and_then(|c| c.get_document("executionStats").ok())
                {
                    println!(
                        "checked sum cursor: {} documents and {} index keys examined",
                        stats.get("totalDocsExamined").unwrap(),
                        stats.get("totalKeysExamined").unwrap()
                    );
                }
            }
            measure("MongoDB native sum on these in-range values", 3, expected, || {
                let mut rows = raw_coll
                    .aggregate(vec![
                        doc! { "$match": { "open": true } },
                        doc! { "$group": { "_id": null, "n": { "$sum": "$points" } } },
                    ])
                    .run()
                    .unwrap();
                rows.next().unwrap().unwrap().get_i64("n").unwrap()
            });
        }
    }
    Ok(())
}

fn questions() {
    let rows = tickets(100_000);
    let lower = filter!(Ticket => |t, min: i64| t.points >= min);
    let q = Ticket::plan().query(|t| t.open).sum(|t| t.points);
    println!("Bound question");
    measure("Rust checked", 50, 412_899, || {
        black_box(&rows)
            .iter()
            .filter(|t| t.open)
            .try_fold(0i64, |a, t| a.checked_add(t.points))
            .unwrap()
    });
    measure("Saved sum", 50, 412_899, || {
        black_box(&rows).ask(&q).run().unwrap()
    });
    measure("Bind and first", 100_000, 1, || {
        i64::from(black_box(&rows).ask(&lower(black_box(0)).exists()).run().unwrap())
    });

    #[derive(Queryable)]
    struct Work {
        points: i64,
        limit: i64,
        text: String,
    }
    let data: Vec<_> = rows
        .iter()
        .map(|t| Work {
            points: t.points,
            limit: if t.open { 4 } else { 10 },
            text: if t.open { "open".into() } else { "closed".into() },
        })
        .collect();
    let pair = Work::filter(q!(|t| t.points >= t.limit));
    let text = Work::filter(q!(|t| t.text.starts_with("op")));
    let expected = data.iter().filter(|t| t.points >= t.limit).count() as i64;
    measure("Rust field pair", 50, expected, || {
        black_box(&data).iter().filter(|t| t.points >= t.limit).count() as i64
    });
    measure("Saved field pair", 20, expected, || {
        black_box(&data).apply(&pair).count().run().unwrap() as i64
    });
    let expected = data.iter().filter(|t| t.text.starts_with("op")).count() as i64;
    measure("Rust prefix", 50, expected, || {
        black_box(&data)
            .iter()
            .filter(|t| t.text.starts_with("op"))
            .count() as i64
    });
    measure("Saved prefix", 20, expected, || {
        black_box(&data).apply(&text).count().run().unwrap() as i64
    });
}

// Run by itself so "cold" means the first artifact lookup in this process.
fn local_pipeline() -> Result<(), Box<dyn std::error::Error>> {
    use linqr_sqlite::{sqlite_cache_stats, Sqlite};
    use std::future::Future;
    use std::task::{Context, Waker};

    let rows = tickets(100_000);
    let expected: i64 = rows.iter().filter(|t| t.open).map(|t| t.points).sum();
    let total = Ticket::plan().query(|t| t.open).sum(|t| t.points);
    let db = Sqlite::in_memory()?;
    let table = db.create_table_named::<Ticket>("tickets")?;
    db.insert_named("tickets", &rows)?;
    let before = sqlite_cache_stats();
    let start = Instant::now();
    let value = (&table).ask(&total).run()?;
    let elapsed = start.elapsed();
    assert_eq!(value, expected);
    let cold = sqlite_cache_stats();
    assert_eq!(cold.misses - before.misses, 1);
    println!(
        "SQLite first artifact + sum: {:.3} us",
        elapsed.as_secs_f64() * 1e6
    );

    measure("SQLite saved warm", 10, expected, || {
        (&table).ask(&total).run().unwrap()
    });
    assert!(sqlite_cache_stats().hits > cold.hits);
    for (label, sql) in [
        (
            "SQLite handwritten checked",
            "SELECT _linqr_sum_i64(points) FROM tickets WHERE open",
        ),
        (
            "SQLite builtin on in-range data",
            "SELECT SUM(points) FROM tickets WHERE open",
        ),
    ] {
        measure(label, 10, expected, || {
            db.with_connection(|conn| conn.query_row(sql, [], |row| row.get::<_, i64>(0)))
                .unwrap()
                .unwrap()
        });
    }

    // A live reader now releases the connection between batches. Hold
    // exclusive access briefly to put cancellation under real contention.
    let mut first = Vec::new();
    let mut cancelled = Vec::new();
    let mut reused = Vec::new();
    for trial in 0..105 {
        let start = Instant::now();
        let mut owner = (&table).rows().uncounted();
        let item = owner.pull_sync(1)?.unwrap();
        let first_elapsed = start.elapsed();
        assert_eq!(item[0].points, rows[0].points);
        assert_eq!(item[0].open, rows[0].open);
        let start = Instant::now();
        drop(owner);
        let mut next = (&table).rows().uncounted();
        assert!(next.pull_sync(1)?.is_some());
        let reuse_elapsed = start.elapsed();
        drop(next);
        let cancel_elapsed = db.with_connection(|_| {
            let mut waiter = (&table).rows().uncounted();
            let mut pull = Box::pin(waiter.pull(1));
            assert!(pull
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending());
            let start = Instant::now();
            drop(pull);
            drop(waiter);
            start.elapsed()
        })?;
        if trial >= 5 {
            first.push(first_elapsed);
            cancelled.push(cancel_elapsed);
            reused.push(reuse_elapsed);
        }
    }
    for (label, mut samples) in [
        ("First row", first),
        ("Cancel queued cursor", cancelled),
        ("Drop active through next first row", reused),
    ] {
        samples.sort_unstable();
        println!(
            "{label}: {:.3} us median, {:.3} us p95",
            samples[49].as_secs_f64() * 1e6,
            samples[94].as_secs_f64() * 1e6
        );
    }

    let threshold = black_box(8_i64);
    measure("Capture plain", 10_000, 1, || {
        black_box(Ticket::plan().query(|t| t.open && t.points >= threshold))
            .capture_error()
            .is_none() as i64
    });
    measure("Capture q!", 10_000, 1, || {
        black_box(Ticket::plan().query(q!(|t| t.open && t.points >= threshold)))
            .capture_error()
            .is_none() as i64
    });
    measure("Saved complete question", 50, expected, || {
        black_box(&rows).ask(&total).run().unwrap()
    });
    Ok(())
}

// Include dispatch, completion, and drop. Keep database setup and runtime creation out of timing.
fn polling() -> Result<(), Box<dyn std::error::Error>> {
    use futures_util::{stream, FutureExt};
    use linqr_sqlite::Sqlite;
    use linqr_stream::watch_on;
    use std::future::IntoFuture;

    let data = tickets(100_000);
    let search = Ticket::plan().query(|t| t.open).exists();
    let sum = Ticket::plan().query(|t| t.open).sum(|t| t.points);
    let expected = data.iter().filter(|t| t.open).map(|t| t.points).sum();
    let tiny = tickets(1);
    let db = Sqlite::in_memory()?;
    let table = db.create_table_named::<Ticket>("polling")?;
    let batch = &data[..65];
    db.insert_named("polling", batch)?;
    let batch_sum = batch.iter().filter(|t| t.open).map(|t| t.points).sum();
    let rt = tokio::runtime::Builder::new_current_thread().build()?;

    println!(
        "Future bytes (Vec exists / Vec sum / SQLite sum): {} / {} / {}",
        size_of_val(&tiny.ask(&search).into_future()),
        size_of_val(&data.ask(&sum).into_future()),
        size_of_val(&(&table).ask(&sum).into_future())
    );
    measure("Vec first hit, first poll", 100_000, 1, || {
        i64::from(
            black_box(&tiny)
                .ask(&search)
                .into_future()
                .now_or_never()
                .unwrap()
                .unwrap(),
        )
    });
    measure("Vec sum, first poll", 100, expected, || {
        black_box(&data)
            .ask(&sum)
            .into_future()
            .now_or_never()
            .unwrap()
            .unwrap()
    });
    measure("Vec sum, run", 100, expected, || {
        black_box(&data).ask(&sum).run().unwrap()
    });
    measure("Watch initial + 32 signals", 2_000, 1, || {
        let answers = watch_on(black_box(&tiny), &search, stream::iter(0..32))
            .into_future()
            .now_or_never()
            .unwrap()
            .unwrap();
        assert_eq!(answers, [true]);
        answers.len() as i64
    });
    measure("SQLite sum, await", 300, batch_sum, || {
        rt.block_on((&table).ask(&sum).into_future()).unwrap()
    });
    measure("SQLite fetch 65, await", 100, 65, || {
        rt.block_on((&table).all().into_future()).unwrap().len() as i64
    });
    measure("SQLite cursor 65, await", 100, batch_sum, || {
        rt.block_on(async {
            let mut rows = (&table).rows().uncounted();
            let mut total = 0;
            while let Some(row) = rows.next().await.unwrap() {
                if row.open {
                    total += row.points;
                }
            }
            total
        })
    });
    Ok(())
}
