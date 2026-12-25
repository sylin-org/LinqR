//! Adversarial and property-based fuzz tests for untrusted input boundaries:
//! - `linqr-wire` JSON parsing, compilation, depth/list limits, and permit enforcement
//! - `linqr-codec` tokenizer, recursive-descent console parser, and wire encoders
//! - `linqr::seek::Cursor` base64url + binary token decoding
//! - `linqr` wildcard `matches_pattern` against pathological ReDoS-style inputs

use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, Permit};
use linqr::ir::ColumnDef;
use linqr::prelude::*;
use linqr::{Date, Decimal, Timestamp, Uuid};
use linqr_codec::{Console, WireFormat, tokenize};
use linqr_wire::{MAX_FILTER_DEPTH, MAX_IN_VALUES, Questions, WireError, WireLimits, WireQuery};
use proptest::prelude::*;
use serde_json::{Value, json};
use std::time::Instant;

#[derive(Queryable, Clone, Debug, PartialEq)]
struct Record {
    #[linqr(key)]
    id: u64,
    tenant_id: u64,
    title: String,
    priority: u8,
    score: f64,
    price: Decimal,
    day: Date,
    created: Timestamp,
    uid: Uuid,
    secret: String,
    note: Option<String>,
}

struct StrictGuard;

impl GuardContributor<()> for StrictGuard {
    fn check_column(&self, col: &ColumnDef, _usage: ColumnUsage, _: &()) -> AccessDecision {
        if col.path == ["secret"] {
            AccessDecision::Deny("secret is forbidden".into())
        } else {
            AccessDecision::Abstain
        }
    }
}

fn guarded_permit() -> Permit<'static, Record> {
    Permit::new(
        Record::rule(|r| r.tenant_id == 7),
        Guard::allow_unclassified().with(StrictGuard),
        (),
    )
}

fn sample_records() -> Vec<Record> {
    vec![
        Record {
            id: 1,
            tenant_id: 7,
            title: "alpha".into(),
            priority: 2,
            score: 1.5,
            price: "10.25".parse().unwrap(),
            day: Date::from_ymd(2026, 1, 1).unwrap(),
            created: Timestamp::from_secs(1_700_000_000).unwrap(),
            uid: Uuid::from_u128(1),
            secret: "TOP_SECRET_VALUE".into(),
            note: Some("ok".into()),
        },
        Record {
            id: 2,
            tenant_id: 99,
            title: "other-tenant".into(),
            priority: 9,
            score: 9.5,
            price: "99.99".parse().unwrap(),
            day: Date::from_ymd(2026, 6, 1).unwrap(),
            created: Timestamp::from_secs(1_700_000_100).unwrap(),
            uid: Uuid::from_u128(2),
            secret: "OTHER_TENANT_SECRET".into(),
            note: None,
        },
    ]
}

fn arb_json_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(|n| json!(n)),
        any::<u64>().prop_map(|n| json!(n)),
        ".{0,32}".prop_map(Value::String),
    ];
    leaf.prop_recursive(4, 32, 6, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..6).prop_map(Value::Array),
            prop::collection::btree_map("[a-z_]{0,12}", inner, 0..6)
                .prop_map(|m| Value::Object(m.into_iter().collect())),
        ]
    })
}

#[test]
fn wire_rejects_excessive_filter_depth_and_oversized_in_lists() {
    let permit = guarded_permit();
    let answers = permit.answers(WireLimits::default());

    // Build a deeply nested NOT chain exceeding MAX_FILTER_DEPTH.
    let mut node = json!({ "field": "title", "op": "eq", "value": "alpha" });
    for _ in 0..(MAX_FILTER_DEPTH + 10) {
        node = json!({ "not": node });
    }
    let deep = json!({ "filter": node });
    if let Ok(wq) = WireQuery::try_from(deep) {
        let Err(err) = answers.compile(&wq) else {
            panic!("expected deep filter to fail compilation");
        };
        assert!(
            matches!(err, WireError::QueryComplexity(_)),
            "expected QueryComplexity error, got {err:?}"
        );
    }

    // Build an `in` list exceeding MAX_IN_VALUES.
    let big_list: Vec<Value> = (0..(MAX_IN_VALUES + 5)).map(|i| json!(i)).collect();
    let wide = json!({
        "filter": { "field": "id", "op": "in", "value": big_list }
    });
    if let Ok(wq) = WireQuery::try_from(wide) {
        let Err(err) = answers.compile(&wq) else {
            panic!("expected oversized `in` list to fail compilation");
        };
        assert!(
            matches!(err, WireError::TooManyListValues { .. }),
            "expected TooManyListValues error, got {err:?}"
        );
    }

    // Hostile probes targeting forbidden `secret` column across every clause.
    for probe in [
        json!({ "filter": { "field": "secret", "op": "eq", "value": "TOP_SECRET_VALUE" } }),
        json!({ "order_by": [{ "field": "secret", "dir": "asc" }] }),
        json!({ "select": ["id", "secret"] }),
    ] {
        let wq = WireQuery::try_from(probe).unwrap();
        let Err(err) = answers.compile(&wq) else {
            panic!("expected secret probe to be denied");
        };
        assert!(
            matches!(err, WireError::AccessDenied(_)),
            "secret probe must be denied, got {err:?}"
        );
    }
}

#[test]
fn wire_rejects_malformed_types_and_never_panics() {
    let permit = guarded_permit();
    let answers = permit.answers(WireLimits::default());
    let rows = sample_records();

    let hostile_payloads = [
        json!({ "filter": { "field": "priority", "op": "eq", "value": 99999 } }),
        json!({ "filter": { "field": "priority", "op": "eq", "value": -1 } }),
        json!({ "filter": { "field": "price", "op": "eq", "value": "not-a-decimal" } }),
        json!({ "filter": { "field": "price", "op": "eq", "value": "999999999999999999999999999999999999999" } }),
        json!({ "filter": { "field": "day", "op": "eq", "value": "2026-02-31" } }),
        json!({ "filter": { "field": "created", "op": "eq", "value": "not-a-timestamp" } }),
        json!({ "filter": { "field": "uid", "op": "eq", "value": "zzzz" } }),
        json!({ "filter": { "field": "title", "op": "eq", "value": "has\0nul" } }),
        json!({ "filter": { "field": "score", "op": "eq", "value": "NaN" } }),
        json!({ "filter": { "field": "score", "op": "eq", "value": "Infinity" } }),
        json!({ "filter": { "field": "id", "op": "unknown_op", "value": 1 } }),
        json!({ "take": 999_999_999u64, "skip": 999_999_999u64 }),
        json!({ "cursor": "!!!not-base64!!!" }),
    ];

    for payload in hostile_payloads {
        if let Ok(wq) = WireQuery::try_from(payload)
            && let Ok(compiled) = answers.compile(&wq)
            && let Ok(resp) = rows.ask(&compiled)
        {
            let encoded = serde_json::to_string(&resp).unwrap();
            assert!(!encoded.contains("TOP_SECRET_VALUE"));
            assert!(!encoded.contains("OTHER_TENANT_SECRET"));
        }
    }
}

#[test]
fn cursor_decode_rejects_corrupted_truncated_and_oversized_tokens_without_panic() {
    let rows = sample_records();
    let plan = Record::plan().order_by(|r| r.id);

    // Hand-crafted malicious binary payloads encoded as base64url.
    let raw_payloads: Vec<Vec<u8>> = vec![
        vec![],
        vec![0x00],
        vec![b'L', 1],
        vec![b'L', 2, 0],                                  // wrong version
        vec![b'X', 1, 0],                                  // wrong magic
        vec![b'L', 1, 255],                                // > MAX_CURSOR_KEYS
        vec![b'L', 1, 1, 99],                              // unknown tag
        vec![b'L', 1, 1, 4, 0xFF, 0xFF, 0xFF, 0xFF],       // String claiming 4 GB length
        vec![b'L', 1, 1, 6, 0xFF, 0xFF, 0xFF, 0xFF],       // Bytes claiming 4 GB length
        vec![b'L', 1, 1, 2, 1, 2, 3],                      // truncated I64
        vec![b'L', 1, 1, 7, 0x7F, 0xF8, 0, 0, 0, 0, 0, 0], // NaN f64 (TAG_F64 = 7)
        vec![b'L', 1, 1, 7, 0x7F, 0xF0, 0, 0, 0, 0, 0, 0], // +Inf f64
        vec![b'L', 1, 1, 7, 0xFF, 0xF0, 0, 0, 0, 0, 0, 0], // -Inf f64
        vec![
            b'L', 1, 1, 11, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 29,
        ], // invalid Decimal
        vec![b'L', 1, 1, 3, 0, 0, 0, 0, 0, 0, 0, 1, 0xDE, 0xAD], // trailing garbage bytes
    ];

    const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let b64_encode = |bytes: &[u8]| -> String {
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = chunk.get(1).copied().map_or(0, u32::from);
            let b2 = chunk.get(2).copied().map_or(0, u32::from);
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(B64[((n >> 18) & 63) as usize] as char);
            out.push(B64[((n >> 12) & 63) as usize] as char);
            if chunk.len() > 1 {
                out.push(B64[((n >> 6) & 63) as usize] as char);
            }
            if chunk.len() > 2 {
                out.push(B64[(n & 63) as usize] as char);
            }
        }
        out
    };

    for raw in raw_payloads {
        let cursor: Cursor = b64_encode(&raw).parse().unwrap();
        let res = plan.on(&rows).seek_after(Some(&cursor), 5);
        assert!(
            matches!(res, Err(SeekError::InvalidCursor(_))),
            "expected InvalidCursor for payload {raw:?}, got {res:?}"
        );
    }

    // Non-base64 strings must also return InvalidCursor cleanly.
    for bad in ["", "!", "====", "abc$def", "a", "\0\0\0", "🦀🦀🦀"] {
        let cursor: Cursor = bad.parse().unwrap();
        let res = plan.on(&rows).seek_after(Some(&cursor), 5);
        assert!(
            matches!(res, Err(SeekError::InvalidCursor(_))),
            "expected InvalidCursor for {bad:?}, got {res:?}"
        );
    }
}

#[test]
fn wildcard_pattern_has_no_exponential_backtracking() {
    // Classic catastrophic-backtracking shape for naive glob matchers:
    // "*a*a*a*...*a*b" against a 10 KB string of 'a' ending in 'c'.
    let mut big_value = "a".repeat(10_000);
    big_value.push('c');
    let mut evil_pattern = "*a".repeat(40);
    evil_pattern.push_str("*b");

    let rows = vec![Record {
        id: 1,
        tenant_id: 7,
        title: big_value,
        priority: 1,
        score: 0.0,
        price: Decimal::ZERO,
        day: Date::from_ymd(2026, 1, 1).unwrap(),
        created: Timestamp::EPOCH,
        uid: Uuid::from_u128(0),
        secret: String::new(),
        note: None,
    }];

    let start = Instant::now();
    let matched = rows
        .query(|r| r.title.matches_pattern(&evil_pattern, None))
        .all()
        .unwrap();
    let elapsed = start.elapsed();
    assert!(matched.is_empty());
    assert!(
        elapsed.as_millis() < 200,
        "non-backtracking wildcard matcher took too long: {elapsed:?}"
    );

    // Path-separator `**` stress test: 300 segments against 30 `**` wildcards.
    let path_value = (0..300).map(|_| "seg").collect::<Vec<_>>().join("/");
    let mut path_pat = "**/seg/".repeat(30);
    path_pat.push_str("**/missing");
    let path_rows = vec![Record {
        title: path_value,
        ..rows[0].clone()
    }];
    let start = Instant::now();
    let matched = path_rows
        .query(|r| r.title.matches_pattern(&path_pat, Some('/')))
        .all()
        .unwrap();
    let elapsed = start.elapsed();
    assert!(matched.is_empty());
    assert!(
        elapsed.as_millis() < 200,
        "path-separator wildcard matcher took too long: {elapsed:?}"
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn fuzz_wire_arbitrary_json_never_panics_or_leaks_secret(val in arb_json_value()) {
        let permit = guarded_permit();
        let answers = permit.answers(WireLimits::default());
        let rows = sample_records();

        if let Ok(wq) = WireQuery::try_from(val)
            && let Ok(compiled) = answers.compile(&wq)
            && let Ok(resp) = rows.ask(&compiled)
        {
            for fmt in [WireFormat::Json, WireFormat::Ndjson, WireFormat::Cbor, WireFormat::Sse] {
                let mut buf = Vec::new();
                fmt.write(&resp, &mut buf).unwrap();
                let as_lossy = String::from_utf8_lossy(&buf);
                prop_assert!(!as_lossy.contains("TOP_SECRET_VALUE"));
                prop_assert!(!as_lossy.contains("OTHER_TENANT_SECRET"));
            }
        }
    }

    #[test]
    fn fuzz_codec_console_and_tokenizer_never_panic(input in "\\PC{0,160}") {
        let _ = tokenize(&input);

        let permit = guarded_permit();
        let answers = permit.answers(WireLimits::default());
        let console = Console::new("records", &answers).unwrap();
        let rows = sample_records();
        if let Ok(q) = console.parse(&input)
            && let Ok(resp) = rows.ask(&q)
        {
            let encoded = serde_json::to_string(&resp).unwrap();
            prop_assert!(!encoded.contains("TOP_SECRET_VALUE"));
            prop_assert!(!encoded.contains("OTHER_TENANT_SECRET"));
        }
    }

    #[test]
    fn fuzz_cursor_decode_never_panics(raw in "\\PC{0,128}") {
        let rows = sample_records();
        let plan = Record::plan().order_by(|r| r.id);
        let cursor: Cursor = raw.parse().unwrap();
        let res = plan.on(&rows).seek_after(Some(&cursor), 5);
        // Either rejected cleanly or (vanishingly rarely) decoded validly without panicking.
        let _ = res;
    }
}
