//! Independent expectations after capture, projection, ordering and observation.
use super::{mongo_database, observable::evaluated};
use linqr::prelude::*;
use linqr_jsondoc::JsonDocDatabase;
use linqr_mongodb::live;
use linqr_sqlite::SqliteDatabase;

#[derive(Queryable, Debug)]
struct Reading {
    id: i64,
    a: bool,
    b: bool,
    c: bool,
    dept: i64,
    units: u64,
    price: i64,
    divisor: i64,
}

#[test]
fn composed_results_and_demand() -> anyhow::Result<()> {
    let rows: Vec<_> = (0..8)
        .map(|id| Reading {
            id,
            a: id & 1 != 0,
            b: id & 2 != 0,
            c: id & 4 != 0,
            dept: id / 2,
            units: if id == 3 { 9 } else { 1 },
            price: if id == 0 { i64::MAX } else { 0 },
            divisor: if id == 1 { 0 } else { 1 },
        })
        .collect();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let sqlite = SqliteDatabase::open_in_memory()?;
    let sq = sqlite.create_table(&rows)?;
    let db = JsonDocDatabase::new();
    let js = db.insert("readings", &rows)?;
    let pg = linqr_sqlx::live::discover_uri()
        .map(|uri| linqr_sqlx::live::Fixture::connect(&rt, &uri).unwrap());
    assert!(pg.is_some() || std::env::var_os("LINQR_REQUIRE_LIVE_DATABASES").is_none());
    let table = pg.as_ref().map(|f| f.load(0, &rows).unwrap());
    let mongo = mongo_database().map(|db| live::Fixture::new(&db));
    let coll = mongo.as_ref().map(|f| f.load(&rows).unwrap());

    macro_rules! check {
        ($plan:expr, $expected:expr) => {{
            let p = $plan;
            let expected = $expected;
            assert_eq!(rows.apply(&p).to_vec(), expected, "Vec {p}");
            assert_eq!(evaluated(js.apply(&p).to_vec()), expected, "JsonDoc {p}");
            assert_eq!(
                evaluated(rt.block_on(async { sq.apply(&p).all().await })),
                expected,
                "SQLite {p}"
            );
            if let Some(pg) = &table {
                assert_eq!(
                    evaluated(rt.block_on(async { pg.apply(&p).all().await })),
                    expected,
                    "PostgreSQL {p}"
                );
            }
            if let Some(coll) = &coll {
                assert_eq!(evaluated(coll.apply(&p).to_vec()), expected, "MongoDB {p}");
            }
        }};
    }

    macro_rules! truth_table {
        ($predicate:expr, $explicit:expr) => {{
            let native: fn(&Reading) -> bool = $predicate;
            let expected: Vec<_> = rows.iter().filter(|r| native(r)).map(|r| r.id).collect();
            for p in [
                Reading::plan().query($predicate),
                Reading::plan().query($explicit),
            ] {
                check!(p.order_by(|r| r.id).select(|r| r.id), Ok(expected.clone()));
            }
        }};
    }
    truth_table!(|r| (r.a || r.b) == r.c, q!(|r| (r.a || r.b) == r.c));
    truth_table!(|r| r.c == (r.a && r.b), q!(|r| r.c == (r.a && r.b)));

    // A projected flag becomes a checked expression at composition. The
    // short-circuit order comes from the reads, even when declared in reverse.
    #[derive(Projection)]
    struct Flags { high: bool, valid: bool, id: i64 }
    let flags = Reading::plan().order_by(|r| r.id)
        .select(q!(|r| Flags { high: 9 / r.divisor > 0, valid: r.divisor != 0, id: r.id }));
    for guard in [Flags::plan().query(|f| f.valid && f.high),
                  Flags::plan().query(q!(|f| f.valid && f.high))] {
        check!(flags.clone().then(&guard).select(|f| f.id), Ok(vec![0, 2, 3, 4, 5, 6, 7]));
    }
    for eager in [Flags::plan().query(|f| f.high && f.valid),
                  Flags::plan().query(q!(|f| f.high && f.valid))] {
        check!(flags.clone().then(&eager).select(|f| f.id), Err(EvalError::DivisionByZero));
    }

    let grouped = Reading::plan()
        .query(|r| r.id < 4)
        .group_by(|r| r.dept)
        .select(|g| (g.key, g.sum(|r| r.units)));
    check!(grouped.clone().order_by(|r| r.1), Ok(vec![(0, 2), (1, 10)]));
    check!(grouped.clone().query(|r| r.1 > 5), Ok(vec![(1, 10)]));
    check!(grouped.clone().query(q!(|r| r.1 == 2)), Ok(vec![(0, 2)]));
    let sum = grouped.sum(|r| r.1);
    assert_eq!(js.run(&sum)?, 12);
    if let Some(coll) = &coll {
        assert_eq!(coll.run(&sum)?, 12);
    }

    let ordered = Reading::plan().order_by(|r| r.id);
    let checked = ordered.clone().query(|r| 9 / r.divisor > 0);
    // Each filter, window and measure advances on the same input row.
    for p in [
        checked.clone(),
        checked.clone().take(1),
        checked.clone().take(2),
        checked.clone().take(2).query(|r| r.id >= 0),
    ] {
        let sum = p.sum(|r| r.price + 1);
        let expected = Err(EvalError::ArithmeticOverflow);
        assert_eq!(rows.run(&sum), expected);
        assert_eq!(evaluated(js.run(&sum)), expected);
        assert_eq!(
            evaluated(rt.block_on(async { sq.run(&sum).await })),
            expected
        );
        if let Some(pg) = &table {
            assert_eq!(
                evaluated(rt.block_on(async { pg.run(&sum).await })),
                expected
            );
        }
        if let Some(coll) = &coll {
            assert_eq!(evaluated(coll.run(&sum)), expected);
        }
    }
    let summary = ordered
        .clone()
        .query(|r| r.id > 1)
        .query(|r| 9 / r.divisor > 0)
        .skip(1)
        .take(4)
        .query(|r| r.id != 4)
        .take(2)
        .summarize(|g| {
            (
                g.count(),
                g.sum(|r| r.id),
                g.avg(|r| r.id),
                g.min(|r| r.id),
                g.max(|r| r.id),
            )
        });
    let expected = rows.run(&summary)?;
    assert_eq!(expected, (2, 8, Some(4.0), Some(3), Some(5)));
    assert_eq!(js.run(&summary)?, expected);
    if let Some(coll) = &coll {
        assert_eq!(coll.run(&summary)?, expected);
    }
    let bounded = checked.clone().take(1).select(|r| r.id);
    check!(bounded.clone(), Ok(vec![0]));
    macro_rules! observe {
        ($source:expr) => {{
            let counted = (*$source).clone().with_exact_output_total();
            for (source, total) in [($source, None), (&counted, Some(1))] {
                let mut pager = source.apply(&bounded).paging();
                assert_eq!(pager.pull(1).await?, Some(vec![0]));
                assert_eq!(pager.total(), total);
                drop(pager);
                let mut ids = vec![];
                source
                    .apply(&bounded)
                    .on_each(|id| ids.push(id))
                    .run()
                    .await?;
                assert_eq!(ids, [0]);
                let mut pages = source
                    .order_by(|r| r.id.desc())
                    .skip(2)
                    .take(3)
                    .select(|r| r.id)
                    .paging();
                assert_eq!(pages.pull(2).await?, Some(vec![5, 4]));
                assert_eq!(pages.total(), total.map(|_| 3));
                assert_eq!(pages.pull(2).await?, Some(vec![3]));
                assert_eq!(pages.position(), 3);
            }
        }};
    }
    rt.block_on(async {
        observe!(&sq);
        if let Some(pg) = &table {
            observe!(pg);
        }
        Ok::<_, anyhow::Error>(())
    })?;
    for p in [
        ordered.clone().query(|r| r.price + 1 > 0).take(1),
        ordered.query(|r| r.price + 1 > 0).skip(1),
    ] {
        check!(p.query(|r| r.id > 0).take(0).select(|r| r.id), Ok(vec![]));
    }
    // An early false prevents the checked join filter. A late false must
    // preserve the check, while an empty window requests no joined row.
    macro_rules! join {
        ($s:expr) => {
            $s.join($s.on(|l, r| l.id == r.id))
        };
    }
    macro_rules! check_join {
        ($s:expr, $($wait:tt)*) => {{
            let result = join!($s).query(|l, r| l.id / r.divisor > 0).query(|_, _| false).count() $($wait)*;
            assert_eq!(evaluated(result), Err(EvalError::DivisionByZero));
            assert_eq!(join!($s).query(|_, _| false).query(|l, r| l.id / r.divisor > 0).count() $($wait)* ?, 0);
            assert_eq!(join!($s).query(|l, r| l.id / r.divisor > 0)
                .select(|l, _| l.id).take(0).count() $($wait)* ?, 0);
        }};
    }
    assert_eq!(
        join!(&rows)
            .query(|l, r| l.id / r.divisor > 0)
            .query(|_, _| false)
            .count(),
        Err(EvalError::DivisionByZero)
    );
    check_join!(js.clone(),);
    if let Some(coll) = &coll {
        check_join!(coll.clone(),);
    }
    rt.block_on(async {
        check_join!(sq.clone(), .await);
        if let Some(pg) = &table {
            check_join!(pg.clone(), .await);
        }
        Ok::<_, anyhow::Error>(())
    })?;
    Ok(())
}
