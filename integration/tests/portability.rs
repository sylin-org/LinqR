//! Portability across provider families (relational and document), and frontend parity:
//!
//! * enum ordering is the Rust declaration order on every engine, not the stored text;
//! * unadorned closures sort by and project native flags and symbolic enum columns;
//! * `.select(..)` takes one value, a tuple of up to six, or a `#[derive(Projection)]` struct;
//! * `q!(Entity => |p| ..)` for detached specs, so `..Proxy` names never appear;
//! * a nested `1:1` value struct: flattened columns in SQLite, a nested object in documents;
//! * value-free artifacts are cached by `PhysicalTemplate`.

use linqr::prelude::*;
use linqr_conformance::TckEntity;
use linqr_jsondoc::*;
use linqr_sqlite::*;
use linqr_store::*;
use std::collections::HashMap;
use std::sync::Arc;

/// Declaration order `Low < Medium < High < Critical`; name order is Critical, High, Low, Medium.
#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Severity {
    Low,
    Medium,
    High,
    Critical,
}

#[derive(Queryable, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Audit {
    updated_at: i64,
    severity: Severity,
    owner: Option<String>,
}

#[derive(Queryable, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Incident {
    id: u64,
    title: String,
    open: bool,
    score: i64,
    meta: Audit,
}

#[derive(Projection, Debug, PartialEq, Clone)]
struct IncidentSummary {
    id: u64,
    severity: Severity,
    net_score: i64,
}

fn incidents() -> Vec<Incident> {
    let mk = |id, title: &str, open, score, updated_at, severity, owner: Option<&str>| Incident {
        id,
        title: title.into(),
        open,
        score,
        meta: Audit {
            updated_at,
            severity,
            owner: owner.map(str::to_owned),
        },
    };
    vec![
        mk(1, "disk full", true, 40, 300, Severity::Medium, Some("ana")),
        mk(2, "cert expiry", true, 90, 100, Severity::Critical, None),
        mk(3, "typo", false, 5, 200, Severity::Low, Some("bo")),
        mk(4, "slow query", true, 60, 150, Severity::High, None),
        mk(
            5,
            "data loss",
            false,
            95,
            250,
            Severity::Critical,
            Some("ana"),
        ),
        mk(6, "flaky test", true, 10, 50, Severity::Low, None),
        mk(7, "login loop", false, 70, 400, Severity::High, Some("cy")),
    ]
}

fn ids(rows: &[Incident]) -> Vec<u64> {
    rows.iter().map(|r| r.id).collect()
}

fn scored_below(limit: i64) -> Rule<Incident> {
    q!(Incident => |i, lim: i64| i.score < lim)(limit)
}

#[test]
fn reused_filter_snapshots_its_binding_and_observes_each_source() {
    let data = incidents();
    let saved = scored_below(40);
    for limit in [i64::MIN, 6, 95, i64::MAX, 40] {
        let plan = scored_below(limit);
        let expected: Vec<_> = data
            .iter()
            .filter(|i| i.score < limit)
            .map(|i| i.id)
            .collect();
        assert_eq!(
            ids(&four_engines(&data, &plan.order_by(|i| i.id))),
            expected
        );
        assert_eq!(data.query(saved.test()).count().unwrap(), 2);
    }
    let changed = vec![Incident {
        score: 0,
        ..data[0].clone()
    }];
    assert!(changed.query(saved.test()).exists().unwrap());
    assert_eq!(changed.query(saved.test()).sum(|i| i.score).unwrap(), 0);
    assert_eq!(data.query(saved.test()).sum(|i| i.score).unwrap(), 15);
}

/// Runs one plan on the four engines and requires the same sequence from each:
/// unfused reference, fused template, live SQLite (flat columns), document tree (nested JSON).
fn four_engines<T: TckEntity + PartialEq>(data: &[T], plan: &Plan<T>) -> Vec<T> {
    let unfused = eval_unfused_rows(None, plan, data).unwrap();
    let (tpl, params) = lower_to_physical(None, plan, Fetch::All).unwrap();
    let fused = eval_fused_rows(&tpl, &params, data).unwrap();
    let sql = SqliteCompiler::compile(&tpl).unwrap();
    let sqlite_db = Sqlite::in_memory().unwrap().blocking();
    let sqlite_table = sqlite_db.create_table::<T>().unwrap();
    sqlite_db.insert(data).unwrap();
    let sqlite = plan.on(&sqlite_table).all().unwrap();

    let pipeline = JsonDocCompiler::compile(&tpl).unwrap();
    let docs_db = JsonDoc::new();
    docs_db.replace(data).unwrap();
    let docs_coll = docs_db.collection::<T>();
    let docs = plan.on(&docs_coll).all().unwrap();

    assert_eq!(unfused, fused, "unfused vs fused");
    assert_eq!(unfused, sqlite, "unfused vs SQLite: {}", sql.sql);
    assert_eq!(
        unfused,
        docs,
        "unfused vs documents: {}",
        pipeline.to_json()
    );
    unfused
}

fn sql_of<T: Queryable>(plan: &Plan<T>) -> String {
    let (tpl, _) = lower_to_physical(None, plan, Fetch::All).unwrap();
    SqliteCompiler::compile(&tpl).unwrap().sql
}

#[test]
fn enum_order_is_rust_declaration_order_on_every_engine() {
    let data = incidents();

    let mut native = data.clone();
    native.sort_by_key(|i| (i.meta.severity, i.id));
    let mut lexical = data.clone();
    lexical.sort_by_key(|i| (i.meta.severity.as_str(), i.id));
    assert_ne!(
        ids(&native),
        ids(&lexical),
        "the fixture must tell the two orders apart"
    );

    let by_closure = Incident::plan().order_by(|i| (i.meta.severity, i.id));
    let by_q = Incident::plan().order_by(q!(|i| (i.meta.severity, i.id)));
    assert_eq!(ids(&four_engines(&data, &by_closure)), ids(&native));
    assert_eq!(ids(&four_engines(&data, &by_q)), ids(&native));
    assert_eq!(ids(&native), vec![3, 6, 1, 4, 7, 2, 5]);

    assert_eq!(sql_of(&by_closure), sql_of(&by_q));
    assert!(
        sql_of(&by_closure).contains(
            "CASE _q0.\"meta_severity\" COLLATE BINARY WHEN 'Low' THEN 0 WHEN 'Medium' THEN 1 WHEN 'High' THEN 2 WHEN 'Critical' THEN 3 END ASC"
        ),
        "{}",
        sql_of(&by_closure)
    );

    let plan = Incident::plan()
        .order_by(|i| ((i.meta.severity, SortDir::Desc), i.id))
        .take(4)
        .order_by(q!(|i| (i.open, i.id)));
    let mut top = data.clone();
    top.sort_by_key(|i| (std::cmp::Reverse(i.meta.severity), i.id));
    top.truncate(4);
    top.sort_by_key(|i| (i.open, i.id));
    assert_eq!(ids(&four_engines(&data, &plan)), ids(&top));

    let min = Severity::High;
    let want: Vec<u64> = data
        .iter()
        .filter(|i| i.meta.severity >= min)
        .map(|i| i.id)
        .collect();
    let c = Incident::plan()
        .query(|i| i.meta.severity >= min)
        .order_by(|i| i.id);
    let q = Incident::plan()
        .query(q!(|i| i.meta.severity >= min))
        .order_by(q!(|i| i.id));
    assert_eq!(ids(&four_engines(&data, &c)), want);
    assert_eq!(ids(&four_engines(&data, &q)), want);
    assert_eq!(want, vec![2, 4, 5, 7]);

    let plan = Incident::plan().order_by(q!(|i| (
        if i.open {
            i.meta.severity
        } else {
            Severity::Low
        },
        i.id
    )));
    let mut want = data.clone();
    want.sort_by_key(|i| {
        (
            if i.open {
                i.meta.severity
            } else {
                Severity::Low
            },
            i.id,
        )
    });
    assert_eq!(ids(&four_engines(&data, &plan)), ids(&want));
}

#[tokio::test]
async fn closures_sort_and_project_flags_and_enum_columns() -> anyhow::Result<()> {
    let data = incidents();
    let sqlite_db = Sqlite::in_memory()?;
    let db_owned = sqlite_db.create_table::<Incident>()?;
    sqlite_db.insert(&data)?;
    let db = &db_owned;

    let docs_db = JsonDoc::new();
    docs_db.replace(&data)?;
    let docs_owned = docs_db.collection::<Incident>();
    let docs = &docs_owned;

    let mut want = data.clone();
    want.sort_by_key(|i| (i.open, i.id));
    assert_eq!(
        ids(&four_engines(
            &data,
            &Incident::plan().order_by(|i| (i.open, i.id))
        )),
        ids(&want)
    );
    assert_eq!(
        sql_of(&Incident::plan().order_by(|i| (i.open, i.id))),
        sql_of(&Incident::plan().order_by(q!(|i| (i.open, i.id))))
    );

    let mut want = data.clone();
    want.sort_by_key(|i| {
        (
            std::cmp::Reverse(i.meta.severity),
            std::cmp::Reverse(i.open),
            i.id,
        )
    });
    let plan = Incident::plan().order_by(|i| {
        (
            (i.meta.severity, SortDir::Desc),
            (i.open, SortDir::Desc),
            i.id,
        )
    });
    assert_eq!(ids(&four_engines(&data, &plan)), ids(&want));

    let plan = Incident::plan()
        .order_by(|i| i.id)
        .order_by(|i| i.meta.severity);
    let mut want = data.clone();
    want.sort_by_key(|i| (i.meta.severity, i.id));
    assert_eq!(ids(&four_engines(&data, &plan)), ids(&want));

    let mut want = data.clone();
    want.sort_by_key(|i| (if i.open { 0 } else { i.score }, i.id));
    let c = Incident::plan().order_by(|i| (if i.open { 0.into() } else { i.score }, i.id));
    let q = Incident::plan().order_by(q!(|i| (if i.open { 0 } else { i.score }, i.id)));
    assert_eq!(ids(&four_engines(&data, &c)), ids(&want));
    assert_eq!(ids(&four_engines(&data, &q)), ids(&want));

    let want: Vec<(u64, bool)> = data.iter().map(|i| (i.id, i.open)).collect();
    let mem: Vec<(u64, bool)> = data.order_by(|i| i.id).select(|i| (i.id, i.open)).all()?;
    let sql: Vec<(u64, bool)> = db
        .order_by(|i| i.id)
        .select(|i| (i.id, i.open))
        .all()
        .await?;
    let doc: Vec<(u64, bool)> = docs.order_by(|i| i.id).select(|i| (i.id, i.open)).all()?;
    let via_q: Vec<(u64, bool)> = db
        .order_by(q!(|i| i.id))
        .select(q!(|i| (i.id, i.open)))
        .all()
        .await?;
    assert_eq!((&mem, &sql, &doc, &via_q), (&want, &want, &want, &want));

    let want: HashMap<u64, Severity> = data.iter().map(|i| (i.id, i.meta.severity)).collect();
    let mem: HashMap<u64, Severity> = data
        .select(|i| (i.id, i.meta.severity))
        .collect::<HashMap<_, _>>()?;
    let sql: HashMap<u64, Severity> = db
        .select(|i| (i.id, i.meta.severity))
        .collect::<HashMap<_, _>>()
        .await?;
    assert_eq!((&mem, &sql), (&want, &want));

    let want: Vec<(u64, bool, Severity)> = data
        .iter()
        .map(|i| {
            (
                i.id,
                i.open && i.score > 50,
                if i.open {
                    i.meta.severity
                } else {
                    Severity::Low
                },
            )
        })
        .collect();
    let sql: Vec<(u64, bool, Severity)> = db
        .order_by(|i| i.id)
        .select(|i| {
            (
                i.id,
                i.open && i.score > 50,
                if i.open {
                    i.meta.severity
                } else {
                    Severity::Low.into()
                },
            )
        })
        .all()
        .await?;
    let doc: Vec<(u64, bool, Severity)> = docs
        .order_by(|i| i.id)
        .select(q!(|i| (
            i.id,
            i.open && i.score > 50,
            if i.open {
                i.meta.severity
            } else {
                Severity::Low
            }
        )))
        .all()?;
    assert_eq!((&sql, &doc), (&want, &want));
    Ok(())
}

#[test]
fn projected_specs_use_the_same_output_fields_on_every_engine() -> anyhow::Result<()> {
    let data = incidents();
    let sqlite_db = Sqlite::in_memory()?.blocking();
    let sql_owned = sqlite_db.create_table::<Incident>()?;
    sqlite_db.insert(&data)?;
    let sql = &sql_owned;

    let docs_db = JsonDoc::new();
    docs_db.replace(&data)?;
    let docs_owned = docs_db.collection::<Incident>();
    let docs = &docs_owned;

    let threshold = 45;
    let output = IncidentSummary::plan()
        .query(|s| s.net_score > threshold)
        .order_by(|s| (s.net_score.desc(), s.id))
        .select(q!(|s| (s.net_score, s.id)));
    let spec = Incident::plan()
        .order_by(|i| i.id)
        .take(6)
        .select(q!(|i| IncidentSummary {
            net_score: if i.open { i.score * 2 } else { i.score },
            severity: i.meta.severity,
            id: i.id
        }))
        .then(&output);
    let expected = [(180, 2), (120, 4), (95, 5), (80, 1)];
    assert_eq!(spec.on(&data).all()?, expected);
    assert_eq!(spec.on(sql).all()?, expected);
    assert_eq!(spec.on(docs).all()?, expected);
    if let Some(db) = linqr_live::mongo::database() {
        let mongo = linqr_live::mongo::Scratch::seeded(db, &data)?;
        assert_eq!(spec.on(&mongo.0).all()?, expected);
    }
    Ok(())
}

#[tokio::test]
async fn select_one_value_tuples_and_named_projection_structs() -> anyhow::Result<()> {
    let data = incidents();
    let sqlite_db = Sqlite::in_memory()?;
    let db_owned = sqlite_db.create_table::<Incident>()?;
    sqlite_db.insert(&data)?;
    let db = &db_owned;

    let docs_db = JsonDoc::new();
    docs_db.replace(&data)?;
    let docs_owned = docs_db.collection::<Incident>();
    let docs = &docs_owned;

    let want: Vec<i64> = data.iter().filter(|i| i.open).map(|i| i.score).collect();
    let mem: Vec<i64> = data
        .query(|i| i.open)
        .order_by(|i| i.id)
        .select(|i| i.score)
        .all()?;
    let sql: Vec<i64> = db
        .query(|i| i.open)
        .order_by(|i| i.id)
        .select(|i| i.score)
        .all()
        .await?;
    let sql_q: Vec<i64> = db
        .query(q!(|i| i.open))
        .order_by(q!(|i| i.id))
        .select(q!(|i| i.score))
        .all()
        .await?;
    let doc: Vec<i64> = docs
        .query(|i| i.open)
        .order_by(|i| i.id)
        .select(q!(|i| i.score))
        .all()?;
    assert_eq!((&mem, &sql, &sql_q, &doc), (&want, &want, &want, &want));

    let top: Option<i64> = db
        .order_by(|i| (i.score, SortDir::Desc))
        .select(|i| i.score)
        .first()
        .await?;
    assert_eq!(top, Some(95));
    let top_title: Option<String> = docs
        .order_by(|i| (i.score, SortDir::Desc))
        .select(|i| i.title)
        .first()?;
    assert_eq!(top_title.as_deref(), Some("data loss"));
    let owners: Vec<Option<String>> = db
        .order_by(|i| i.id)
        .take(2)
        .select(|i| i.meta.owner)
        .all()
        .await?;
    assert_eq!(owners, vec![Some("ana".to_owned()), None]);

    let t3: Vec<(u64, String, i64)> = db
        .order_by(|i| i.id)
        .take(1)
        .select(|i| (i.id, i.title, i.score))
        .all()
        .await?;
    assert_eq!(t3, vec![(1, "disk full".to_owned(), 40)]);
    let t4: Vec<(u64, bool, Severity, i64)> = docs
        .order_by(|i| i.id)
        .take(1)
        .select(|i| (i.id, i.open, i.meta.severity, i.meta.updated_at))
        .all()?;
    assert_eq!(t4, vec![(1, true, Severity::Medium, 300)]);
    let t5: Vec<(u64, String, bool, i64, Option<String>)> = data
        .order_by(|i| i.id)
        .take(1)
        .select(q!(|i| (i.id, i.title, i.open, i.score * 2, i.meta.owner)))
        .all()?;
    assert_eq!(
        t5,
        vec![(1, "disk full".to_owned(), true, 80, Some("ana".to_owned()))]
    );
    let want: Vec<(u64, String, bool, i64, i64, Severity)> = data
        .iter()
        .map(|i| {
            (
                i.id,
                i.title.clone(),
                i.open,
                i.score,
                i.meta.updated_at,
                i.meta.severity,
            )
        })
        .collect();
    let t6: Vec<(u64, String, bool, i64, i64, Severity)> = db
        .order_by(|i| i.id)
        .select(|i| {
            (
                i.id,
                i.title,
                i.open,
                i.score,
                i.meta.updated_at,
                i.meta.severity,
            )
        })
        .all()
        .await?;
    let t6_q: Vec<(u64, String, bool, i64, i64, Severity)> = docs
        .order_by(q!(|i| i.id))
        .select(q!(|i| (
            i.id,
            i.title,
            i.open,
            i.score,
            i.meta.updated_at,
            i.meta.severity
        )))
        .all()?;
    assert_eq!((&t6, &t6_q), (&want, &want));

    let want: Vec<IncidentSummary> = data
        .iter()
        .filter(|i| i.score >= 40)
        .map(|i| IncidentSummary {
            id: i.id,
            severity: i.meta.severity,
            net_score: if i.open { i.score - 10 } else { i.score },
        })
        .collect();
    // Value constructor `IncidentSummary(..)` directly in unadorned closures!
    let mem: Vec<IncidentSummary> = data
        .query(|i| i.score >= 40)
        .order_by(|i| i.id)
        .select(|i| {
            IncidentSummary(
                i.id,
                i.meta.severity,
                if i.open { i.score - 10 } else { i.score },
            )
        })
        .all()?;
    let sql: Vec<IncidentSummary> = db
        .query(|i| i.score >= 40)
        .order_by(|i| i.id)
        .select(|i| IncidentSummaryProj {
            id: i.id,
            severity: i.meta.severity,
            net_score: if i.open { i.score - 10 } else { i.score },
        })
        .all()
        .await?;
    let sql_q: Vec<IncidentSummary> = db
        .query(q!(|i| i.score >= 40))
        .order_by(q!(|i| i.id))
        .select(q!(|i| IncidentSummary {
            id: i.id,
            severity: i.meta.severity,
            net_score: if i.open { i.score - 10 } else { i.score },
        }))
        .all()
        .await?;
    let doc_q: Vec<IncidentSummary> = docs
        .query(q!(|i| i.score >= 40))
        .order_by(q!(|i| i.id))
        .select(q!(|i| IncidentSummary {
            id: i.id,
            severity: i.meta.severity,
            net_score: if i.open { i.score - 10 } else { i.score },
        }))
        .all()?;
    assert_eq!((&mem, &sql, &sql_q, &doc_q), (&want, &want, &want, &want));

    let first: Option<IncidentSummary> = db
        .order_by(|i| ((i.meta.severity, SortDir::Desc), i.id))
        .select(|i| IncidentSummary(i.id, i.meta.severity, i.score))
        .first()
        .await?;
    assert_eq!(
        first,
        Some(IncidentSummary {
            id: 2,
            severity: Severity::Critical,
            net_score: 90
        })
    );
    Ok(())
}

fn at_least(i: &ProxyOf<Incident>, min: Severity) -> Pred {
    q!(Incident => |i| i.meta.severity >= min)(i)
}

#[tokio::test]
async fn entity_qualified_q_hides_proxy_types() -> anyhow::Result<()> {
    let data = incidents();
    let sqlite_db = Sqlite::in_memory()?;
    let db_owned = sqlite_db.create_table::<Incident>()?;
    sqlite_db.insert(&data)?;
    let db = &db_owned;

    let docs_db = JsonDoc::new();
    docs_db.replace(&data)?;
    let docs_owned = docs_db.collection::<Incident>();
    let docs = &docs_owned;
    let floor = 50i64;

    let hot = q!(Incident => |i| i.open && i.score >= floor);
    let by_recent = q!(Incident => |i| ((i.meta.updated_at, SortDir::Desc), i.id));
    let brief = q!(Incident => |i| (i.id, i.meta.severity));

    let want: Vec<u64> = data
        .iter()
        .filter(|i| i.open && i.score >= floor)
        .map(|i| i.id)
        .collect();
    let mem: Vec<Incident> = data.query(hot).order_by(|i| i.id).collect::<Vec<_>>()?;
    let sql: Vec<Incident> = db.query(hot).order_by(|i| i.id).all().await?;
    let doc: Vec<Incident> = docs.query(hot).order_by(|i| i.id).all()?;
    assert_eq!(
        (ids(&mem), ids(&sql), ids(&doc)),
        (want.clone(), want.clone(), want)
    );

    let recent: Vec<(u64, Severity)> = db.order_by(by_recent).select(brief).take(2).all().await?;
    assert_eq!(recent, vec![(7, Severity::High), (1, Severity::Medium)]);

    let want = data
        .iter()
        .filter(|i| i.meta.severity >= Severity::High && !i.open)
        .count();
    assert_eq!(
        db.query(q!(|i| at_least(i, Severity::High) && !i.open))
            .count()
            .await?,
        want
    );
    assert_eq!(
        docs.query(q!(|i| at_least(i, Severity::High) && !i.open))
            .count()?,
        want
    );
    assert!(
        docs.query(q!(|i| at_least(i, Severity::Critical)))
            .exists()?
    );
    Ok(())
}

#[test]
fn nested_struct_is_flat_in_sqlite_and_nested_in_documents() {
    let data = incidents();

    let schema = Incident::schema();
    let names: Vec<String> = schema
        .columns
        .iter()
        .map(linqr_sqlite::column_name)
        .collect();
    assert_eq!(
        names,
        [
            "id",
            "title",
            "open",
            "score",
            "meta_updated_at",
            "meta_severity",
            "meta_owner"
        ]
    );
    assert_eq!(schema.columns[5].path, ["meta", "severity"]);
    assert_eq!(schema.key, &[Incident::F_ID]);
    assert_eq!(Audit::schema().key, &[], "a value struct has no key");

    let docs_db = JsonDoc::new();
    docs_db.replace(&data).unwrap();
    let coll_name = docs_db.collection::<Incident>().name().to_owned();
    assert_eq!(
        docs_db.docs(&coll_name)[1],
        serde_json::json!({
            "id": 2, "title": "cert expiry", "open": true, "score": 90,
            "meta": { "updated_at": 100, "severity": "Critical", "owner": null }
        })
    );

    let since = 150i64;
    let plan = Incident::plan()
        .query(|i| i.meta.updated_at >= since && i.meta.owner.is_none())
        .order_by(|i| ((i.meta.updated_at, SortDir::Desc), i.id));
    let plan_q = Incident::plan()
        .query(q!(|i| i.meta.updated_at >= since && i.meta.owner.is_none()))
        .order_by(q!(|i| ((i.meta.updated_at, SortDir::Desc), i.id)));
    assert_eq!(ids(&four_engines(&data, &plan)), vec![4]);
    assert_eq!(ids(&four_engines(&data, &plan_q)), vec![4]);

    let (tpl, params) = lower_to_physical(None, &plan, Fetch::All).unwrap();
    let sql = SqliteCompiler::compile(&tpl).unwrap().sql;
    assert!(
        sql.contains("_q0.\"meta_updated_at\" >= ?") && sql.contains("_q0.\"meta_owner\" IS NULL"),
        "{sql}"
    );

    let pipeline = JsonDocCompiler::compile(&tpl).unwrap().to_json();
    assert_eq!(
        pipeline[0],
        serde_json::json!({ "$match": { "$and": [
            { "meta.updated_at": { "$gte": { "$param": 0 } } },
            { "meta.owner": null },
        ] } }),
    );
    assert!(!pipeline.to_string().contains("150"), "{pipeline}");
    assert_eq!(params, vec![Scalar::I64(150)]);

    let who = "ana";
    let plan = Incident::plan()
        .query(|i| i.meta.owner != Some(who))
        .order_by(|i| i.id);
    assert_eq!(ids(&four_engines(&data, &plan)), vec![2, 3, 4, 6, 7]);
}

#[test]
fn document_artifacts_are_value_free_and_cached_by_template() {
    let template = |min: i64, sev: Severity, offset| {
        let plan = Incident::plan()
            .query(q!(|i| i.score >= min && i.meta.severity == sev))
            .order_by(|i| i.id)
            .skip(offset);
        lower_to_physical(None, &plan, Fetch::All).unwrap()
    };
    let (t1, p1) = template(5, Severity::Low, 1);
    let (t2, p2) = template(77, Severity::Critical, 2);
    assert!(t1 == t2, "templates differ only in parameter values");
    assert_ne!(p1, p2);

    let (a1, _) = compile_cached_jsondoc(&t1).unwrap();
    let (a2, hit) = compile_cached_jsondoc(&t2).unwrap();
    assert!(hit && Arc::ptr_eq(&a1, &a2));
    let (s1, _) = compile_cached_sqlite(&t1).unwrap();
    let (s2, hit) = compile_cached_sqlite(&t2).unwrap();
    assert!(hit && Arc::ptr_eq(&s1, &s2));

    assert_eq!(
        a1.to_json(),
        serde_json::json!([
            { "$match": { "$and": [
                { "score": { "$gte": { "$param": 0 } } },
                { "meta.severity": { "$eq": { "$param": 1 } } },
            ] } },
            { "$sort": { "id": 1, "_id": 1 } },
            { "$skip": { "$param": 2 } },
            { "$project": { "_id": 0 } },
        ])
    );
    assert_eq!(
        s1.sql,
        "SELECT \"id\", \"title\", \"open\", \"score\", \"meta_updated_at\", \"meta_severity\", \"meta_owner\" FROM \"incidents\" AS _q0 \
         WHERE (((_q0.\"score\" >= ?1)) AND ((_q0.\"meta_severity\" COLLATE BINARY = ?2))) ORDER BY _q0.\"id\" ASC NULLS FIRST LIMIT -1 OFFSET ?3"
    );

    let data = incidents();
    let docs_db = JsonDoc::new();
    docs_db.replace(&data).unwrap();
    let coll_rels = [docs_db.collection::<Incident>().name().to_owned()];
    let d1 = decode_rows::<Incident>(
        docs_db
            .driver()
            .query_rows_sync(PhysicalRequest {
                template: t1.clone(),
                params: p1.clone(),
                relations: &coll_rels,
                exact_output_total: false,
            })
            .unwrap(),
    )
    .unwrap();
    assert_eq!(ids(&d1), vec![6]);
    let d2 = decode_rows::<Incident>(
        docs_db
            .driver()
            .query_rows_sync(PhysicalRequest {
                template: t1.clone(),
                params: p2.clone(),
                relations: &coll_rels,
                exact_output_total: false,
            })
            .unwrap(),
    )
    .unwrap();
    assert!(d2.is_empty());

    let sql_db = Sqlite::in_memory().unwrap();
    let sql_table = sql_db.create_table::<Incident>().unwrap();
    sql_db.insert(&data).unwrap();
    let sql_rels = [sql_table.name().to_owned()];
    let r1 = decode_rows::<Incident>(
        sql_db
            .blocking()
            .driver()
            .query_rows_sync(PhysicalRequest {
                template: t1.clone(),
                params: p1,
                relations: &sql_rels,
                exact_output_total: false,
            })
            .unwrap(),
    )
    .unwrap();
    assert_eq!(ids(&r1), vec![6]);
    let r2 = decode_rows::<Incident>(
        sql_db
            .blocking()
            .driver()
            .query_rows_sync(PhysicalRequest {
                template: t1,
                params: p2,
                relations: &sql_rels,
                exact_output_total: false,
            })
            .unwrap(),
    )
    .unwrap();
    assert!(r2.is_empty());
}

#[test]
fn composite_keys_work_across_vec_sqlite_and_jsondoc() {
    #[derive(Queryable, Clone, Debug, PartialEq, Eq)]
    struct TenantTicket {
        #[linqr(key)]
        tenant_id: u64,
        #[linqr(key)]
        id: u64,
        points: i64,
    }

    assert_eq!(
        TenantTicket::KEY,
        &[TenantTicket::F_TENANT_ID, TenantTicket::F_ID]
    );

    let seed = vec![
        TenantTicket {
            tenant_id: 2,
            id: 10,
            points: 5,
        },
        TenantTicket {
            tenant_id: 1,
            id: 10,
            points: 20,
        },
        TenantTicket {
            tenant_id: 1,
            id: 20,
            points: 5,
        },
        TenantTicket {
            tenant_id: 2,
            id: 20,
            points: 5,
        },
    ];

    let sql_db = Sqlite::in_memory().unwrap().blocking();
    let sql_table = sql_db.create_table::<TenantTicket>().unwrap();
    sql_db.insert(&seed).unwrap();
    // Duplicate composite primary key is rejected by SQLite's composite PRIMARY KEY constraint.
    assert!(
        sql_db
            .insert(&[TenantTicket {
                tenant_id: 1,
                id: 10,
                points: 99
            }])
            .is_err()
    );

    let doc_db = JsonDoc::new();
    doc_db.replace(&seed).unwrap();
    let doc_coll = doc_db.collection::<TenantTicket>();

    // 1. Composite .find((tenant_id, id)) with integer literal inference
    assert_eq!(seed.find((2, 10)).unwrap(), Some(&seed[0]));
    assert_eq!(sql_table.find((2, 10)).unwrap(), Some(seed[0].clone()));
    assert_eq!(doc_coll.find((2, 10)).unwrap(), Some(seed[0].clone()));
    assert_eq!(seed.find((99, 10)).unwrap(), None);

    // 2. Sorting by partial key (`id`) does NOT discard earlier `points` tie-breaker
    let by_points_then_id = TenantTicket::plan()
        .order_by(|t| t.points)
        .order_by(|t| t.id);
    let vec_order: Vec<(u64, u64, i64)> = by_points_then_id
        .on(&seed)
        .select(|t| (t.tenant_id, t.id, t.points))
        .all()
        .unwrap();
    let sql_order: Vec<(u64, u64, i64)> = by_points_then_id
        .on(&sql_table)
        .select(|t| (t.tenant_id, t.id, t.points))
        .all()
        .unwrap();
    let doc_order: Vec<(u64, u64, i64)> = by_points_then_id
        .on(&doc_coll)
        .select(|t| (t.tenant_id, t.id, t.points))
        .all()
        .unwrap();
    // For id=10: tenant 2 (points=5) MUST come before tenant 1 (points=20)!
    assert_eq!(vec_order[0], (2, 10, 5));
    assert_eq!(vec_order[1], (1, 10, 20));
    assert_eq!(sql_order[0], (2, 10, 5));
    assert_eq!(sql_order[1], (1, 10, 20));
    assert_eq!(doc_order[0], (2, 10, 5));
    assert_eq!(doc_order[1], (1, 10, 20));

    // Points tie across tenants. Projecting away the tenant must preserve
    // both the complete tie-breaker and the position encoded in the cursor.
    let ranked = TenantTicket::plan().order_by(|t| t.points);
    let visible = TenantTicket::plan()
        .select(q!(|t| (t.id, t.points)))
        .order_by(q!(|r| r.1));
    let mut expected = seed.clone();
    expected.sort_by_key(|t| (t.points, t.tenant_id, t.id));
    for size in [1, 2, 3, 4, 5] {
        let mut cursor = None;
        for (index, chunk) in expected.chunks(size).enumerate() {
            let whole = ranked.seek_after(cursor.as_ref(), size);
            let page = seed.ask(&whole).unwrap();
            assert_eq!(page.items, chunk);
            assert_eq!(sql_table.ask(&whole).unwrap(), page);
            assert_eq!(doc_coll.ask(&whole).unwrap(), page);
            let projected = visible.seek_after(cursor.as_ref(), size);
            let rows = seed.ask(&projected).unwrap();
            assert_eq!(
                rows.items,
                chunk.iter().map(|t| (t.id, t.points)).collect::<Vec<_>>()
            );
            assert_eq!(sql_table.ask(&projected).unwrap(), rows);
            assert_eq!(doc_coll.ask(&projected).unwrap(), rows);
            let more = (index + 1) * size < expected.len();
            assert_eq!(page.has_more, more);
            assert_eq!(page.next_cursor.is_some(), more);
            assert_eq!(rows.has_more, more);
            assert_eq!(rows.next_cursor, page.next_cursor);
            cursor = page.next_cursor;
        }
    }
}

#[test]
fn synthetic_column_names_do_not_collide_with_user_fields() {
    #[derive(Queryable, Clone, Debug, PartialEq, Eq)]
    struct Tricky {
        id: u64,
        __gk0: i64,
        __checked: i64,
        __g0_0: i64,
    }

    let seed = vec![
        Tricky {
            id: 1,
            __gk0: 10,
            __checked: 2,
            __g0_0: 100,
        },
        Tricky {
            id: 2,
            __gk0: 10,
            __checked: 3,
            __g0_0: 200,
        },
        Tricky {
            id: 3,
            __gk0: 20,
            __checked: 4,
            __g0_0: 300,
        },
    ];

    let sql_db = Sqlite::in_memory().unwrap().blocking();
    let sql_table = sql_db.create_table::<Tricky>().unwrap();
    sql_db.insert(&seed).unwrap();

    let doc_db = JsonDoc::new();
    doc_db.replace(&seed).unwrap();
    let doc_coll = doc_db.collection::<Tricky>();

    let plan = Tricky::plan()
        .group_by(|r| r.__gk0 + 1)
        .select(|g| (g.key(), g.count(), (g.__checked + g.__g0_0).sum()))
        .order_by(|r| r.0);

    let expected = plan.on(&seed).all().unwrap();
    let sql_actual = plan.on(&sql_table).all().unwrap();
    let doc_actual = plan.on(&doc_coll).all().unwrap();
    assert_eq!(expected, vec![(11, 2, 305), (21, 1, 304)]);
    assert_eq!(sql_actual, expected);
    assert_eq!(doc_actual, expected);
}
