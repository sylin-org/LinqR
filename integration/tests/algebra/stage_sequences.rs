//! Exhaustive short pipelines over rows that distinguish two checked failures.
use super::observable::evaluated;
use linqr::ir::{eval_unfused_rows, Plan};
use linqr::prelude::*;
use linqr_jsondoc::JsonDoc;
use linqr_sqlite::Sqlite;

#[derive(Queryable, Debug)]
struct Row {
    id: i64,
    a: i64,
    b: i64,
}

type Stage = fn(Plan<Row>) -> Plan<Row>;
const STAGES: &[Stage] = &[
    |p| p.order_by(|r| r.id),
    |p| p.order_by(|r| r.id.desc()),
    |p| p.order_by(|r| r.a / r.b),
    |p| p.order_by(|r| r.a + 1),
    |p| p.query(|r| r.a / r.b > 1),
    |p| p.query(|r| r.a + 1 > 0),
    |p| p.query(|r| r.id > 1),
    |p| p.query(|_| false),
    |p| p.take(0),
    |p| p.take(1),
    |p| p.skip(1),
    |p| p.order_by(|r| r.b),
    |p| p.order_by(|r| (r.id, r.a / r.b)),
    |p| p.order_by(|r| (r.a + 1) / r.b),
    |p| p.query(|r| (r.a + 1) / r.b > 0),
    |p| p.query(|r| r.id == 0),
    |p| p.query(|r| r.id.is_in(&[])),
    |p| p.take(2),
];

#[tokio::test]
async fn short_stage_sequences_preserve_results_and_first_error() -> anyhow::Result<()> {
    let rows = vec![
        Row { id: 1, a: 4, b: 0 },
        Row {
            id: 2,
            a: i64::MAX,
            b: 1,
        },
        Row { id: 3, a: 12, b: 4 },
    ];
    let sql_db = Sqlite::in_memory()?;
    let sql_owned = sql_db.create_table::<Row>()?;
    sql_db.insert(&rows)?;
    let sql = &sql_owned;

    let docs_db = JsonDoc::new();
    docs_db.replace(&rows)?;
    let docs_owned = docs_db.collection::<Row>();
    let docs = &docs_owned;

    let mut prefixes = vec![Row::plan()];
    let mut cases = 0;
    for depth in 1..=3 {
        let mut next = Vec::new();
        for prefix in prefixes {
            for stage in STAGES {
                let plan = stage(prefix.clone());
                if depth < 3 {
                    next.push(plan.clone());
                }
                let expected = eval_unfused_rows(None, &plan, &rows)
                    .map(|items| items.into_iter().map(|r| r.id).collect::<Vec<_>>());
                let exists = eval_unfused_rows(None, &plan.clone().take(1), &rows)
                    .map(|r| !r.is_empty());
                let p = plan.select(|r| r.id);
                macro_rules! check {
                    ($terminal:ident, $expected:expr) => {{
                        let want = $expected;
                        assert_eq!(rows.apply(&p).$terminal().run(), want, "Vec {p}");
                        assert_eq!(
                            evaluated(docs.apply(&p).$terminal().run()),
                            want,
                            "JsonDoc {p}"
                        );
                        assert_eq!(
                            evaluated(sql.apply(&p).$terminal().await),
                            want,
                            "SQLite {p}"
                        );
                    }};
                }
                check!(count, expected.clone().map(|v| v.len()));
                check!(exists, exists);
                check!(all, expected);
                cases += 1;
            }
        }
        prefixes = next;
    }
    assert_eq!(cases, 6174);
    Ok(())
}
