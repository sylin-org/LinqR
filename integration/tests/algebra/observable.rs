//! Rust is the oracle here. Neither a captured predicate nor another provider supplies an answer.
use super::{algebra_config, mongo_database};
use linqr::prelude::*;
use linqr_jsondoc::JsonDocDatabase;
use linqr_mongodb::live;
use linqr_sqlite::SqliteDatabase;
use linqr_storage::StorageError;
use proptest::prelude::*;
use std::collections::BTreeSet;

#[derive(Clone, Debug, Queryable)]
struct Line {
    id: i64,
    exempt: bool,
    price: i64,
    units: i64,
    owner: Option<i64>,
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
        exempt,
        price,
        units,
        owner,
    })
    .collect()
}

fn evaluated<T>(result: Result<T, StorageError>) -> Result<T, EvalError> {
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
        ($plan:expr, $terminal:ident, $expected:expr) => {{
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
                evaluated(rt.block_on(async { sq.apply(&plan).$terminal().await })),
                expected,
                "SQLite {}",
                plan.describe()
            );
            if let Some(pg) = &table {
                assert_eq!(
                    evaluated(rt.block_on(async { pg.apply(&plan).$terminal().await })),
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
    check!(checked.clone(), exists, Err(EvalError::ArithmeticOverflow));
    check!(
        checked.clone().take(1),
        count,
        Err(EvalError::ArithmeticOverflow)
    );
    check!(checked.take(0), count, Err(EvalError::ArithmeticOverflow));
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

    proptest!(ProptestConfig { cases: 150, ..algebra_config() }, |(
        lo in 0i64..=7, hi in 1i64..=8, delta in -2i64..=4,
        owner in prop_oneof![Just(None), Just(Some(7_i64)), (-2_i64..=10).prop_map(Some)],
        shape in 0_u8..6,
    )| {
        let mut population = lines.iter().filter(|l| l.id >= lo && l.id <= hi);
        let plain = Line::plan().query(|l| l.id >= lo && l.id <= hi);
        let explicit = Line::plan().query(q!(|l| l.id >= lo && l.id <= hi));
        match shape {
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
