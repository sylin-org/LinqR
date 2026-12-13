//! Rust is the oracle here. Neither a captured predicate nor another provider supplies an answer.
use super::{algebra_config, mongo_database};
use linqr::prelude::*;
use linqr_jsondoc::JsonDocDatabase;
use linqr_mongodb::live;
use linqr_sqlite::SqliteDatabase;
use linqr_storage::StorageError;
use proptest::prelude::*;
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, Queryable, PartialEq, PartialOrd)]
#[repr(i32)]
enum Priority { Low = 20, High = 10 }

#[derive(Clone, Debug, Queryable)]
struct Line {
    id: i64,
    priority: Priority,
    exempt: bool,
    price: i64,
    units: i64,
    owner: Option<i64>,
    reviewer: Option<i64>,
}

fn sample() -> Vec<Line> {
    [
        (true, 120, 0, None),
        (false, i64::MAX, 2, Some(7)),
        (false, 120, 2, Some(7)),
        (false, 30, 1, None),
        (false, 120, 3, Some(9)),
        (false, -10, 2, Some(0)),
        (true, 0, 0, Some(-1)),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (exempt, price, units, owner))| Line {
        id: i as i64 + 1,
        priority: if i < 2 { Priority::High } else { Priority::Low },
        exempt,
        price,
        units,
        owner,
        reviewer: [None, Some(7), None, Some(7), Some(7), Some(0), None][i],
    })
    .collect()
}

pub(super) fn evaluated<T>(result: Result<T, StorageError>) -> Result<T, EvalError> {
    result.map_err(|error| match error {
        StorageError::Eval(e) => e,
        other => panic!("unexpected provider error {other:?}"),
    })
}

#[test]
fn proptest_observable_compositions_match_rust() {
    let lines = sample();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let sqlite = SqliteDatabase::open_in_memory().unwrap();
    let sq = sqlite.create_table_named("lines", &lines).unwrap();
    let docs = JsonDocDatabase::new();
    let js = docs.insert("lines", &lines).unwrap();
    let pg = linqr_sqlx::live::discover_uri()
        .map(|uri| linqr_sqlx::live::Fixture::connect(&rt, &uri).unwrap());
    assert!(pg.is_some() || std::env::var_os("LINQR_REQUIRE_LIVE_DATABASES").is_none());
    let table = pg.as_ref().map(|f| f.load(0, &lines).unwrap());
    let mongo = mongo_database().map(|db| live::Fixture::new(&db));
    let coll = mongo.as_ref().map(|f| f.load(&lines).unwrap());

    // One read-only input per provider. Vary expressions and values even on a cache hit.
    macro_rules! check {
        ($plan:expr, $terminal:ident, $expected:expr) => {
            check!($plan, $terminal, $terminal, $expected)
        };
        ($plan:expr, $terminal:ident, $remote:ident, $expected:expr) => {{
            let plan = $plan;
            let expected = $expected;
            assert_eq!(
                lines.apply(&plan).$terminal(),
                expected,
                "Vec {}",
                plan.describe()
            );
            assert_eq!(
                evaluated(js.apply(&plan).$terminal()),
                expected,
                "JsonDoc {}",
                plan.describe()
            );
            assert_eq!(
                evaluated(rt.block_on(async { sq.apply(&plan).$remote().await })),
                expected,
                "SQLite {}",
                plan.describe()
            );
            if let Some(pg) = &table {
                assert_eq!(
                    evaluated(rt.block_on(async { pg.apply(&plan).$remote().await })),
                    expected,
                    "PostgreSQL {}",
                    plan.describe()
                );
            }
            if let Some(mongo) = &coll {
                assert_eq!(
                    evaluated(mongo.apply(&plan).$terminal()),
                    expected,
                    "MongoDB {}",
                    plan.describe()
                );
            }
        }};
    }
    macro_rules! both {
        ($inline:expr, $explicit:expr, $terminal:ident, $expected:expr) => {{
            let answer = $expected;
            check!($inline, $terminal, answer.clone());
            check!($explicit, $terminal, answer);
        }};
    }

    for (plain, explicit, equal) in [
        (Line::filter(|l| l.owner == l.reviewer), Line::filter(q!(|l| l.owner == l.reviewer)), true),
        (Line::filter(|l| l.owner != l.reviewer), Line::filter(q!(|l| l.owner != l.reviewer)), false),
    ] {
        let ids: Vec<_> = lines.iter().filter(|l| (l.owner == l.reviewer) == equal).map(|l| l.id).collect();
        for p in [plain, explicit] {
            check!(p.order_by(|l| l.id).select(|l| l.id), to_vec, all, Ok(ids.clone()));
        }
    }

    // The two declaration ranks are intentionally opposite their Rust discriminants.
    both!(Line::filter(|l| l.priority > Priority::Low),
          Line::filter(q!(|l| l.priority > Priority::Low)), count, Ok(2));

    // One saved question per case. An indexed primary key can make an ORDER BY
    // redundant but it cannot discard the computation of a checked key.
    let overflow = EvalError::ArithmeticOverflow;
    let zero = EvalError::DivisionByZero;
    // Rust short-circuits the guard regardless of the layout of the projected tuple.
    let guarded = lines.iter().filter(|l| l.units != 0 && l.price / l.units > 0).count();
    let first = Line::plan().select(|l| (l.price / l.units, l.units));
    let second = Line::plan().select(|l| (l.units, l.price / l.units));
    both!(first.clone().query(|p| p.1 != 0 && p.0 > 0),
          second.clone().query(q!(|p| p.0 != 0 && p.1 > 0)), count, Ok(guarded));
    both!(first.query(q!(|p| p.0 > 0 && p.1 != 0)),
          second.query(|p| p.1 > 0 && p.0 != 0), count, Err(zero.clone()));
    // An ordered prefix is enough for a decision. The second matching ticket
    // would overflow. A full reduction and a two-row question still have to see it.
    for suffix in [
        Line::plan().query(|l| l.price + 1 > 0),
        Line::plan().query(q!(|l| l.price + 1 > 0)),
    ] {
        let query = Line::plan().order_by(|l| l.id).then(&suffix);
        check!(query.clone(), exists, Ok(true));
        check!(query.clone().take(1), count, Ok(1));
        check!(query.clone().take(0), count, Ok(0));
        // The projection has its own check. It must not force an extra input
        // row, including when another filter follows a bounded window.
        check!(query.clone().select(|l| l.price + 2), exists, Ok(true));
        check!(query.clone().take(2).query(|l| l.id > 0).select(|l| l.price + 2), exists, Ok(true));
        check!(suffix.clone().take(2).query(|l| l.id > 0).select(|l| l.price + 2), exists, Ok(true));
        check!(query.clone().take(2).query(|l| l.id > 1).select(|l| l.price + 2), exists, Err(overflow.clone()));
        check!(query.clone(), is_unique, Err(overflow.clone()));
        check!(query.clone().skip(1), exists, Err(overflow.clone()));
        check!(query, count, Err(overflow.clone()));
    }
    // The second predicate fails on row one, the first predicate on row two.
    // Combining the two tests must preserve the first failure in source order.
    let filter = Line::plan().query(|l| l.price + 1 > 0).query(|l| l.price / l.units > 0);
    for suffix in [filter.clone(), filter.not().not()] {
        let query = Line::plan().order_by(|l| l.id).then(&suffix);
        check!(query.clone(), exists, Err(zero.clone()));
        check!(query, count, Err(zero.clone()));
    }
    let members = lines.iter().filter(|l| [2, 5].contains(&(l.id + 1))).count();
    both!(Line::filter(|l| (l.id + 1).is_in([2, 5])),
          Line::filter(q!(|l| (l.id + 1).is_in([2, 5]))), count, Ok(members));
    check!(Line::filter(|l| (l.price / l.units).is_in(&[])), count, Err(zero.clone()));
    let checked = Line::plan().order_by(|l| l.price / l.units);
    let include = false;
    check!(Line::plan().query(|_| false).order_by(|l| l.price / l.units), count, Ok(0));
    for (plan, error) in [
        (checked.clone().take(0), zero.clone()),
        (checked.clone().query(|_| false), zero.clone()),
        (checked.clone().query(|l| include && l.id > 0), zero.clone()),
        (checked.clone().query(|l| l.id > 1).query(|l| l.id == 0), zero.clone()),
        (checked.query(q!(|l| l.id > 1 && l.id == 0)), zero.clone()),
        (Line::plan().query(|l| l.price / l.units > 0).take(1).query(|_| false), zero.clone()),
        (Line::plan().order_by(|l| l.price / l.units).order_by(|l| l.id), zero.clone()),
        (Line::plan().order_by(q!(|l| (l.id, l.price / l.units))), zero.clone()),
        (Line::plan().order_by(|l| l.price / l.units).order_by(|l| l.price + 1), zero.clone()),
        (Line::plan().order_by(|l| l.price + 1).order_by(|l| l.price / l.units), overflow.clone()),
        (Line::plan().query(|l| l.id <= 3).order_by(|l| l.id.desc())
            .order_by(|l| (l.price + 1) / l.units), overflow.clone()),
    ] {
        let ids = plan.select(|l| l.id);
        check!(ids.clone(), to_vec, all, Err(error.clone()));
        check!(ids.clone(), count, Err(error.clone()));
        check!(ids, exists, Err(error));
    }

    let descending = Line::plan().query(|l| l.id <= 3).order_by(|l| l.id.desc())
        .query(|l| (l.price + 1) / l.units > 0).select(|l| l.id);
    check!(descending.clone(), exists, Ok(true));
    check!(descending.clone(), count, Err(overflow.clone()));
    check!(descending, to_vec, all, Err(overflow.clone()));

    // Checked output belongs to the selected rows. Put MAX before, after and inside the window.
    let mut sorted: Vec<_> = lines.iter().collect();
    sorted.sort_by_key(|l| (l.price, l.id));
    let ordered = Line::plan().order_by(|l| (l.price, l.id));
    for n in [0, 1, sorted.len() - 1, sorted.len()] {
        let expected = sorted.iter().take(n).map(|l| l.price.checked_add(1)
            .ok_or(EvalError::ArithmeticOverflow)).collect::<Result<Vec<_>, _>>();
        let p = ordered.clone().take(n).select(|l| l.price + 1);
        check!(p.clone(), to_vec, all, expected.clone());
        check!(p.clone(), count, expected.map(|v| v.len()));
        check!(p, exists, Ok(n != 0));
    }
    let rest: Vec<_> = sorted.iter().rev().skip(1).map(|l| l.price + 1).collect();
    check!(Line::plan().order_by(q!(|l| (l.price.desc(), l.id.desc()))).skip(1)
        .select(q!(|l| l.price + 1)), to_vec, all, Ok(rest));

    // Pin the exact regression shapes, including terminal-only changes on one saved query.
    let ranked = Line::plan().order_by(|l| l.price + 1);
    check!(ranked.clone(), count, Err(EvalError::ArithmeticOverflow));
    check!(ranked.clone(), exists, Err(EvalError::ArithmeticOverflow));
    check!(
        ranked.clone().query(|l| l.id == 3),
        count,
        Err(EvalError::ArithmeticOverflow)
    );
    check!(
        ranked.clone().query(|l| l.id == 3).take(0),
        count,
        Err(EvalError::ArithmeticOverflow)
    );
    check!(ranked.take(0), count, Err(EvalError::ArithmeticOverflow));
    let checked = Line::plan().query(|l| l.price + 1 > 0);
    check!(checked.clone(), exists, Ok(true));
    check!(
        checked.clone().take(1),
        count,
        Ok(1)
    );
    check!(checked.take(0), count, Ok(0));
    check!(
        Line::plan().take(0).query(|l| l.price + 1 > 0),
        count,
        Ok(0)
    );
    check!(Line::plan().take(0).order_by(|l| l.price + 1), count, Ok(0));
    check!(
        Line::plan().query(|l| l.price + 1 > 0).query(|l| l.id == 3),
        count,
        Err(EvalError::ArithmeticOverflow)
    );
    check!(
        Line::plan().query(|l| l.id == 3).query(|l| l.price + 1 > 0),
        count,
        Ok(1)
    );
    check!(
        Line::plan()
            .query(|l| l.price / l.units > 0)
            .query(|l| !l.exempt),
        count,
        Err(EvalError::DivisionByZero)
    );
    check!(
        Line::plan()
            .group_by(|l| l.owner)
            .select(|g| (g.key, g.count()))
            .query(|g| g.0.is_in([None])),
        count,
        Ok(1)
    );
    check!(
        Line::plan().select(|l| (l.id, l.price + 1)),
        count,
        Err(EvalError::ArithmeticOverflow)
    );
    check!(
        Line::plan().order_by(|l| l.id).select(|l| l.price + 1),
        exists,
        Ok(true)
    );
    check!(
        Line::plan()
            .order_by(|l| l.id)
            .skip(1)
            .select(|l| l.price + 1),
        exists,
        Err(EvalError::ArithmeticOverflow)
    );
    check!(
        Line::plan()
            .order_by(|l| l.id)
            .take(1)
            .select(|l| l.price + 1),
        count,
        Ok(1)
    );
    check!(
        Line::plan().order_by(|l| l.id).select(|l| l.price + 1),
        is_unique,
        Err(EvalError::ArithmeticOverflow)
    );
    check!(
        Line::plan().take(0).select(|l| l.price / l.units),
        count,
        Ok(0)
    );

    // Both checks on row one run before the first check on row two.
    check!(Line::plan().order_by(|l| l.id)
        .query(|l| l.price + 1 > 0)
        .query(|l| l.price / l.units > 0), count, Err(EvalError::DivisionByZero));
    let totals = Line::plan().order_by(|l| l.id).group_by(|l| l.owner)
        .select(|g| (g.key, g.sum(|l| l.price)));
    check!(totals.clone(), count, Err(EvalError::ArithmeticOverflow));
    check!(totals.clone().take(0), exists, Err(EvalError::ArithmeticOverflow));
    check!(totals.query(|g| g.0 == Some(9)), to_vec, all, Err(EvalError::ArithmeticOverflow));

    let by_id = Line::plan().group_by(|l| l.id)
        .select(|g| (g.key, g.sum(|l| l.price / l.units)));
    check!(by_id.clone(), exists, Err(EvalError::DivisionByZero));
    check!(by_id.clone().query(|g| g.0 == 3), to_vec, all, Err(EvalError::DivisionByZero));
    check!(by_id.clone().order_by(|g| g.0.desc()).take(1), exists, Err(EvalError::DivisionByZero));
    check!(by_id.select(|g| g.0).distinct().take(0), count, Err(EvalError::DivisionByZero));

    let range = q!(Line => |l, lo: i64, hi: i64| l.id >= lo && l.id <= hi);
    proptest!(algebra_config(), |(
        lo in 0i64..=7, hi in 1i64..=8, delta in -2i64..=4,
        owner in prop_oneof![Just(None), Just(Some(7_i64)), (-2_i64..=10).prop_map(Some)],
        shape in 0_u8..18,
        steps in prop::collection::vec((0_u8..4, 0_usize..8), 0..5),
        offset in 0_usize..4, take in 0_usize..5, shift in 0_i64..3,
        terminal in 0_u8..4,
    )| {
        let mut population = lines.iter().filter(|l| l.id >= lo && l.id <= hi);
        let plain = Line::plan().query(|l| l.id >= lo && l.id <= hi);
        let explicit = Line::plan().query(q!(|l| l.id >= lo && l.id <= hi));
        match shape {
            16 | 17 => {
                // Evaluate the complete first key before touching the next stage.
                // The last sort fixes the result order independently of either key.
                let rows: Vec<_> = population.collect();
                let divide = || rows.iter().try_for_each(|l| l.price.checked_div(l.units)
                    .map(drop).ok_or(EvalError::DivisionByZero));
                let add = || rows.iter().try_for_each(|l| l.price.checked_add(delta)
                    .map(drop).ok_or(EvalError::ArithmeticOverflow));
                let (a, b, result) = if shape == 16 {
                    (plain.order_by(|l| l.price / l.units).order_by(|l| l.price + delta),
                     explicit.order_by(q!(|l| l.price / l.units)).order_by(q!(|l| l.price + delta)),
                     divide().and_then(|_| add()))
                } else {
                    (plain.order_by(|l| l.price + delta).order_by(|l| l.price / l.units),
                     explicit.order_by(q!(|l| l.price + delta)).order_by(q!(|l| l.price / l.units)),
                     add().and_then(|_| divide()))
                };
                let a = a.order_by(|l| l.id).select(|l| l.id);
                let b = b.order_by(q!(|l| l.id)).select(q!(|l| l.id));
                match terminal {
                    0 => both!(a, b, count, result.map(|_| rows.len())),
                    1 => both!(a, b, exists, result.map(|_| !rows.is_empty())),
                    _ => {
                        let ids = result.map(|_| rows.iter().map(|l| l.id).collect::<Vec<_>>());
                        check!(a, to_vec, all, ids.clone());
                        check!(b, to_vec, all, ids);
                    }
                }
            }
            12 => {
                let q = range(lo, hi).sum(|l| l.units);
                let expected = population.map(|l| l.units).sum::<i64>();
                assert_eq!(lines.run(&q).unwrap(), expected);
                assert_eq!(js.run(&q).unwrap(), expected);
                assert_eq!(rt.block_on(sq.run(&q)).unwrap(), expected);
                if let Some(pg) = &table { assert_eq!(rt.block_on(pg.run(&q)).unwrap(), expected); }
                if let Some(coll) = &coll { assert_eq!(coll.run(&q).unwrap(), expected); }
            }
            13..=15 => {
                let expected = lines.iter().filter(|left| {
                    let mut peers = population.clone().filter(|right| right.units == left.units).peekable();
                    peers.peek().is_some() && if shape == 13 {
                        peers.count() >= take
                    } else if shape == 14 { peers.map(|r| r.id).sum::<i64>() > delta }
                    else { peers.all(|r| !r.exempt) }
                }).map(|l| l.id).collect::<Vec<_>>();
                let peers = lines.apply(&range(lo, hi)).having(|g| if shape == 13 {
                    g.at_least(take)
                } else if shape == 14 { g.sum(|r| r.id).above(delta) }
                else { g.every(q!(|r| !r.exempt)) });
                let query = lines.with(peers.on(|l, r| l.units == r.units)).order_by(|l| l.id).select(|l| l.id);
                let plan = query.plan();
                assert_eq!(query.to_vec().unwrap(), expected);
                assert_eq!(plan.bind((&js, &js)).to_vec().unwrap(), expected);
                assert_eq!(rt.block_on(async { plan.bind((&sq, &sq)).all().await }).unwrap(), expected);
                if let Some(pg) = &table { assert_eq!(rt.block_on(async { plan.bind((pg, pg)).all().await }).unwrap(), expected); }
                if let Some(coll) = &coll { assert_eq!(plan.bind((coll, coll)).to_vec().unwrap(), expected); }
            }
            0 => {
                let distinct = population.map(|l| l.owner).collect::<BTreeSet<_>>();
                let n = distinct.iter().filter(|v| [None, owner].contains(v)).count();
                both!(plain.select(|l| l.owner).distinct().query(|o| o.is_in([None, owner])),
                      explicit.select(q!(|l| l.owner)).distinct().query(q!(|o| (*o).is_in([None, owner]))),
                      count, Ok(n));
            }
            1 | 2 => {
                let expected = population.try_fold(0_usize, |n, l| {
                    let positive = || l.price.checked_div(l.units).map(|v| v > delta).ok_or(EvalError::DivisionByZero);
                    let include = if shape == 1 { l.exempt || positive()? } else { positive()? || l.exempt };
                    Ok(n + usize::from(include))
                });
                if shape == 1 {
                    both!(plain.query(|l| l.exempt || l.price / l.units > delta),
                          explicit.query(q!(|l| l.exempt || l.price / l.units > delta)), count, expected);
                } else {
                    both!(plain.query(|l| l.price / l.units > delta || l.exempt),
                          explicit.query(q!(|l| l.price / l.units > delta || l.exempt)), count, expected);
                }
            }
            10 => {
                let expected = population.filter(|l| l.owner == l.reviewer).count();
                both!(plain.query(|l| l.owner == l.reviewer),
                      explicit.query(q!(|l| l.owner == l.reviewer)), count, Ok(expected));
            }
            11 => {
                let mut sorted: Vec<_> = population.collect();
                sorted.sort_by_key(|l| (l.price, l.id));
                let expected = sorted.into_iter().skip(offset).take(take)
                    .map(|l| l.price.checked_add(delta).ok_or(EvalError::ArithmeticOverflow))
                    .collect::<Result<Vec<_>, _>>();
                let a = plain.order_by(|l| (l.price, l.id)).skip(offset).take(take)
                    .select(|l| l.price + delta);
                let b = explicit.order_by(q!(|l| (l.price, l.id))).skip(offset).take(take)
                    .select(q!(|l| l.price + delta));
                check!(a, to_vec, all, expected.clone());
                check!(b, to_vec, all, expected);
            }
            9 => {
                // Generate a sequence, including repeated filters and windows.
                // Keep an independent Rust population beside the two saved plans.
                let mut rows: Vec<_> = population.collect();
                let mut a = plain.order_by(|l| l.id);
                let mut b = explicit.order_by(q!(|l| l.id));
                for (op, n) in steps {
                    match op {
                        0 => {
                            rows.truncate(n);
                            a = a.take(n);
                            b = b.take(n);
                        }
                        1 => {
                            rows.drain(..n.min(rows.len()));
                            a = a.skip(n);
                            b = b.skip(n);
                        }
                        2 => {
                            let bound = n as i64;
                            rows.retain(|l| l.id >= bound);
                            a = a.query(|l| l.id >= bound);
                            b = b.query(q!(|l| l.id >= bound));
                        }
                        _ => {
                            rows.sort_by_key(|l| std::cmp::Reverse(l.id));
                            a = a.order_by(|l| l.id.desc());
                            b = b.order_by(q!(|l| l.id.desc()));
                        }
                    }
                }
                let expected = [false, true].into_iter().filter_map(|flag| {
                    let (sum, count) = rows.iter().filter(|l| l.exempt == flag)
                        .fold((0_i128, 0_usize), |(s, n), l| (s + i128::from(l.price), n + 1));
                    (count != 0).then(|| (flag, Some(sum as f64 / count as f64)))
                }).collect::<Vec<_>>();
                let field = a.group_by(|l| l.exempt)
                    .select(|g| (g.key, g.avg(|l| l.price))).order_by(|g| g.0);
                let computed = b.group_by(q!(|l| l.exempt))
                    .select(|g| (g.key, g.avg(q!(|l| l.price + 0)))).order_by(q!(|g| g.0));
                check!(field, to_vec, all, Ok(expected.clone()));
                check!(computed, to_vec, all, Ok(expected));
            }
            6..=8 => {
                // Derive every expected value before applying the output window. The
                // Rust loop deliberately knows nothing about either plan representation.
                let selected = population.map(|l| {
                    l.price.checked_div(l.units + shift).map(|v| (l.id, v))
                        .ok_or(EvalError::DivisionByZero)
                }).collect::<Result<Vec<_>, _>>();
                macro_rules! terminals {
                    ($a:expr, $b:expr, $expected:expr) => {{
                        let rows = $expected;
                        match terminal {
                            0 => {
                                check!($a, to_vec, all, rows.clone());
                                check!($b, to_vec, all, rows);
                            }
                            1 => both!($a, $b, count, rows.map(|r| r.len())),
                            2 => both!($a, $b, exists, rows.map(|r| !r.is_empty())),
                            _ => both!($a, $b, is_unique, rows.map(|r| r.len() == 1)),
                        }
                    }}
                }
                if shape == 6 {
                    let expected = selected.map(|rows| rows.into_iter().map(|(_, v)| v)
                        .collect::<BTreeSet<_>>().into_iter().filter(|v| *v >= delta)
                        .skip(offset).take(take).collect::<Vec<_>>());
                    let a = plain.select(|l| l.price / (l.units + shift)).distinct()
                        .query(|v| *v >= delta).order_by(|v| *v).skip(offset).take(take);
                    let b = explicit.select(q!(|l| l.price / (l.units + shift))).distinct()
                        .query(q!(|v| *v >= delta)).order_by(q!(|v| *v)).skip(offset).take(take);
                    terminals!(a, b, expected);
                } else {
                    let expected = selected.map(|rows| rows.into_iter().filter(|(id, _)| *id >= delta)
                        .rev().skip(offset).take(take).collect::<Vec<_>>());
                    let a = plain.group_by(|l| l.id)
                        .select(|g| (g.key, g.sum(|l| l.price / (l.units + shift))))
                        .query(|g| g.0 >= delta).order_by(|g| g.0.desc()).skip(offset).take(take);
                    let b = explicit.group_by(q!(|l| l.id))
                        .select(|g| (g.key, g.sum(q!(|l| l.price / (l.units + shift)))))
                        .query(q!(|g| g.0 >= delta)).order_by(q!(|g| g.0.desc())).skip(offset).take(take);
                    if shape == 7 {
                        terminals!(a, b, expected);
                    } else {
                        let expected = expected.map(|rows| rows.into_iter().map(|(id, _)| id).collect::<Vec<_>>());
                        terminals!(a.select(|g| g.0), b.select(q!(|g| g.0)), expected);
                    }
                }
            }
            _ => {
                let expected = population.try_fold(0_usize, |n, l| {
                    let value = l.price.checked_add(delta).ok_or(EvalError::ArithmeticOverflow)?;
                    Ok(n + usize::from(shape != 5 || (value > 0 && l.id == 3)))
                });
                match shape {
                    3 => both!(plain.select(|l| l.price + delta), explicit.select(q!(|l| l.price + delta)), count, expected),
                    4 => both!(plain.order_by(|l| l.price + delta), explicit.order_by(q!(|l| l.price + delta)), count, expected),
                    _ => both!(plain.query(|l| l.price + delta > 0).query(|l| l.id == 3),
                               explicit.query(q!(|l| l.price + delta > 0)).query(q!(|l| l.id == 3)), count, expected),
                }
            }
        }
    });
}
