//! A mandatory scope hides rows, so an expression the caller wrote must never run on a hidden
//! row: if it fails there, the error tells the caller something about a row it cannot read.
//!
//! Each probe below fails on the rows outside the scope and on no row inside it. A Rust
//! collection answers every one of them, and so must every adapter.

use linqr::prelude::*;
use linqr_jsondoc::JsonDoc;
use linqr_mongodb::MongoSync;
use linqr_sqlite::Sqlite;

#[derive(Queryable, Clone, Debug, PartialEq)]
struct Order {
    id: i64,
    number: i64,
    tenant: i64,
    n: i64,
    d: i64,
}

#[derive(Queryable, Clone, Debug, PartialEq)]
struct Line {
    id: i64,
    order_number: i64,
    tenant: i64,
    n: i64,
    d: i64,
}

fn orders() -> Vec<Order> {
    vec![
        Order {
            id: 1,
            number: 10,
            tenant: 1,
            n: 10,
            d: 2,
        },
        Order {
            id: 2,
            number: 20,
            tenant: 1,
            n: 9,
            d: 3,
        },
        // Hidden. Dividing by its `d` fails.
        Order {
            id: 3,
            number: 30,
            tenant: 2,
            n: 5,
            d: 0,
        },
    ]
}

fn lines() -> Vec<Line> {
    vec![
        Line {
            id: 1,
            order_number: 10,
            tenant: 1,
            n: 8,
            d: 4,
        },
        Line {
            id: 2,
            order_number: 20,
            tenant: 1,
            n: 6,
            d: 3,
        },
        // Hidden: one on a hidden order, one on an order the caller can read.
        Line {
            id: 3,
            order_number: 30,
            tenant: 2,
            n: 7,
            d: 0,
        },
        Line {
            id: 4,
            order_number: 10,
            tenant: 2,
            n: 1,
            d: 0,
        },
        // Visible, on a hidden order.
        Line {
            id: 5,
            order_number: 30,
            tenant: 1,
            n: 2,
            d: 1,
        },
    ]
}

/// Runs every probe under each spelling of the scope and returns `(probe, outcome)`.
///
/// The spellings select the same rows. An engine that orders predicates by estimated cost
/// treats them differently: a comparison is cheaper than a division, three are dearer.
macro_rules! probes {
    ($orders:expr, $lines:expr, $run:ident) => {{
        let mut out: Vec<(String, String)> = Vec::new();
        for (scope, o, l) in [
            (
                "one comparison",
                ($orders).scoped(|o| o.tenant == 1),
                ($lines).scoped(|l| l.tenant == 1),
            ),
            (
                "membership",
                ($orders).scoped(|o| o.tenant.is_in([1i64, -5, -6, -7])),
                ($lines).scoped(|l| l.tenant.is_in([1i64, -5, -6, -7])),
            ),
            (
                "three comparisons",
                ($orders).scoped(|o| o.tenant == 1 || o.tenant == -5 || o.tenant == -6),
                ($lines).scoped(|l| l.tenant == 1 || l.tenant == -5 || l.tenant == -6),
            ),
        ] {
            macro_rules! record {
                ($name:literal, $q:expr) => {
                    out.push((
                        format!("{} / {scope}", $name),
                        match $run!($q) {
                            Ok(v) => format!("ok {v:?}"),
                            Err(e) => format!("{e:?}"),
                        },
                    ));
                };
            }
            record!("filter", (&o).query(|o| o.n / o.d > 0).count());
            record!(
                "filter then rows",
                (&o).query(|o| o.n / o.d > 0)
                    .select(|o| o.id)
                    .order_by(|v| *v)
                    .all()
            );
            record!("sort", (&o).order_by(|o| o.n / o.d).select(|o| o.id).all());
            record!("project", (&o).select(|o| o.n / o.d).order_by(|v| *v).all());
            record!(
                "project then filter",
                (&o).select(|o| (o.id, o.d))
                    .query(|r| 10 / r.1 > 0)
                    .order_by(|r| r.0)
                    .all()
            );
            record!(
                "sort then filter",
                (&o).order_by(|o| o.id)
                    .query(|o| o.n / o.d > 0)
                    .select(|o| o.id)
                    .all()
            );
            record!(
                "window then filter",
                (&o).order_by(|o| o.id)
                    .take(5)
                    .query(|o| o.n / o.d > 0)
                    .select(|o| o.id)
                    .all()
            );
            record!("sum", (&o).sum(|o| o.n / o.d));
            record!("exists", (&o).query(|o| o.n / o.d > 100).exists());
            record!(
                "group then filter",
                (&o).group_by(|o| o.d)
                    .select(|g| (g.key(), g.count()))
                    .query(|r| 10 / r.0 > 0)
                    .order_by(|r| r.0)
                    .all()
            );
            record!(
                "group then filter then count",
                (&o).group_by(|o| o.d)
                    .select(|g| (g.key(), g.count()))
                    .query(|r| 10 / r.0 > 0)
                    .count()
            );
            record!(
                "distinct then filter",
                (&o).select(|o| o.d)
                    .distinct()
                    .query(|d| 10 / *d > 0)
                    .order_by(|d| *d)
                    .all()
            );
            record!(
                "join, filter right",
                (&o).join(l.on(|o, l| o.number == l.order_number))
                    .query(|_, l| l.n / l.d > 0)
                    .select(|o, l| (o.id, l.id))
                    .order_by(|r| r.1)
                    .all()
            );
            record!(
                "join, filter left",
                (&o).join(l.on(|o, l| o.number == l.order_number))
                    .query(|o, _| o.n / o.d > 0)
                    .select(|o, l| (o.id, l.id))
                    .order_by(|r| r.1)
                    .all()
            );
            record!(
                "join, filter both",
                (&o).join(l.on(|o, l| o.number == l.order_number))
                    .query(|o, l| o.n / l.d > 0)
                    .select(|o, l| (o.id, l.id))
                    .order_by(|r| r.1)
                    .all()
            );
            record!(
                "join turned, filter left",
                (&l).join(o.on(|l, o| o.number == l.order_number))
                    .query(|l, _| l.n / l.d > 0)
                    .select(|l, o| (o.id, l.id))
                    .order_by(|r| r.1)
                    .all()
            );
            record!(
                "join turned, filter right",
                (&l).join(o.on(|l, o| o.number == l.order_number))
                    .query(|_, o| o.n / o.d > 0)
                    .select(|l, o| (o.id, l.id))
                    .order_by(|r| r.1)
                    .all()
            );
            record!(
                "join, project",
                (&o).join(l.on(|o, l| o.number == l.order_number))
                    .select(|o, l| (o.id, l.n / l.d))
                    .order_by(|r| r.0)
                    .all()
            );
            record!(
                "join, project then filter",
                (&o).join(l.on(|o, l| o.number == l.order_number))
                    .select(|o, l| (o.id, l.d))
                    .query(|r| 10 / r.1 > 0)
                    .order_by(|r| r.0)
                    .all()
            );
            record!(
                "join, count",
                (&o).join(l.on(|o, l| o.number == l.order_number))
                    .query(|_, l| l.n / l.d > 0)
                    .count()
            );
            record!(
                "join, sum",
                (&o).join(l.on(|o, l| o.number == l.order_number))
                    .sum(|_, l| l.n / l.d)
            );
            record!(
                "join, group then filter",
                (&o).join(l.on(|o, l| o.number == l.order_number))
                    .select(|o, l| (o.id, l.d))
                    .group_by(|r| r.1)
                    .select(|g| (g.key(), g.count()))
                    .query(|r| 10 / r.0 > 0)
                    .order_by(|r| r.0)
                    .all()
            );
            record!(
                "three-way join, filter between",
                (&o).join(l.on(|o, l| o.number == l.order_number))
                    .query(|_, l| l.n / l.d > 0)
                    .join(l.on(|o, _, other| o.number == other.order_number))
                    .select(|o, l, other| (o.id, l.id, other.id))
                    .order_by(|r| (r.1, r.2))
                    .all()
            );
            record!(
                "left join, filter left",
                (&o).left_join(l.on(|o, l| o.number == l.order_number))
                    .query(|o, _| o.n / o.d > 0)
                    .select(|o, _| o.id)
                    .order_by(|v| *v)
                    .all()
            );
            record!(
                "has, filter inside",
                (&o).with(
                    (&l).query(|l| l.n / l.d > 0)
                        .on(|o, l| o.number == l.order_number)
                )
                .select(|o| o.id)
                .order_by(|v| *v)
                .all()
            );
            record!(
                "lacks, filter inside",
                (&o).without(
                    (&l).query(|l| l.n / l.d > 100)
                        .on(|o, l| o.number == l.order_number)
                )
                .select(|o| o.id)
                .order_by(|v| *v)
                .all()
            );
            record!(
                "has, filter after",
                (&o).with(l.on(|o, l| o.number == l.order_number))
                    .query(|o| o.n / o.d > 0)
                    .select(|o| o.id)
                    .order_by(|v| *v)
                    .all()
            );
            record!(
                "has turned, filter after",
                (&l).with(o.on(|l, o| o.number == l.order_number))
                    .query(|l| l.n / l.d > 0)
                    .select(|l| l.id)
                    .order_by(|v| *v)
                    .all()
            );
            // The second page compares the computed key with the cursor's value.
            let first = $run!(
                (&o).order_by(|o| o.n / o.d)
                    .select(|o| o.id)
                    .seek_after(None, 1)
            );
            let cursor = first
                .as_ref()
                .ok()
                .and_then(|page| page.next_cursor.clone());
            out.push((
                format!("seek by a computed key, first page / {scope}"),
                match first {
                    Ok(v) => format!("ok {v:?}"),
                    Err(e) => format!("{e:?}"),
                },
            ));
            record!(
                "seek by a computed key, next page",
                (&o).order_by(|o| o.n / o.d)
                    .select(|o| o.id)
                    .seek_after(cursor.as_ref(), 5)
            );
        }
        out
    }};
}

macro_rules! run_sync {
    ($q:expr) => {
        $q
    };
}

/// Every probe must be answered as a Rust collection answers it. A refusal counts as a
/// disagreement here, so a probe is never skipped unnoticed.
fn judge(adapter: &str, expected: &[(String, String)], actual: &[(String, String)]) {
    let wrong: Vec<_> = expected
        .iter()
        .zip(actual)
        .filter(|((_, want), (_, got))| want != got)
        .map(|((probe, want), (_, got))| format!("  {probe}: expected {want}, got {got}"))
        .collect();
    assert!(
        wrong.is_empty(),
        "{adapter} disagrees with a Rust collection:\n{}",
        wrong.join("\n")
    );
}

#[test]
fn an_expression_that_fails_never_runs_on_a_row_outside_the_scope() {
    let (orders, lines) = (orders(), lines());
    let expected = probes!(&orders, &lines, run_sync);
    for (probe, outcome) in &expected {
        assert!(
            outcome.starts_with("ok"),
            "a Rust collection failed {probe}: {outcome}"
        );
    }

    let db = Sqlite::in_memory().unwrap().blocking();
    let order_table = db.create_table::<Order>().unwrap();
    let line_table = db.create_table::<Line>().unwrap();
    db.insert(&orders).unwrap();
    db.insert(&lines).unwrap();
    // Ordinary foreign-key indexes. Each holds the columns the probes compute with and not the
    // scope's column, so SQLite can test a probe's filter before it reads the row the scope needs.
    db.driver()
        .execute_batch(
            "CREATE INDEX lines_by_order ON lines(order_number, n, d);
             CREATE INDEX orders_by_number ON orders(number, n, d);",
        )
        .unwrap();
    let sqlite = probes!(&order_table, &line_table, run_sync);
    judge("SQLite", &expected, &sqlite);

    let docs = JsonDoc::new();
    docs.replace(&orders).unwrap();
    docs.replace(&lines).unwrap();
    let json = probes!(
        &docs.collection::<Order>(),
        &docs.collection::<Line>(),
        run_sync
    );
    judge("JsonDoc", &expected, &json);

    if let Some(uri) = linqr_live::postgres::discover_uri() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let pg = linqr_live::postgres::Fixture::connect(&rt, &uri).unwrap();
        let order_table = pg.load(0, &orders).unwrap();
        let line_table = pg.load(0, &lines).unwrap();
        macro_rules! run_pg {
            ($q:expr) => {
                rt.block_on(async { $q.await })
            };
        }
        let postgres = probes!(&order_table, &line_table, run_pg);
        judge("PostgreSQL", &expected, &postgres);
    } else {
        eprintln!("SKIPPED PostgreSQL: no server at LINQR_TEST_POSTGRES_URI");
    }

    if let Some(raw) = linqr_live::mongo::database() {
        let mongo = MongoSync::from_db(raw.clone());
        let (order_fixture, line_fixture) = (
            linqr_live::mongo::Fixture::new(&mongo),
            linqr_live::mongo::Fixture::new(&mongo),
        );
        let order_docs = order_fixture.load(&orders).unwrap();
        let line_docs = line_fixture.load(&lines).unwrap();
        for (fixture, key) in [(&order_fixture, "number"), (&line_fixture, "order_number")] {
            let index = mongodb::IndexModel::builder()
                .keys(mongodb::bson::doc! { key: 1, "n": 1, "d": 1 })
                .build();
            raw.collection::<mongodb::bson::Document>(fixture.name())
                .create_index(index)
                .run()
                .unwrap();
        }
        let mongodb = probes!(&order_docs, &line_docs, run_sync);
        judge("MongoDB", &expected, &mongodb);
    } else {
        eprintln!("SKIPPED MongoDB: no server at LINQR_TEST_MONGODB_URI or 127.0.0.1:27017");
    }
}
