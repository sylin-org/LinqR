//! Exhaustive short pipelines over rows that distinguish two checked failures.
use super::observable::evaluated;
use linqr::ir::{eval_unfused_rows, Plan};
use linqr::prelude::*;
use linqr_jsondoc::JsonDoc;
use linqr_sqlite::Sqlite;

use linqr_stream::{Feed, FeedError};

fn drain<T, E: std::fmt::Debug>(page: Result<Option<Vec<T>>, PageError<E>>) -> Result<Vec<T>, E> {
    match page {
        Ok(v) => Ok(v.unwrap_or_default()),
        Err(PageError::Source(e)) => Err(e),
        Err(e) => panic!("unexpected cursor error: {e:?}"),
    }
}

fn seam_eval(err: SeamError) -> EvalError {
    match err {
        SeamError::Eval(err) => err,
        other => panic!("unexpected federated source failure: {other:?}"),
    }
}

#[derive(Queryable, Clone, Debug)]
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

    let feed = || Feed::new(futures_util::stream::iter(rows.clone()));
    use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor};
    struct NoOperandOutput;
    impl GuardContributor<()> for NoOperandOutput {
        fn check_column(
            &self,
            c: &linqr::entity::ColumnDef,
            usage: ColumnUsage,
            _: &(),
        ) -> AccessDecision {
            if usage == ColumnUsage::Project && c.path != ["id"] {
                AccessDecision::Deny("operands are only used for filtering and ordering".into())
            } else {
                AccessDecision::Abstain
            }
        }
    }
    let permit = Permit::from_guard(Guard::allow_unclassified().with(NoOperandOutput), ());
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
                let exists =
                    eval_unfused_rows(None, &plan.take(1), &rows).map(|r| !r.is_empty());
                let p = plan.select(|r| r.id);
                macro_rules! check {
                    ($terminal:ident, $expected:expr) => {{
                        let want = $expected;
                        assert_eq!(p.on(&rows).$terminal(), want, "Vec {p}");
                        assert_eq!(
                            p.on(locally((&rows, docs), 10).0)
                                .$terminal()
                                .map_err(seam_eval),
                            want,
                            "sync seam {p}"
                        );
                        assert_eq!(
                            p.on(locally((&rows, sql), 10).0)
                                .$terminal()
                                .await
                                .map_err(seam_eval),
                            want,
                            "async seam {p}"
                        );
                        assert_eq!(
                            evaluated(p.on(docs).$terminal()),
                            want,
                            "JsonDoc {p}"
                        );
                        assert_eq!(
                            evaluated(p.on(sql).$terminal().await),
                            want,
                            "SQLite {p}"
                        );
                    }};
                }
                check!(count, expected.clone().map(|v| v.len()));
                check!(exists, exists);
                // One page bigger than the input drains every possible answer.
                let size = rows.len() + 1;
                assert_eq!(
                    drain(p.on(&rows).rows().pull(size)),
                    expected,
                    "Vec cursor {p}"
                );
                assert_eq!(
                    evaluated(drain(p.on(sql).rows().pull(size).await)),
                    expected,
                    "SQLite cursor {p}"
                );
                assert_eq!(
                    evaluated(drain(p.on(docs).rows().pull(size))),
                    expected,
                    "JsonDoc cursor {p}"
                );
                // A single branch isolates post-join stages from join cardinality.
                assert_eq!(
                    drain(p.on(locally((&rows, docs), 10).0).rows().pull(size)).map_err(seam_eval),
                    expected,
                    "sync seam cursor {p}"
                );
                assert_eq!(
                    drain(p.on(locally((&rows, sql), 10).0).rows().pull(size).await).map_err(seam_eval),
                    expected,
                    "async seam cursor {p}"
                );
                let sorted = plan
                    .stages()
                    .iter()
                    .any(|s| matches!(s, linqr::ir::LogicalStage::Sort(_)));
                let stream_result = if sorted {
                    Err(FeedError::UnsupportedSort)
                } else {
                    expected.clone().map_err(FeedError::Evaluation)
                };
                assert_eq!(
                    drain(p.on(feed()).rows().pull(size).await),
                    stream_result,
                    "Feed cursor {p}"
                );
                assert_eq!(
                    p.on(feed()).all().await,
                    stream_result,
                    "Feed fetch {p}"
                );
                for k in [0, 1, 2, size] {
                    let prefix = eval_unfused_rows(None, &plan.take(k), &rows)
                        .map(|items| items.into_iter().map(|r| r.id).collect::<Vec<_>>());
                    let want = prefix.as_ref().map(|v| v.len() >= k).map_err(Clone::clone);
                    let question = p.at_least(k);
                    assert_eq!(rows.ask(&question), want, "Vec {p} at_least({k})");
                    assert_eq!(
                        evaluated(sql.ask(&question).await),
                        want,
                        "SQLite {p} at_least({k})"
                    );
                    assert_eq!(
                        evaluated(docs.ask(&question)),
                        want,
                        "JsonDoc {p} at_least({k})"
                    );
                    assert_eq!(
                        rows.under(&permit)
                            .ask(&question)
                            .map_err(|e| match e {
                                linqr::guard::GuardedError::Source(e) => e,
                                other => panic!("unexpected refusal {other:?}"),
                            }),
                        want,
                        "guarded {p} at_least({k})"
                    );
                    let streamed = if sorted {
                        Err(FeedError::UnsupportedSort)
                    } else {
                        want.clone().map_err(FeedError::Evaluation)
                    };
                    assert_eq!(
                        feed().ask(&question).await,
                        streamed,
                        "Feed {p} at_least({k})"
                    );
                    let window = i64::plan().take(k);
                    let suffix = window.all();
                    assert_eq!(
                        p.on(&rows).then(&window).all(),
                        prefix,
                        "inline suffix {p} take({k})"
                    );
                    assert_eq!(
                        p.on(&rows).take(k).count().map(|n| n >= k),
                        want,
                        "Vec {p} take({k})"
                    );
                    assert_eq!(
                        evaluated(p.on(sql).take(k).count().await).map(|n| n >= k),
                        want,
                        "SQLite {p} take({k})"
                    );
                    assert_eq!(
                        evaluated(p.on(docs).take(k).count()).map(|n| n >= k),
                        want,
                        "JsonDoc {p} take({k})"
                    );
                    assert_eq!(
                        p.on(feed()).take(k).count().await.map(|n| n >= k),
                        streamed,
                        "Feed {p} take({k})"
                    );
                    assert_eq!(
                        p.on(&rows).ask(&suffix),
                        prefix,
                        "saved suffix {p} take({k})"
                    );
                }
                check!(all, expected);
                cases += 1;
            }
        }
        prefixes = next;
    }
    assert_eq!(cases, 6174);
    Ok(())
}
