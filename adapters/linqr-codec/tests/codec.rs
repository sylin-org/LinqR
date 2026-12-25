use linqr::guard::Permit;
use linqr::prelude::*;
use linqr_codec::{
    Clause, ClauseKind, Codec, CodecBuildError, CodecError, HotCodecCache, RESERVED_KEYWORDS, Span,
};
use linqr_wire::{
    AllOrError, Questions, WireFilter, WireLimits, WireOp, WireSort, WireSortDir, WireTerminal,
};
use serde_json::json;
use std::sync::Arc;

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq)]
enum ServiceState {
    Running,
    Stopped,
    Paused,
}

#[derive(Queryable)]
struct Service {
    id: u64,
    name: String,
    state: ServiceState,
    cpu_pct: f64,
    memory_mb: i64,
    autostart: bool,
    description: Option<String>,
    owner_tenant: u64,
}

#[derive(Queryable)]
struct Dependency {
    service_id: u64,
    target: String,
    required: bool,
}

#[derive(Queryable)]
struct Frame {
    seq: u64,
    device: String,
    motion: f64,
    width: u64,
}

fn build_test_codec() -> Codec {
    Codec::builder()
        .schema("services", &["svc", "service"], Service::schema())
        .schema("dependencies", &["deps"], Dependency::schema())
        .schema("frames", &["screen"], Frame::schema())
        .clause(Clause::flag("details").aliases(&["--details"]))
        .clause(Clause::flag("changes_only").aliases(&["--changes-only"]))
        .clause(
            Clause::keyword("every")
                .doc("Polling cadence")
                .hint("duration"),
        )
        .clause(
            Clause::keyword("as")
                .aliases(&["--format"])
                .doc("Output format or MIME type")
                .values(&["json", "table", "image/png", "multipart/x-mixed-replace"]),
        )
        .clause(Clause::key_value("width"))
        .clause(
            Clause::key_value("compression")
                .aliases(&["comp"])
                .values(&["auto", "none", "zstd"]),
        )
        .clause(Clause::keyword("mode").values(&["color", "gray"]))
        .clause(Clause::key_value("tag").repeatable(true))
        .clause(Clause::nested("having"))
        .build()
        .expect("valid dialect codec")
}

// ============================================================================
// 1. Boot-time validation
// ============================================================================

#[test]
fn rejects_reserved_keyword_collisions_at_boot() {
    for reserved in ["where", "SELECT", "order_by", "and", "null", "desc"] {
        let err = Codec::builder()
            .schema("services", &[], Service::schema())
            .clause(Clause::flag(reserved))
            .build()
            .unwrap_err();
        assert!(
            matches!(err, CodecBuildError::ReservedKeywordCollision { .. }),
            "expected collision for `{reserved}`, got {err:?}"
        );
    }

    // Alias collision with reserved keyword also rejected.
    let err = Codec::builder()
        .schema("services", &[], Service::schema())
        .clause(Clause::keyword("fmt").aliases(&["select"]))
        .build()
        .unwrap_err();
    assert!(matches!(
        err,
        CodecBuildError::ReservedKeywordCollision { ref token, .. } if token == "select"
    ));
}

#[test]
fn rejects_duplicate_clauses_aliases_and_entities_at_boot() {
    let dup_clause = Codec::builder()
        .schema("services", &[], Service::schema())
        .clause(Clause::flag("details").aliases(&["--d"]))
        .clause(Clause::keyword("other").aliases(&["--D"]))
        .build()
        .unwrap_err();
    assert!(matches!(
        dup_clause,
        CodecBuildError::DuplicateClause { .. }
    ));

    let dup_entity = Codec::builder()
        .schema("services", &["svc"], Service::schema())
        .schema("SVC", &[], Dependency::schema())
        .build()
        .unwrap_err();
    assert!(matches!(
        dup_entity,
        CodecBuildError::DuplicateEntity { .. }
    ));
}

// ============================================================================
// 2. Full LinqR relational grammar
// ============================================================================

#[test]
fn parses_all_relational_ops_precedence_and_clauses() {
    let codec = build_test_codec();
    let input = r#"where (state = running and cpu_pct >= .5 or not autostart = no) and id in (1, 2, 3) and description is not null and name contains "rpc" orderby cpu_pct desc, name asc select id, name, state distinct skip 5 take 25"#;

    let decoded = codec.decode_for("svc", input).unwrap();
    assert_eq!(decoded.entity, "services");
    assert!(decoded.query.distinct);
    assert_eq!(decoded.query.skip, Some(5));
    assert_eq!(decoded.query.take, Some(25));
    assert_eq!(
        decoded.query.select.as_deref(),
        Some(&["id".to_string(), "name".to_string(), "state".to_string()][..])
    );
    assert_eq!(
        decoded.query.order_by,
        vec![
            WireSort {
                field: "cpu_pct".into(),
                dir: WireSortDir::Desc
            },
            WireSort {
                field: "name".into(),
                dir: WireSortDir::Asc
            },
        ]
    );

    // Verify precedence: top-level AND with 4 children; child[0] is OR(AND(state, cpu_pct), NOT(autostart)).
    let WireFilter::And { and } = decoded.query.filter.as_ref().unwrap() else {
        panic!("expected top-level And");
    };
    assert_eq!(and.len(), 4);
    assert!(matches!(and[0], WireFilter::Or { ref or } if or.len() == 2));
    assert_eq!(
        and[1],
        WireFilter::Predicate {
            field: "id".into(),
            op: WireOp::In,
            value: Some(json!([1, 2, 3])),
        }
    );
    assert_eq!(
        and[2],
        WireFilter::Predicate {
            field: "description".into(),
            op: WireOp::IsNotNull,
            value: None,
        }
    );
    assert_eq!(
        and[3],
        WireFilter::Predicate {
            field: "name".into(),
            op: WireOp::Contains,
            value: Some(json!("rpc")),
        }
    );
}

#[test]
fn parses_inline_operators_all_16_wire_ops_and_bare_in_lists() {
    let codec = build_test_codec();

    let cases: &[(&str, WireOp)] = &[
        ("where id=1", WireOp::Eq),
        ("where id==1", WireOp::Eq),
        ("where id eq 1", WireOp::Eq),
        ("where id!=1", WireOp::Ne),
        ("where id<>1", WireOp::Ne),
        ("where id ne 1", WireOp::Ne),
        ("where id<10", WireOp::Lt),
        ("where id lt 10", WireOp::Lt),
        ("where id<=10", WireOp::Le),
        ("where id lte 10", WireOp::Le),
        ("where id>10", WireOp::Gt),
        ("where id gt 10", WireOp::Gt),
        ("where id>=10", WireOp::Ge),
        ("where id gte 10", WireOp::Ge),
        ("where id in 1,2,3", WireOp::In),
        ("where name~rpc", WireOp::Contains),
        ("where name like rpc", WireOp::Contains),
        ("where name starts_with win", WireOp::StartsWith),
        ("where name ends_with svc", WireOp::EndsWith),
        ("where name ilike RPC", WireOp::Icontains),
        ("where name istartswith WIN", WireOp::IstartsWith),
        ("where name iendswith SVC", WireOp::IendsWith),
        ("where name ieq RpcSs", WireOp::Ieq),
        ("where description is null", WireOp::IsNull),
        ("where description is_null", WireOp::IsNull),
        ("where description is not null", WireOp::IsNotNull),
        ("where description is_not_null", WireOp::IsNotNull),
    ];

    for (q, expected_op) in cases {
        let d = codec.decode_for("services", q).unwrap_or_else(|e| {
            panic!("failed to parse `{q}`: {e}");
        });
        match d.query.filter.unwrap() {
            WireFilter::Predicate { op, .. } => assert_eq!(op, *expected_op, "for `{q}`"),
            other => panic!("expected Predicate for `{q}`, got {other:?}"),
        }
    }
}

#[test]
fn parses_terminals_count_and_exists() {
    let codec = build_test_codec();
    let c = codec.decode("services where state=Running count").unwrap();
    assert_eq!(c.query.terminal, Some(WireTerminal::Count));

    let e = codec.decode("services where state=Stopped exists").unwrap();
    assert_eq!(e.query.terminal, Some(WireTerminal::Exists));
}

#[test]
fn preserves_windows_paths_and_quotes_and_supports_cli_argv_tokens() {
    let codec = build_test_codec();
    let d = codec
        .decode_for("frames", r"where device = \\.\DISPLAY1 and motion > .05")
        .unwrap();
    let WireFilter::And { and } = d.query.filter.as_ref().unwrap() else {
        panic!("expected And");
    };
    assert_eq!(
        and[0],
        WireFilter::Predicate {
            field: "device".into(),
            op: WireOp::Eq,
            value: Some(json!(r"\\.\DISPLAY1")),
        }
    );

    // Pre-tokenized CLI argv (including unsplit comma lists & spaced values).
    let argv: Vec<String> = [
        "services",
        "select",
        "id,name",
        "where",
        "id",
        "in",
        "1,2,3",
        "and",
        "name=Windows Audio",
        "--details",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let d2 = codec.decode_tokens(&argv).unwrap();
    assert_eq!(d2.entity, "services");
    assert_eq!(d2.query.select.unwrap(), vec!["id", "name"]);
    assert!(d2.clauses.has_flag("details"));
}

// ============================================================================
// 3. Typo suggestions, spans, and DoS complexity bounds
// ============================================================================

#[test]
fn reports_closest_field_typo_suggestions_and_exact_byte_spans() {
    let codec = build_test_codec();
    let q = "where memry_mb > 100";
    let err = codec.decode_for("services", q).unwrap_err();
    match &err {
        CodecError::UnknownField {
            entity,
            field,
            suggestion,
            span,
            ..
        } => {
            assert_eq!(entity, "services");
            assert_eq!(field, "memry_mb");
            assert_eq!(suggestion.as_deref(), Some("memory_mb"));
            assert_eq!(*span, Span::new(6, 14));
            assert_eq!(&q[span.start..span.end], "memry_mb");
        }
        other => panic!("expected UnknownField, got {other:?}"),
    }

    // Entity typo suggestion.
    let q2 = "servces where id=1";
    let err2 = codec.decode(q2).unwrap_err();
    assert!(matches!(
        err2,
        CodecError::UnknownEntity {
            ref suggestion,
            span: Span { start: 0, end: 7 },
            ..
        } if suggestion.as_deref() == Some("services")
    ));

    // Unknown top-level token typo suggestion.
    let q3 = "where id=1 evry .5s";
    let err3 = codec.decode_for("services", q3).unwrap_err();
    assert!(matches!(
        err3,
        CodecError::UnknownToken {
            ref suggestion,
            span: Span { start: 11, end: 15 },
            ..
        } if suggestion.as_deref() == Some("every")
    ));
}

#[test]
fn enforces_max_filter_depth_and_clause_validation() {
    let codec = build_test_codec();

    // 70 nested `not` exceeds MAX_FILTER_DEPTH (64).
    let deep = format!("where {}id = 1", "not ".repeat(70));
    let err = codec.decode_for("services", &deep).unwrap_err();
    assert!(matches!(err, CodecError::Complexity { .. }));

    // Invalid allowed value reports suggestion.
    let bad_val = codec.decode_for("services", "as jsn").unwrap_err();
    assert!(matches!(
        bad_val,
        CodecError::InvalidClauseValue {
            ref clause,
            ref value,
            ref hint,
            ..
        } if clause == "as" && value == "jsn" && hint.as_deref() == Some("did you mean `json`?")
    ));

    // Duplicate non-repeatable clause rejected.
    let dup = codec
        .decode_for("services", "every 1s every 2s")
        .unwrap_err();
    assert!(matches!(
        dup,
        CodecError::DuplicateClause { ref clause, .. } if clause == "every"
    ));

    // Invalid enum variant rejected eagerly.
    let bad_enum = codec
        .decode_for("services", "where state=Crashed")
        .unwrap_err();
    assert!(matches!(
        bad_enum,
        CodecError::InvalidLiteral { ref field, .. } if field == "state"
    ));
}

// ============================================================================
// 4. All 4 host clause kinds interspersed anywhere
// ============================================================================

#[test]
fn parses_all_four_host_clause_kinds_in_any_order() {
    let codec = build_test_codec();

    // Host clauses before, between, and after relational clauses.
    let q = "width=256 compression=AUTO mode gray where motion gt .01 every .5s as multipart/x-mixed-replace --details tag=prod tag=gpu take 10";
    let d = codec.decode_for("frames", q).unwrap();
    assert_eq!(d.clauses.value("width"), Some("256"));
    assert_eq!(d.clauses.value("compression"), Some("auto")); // canonicalized!
    assert_eq!(d.clauses.value("mode"), Some("gray"));
    assert_eq!(d.clauses.value("every"), Some(".5s"));
    assert_eq!(d.clauses.value("as"), Some("multipart/x-mixed-replace"));
    assert!(d.clauses.has_flag("details"));
    assert_eq!(d.clauses.values("tag"), &["prod", "gpu"]);
    assert_eq!(d.query.take, Some(10));

    // KeywordValue also supports inline `keyword=value` syntax.
    let inline_kw = codec.decode_for("frames", "as=IMAGE/PNG").unwrap();
    assert_eq!(inline_kw.clauses.value("as"), Some("image/png"));

    // Column named `width` still works inside `select` alongside `width=256` host clause!
    let col_and_kv = codec
        .decode_for("frames", "select seq, width width=256")
        .unwrap();
    assert_eq!(col_and_kv.query.select.unwrap(), vec!["seq", "width"]);
    assert_eq!(col_and_kv.clauses.value("width"), Some("256"));

    // NestedQuery (`having`): both unparenthesized and parenthesized forms.
    let nested = codec
        .decode(
            "services where state=running having dependencies where target=RpcSs and required=true",
        )
        .unwrap();
    let h = nested.clauses.nested("having").unwrap();
    assert_eq!(h.keyword, "having");
    assert_eq!(h.target, "dependencies");
    assert_eq!(h.query.entity, "dependencies");
    assert!(h.query.query.filter.is_some());

    // Parenthesized nested query followed by outer clauses.
    let nested_paren = codec
        .decode("services having dependencies (where target=RpcSs) take 5 details")
        .unwrap();
    assert_eq!(nested_paren.query.take, Some(5));
    assert!(nested_paren.clauses.has_flag("details"));
    assert_eq!(
        nested_paren.clauses.nested("having").unwrap().target,
        "dependencies"
    );
}

// ============================================================================
// 5. Real end-to-end execution with LinqSource + Permit
// ============================================================================

#[test]
fn executes_decoded_wire_query_with_permit_enforcement() {
    let codec = build_test_codec();
    let rows = vec![
        Service {
            id: 1,
            name: "RpcSs".into(),
            state: ServiceState::Running,
            cpu_pct: 1.5,
            memory_mb: 120,
            autostart: true,
            description: Some("Remote Procedure Call".into()),
            owner_tenant: 42,
        },
        Service {
            id: 2,
            name: "RpcEptMapper".into(),
            state: ServiceState::Running,
            cpu_pct: 0.4,
            memory_mb: 45,
            autostart: true,
            description: Some("Endpoint Mapper".into()),
            owner_tenant: 42,
        },
        Service {
            id: 3,
            name: "RpcSecret".into(),
            state: ServiceState::Running,
            cpu_pct: 9.9,
            memory_mb: 900,
            autostart: true,
            description: Some("Other Tenant".into()),
            owner_tenant: 99,
        },
    ];

    let decoded = codec
        .decode(
            r#"services where state=running and name starts_with "Rpc" orderby cpu_pct desc select id, name, state as json"#,
        )
        .unwrap();

    // Caller is restricted to owner_tenant == 42; row 3 MUST be hidden by Permit!
    let permit = Permit::from(Service::rule(|s| s.owner_tenant == 42));
    assert!(codec.parse("services as json").is_err());
    assert!(codec.parse("services bogus").is_err());
    let parsed = codec.parse(r#"services where state=running and name starts_with "Rpc" orderby cpu_pct desc select id, name, state"#).unwrap();
    assert_eq!(parsed.query, decoded.query);
    let question = permit
        .answers(WireLimits::default())
        .compile(&parsed.query)
        .unwrap();
    let linqr_wire::WireResponse::Rows(out) = (&rows).ask(&question).unwrap() else {
        panic!("rows")
    };

    assert_eq!(
        out,
        vec![
            json!({ "id": 1, "name": "RpcSs", "state": "Running" }),
            json!({ "id": 2, "name": "RpcEptMapper", "state": "Running" }),
        ]
    );
}

// ============================================================================
// 6. Bidirectional round-trip tests
// ============================================================================

#[test]
fn bidirectional_encode_decode_round_trips_identically() {
    let codec = build_test_codec();
    let samples = [
        ("services", ""),
        (
            "services",
            r#"where (state = running or memory_mb >= 256) and not autostart = false and id in (1, 2, 3) and description is not null orderby cpu_pct desc, name select id, name distinct skip 2 take 15 details every .5s as json"#,
        ),
        (
            "services",
            r#"where description = "null" or name = "hello \"world\" \\" count"#,
        ),
        (
            "frames",
            r#"where device = \\.\DISPLAY1 and motion > .25 width=256 compression=zstd as multipart/x-mixed-replace"#,
        ),
        (
            "services",
            "where state=running having dependencies where target=RpcSs and required=yes details",
        ),
    ];

    for (entity, raw) in samples {
        let first = codec.decode_for(entity, raw).unwrap();

        let encoded_clauses = codec.encode_clauses(&first);
        let second = codec
            .decode_for(entity, &encoded_clauses)
            .unwrap_or_else(|e| {
                panic!("round-trip clause decode failed for `{encoded_clauses}`: {e}");
            });
        assert_eq!(
            second, first,
            "clause round-trip mismatch for `{raw}` -> `{encoded_clauses}`"
        );

        let encoded_full = codec.encode(&first);
        let third = codec.decode(&encoded_full).unwrap_or_else(|e| {
            panic!("round-trip full decode failed for `{encoded_full}`: {e}");
        });
        assert_eq!(
            third, first,
            "full round-trip mismatch for `{raw}` -> `{encoded_full}`"
        );
    }
}

// ============================================================================
// 7. HotCodecCache & describe() manifest
// ============================================================================

#[test]
fn hot_codec_cache_hits_misses_epoch_invalidation_and_bounded_eviction() {
    let codec = Arc::new(build_test_codec());
    let cache = HotCodecCache::from_arc(Arc::clone(&codec), 2);

    // First decode is a miss.
    let a1 = cache.decode_hot("svc", "where state=running", 1).unwrap();
    // Alias `"services"` shares canonical cache key with `"svc"` -> HIT!
    let a2 = cache
        .decode_hot("services", "where state=running", 1)
        .unwrap();
    assert!(Arc::ptr_eq(&a1, &a2));

    let s1 = cache.stats();
    assert_eq!(s1.hits, 1);
    assert_eq!(s1.misses, 1);
    assert_eq!(s1.entries, 1);
    assert!((s1.hit_rate - 0.5).abs() < 1e-9);

    // Epoch bump immediately bypasses stale entry!
    let a3 = cache
        .decode_hot("services", "where state=running", 2)
        .unwrap();
    assert!(!Arc::ptr_eq(&a1, &a3));
    assert_eq!(*a1, *a3);
    assert_eq!(cache.stats().entries, 2);

    // Inserting a 3rd entry evicts oldest (capacity = 2).
    let _b = cache
        .decode_command_hot("frames where motion > .1", 2)
        .unwrap();
    let s2 = cache.stats();
    assert_eq!(s2.entries, 2);
    assert_eq!(s2.evictions, 1);
    assert_eq!(s2.entities, 3);
    assert_eq!(s2.clauses, 9);

    cache.clear();
    assert_eq!(cache.stats().entries, 0);
}

#[test]
fn handles_edge_cases_and_key_value_syntax_enforcement() {
    let codec = build_test_codec();

    // Strict key-value clauses require an equals sign.
    let err = codec.decode_for("frames", "width 256").unwrap_err();
    assert!(matches!(err, CodecError::Syntax { .. }));

    // Empty query produces empty ClauseBag and default WireQuery.
    let empty = codec.decode_for("services", "").unwrap();
    assert!(empty.clauses.is_empty());
    assert!(empty.query.filter.is_none());

    // Multiple repeatable `having` nested queries in one command.
    let multi_having = codec
        .decode(
            "services having dependencies (where target=RpcSs) having dependencies (where required=false)",
        )
        .unwrap();
    assert_eq!(multi_having.clauses.nested_all("having").len(), 2);

    // Round-trip multiple nested clauses too!
    let encoded = codec.encode(&multi_having);
    assert_eq!(codec.decode(&encoded).unwrap(), multi_having);

    // `MAX_IN_VALUES` (> 1024) complexity check.
    let many_ids: Vec<String> = (0..1030).map(|i| i.to_string()).collect();
    let too_many = format!("where id in ({})", many_ids.join(", "));
    assert!(matches!(
        codec.decode_for("services", &too_many).unwrap_err(),
        CodecError::Complexity { .. }
    ));

    // `decode_tokens_for` directly on alias.
    let tokens: Vec<String> = ["where", "id=7", "take", "3"]
        .into_iter()
        .map(String::from)
        .collect();
    let d = codec.decode_tokens_for("svc", &tokens).unwrap();
    assert_eq!(d.entity, "services");
    assert_eq!(d.query.take, Some(3));
}

#[test]
fn describe_exports_complete_serializable_manifest() {
    let codec = build_test_codec();
    let desc = codec.describe();

    assert_eq!(desc.entities.len(), 3);
    assert_eq!(desc.entities[0].name, "services");
    assert_eq!(desc.entities[0].aliases, vec!["svc", "service"]);
    let state_col = desc.entities[0]
        .columns
        .iter()
        .find(|c| c.name == "state")
        .unwrap();
    assert_eq!(state_col.ty, "enum");
    assert_eq!(state_col.variants, vec!["Running", "Stopped", "Paused"]);

    let as_clause = desc.clauses.iter().find(|c| c.name == "as").unwrap();
    assert_eq!(as_clause.kind, ClauseKind::KeywordValue);
    assert_eq!(as_clause.doc.as_deref(), Some("Output format or MIME type"));
    assert_eq!(as_clause.allowed_values.len(), 4);

    assert_eq!(desc.relational_keywords.len(), RESERVED_KEYWORDS.len());

    // Manifest round-trips cleanly through JSON.
    let json = serde_json::to_string(&desc).unwrap();
    let parsed: linqr_codec::CodecDescriptor = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed, desc);

    let rebuilt = parsed
        .clauses
        .into_iter()
        .fold(
            Codec::builder().schema("frames", &[], Frame::schema()),
            |b, c| b.clause(c),
        )
        .build()
        .unwrap();
    assert_eq!(rebuilt.describe().clauses, desc.clauses);
    let command = "frames --format json mode=gray tag=a tag=b width=256";
    let decoded = rebuilt.decode(command).unwrap();
    assert_eq!(
        rebuilt.encode(&decoded),
        codec.encode(&codec.decode(command).unwrap())
    );
    assert!(rebuilt.decode("frames --format invalid").is_err());
    assert!(rebuilt.decode("frames width 256").is_err());
}

#[test]
fn m0_decoded_queries_preserve_all_clauses_and_reject_unhandled_host_clauses() {
    use linqr_wire::{WireDelivery, WireError};

    let codec = build_test_codec();

    // Unhandled host clauses are surfaced cleanly so hosts never drop them silently.
    let decoded = codec
        .decode("services where state=running select id, name details every .5s")
        .unwrap();
    assert_eq!(decoded.clauses.unconsumed(&["every"]), vec!["details"]);
    assert_eq!(
        decoded.clauses.reject_unhandled(&["every"]),
        Err("details".to_owned())
    );
    assert!(
        decoded
            .clauses
            .reject_unhandled(&["every", "details"])
            .is_ok()
    );

    // Text commands with `skip` or `count` refuse keyed snapshot delivery cleanly instead of
    // silently returning rows.
    let with_skip = codec
        .decode("services where state=running skip 1 select id")
        .unwrap();
    assert!(matches!(
        Permit::<Service>::unrestricted()
            .answers(AllOrError { max_rows: 32 })
            .compile(&with_skip.query),
        Err(WireError::UnsupportedOperation {
            operation: "skip",
            delivery: WireDelivery::KeyedSnapshot,
            ..
        })
    ));

    let with_count = codec.decode("services where state=running count").unwrap();
    assert!(matches!(
        Permit::<Service>::unrestricted()
            .answers(AllOrError { max_rows: 32 })
            .compile(&with_count.query),
        Err(WireError::UnsupportedOperation {
            operation: "terminal",
            delivery: WireDelivery::KeyedSnapshot,
            ..
        })
    ));
    assert!(matches!(
        with_count.query.compile::<Service>(),
        Err(WireError::UnsupportedOperation {
            operation: "terminal",
            delivery: WireDelivery::Rule,
            ..
        })
    ));
}

#[test]
fn text_and_argv_share_field_lists_without_splitting_literal_commas() {
    let codec = build_test_codec();
    let expected = codec
        .parse("svc where name = 'a,b' orderby name desc, id asc select id, name")
        .unwrap();
    for tail in [
        vec!["name", "desc,", "id", "asc", "select", "id,", "name"],
        vec!["name", "desc,id", "asc", "select", "id", ",name"],
        vec!["name", "desc", ",", "id", "asc", "select", "id,name"],
    ] {
        let args = ["svc", "where", "name", "=", "a,b", "orderby"]
            .into_iter()
            .chain(tail)
            .map(String::from)
            .collect::<Vec<_>>();
        assert_eq!(codec.parse_tokens(&args).unwrap(), expected);
    }
    for clause in ["select", "orderby"] {
        for arg in [",id", "id,", "id,,name", ""] {
            assert!(
                codec
                    .parse_tokens(&["svc", clause, arg].map(String::from))
                    .is_err()
            );
        }
    }
}

#[test]
fn restricted_fields_are_absent_from_discovery_lookup_hints_and_suggestions() {
    use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor};
    struct Private;
    impl GuardContributor<()> for Private {
        fn check_column(
            &self,
            col: &linqr::entity::ColumnDef,
            _: ColumnUsage,
            _: &(),
        ) -> AccessDecision {
            if col.path == ["owner_tenant"] {
                AccessDecision::Deny("private".into())
            } else {
                AccessDecision::Abstain
            }
        }
    }
    let permit = Permit::<Service>::from_guard(Guard::allow_unclassified().with(Private), ());
    let answers = permit.answers(WireLimits::default());
    let codec = Codec::builder()
        .questions("services", &["svc"], &answers)
        .build()
        .unwrap();
    assert!(codec.schema("services").is_none());
    assert!(codec.proto_schema("svc", None).is_none());
    assert!(
        codec.describe().entities[0]
            .columns
            .iter()
            .all(|c| c.name != "owner_tenant")
    );
    for query in [
        "select owner_tenant",
        "where OWNER_TENANT = 1",
        "order_by owner_tenan",
    ] {
        let err = codec.decode_for("svc", query).unwrap_err();
        let CodecError::UnknownField {
            valid_fields,
            suggestion,
            ..
        } = err
        else {
            panic!("{err}");
        };
        assert!(valid_fields.iter().any(|v| v == "name"));
        assert!(valid_fields.iter().all(|v| v != "owner_tenant"));
        assert_ne!(suggestion.as_deref(), Some("owner_tenant"));
    }
    for cmd in ["svc select", "svc order_by", "svc select owner_tenan"] {
        assert!(
            !codec
                .parse(cmd)
                .unwrap_err()
                .to_string()
                .contains("owner_tenant")
        );
    }
}

#[test]
fn relational_parsing_checks_host_clauses_in_text_and_tokens() {
    let codec = Codec::builder()
        .schema("svc", &[], Service::schema())
        .clause(Clause::flag("details"))
        .build()
        .unwrap();
    let argv = ["svc", "select", "id", "details"].map(String::from);
    assert!(codec.parse_for("svc", "select id").is_ok());
    assert!(codec.parse_for("svc", "details").is_err());
    assert!(codec.parse_tokens(&argv[..3]).is_ok());
    assert!(codec.parse_tokens_for("svc", &argv[1..3]).is_ok());
    for err in [
        codec.parse_tokens(&argv).unwrap_err(),
        codec.parse_tokens_for("svc", &argv[1..]).unwrap_err(),
    ] {
        assert!(err.to_string().contains("unhandled host clause"));
    }
}

#[test]
fn rejected_host_clauses_do_not_evict_or_count_as_relational_hits() {
    let codec = Codec::builder()
        .schema("svc", &[], Service::schema())
        .clause(Clause::flag("details"))
        .build()
        .unwrap();
    let hot = HotCodecCache::new(codec, 1);
    let valid = hot.parse_command_hot("svc select id", 1).unwrap();
    for result in [
        hot.parse_hot("svc", "details", 1),
        hot.parse_command_hot("svc details", 1),
    ] {
        assert!(matches!(result, Err(CodecError::UnhandledClause { .. })));
    }
    let stats = hot.stats();
    assert_eq!(
        (stats.entries, stats.evictions, stats.hits, stats.misses),
        (1, 0, 0, 3)
    );
    assert!(Arc::ptr_eq(
        &valid,
        &hot.parse_command_hot("svc select id", 1).unwrap()
    ));

    hot.decode_hot("svc", "details", 1).unwrap();
    assert!(matches!(
        hot.parse_hot("svc", "details", 1),
        Err(CodecError::UnhandledClause { .. })
    ));
    hot.decode_command_hot("svc details", 1).unwrap();
    assert!(matches!(
        hot.parse_command_hot("svc details", 1),
        Err(CodecError::UnhandledClause { .. })
    ));
    let stats = hot.stats();
    assert_eq!(
        (stats.entries, stats.evictions, stats.hits, stats.misses),
        (1, 2, 1, 5)
    );
}

#[test]
fn disallowed_column_position_fails_before_parsing_operands_and_hides_unknown_fields() {
    use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor};
    use linqr::ir::ColumnDef;

    struct PositionPolicy;
    impl GuardContributor<()> for PositionPolicy {
        fn check_column(&self, col: &ColumnDef, usage: ColumnUsage, _: &()) -> AccessDecision {
            match (col.path.as_slice(), usage) {
                (["owner_tenant"], _) => AccessDecision::Deny("hidden".into()),
                (["state"], ColumnUsage::Project) => AccessDecision::Permit,
                (["state"], _) => AccessDecision::Deny("project only".into()),
                (["memory_mb"], ColumnUsage::Filter) => AccessDecision::Permit,
                (["memory_mb"], _) => AccessDecision::Deny("filter only".into()),
                _ => AccessDecision::Permit,
            }
        }
    }

    let permit = Permit::<Service>::from_guard(Guard::new().with(PositionPolicy), ());
    let answers = permit.answers(WireLimits::default());
    let console = linqr_codec::Console::new("svc", &answers).unwrap();
    let parse_err = |input: &str| match console.parse(input) {
        Err(err) => err,
        Ok(_) => panic!("expected error for {input:?}"),
    };

    // Truly hidden field still reports UnknownField.
    let err = parse_err("svc where owner_tenant = 1");
    assert!(
        matches!(err, CodecError::UnknownField { .. }),
        "got {err:?}"
    );

    // Project-only enum column used in `where` with bogus value reports DisallowedField (not InvalidLiteral).
    let err = parse_err("svc where state = bogus_variant");
    assert!(
        matches!(err, CodecError::DisallowedField { clause: "where", ref field, .. } if field == "state"),
        "got {err:?}"
    );
    assert!(!err.to_string().contains("Running"));

    // Filter-only column used in `select` / `orderby` reports DisallowedField.
    let err = parse_err("svc select memory_mb");
    assert!(
        matches!(err, CodecError::DisallowedField { clause: "select", ref field, .. } if field == "memory_mb"),
        "got {err:?}"
    );
    let err = parse_err("svc orderby memory_mb");
    assert!(
        matches!(err, CodecError::DisallowedField { clause: "orderby", ref field, .. } if field == "memory_mb"),
        "got {err:?}"
    );
}

#[test]
fn console_preserves_exact_float_precision_matching_json() {
    #[derive(Queryable)]
    struct Measurement {
        wide: f64,
        narrow: f32,
    }
    let permit = Permit::<Measurement>::unrestricted();
    let answers = permit.answers(WireLimits::default());
    let console = linqr_codec::Console::new("m", &answers).unwrap();

    for ok in ["0", "-0.0", ".5", "-.5", "9007199254740992"] {
        assert!(
            console.parse(&format!("m where wide = {ok}")).is_ok(),
            "should accept {ok}"
        );
    }
    for bad in ["9007199254740993", "1e-400"] {
        let console_err = console.parse(&format!("m where wide = {bad}"));
        let json_err = answers.json(json!({"filter": {"field": "wide", "op": "eq", "value": serde_json::from_str::<serde_json::Number>(bad).unwrap()}}));
        assert!(console_err.is_err(), "console should reject {bad}");
        assert!(json_err.is_err(), "json should reject {bad}");
    }
    // f32 precision bound (2^24 + 1 cannot be represented exactly as f32).
    assert!(console.parse("m where narrow = 16777216").is_ok());
    assert!(console.parse("m where narrow = 16777217").is_err());
}

#[test]
fn codec_parses_executes_and_roundtrips_per_group_clause() {
    #[derive(Queryable, Clone)]
    struct Job {
        id: u64,
        queue: String,
        priority: i64,
    }

    let permit = Permit::<Job>::unrestricted();
    let answers = permit.answers(WireLimits::default()).with_max_per_group(2);
    let codec = linqr_codec::Codec::builder()
        .questions("jobs", &[], &answers)
        .build()
        .unwrap();

    let decoded = codec
        .decode(
            "jobs per_group queue orderby priority desc skip 0 take 1 orderby id select id, queue",
        )
        .unwrap();
    let pg = decoded.query.per_group.as_ref().unwrap();
    assert_eq!(pg.group_by, vec!["queue"]);
    assert_eq!(pg.take, 1);
    assert_eq!(pg.skip, Some(0));

    let formatted = codec.encode(&decoded);
    assert!(formatted.contains("per_group queue orderby priority desc skip 0 take 1"));
    let reparsed = codec.decode(&formatted).unwrap();
    assert_eq!(reparsed.query, decoded.query);

    let jobs = vec![
        Job {
            id: 1,
            queue: "a".into(),
            priority: 10,
        },
        Job {
            id: 2,
            queue: "a".into(),
            priority: 50,
        },
        Job {
            id: 3,
            queue: "b".into(),
            priority: 20,
        },
        Job {
            id: 4,
            queue: "b".into(),
            priority: 5,
        },
    ];
    let console = linqr_codec::Console::new("jobs", &answers).unwrap();
    let question = console
        .parse("jobs per_group queue orderby priority desc take 1 orderby id select id, queue")
        .unwrap();
    let linqr_wire::WireResponse::Rows(rows) = jobs.ask(&question).unwrap() else {
        panic!("expected rows");
    };
    assert_eq!(
        rows,
        vec![
            serde_json::json!({"id": 2, "queue": "a"}),
            serde_json::json!({"id": 3, "queue": "b"}),
        ]
    );
}
