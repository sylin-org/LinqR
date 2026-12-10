//! F7 (spike iteration 3): portability across provider FAMILIES and the remaining parity gaps.
//!
//! * enum ordering is the Rust declaration order on every engine, not the stored text;
//! * unadorned closures sort by and project native `bool` / enum proxy fields;
//! * `.select(..)` takes one value, a tuple of up to six, or a `#[derive(Projection)]` struct;
//! * `q!(Entity => |p| ..)` for detached specs, so `..Proxy` names never appear;
//! * a nested `1:1` value struct: flattened columns in SQLite, a nested object in documents;
//! * the document-tree provider passes the conformance kit and its mutants are caught.
//!
//! The entity here is declared in this file only. Nothing below is hand-written per entity.

use linqr_foundation::ir::*;
use linqr_foundation::jsondoc::compile_cached_jsondoc;
use linqr_foundation::prelude::*;
use linqr_foundation::sqlite::compile_cached_sqlite;
use linqr_foundation::tck::TckEntity;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

/// Declaration order `Low < Medium < High < Critical`; name order is Critical, High, Low, Medium.
#[derive(QueryableEnum, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Severity {
    Low,
    Medium,
    High,
    Critical,
}

#[derive(Queryable, Serialize, Deserialize, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Audit {
    updated_at: i64,
    severity: Severity,
    owner: Option<String>,
}

#[derive(Queryable, Serialize, Deserialize, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[linq(table = "incidents")]
struct Incident {
    id: u64,
    title: String,
    open: bool,
    score: i64,
    #[linq(nested)]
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
        meta: Audit { updated_at, severity, owner: owner.map(str::to_owned) },
    };
    vec![
        mk(1, "disk full", true, 40, 300, Severity::Medium, Some("ana")),
        mk(2, "cert expiry", true, 90, 100, Severity::Critical, None),
        mk(3, "typo", false, 5, 200, Severity::Low, Some("bo")),
        mk(4, "slow query", true, 60, 150, Severity::High, None),
        mk(5, "data loss", false, 95, 250, Severity::Critical, Some("ana")),
        mk(6, "flaky test", true, 10, 50, Severity::Low, None),
        mk(7, "login loop", false, 70, 400, Severity::High, Some("cy")),
    ]
}

fn ids(rows: &[Incident]) -> Vec<u64> {
    rows.iter().map(|r| r.id).collect()
}

/// Runs one plan on the four engines and requires the same SEQUENCE from each:
/// unfused reference, fused template, live SQLite (flat columns), document tree (nested JSON).
fn four_engines<T: TckEntity + PartialEq>(data: &[T], plan: &Plan<T>) -> Vec<T> {
    let unfused = eval_unfused_rows(None, plan, data).unwrap();
    let (tpl, params) = lower_to_physical(None, plan, TerminalDemand::Rows(ProjectionShape::AllEntityColumns));
    let fused = eval_fused_rows(&tpl, &params, data).unwrap();
    let sql = SqliteCompiler::compile(&tpl).unwrap();
    let sqlite = SqliteStore::open_in_memory(data).unwrap().exec_artifact_rows(&sql, &params).unwrap();
    let pipeline = JsonDocCompiler::compile(&tpl).unwrap();
    let docs = JsonDocStore::new(data).unwrap().exec_rows(&pipeline, &params).unwrap();
    assert_eq!(unfused, fused, "unfused vs fused");
    assert_eq!(unfused, sqlite, "unfused vs SQLite: {}", sql.sql);
    assert_eq!(unfused, docs, "unfused vs documents: {}", pipeline.to_json());
    unfused
}

fn sql_of<T: Queryable>(plan: &Plan<T>) -> String {
    let (tpl, _) = lower_to_physical(None, plan, TerminalDemand::Rows(ProjectionShape::AllEntityColumns));
    SqliteCompiler::compile(&tpl).unwrap().sql
}

// ---------------------------------------------------------------------------------------------
// 1.1 Enum ordering is declaration order
// ---------------------------------------------------------------------------------------------

#[test]
fn f7_enum_order_is_rust_declaration_order_on_every_engine() {
    let data = incidents();

    let mut native = data.clone();
    native.sort_by_key(|i| (i.meta.severity, i.id)); // Rust `Ord` on the enum
    let mut lexical = data.clone();
    lexical.sort_by_key(|i| (i.meta.severity.as_str(), i.id));
    assert_ne!(ids(&native), ids(&lexical), "the fixture must tell the two orders apart");

    // Unadorned closure (native enum proxy field as a sort key) and `q!`.
    let by_closure = Incident::plan().order_by(|i| (i.meta.severity, i.id));
    let by_q = Incident::plan().order_by(q!(|i| (i.meta.severity, i.id)));
    assert_eq!(ids(&four_engines(&data, &by_closure)), ids(&native));
    assert_eq!(ids(&four_engines(&data, &by_q)), ids(&native));
    assert_eq!(ids(&native), vec![3, 6, 1, 4, 7, 2, 5]);

    // Both frontends produce the same SQL, and it ranks the text column.
    assert_eq!(sql_of(&by_closure), sql_of(&by_q));
    assert!(
        sql_of(&by_closure).contains(
            "CASE _q0.meta_severity WHEN 'Low' THEN 0 WHEN 'Medium' THEN 1 WHEN 'High' THEN 2 WHEN 'Critical' THEN 3 END ASC"
        ),
        "{}",
        sql_of(&by_closure)
    );

    // Descending, across a window, then re-sorted.
    let plan = Incident::plan()
        .order_by(|i| ((i.meta.severity, SortDir::Desc), i.id))
        .take(4)
        .order_by(q!(|i| (i.open, i.id)));
    let mut top = data.clone();
    top.sort_by_key(|i| (std::cmp::Reverse(i.meta.severity), i.id));
    top.truncate(4);
    top.sort_by_key(|i| (i.open, i.id));
    assert_eq!(ids(&four_engines(&data, &plan)), ids(&top));

    // Ordered comparison on the enum: native `>=` in the closure (the proxy field is the enum
    // itself), an `OrdSem` comparison node in `q!`.
    let min = Severity::High;
    let want: Vec<u64> = data.iter().filter(|i| i.meta.severity >= min).map(|i| i.id).collect();
    let c = Incident::plan().query(|i| i.meta.severity >= min).order_by(|i| i.id);
    let q = Incident::plan().query(q!(|i| i.meta.severity >= min)).order_by(q!(|i| i.id));
    assert_eq!(ids(&four_engines(&data, &c)), want);
    assert_eq!(ids(&four_engines(&data, &q)), want);
    assert_eq!(want, vec![2, 4, 5, 7]);

    // An enum produced by CASE keeps its declaration order as a sort key too.
    let plan = Incident::plan()
        .order_by(q!(|i| (if i.open { i.meta.severity } else { Severity::Low }, i.id)));
    let mut want = data.clone();
    want.sort_by_key(|i| (if i.open { i.meta.severity } else { Severity::Low }, i.id));
    assert_eq!(ids(&four_engines(&data, &plan)), ids(&want));
}

// ---------------------------------------------------------------------------------------------
// 1.2 Unadorned closures: native bool / enum fields as sort keys and projection slots
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn f7_closures_sort_and_project_native_bool_and_enum_fields() -> anyhow::Result<()> {
    let data = incidents();
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&data)?));
    let docs = JsonDocStore::new(&data)?;

    // Sort by a native bool, by `(enum, SortDir)`, and by both.
    let mut want = data.clone();
    want.sort_by_key(|i| (i.open, i.id));
    assert_eq!(ids(&four_engines(&data, &Incident::plan().order_by(|i| (i.open, i.id)))), ids(&want));
    assert_eq!(sql_of(&Incident::plan().order_by(|i| (i.open, i.id))), sql_of(&Incident::plan().order_by(q!(|i| (i.open, i.id)))));

    let mut want = data.clone();
    want.sort_by_key(|i| (std::cmp::Reverse(i.meta.severity), std::cmp::Reverse(i.open), i.id));
    let plan = Incident::plan().order_by(|i| ((i.meta.severity, SortDir::Desc), (i.open, SortDir::Desc), i.id));
    assert_eq!(ids(&four_engines(&data, &plan)), ids(&want));

    // A single-key closure with no tuple at all.
    let plan = Incident::plan().order_by(|i| i.id).order_by(|i| i.meta.severity);
    let mut want = data.clone();
    want.sort_by_key(|i| (i.meta.severity, i.id));
    assert_eq!(ids(&four_engines(&data, &plan)), ids(&want));

    // A computed conditional key. `q!` takes the body as written; the unadorned closure is real
    // Rust, so both `if` branches must have one type and the literal needs `.into()`.
    let mut want = data.clone();
    want.sort_by_key(|i| (if i.open { 0 } else { i.score }, i.id));
    let c = Incident::plan().order_by(|i| (if i.open { 0.into() } else { i.score }, i.id));
    let q = Incident::plan().order_by(q!(|i| (if i.open { 0 } else { i.score }, i.id)));
    assert_eq!(ids(&four_engines(&data, &c)), ids(&want));
    assert_eq!(ids(&four_engines(&data, &q)), ids(&want));

    // Projection slots: `(u64, bool)`, `(u64, enum)`, a bool computed from a comparison.
    let want: Vec<(u64, bool)> = data.iter().map(|i| (i.id, i.open)).collect();
    let mem: Vec<(u64, bool)> = data.order_by(|i| i.id).select(|i| (i.id, i.open)).into();
    let sql: Vec<(u64, bool)> = db.order_by(|i| i.id).select(|i| (i.id, i.open)).await?;
    let doc: Vec<(u64, bool)> = docs.order_by(|i| i.id).select(|i| (i.id, i.open)).to_vec()?;
    let via_q: Vec<(u64, bool)> = db.order_by(q!(|i| i.id)).select(q!(|i| (i.id, i.open))).await?;
    assert_eq!((&mem, &sql, &doc, &via_q), (&want, &want, &want, &want));

    let want: HashMap<u64, Severity> = data.iter().map(|i| (i.id, i.meta.severity)).collect();
    let mem: HashMap<u64, Severity> = data.select(|i| (i.id, i.meta.severity)).into();
    let sql: HashMap<u64, Severity> = db.select(|i| (i.id, i.meta.severity)).await?;
    assert_eq!((&mem, &sql), (&want, &want));

    let want: Vec<(u64, bool, Severity)> =
        data.iter().map(|i| (i.id, i.open && i.score > 50, if i.open { i.meta.severity } else { Severity::Low })).collect();
    let sql: Vec<(u64, bool, Severity)> = db
        .order_by(|i| i.id)
        .select(|i| (i.id, i.open && i.score > 50, if i.open { i.meta.severity } else { Severity::Low }))
        .await?;
    let doc: Vec<(u64, bool, Severity)> = docs
        .order_by(|i| i.id)
        .select(q!(|i| (i.id, i.open && i.score > 50, if i.open { i.meta.severity } else { Severity::Low })))
        .to_vec()?;
    assert_eq!((&sql, &doc), (&want, &want));
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 1.3 Projections: one value, tuples up to six, named structs
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn f7_select_one_value_tuples_and_named_projection_structs() -> anyhow::Result<()> {
    let data = incidents();
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&data)?));
    let docs = JsonDocStore::new(&data)?;

    // One scalar, into `Vec` and `Option`, both frontends, three engines.
    let want: Vec<i64> = data.iter().filter(|i| i.open).map(|i| i.score).collect();
    let mem: Vec<i64> = data.query(|i| i.open).order_by(|i| i.id).select(|i| i.score).into();
    let sql: Vec<i64> = db.query(|i| i.open).order_by(|i| i.id).select(|i| i.score).await?;
    let sql_q: Vec<i64> = db.query(q!(|i| i.open)).order_by(q!(|i| i.id)).select(q!(|i| i.score)).await?;
    let doc: Vec<i64> = docs.query(|i| i.open).order_by(|i| i.id).select(q!(|i| i.score)).to_vec()?;
    assert_eq!((&mem, &sql, &sql_q, &doc), (&want, &want, &want, &want));

    let top: Option<i64> = db.order_by(|i| (i.score, SortDir::Desc)).select(|i| i.score).await?;
    assert_eq!(top, Some(95));
    let top_title: Option<String> = docs.order_by(|i| (i.score, SortDir::Desc)).select(|i| i.title).first()?;
    assert_eq!(top_title.as_deref(), Some("data loss"));
    let owners: Vec<Option<String>> = db.order_by(|i| i.id).take(2).select(|i| i.meta.owner).await?;
    assert_eq!(owners, vec![Some("ana".to_owned()), None]);

    // Arity 3, 4, 5 and 6.
    let t3: Vec<(u64, String, i64)> = db.order_by(|i| i.id).take(1).select(|i| (i.id, i.title, i.score)).await?;
    assert_eq!(t3, vec![(1, "disk full".to_owned(), 40)]);
    let t4: Vec<(u64, bool, Severity, i64)> =
        docs.order_by(|i| i.id).take(1).select(|i| (i.id, i.open, i.meta.severity, i.meta.updated_at)).to_vec()?;
    assert_eq!(t4, vec![(1, true, Severity::Medium, 300)]);
    let t5: Vec<(u64, String, bool, i64, Option<String>)> =
        data.order_by(|i| i.id).take(1).select(q!(|i| (i.id, i.title, i.open, i.score * 2, i.meta.owner))).into();
    assert_eq!(t5, vec![(1, "disk full".to_owned(), true, 80, Some("ana".to_owned()))]);
    let want: Vec<(u64, String, bool, i64, i64, Severity)> = data
        .iter()
        .map(|i| (i.id, i.title.clone(), i.open, i.score, i.meta.updated_at, i.meta.severity))
        .collect();
    let t6: Vec<(u64, String, bool, i64, i64, Severity)> = db
        .order_by(|i| i.id)
        .select(|i| (i.id, i.title, i.open, i.score, i.meta.updated_at, i.meta.severity))
        .await?;
    let t6_q: Vec<(u64, String, bool, i64, i64, Severity)> = docs
        .order_by(q!(|i| i.id))
        .select(q!(|i| (i.id, i.title, i.open, i.score, i.meta.updated_at, i.meta.severity)))
        .to_vec()?;
    assert_eq!((&t6, &t6_q), (&want, &want));

    // A named projection struct, the same body in both frontends.
    let want: Vec<IncidentSummary> = data
        .iter()
        .filter(|i| i.score >= 40)
        .map(|i| IncidentSummary {
            id: i.id,
            severity: i.meta.severity,
            net_score: if i.open { i.score - 10 } else { i.score },
        })
        .collect();
    let mem: Vec<IncidentSummary> = data
        .query(|i| i.score >= 40)
        .order_by(|i| i.id)
        .select(|i| IncidentSummaryProj {
            id: i.id,
            severity: i.meta.severity,
            net_score: if i.open { i.score - 10 } else { i.score },
        })
        .into();
    let sql: Vec<IncidentSummary> = db
        .query(|i| i.score >= 40)
        .order_by(|i| i.id)
        .select(|i| IncidentSummaryProj {
            id: i.id,
            severity: i.meta.severity,
            net_score: if i.open { i.score - 10 } else { i.score },
        })
        .await?;
    let sql_q: Vec<IncidentSummary> = db
        .query(q!(|i| i.score >= 40))
        .order_by(q!(|i| i.id))
        .select(q!(|i| IncidentSummaryProj {
            id: i.id,
            severity: i.meta.severity,
            net_score: if i.open { i.score - 10 } else { i.score },
        }))
        .await?;
    let doc_q: Vec<IncidentSummary> = docs
        .query(q!(|i| i.score >= 40))
        .order_by(q!(|i| i.id))
        .select(q!(|i| IncidentSummaryProj {
            id: i.id,
            severity: i.meta.severity,
            net_score: if i.open { i.score - 10 } else { i.score },
        }))
        .to_vec()?;
    assert_eq!((&mem, &sql, &sql_q, &doc_q), (&want, &want, &want, &want));

    let first: Option<IncidentSummary> = db
        .order_by(|i| ((i.meta.severity, SortDir::Desc), i.id))
        .select(|i| IncidentSummaryProj { id: i.id, severity: i.meta.severity, net_score: i.score })
        .await?;
    assert_eq!(first, Some(IncidentSummary { id: 2, severity: Severity::Critical, net_score: 90 }));
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 1.4 Detached specs without `..Proxy` names
// ---------------------------------------------------------------------------------------------

/// A predicate helper: the entity is the only type the author names.
fn at_least(i: &ProxyOf<Incident>, min: Severity) -> Pred {
    q!(Incident => |i| i.meta.severity >= min)(i)
}

#[tokio::test]
async fn f7_entity_qualified_q_hides_proxy_types() -> anyhow::Result<()> {
    let data = incidents();
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&data)?));
    let docs = JsonDocStore::new(&data)?;
    let floor = 50i64;

    // Bound to a `let`, reused across sources and frontends.
    let hot = q!(Incident => |i| i.open && i.score >= floor);
    let by_recent = q!(Incident => |i| ((i.meta.updated_at, SortDir::Desc), i.id));
    let brief = q!(Incident => |i| (i.id, i.meta.severity));

    let want: Vec<u64> = data.iter().filter(|i| i.open && i.score >= floor).map(|i| i.id).collect();
    let mem: Vec<Incident> = data.query(&hot).order_by(|i| i.id).into();
    let sql: Vec<Incident> = db.query(&hot).order_by(|i| i.id).await?;
    let doc: Vec<Incident> = docs.query(&hot).order_by(|i| i.id).to_vec()?;
    assert_eq!((ids(&mem), ids(&sql), ids(&doc)), (want.clone(), want.clone(), want));

    let recent: Vec<(u64, Severity)> = db.order_by(&by_recent).select(&brief).take(2).await?;
    assert_eq!(recent, vec![(7, Severity::High), (1, Severity::Medium)]);

    // A helper composed inside another `q!`, and counted on both providers.
    let want = data.iter().filter(|i| i.meta.severity >= Severity::High && !i.open).count();
    assert_eq!(db.query(q!(|i| at_least(i, Severity::High) && !i.open)).count().await?, want);
    assert_eq!(docs.query(q!(|i| at_least(i, Severity::High) && !i.open)).count()?, want);
    assert!(docs.query(q!(|i| at_least(i, Severity::Critical))).exists()?);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 2.1 Nested 1:1 value struct: flat columns vs nested objects
// ---------------------------------------------------------------------------------------------

#[test]
fn f7_nested_struct_is_flat_in_sqlite_and_nested_in_documents() {
    let data = incidents();

    // One schema, two realizations of a path.
    let schema = Incident::schema();
    let names: Vec<&str> = schema.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id", "title", "open", "score", "meta_updated_at", "meta_severity", "meta_owner"]);
    assert_eq!(schema.columns[5].path, ["meta", "severity"]);
    assert_eq!(schema.key, Some(Incident::F_ID));
    assert_eq!(Audit::schema().key, None, "a value struct has no key");
    // `open` (2) x nested `severity` (4): the nested struct's native fields count toward the cap.
    assert_eq!(Incident::static_dims().iter().map(|d| d.states()).product::<usize>(), 8);

    let docs = JsonDocStore::new(&data).unwrap();
    assert_eq!(
        docs.docs()[1],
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

    let (tpl, params) = lower_to_physical(None, &plan, TerminalDemand::Rows(ProjectionShape::AllEntityColumns));
    let sql = SqliteCompiler::compile(&tpl).unwrap().sql;
    assert!(sql.contains("_q0.meta_updated_at >= ?") && sql.contains("_q0.meta_owner IS NULL"), "{sql}");

    // The document artifact addresses the same fields by dotted path and holds no value.
    let pipeline = JsonDocCompiler::compile(&tpl).unwrap().to_json();
    let text = pipeline.to_string();
    assert!(text.contains("\"$meta.updated_at\"") && text.contains("\"$meta.owner\""), "{text}");
    assert!(text.contains("{\"$param\":0}") && !text.contains("150"), "{text}");
    assert_eq!(params, vec![Scalar::I64(150)]);

    // Nullable nested field, null-safe on both sides; a missing field reads as null.
    let who = "ana";
    let plan = Incident::plan().query(|i| i.meta.owner != Some(who)).order_by(|i| i.id);
    assert_eq!(ids(&four_engines(&data, &plan)), vec![2, 3, 4, 6, 7]);
}

// ---------------------------------------------------------------------------------------------
// 2.2 The document provider under the conformance kit
// ---------------------------------------------------------------------------------------------

#[test]
fn f7_document_provider_passes_the_kit_and_its_mutants_are_caught() {
    use CapabilityTag::*;

    for report in [run_conformance_suite(&SqliteConformanceDriver), run_conformance_suite(&JsonDocConformanceDriver)] {
        assert!(report.is_compliant(), "{} must pass: {:#?}", report.driver_name, report.outcomes);
        for cap in [EnumDeclarationOrderSort, EnumOrderedComparison, NestedValuePath, MultiBlockStageBarrier, Utf8ByteLen, UnicodeCharCount] {
            assert!(report.verified_capabilities.contains(&cap), "{}: {cap:?}", report.driver_name);
        }
    }

    // The same sabotage, wrapped around the document provider.
    let filter = run_conformance_suite(&FilterDroppingDriver(JsonDocConformanceDriver));
    assert!(!filter.is_compliant() && filter.failed(BasicFilter) && filter.failed(NestedValuePath));
    let sort = run_conformance_suite(&SortReversingDriver(JsonDocConformanceDriver));
    assert!(!sort.is_compliant() && sort.failed(TotalOrderSort) && sort.failed(EnumDeclarationOrderSort));
    let offset = run_conformance_suite(&OffsetIgnoringDriver(JsonDocConformanceDriver));
    assert!(!offset.is_compliant());
    for cap in [WindowTakeOffset, WindowedCount, WindowedExists] {
        assert!(offset.failed(cap), "offset mutant on documents should fail {cap:?}");
    }

    // A provider that orders enums by their stored name fails exactly the enum-order cases.
    for (name, report) in [
        ("sqlite", run_conformance_suite(&EnumLexicalSortDriver(SqliteConformanceDriver))),
        ("documents", run_conformance_suite(&EnumLexicalSortDriver(JsonDocConformanceDriver))),
    ] {
        assert!(!report.is_compliant(), "{name}: lexical enum order must not pass");
        assert!(report.failed(EnumDeclarationOrderSort), "{name}: {:#?}", report.outcomes);
        assert!(report.failed(EnumOrderedComparison), "{name}: {:#?}", report.outcomes);
        let failed: Vec<_> = report
            .outcomes
            .iter()
            .filter_map(|o| match o {
                TckOutcome::Failed { capability, .. } => Some(*capability),
                _ => None,
            })
            .collect();
        assert!(failed.iter().all(|c| matches!(c, EnumDeclarationOrderSort | EnumOrderedComparison)), "{name}: {failed:?}");
        assert!(report.missing_mandatory.is_empty(), "{name}: the mandatory baseline has no enum case");
    }
}

#[test]
fn f7_document_artifacts_are_value_free_and_cached_by_template() {
    let template = |min: i64, sev: Severity| {
        let plan = Incident::plan().query(q!(|i| i.score >= min && i.meta.severity == sev)).order_by(|i| i.id).skip(1);
        lower_to_physical(None, &plan, TerminalDemand::Rows(ProjectionShape::AllEntityColumns))
    };
    let (t1, p1) = template(5, Severity::Low);
    let (t2, p2) = template(77, Severity::Critical);
    assert!(t1 == t2, "templates differ only in parameter values");
    assert_ne!(p1, p2);

    let (a1, _) = compile_cached_jsondoc(&t1).unwrap();
    let (a2, hit) = compile_cached_jsondoc(&t2).unwrap();
    assert!(hit && Arc::ptr_eq(&a1, &a2));
    let (s1, _) = compile_cached_sqlite(&t1).unwrap();
    let (s2, hit) = compile_cached_sqlite(&t2).unwrap();
    assert!(hit && Arc::ptr_eq(&s1, &s2));

    // One template, two artifacts of different families.
    assert_eq!(
        a1.to_json(),
        serde_json::json!([
            { "$match": { "$expr": { "$and": [
                { "$gte": ["$score", { "$param": 0 }] },
                { "$eq": ["$meta.severity", { "$param": 1 }] },
            ] } } },
            { "$sort": [{ "by": "$id", "dir": 1 }] },
            { "$skip": 1 },
        ])
    );
    assert_eq!(
        s1.sql,
        "SELECT id, title, open, score, meta_updated_at, meta_severity, meta_owner FROM incidents AS _q0 \
         WHERE ((_q0.score >= ?1)) AND ((_q0.meta_severity = ?2)) ORDER BY _q0.id ASC NULLS FIRST LIMIT -1 OFFSET 1"
    );

    // Different bound values through the one cached artifact give different rows.
    let data = incidents();
    let docs = JsonDocStore::new(&data).unwrap();
    assert_eq!(ids(&docs.exec_rows(&a1, &p1).unwrap()), vec![6]);
    assert_eq!(ids(&docs.exec_rows(&a1, &p2).unwrap()), vec![5]);
}
