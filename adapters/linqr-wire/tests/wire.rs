//! Meaningful end-to-end tests for `linqr-wire`: `Permit`-filtered JSON Schemas,
//! MCP tool descriptors, parameterized `WireQuery` compilation, `WireLimits`,
//! cursor seek plans, and veiled `ScalarRow` JSON encoding.

use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, Permit};
use linqr::ir::ColumnDef;
use linqr::prelude::*;
use linqr_wire::{
    AllOrError, MAX_FILTER_DEPTH, MAX_IN_VALUES, Questions, SelectFields, WireError, WireExecError,
    WireLimits, WireQuery, WireResponse, WireSort, WireSortDir,
};
use serde_json::{Value, json};

fn items(response: WireResponse) -> Vec<Value> {
    let WireResponse::Rows(rows) = response else {
        panic!("expected rows")
    };
    rows
}

fn page(response: WireResponse) -> linqr_wire::WireSeekPage {
    let WireResponse::Page(page) = response else {
        panic!("expected a page")
    };
    page
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Queryable)]
enum TicketState {
    Open,
    Triaged,
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq, Queryable)]
struct Meta {
    region: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Queryable)]
struct Ticket {
    id: u64,
    tenant_id: u64,
    title: String,
    priority: u8,
    state: TicketState,
    secret_token: String,
    customer_email: String,
    note: Option<String>,
    meta: Meta,
}

struct SupportGuard;

impl GuardContributor<()> for SupportGuard {
    fn check_column(&self, col: &ColumnDef, usage: ColumnUsage, _: &()) -> AccessDecision {
        if col.path == ["secret_token"] {
            AccessDecision::Deny("secret_token is never exposed".into())
        } else if col.path == ["tenant_id"] && usage == ColumnUsage::Project {
            AccessDecision::Deny("tenant_id cannot be projected".into())
        } else {
            AccessDecision::Abstain
        }
    }

    fn veil(&self, col: &ColumnDef, _: &()) -> Option<linqr::guard::Veil<()>> {
        if col.path != ["customer_email"] {
            return None;
        }
        Some(|value, _| match value {
            Scalar::Str(s) => format!("***@{}", s.split('@').nth(1).unwrap_or("***")),
            _ => "***".into(),
        })
    }
}

fn support_permit() -> Permit<'static, Ticket> {
    Permit::new(
        Ticket::rule(|t| t.tenant_id == 42),
        Guard::allow_unclassified().with(SupportGuard),
        (),
    )
}

#[test]
fn permit_filtered_json_schema_and_mcp_tool_descriptor_hide_denied_columns() {
    let permit = support_permit();
    let schema = permit.schema();
    let props = schema["properties"].as_object().unwrap();

    // `secret_token` is denied across all usages -> completely omitted from schema.
    assert!(!props.contains_key("secret_token"));
    // `tenant_id` allows filter & sort, but not project.
    assert_eq!(
        props["tenant_id"]["x-linqr-usages"],
        json!(["filter", "sort"])
    );
    // Enum variants are surfaced in declaration order.
    assert_eq!(props["state"]["enum"], json!(["Open", "Triaged", "Closed"]));
    // Nested path uses dotted notation.
    assert!(props.contains_key("meta.region"));
    // Narrow integer `priority: u8` carries authoritative [0, 255] bounds from `ColumnDef::domain`.
    assert_eq!(props["priority"]["minimum"], json!(0));
    assert_eq!(props["priority"]["maximum"], json!(255));

    let mcp = permit
        .answers(WireLimits {
            max_take: 25,
            ..Default::default()
        })
        .describe_tool("query_tickets");
    assert_eq!(mcp["name"], "query_tickets");
    assert_eq!(mcp["inputSchema"]["properties"]["take"]["maximum"], 25);
    let projectable = mcp["inputSchema"]["properties"]["select"]["items"]["enum"]
        .as_array()
        .unwrap();
    assert!(!projectable.contains(&json!("secret_token")));
    assert!(!projectable.contains(&json!("tenant_id")));
    assert!(projectable.contains(&json!("customer_email")));
}

#[test]
fn wire_query_compiles_parameterized_plans_enforces_permit_and_veils_json_rows() {
    let permit = support_permit();
    let limits = WireLimits {
        default_take: 10,
        max_take: 20,
    };

    // The caller's permit refuses a column while compiling. A restriction that only the
    // source carries is checked when the compiled query is bound to it.
    let denied_q = WireQuery::try_from(json!({
        "filter": { "field": "secret_token", "op": "eq", "value": "leak" }
    }))
    .unwrap();
    assert!(matches!(
        permit.compile(&denied_q),
        Err(WireError::AccessDenied(_))
    ));
    let tickets = Vec::<Ticket>::new();
    assert!(matches!(
        tickets.under(&permit).ask(
            &Permit::<Ticket>::unrestricted()
                .answers(limits)
                .compile(&denied_q)
                .unwrap()
        ),
        Err(WireExecError::Wire(WireError::AccessDenied(_)))
    ));

    // Out-of-range narrow integer `u8` literal (300 > 255) is refused before touching any store.
    let out_of_range = WireQuery::try_from(json!({
        "filter": { "field": "priority", "op": "eq", "value": 300 }
    }))
    .unwrap();
    assert!(matches!(
        permit.compile(&out_of_range),
        Err(WireError::ValueOutOfRange { ref field, .. }) if field == "priority"
    ));

    // Over-limit `take` is refused.
    let over_limit = WireQuery::try_from(r#"{"take": 25}"#).unwrap();
    assert!(matches!(
        permit.answers(limits).compile(&over_limit),
        Err(WireError::TakeExceedsLimit {
            requested: 25,
            max: 20
        })
    ));

    // Valid compound wire query with case-folding, enum membership, null check, and nested path:
    let query = WireQuery::try_from(json!({
        "filter": {
            "and": [
                { "field": "state", "op": "in", "value": ["Open", "Triaged"] },
                { "field": "title", "op": "icontains", "value": "billing" },
                { "field": "note", "op": "is_null" },
                { "field": "meta.region", "op": "eq", "value": "us-east" }
            ]
        },
        "order_by": [{ "field": "id", "dir": "asc" }],
        "select": ["id", "title", "customer_email", "meta.region"],
        "take": 5
    }))
    .unwrap();

    let plan = permit.answers(limits).compile(&query).unwrap();
    // All string literals travel as bound parameters in `PlanArena`, never interpolated.
    assert!(plan.plan().arena().params().len() >= 3);

    let seed = vec![
        Ticket {
            id: 1,
            tenant_id: 42,
            title: "Billing webhook timeout".into(),
            priority: 1,
            state: TicketState::Open,
            secret_token: "tok-1".into(),
            customer_email: "alice@acme.io".into(),
            note: None,
            meta: Meta {
                region: "us-east".into(),
            },
        },
        Ticket {
            id: 2,
            tenant_id: 99, // filtered out by `Permit` mandatory row scope!
            title: "Billing duplicate charge".into(),
            priority: 2,
            state: TicketState::Open,
            secret_token: "tok-2".into(),
            customer_email: "bob@other.io".into(),
            note: None,
            meta: Meta {
                region: "us-east".into(),
            },
        },
    ];

    let raw_rows = items(seed.ask(&plan).unwrap());
    assert_eq!(raw_rows.len(), 1);

    // A mandatory row scope can inspect a column denied to user filters.
    let strict_permit = Permit::new(
        Ticket::rule(|t| t.tenant_id == 42 && t.secret_token == "tok-1"),
        Guard::allow_unclassified().with(SupportGuard),
        (),
    );
    let atomic_flat = items(
        seed.ask(&strict_permit.answers(limits).compile(&query).unwrap())
            .unwrap(),
    );
    assert_eq!(
        atomic_flat,
        vec![json!({
            "id": 1,
            "title": "Billing webhook timeout",
            "customer_email": "***@acme.io",
            "meta.region": "us-east"
        })]
    );

    let atomic_nested = items(
        seed.ask(
            &strict_permit
                .answers(limits)
                .compile(&query)
                .unwrap()
                .nested(),
        )
        .unwrap(),
    );
    assert_eq!(
        atomic_nested,
        vec![json!({
            "id": 1,
            "title": "Billing webhook timeout",
            "customer_email": "***@acme.io",
            "meta": { "region": "us-east" }
        })]
    );

    let fields = query.select.as_ref().unwrap();
    assert_eq!(
        seed.under(&strict_permit)
            .select_fields(fields)
            .unwrap()
            .all()
            .unwrap(),
        atomic_flat
    );
    assert_eq!(
        seed.under(&strict_permit)
            .select_fields(&["id", "title", "customer_email", "meta.region"])
            .unwrap()
            .nested()
            .all()
            .unwrap(),
        atomic_nested
    );
    for field in ["missing", "secret_token"] {
        assert!(seed.under(&strict_permit).select_fields(&[field]).is_err());
    }
    let flat_json = items(seed.under(&permit).ask(&plan).unwrap());
    assert_eq!(
        flat_json,
        vec![json!({
            "id": 1,
            "title": "Billing webhook timeout",
            "customer_email": "***@acme.io",
            "meta.region": "us-east"
        })]
    );

    let nested_json = items(seed.under(&permit).ask(&plan.nested()).unwrap())[0].clone();
    assert_eq!(
        nested_json,
        json!({
            "id": 1,
            "title": "Billing webhook timeout",
            "customer_email": "***@acme.io",
            "meta": { "region": "us-east" }
        })
    );
}

#[test]
fn wire_query_compiles_seek_plan_and_rejects_skip_with_cursor() {
    let permit = support_permit();
    let limits = WireLimits::default();

    let bad = WireQuery::try_from(json!({
        "order_by": [{ "field": "id", "dir": "asc" }],
        "skip": 5,
        "cursor": "v1:1:u64=1"
    }))
    .unwrap();
    assert!(matches!(
        permit.answers(limits).compile(&WireQuery {
            page: true,
            ..bad.clone()
        }),
        Err(WireError::InvalidCursor(_))
    ));

    let seek_q = WireQuery::try_from(json!({
        "order_by": [{ "field": "id", "dir": "asc" }],
        "select": ["id", "title"],
        "take": 2
    }))
    .unwrap();
    let question = permit
        .answers(limits)
        .compile(&WireQuery {
            page: true,
            ..seek_q.clone()
        })
        .unwrap();

    assert!(matches!(
        question.plan().stages().last(),
        Some(linqr::ir::LogicalStage::Take(3))
    ));
    assert_eq!(question.plan().projections().len(), 2 + 1);
}

#[derive(Queryable)]
struct Reading {
    gain: f32,
    wide: f64,
}

#[test]
fn wire_binds_comparisons_and_membership_in_the_declared_float_domain() {
    let bind = |field: &str, op: &str, value| {
        let query = json!({"filter": {"field":field, "op":op, "value":value}});
        WireQuery::try_from(query.to_string().as_str())
            .unwrap()
            .compile::<Reading>()
    };
    for (field, literal) in [
        ("gain", "16777217"),
        ("gain", "16777217.0"),
        ("gain", "167772170e-1"),
        ("gain", "-1.6777217e7"),
        ("wide", "9007199254740993"),
        ("wide", "9.007199254740993e15"),
        ("wide", "18446744073709551617"),
        ("gain", "1e-100"),
    ] {
        for op in ["eq", "lt", "ge", "in"] {
            let value = if op == "in" {
                format!("[0.1,{literal}]")
            } else {
                literal.into()
            };
            let raw = format!(r#"{{"filter":{{"field":"{field}","op":"{op}","value":{value}}}}}"#);
            let result = WireQuery::try_from(raw.as_str())
                .unwrap()
                .compile::<Reading>();
            assert!(
                matches!(result, Err(WireError::ValueOutOfRange { .. })),
                "{raw}"
            );
        }
    }
    bind("gain", "eq", json!(16777218)).unwrap();
    bind("wide", "eq", json!(9007199254740994_i64)).unwrap();
    let narrow = bind("gain", "eq", json!(0.1)).unwrap();
    let typed = Reading::rule(|r| r.gain == 0.1_f32);
    assert_eq!(narrow.params_unredacted(), typed.params_unredacted());
    let wide = bind("wide", "eq", json!(0.1)).unwrap();
    let set = bind("gain", "in", json!([0.1, 16777216])).unwrap();
    for gain in [0.1_f32, 0.1_f32.next_up(), 16_777_216.0, 16_777_218.0] {
        let row = Reading { gain, wide: 0.1 };
        assert_eq!(narrow.matches(&row).unwrap(), gain == 0.1_f32);
        assert_eq!(
            set.matches(&row).unwrap(),
            [0.1_f32, 16_777_216.0].contains(&gain)
        );
        assert!(wide.matches(&row).unwrap());
    }
    assert!(matches!(
        bind("gain", "eq", json!(1e100)),
        Err(WireError::ValueOutOfRange { .. })
    ));
}

#[test]
fn authorized_wire_seek_reuses_the_window_and_omits_keys_from_items() {
    #[derive(Queryable)]
    struct Item {
        #[linqr(key)]
        id: i64,
        weight: i64,
        label: String,
    }
    let items: Vec<_> = (1..=4)
        .rev()
        .map(|id| Item {
            id,
            weight: 5,
            label: format!("r{id}"),
        })
        .collect();
    let permit = Permit::new(Item::rule(|i| i.id > 1), Guard::allow_unclassified(), ());
    let limits = WireLimits::default();
    let mut wire = WireQuery::try_from(json!({
        "order_by": [{"field": "weight", "dir": "asc"}], "take": 2, "select": ["label"]
    }))
    .unwrap();
    struct DenyId;
    impl GuardContributor<()> for DenyId {
        fn check_column(&self, col: &ColumnDef, usage: ColumnUsage, _: &()) -> AccessDecision {
            if col.path == ["id"] && usage == ColumnUsage::Project {
                AccessDecision::Deny("private key".into())
            } else {
                AccessDecision::Abstain
            }
        }
    }
    let denied = Permit::new(
        Item::rule(|_| true),
        Guard::allow_unclassified().with(DenyId),
        (),
    );
    wire.page = true;
    let answers = permit.answers(limits);
    let first = page(items.ask(&answers.compile(&wire).unwrap()).unwrap());
    assert_eq!(first.items, [json!({"label":"r2"}), json!({"label":"r3"})]);
    assert!(first.has_more);
    wire.page = false;
    wire.cursor = first.next_cursor;
    let next = answers.compile(&wire).unwrap();
    let last = page(items.ask(&next).unwrap());
    assert_eq!(last.items, [json!({"label":"r4"})]);
    assert!(!last.has_more);
    assert!(last.next_cursor.is_none());
    assert!(matches!(items.under(&denied).ask(&next),
        Err(WireExecError::Wire(WireError::AccessDenied(d))) if d.field == "id"));
}

#[test]
fn layered_permits_keep_user_fields_scopes_and_presentation_separate() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Queryable, Debug)]
    struct Row {
        #[linqr(key)]
        id: i64,
        hidden: bool,
        name: String,
    }
    struct Private(Arc<AtomicUsize>);
    impl GuardContributor<()> for Private {
        fn check_column(&self, col: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
            if col.path == ["hidden"] {
                AccessDecision::Deny("private".into())
            } else {
                AccessDecision::Abstain
            }
        }
        fn on_access(&self, _: &ColumnDef, _: ColumnUsage, _: &()) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        fn veil(&self, col: &ColumnDef, _: &()) -> Option<linqr::guard::Veil<()>> {
            if col.path != ["name"] {
                return None;
            }
            Some(|_, _| "***".into())
        }
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let permit = Permit::new(
        Row::rule(|r| !r.hidden),
        Guard::allow_unclassified().with(Private(calls.clone())),
        (),
    );
    let seed: Vec<_> = (1..=3)
        .map(|id| Row {
            id,
            hidden: id == 1,
            name: format!("n{id}"),
        })
        .collect();
    let source = || (&seed).under(&permit);
    let wire = WireQuery::try_from(json!({
        "select": ["name"], "order_by": [{"field":"id","dir":"asc"}], "take":1
    }))
    .unwrap();
    let limits = WireLimits::default();
    let expected = vec![json!({"name":"***"})];
    let compiled = permit.answers(limits).compile(&wire).unwrap();
    assert!(!compiled.plan().describe().contains("hidden"));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(items(source().ask(&compiled).unwrap()), expected);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let saved = permit
        .answers(limits)
        .compile(&WireQuery {
            page: true,
            ..wire.clone()
        })
        .unwrap();
    let first = page(source().ask(&saved).unwrap());
    assert!(first.has_more);
    assert_eq!(first.items, expected);
    assert_eq!(page(seed.ask(&saved).unwrap()), first);
    let implicit = WireQuery {
        select: None,
        ..wire.clone()
    };
    let guard = Guard::allow_unclassified().with(Private(calls.clone()));
    let ctx = ();
    let borrowed = (&seed).under(&guard.on(&ctx));
    let restricted = borrowed.under(&permit);
    let first = vec![json!({"id":2,"name":"***"})];
    let answers = Permit::<Row>::unrestricted().answers(limits);
    let selection = answers.compile(&implicit).unwrap();
    let paged = answers
        .compile(&WireQuery {
            page: true,
            ..implicit
        })
        .unwrap();
    for binding in [source(), restricted.clone()] {
        assert_eq!(items(binding.ask(&selection).unwrap()), first);
        assert_eq!(page(binding.ask(&paged).unwrap()).items, first);
    }
    assert_eq!((&restricted).count().unwrap(), 2);
    assert_eq!(
        (&restricted).select(|r| r.id).stream().next().unwrap(),
        Some(2)
    );
    let narrowed = permit.and(&Permit::from(Row::rule(|r| r.id > 2)));
    calls.store(0, Ordering::SeqCst);
    let names = WireQuery::try_from(json!({"select":["name"]})).unwrap();
    assert_eq!(
        items(
            source()
                .ask(&narrowed.answers(limits).compile(&names).unwrap())
                .unwrap()
        ),
        expected
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1); // one projection
    let filter = narrowed
        .compile(
            &WireQuery::try_from(json!({
                "filter":{"field":"id","op":"gt","value":1}
            }))
            .unwrap(),
        )
        .unwrap();
    for row in &seed {
        let result = filter.matches(row).unwrap();
        assert_eq!(result, row.id == 3);
    }
    let second = Permit::from(Row::rule(|r| r.hidden));
    assert!(
        items(
            source()
                .ask(&second.answers(limits).compile(&wire).unwrap())
                .unwrap()
        )
        .is_empty()
    );
    let wrapped = source().under(&permit);
    assert_eq!(wrapped.sum(|r| r.id).unwrap(), 5);
    let narrow = source().under(&second);
    assert!(narrow.select(|r| r.id).stream().pull(1).unwrap().is_none());
    let forbidden = WireQuery::try_from(json!({
        "select":["name"], "filter":{"field":"hidden","op":"eq","value":false}
    }))
    .unwrap();
    let question = Permit::unrestricted()
        .answers(limits)
        .compile(&forbidden)
        .unwrap();
    assert!(source().ask(&question).is_err());
}

#[test]
fn borrowed_guard_masks_equal_and_unequal_numbers_on_every_wire_path() {
    #[derive(Queryable)]
    struct Account {
        #[linqr(key)]
        id: i64,
        amount: i64,
        hidden: bool,
    }
    struct Mask;
    impl GuardContributor<String> for Mask {
        fn check_column(&self, col: &ColumnDef, _: ColumnUsage, _: &String) -> AccessDecision {
            if col.path == ["hidden"] {
                AccessDecision::Deny("hidden".into())
            } else {
                AccessDecision::Abstain
            }
        }
        fn veil(&self, col: &ColumnDef, _: &String) -> Option<linqr::guard::Veil<String>> {
            if col.path != ["amount"] {
                return None;
            }
            Some(|_, ctx| ctx.clone())
        }
    }
    let rows = vec![
        Account {
            id: 1,
            amount: 0,
            hidden: true,
        },
        Account {
            id: 2,
            amount: 50,
            hidden: false,
        },
    ];
    let guard = Guard::allow_unclassified().with(Mask);
    let ctx = String::from("0");
    let source = (&rows).under(&guard.on(&ctx));
    let query = WireQuery::try_from(json!({"order_by":[{"field":"id","dir":"asc"}]})).unwrap();
    let limits = WireLimits::default();
    let expected = vec![json!({"id":1,"amount":"0"}), json!({"id":2,"amount":"0"})];
    assert_eq!(
        items(
            source
                .ask(
                    &Permit::unrestricted()
                        .answers(limits)
                        .compile(&query)
                        .unwrap()
                )
                .unwrap()
        ),
        expected
    );
    assert_eq!(
        items(
            source
                .ask(
                    &Permit::unrestricted()
                        .answers(limits)
                        .compile(&query)
                        .unwrap()
                        .nested()
                )
                .unwrap()
        ),
        expected
    );
    assert_eq!(
        page(
            source
                .ask(
                    &Permit::unrestricted()
                        .answers(limits)
                        .compile(&WireQuery {
                            page: true,
                            ..query.clone()
                        })
                        .unwrap()
                )
                .unwrap()
        )
        .items,
        expected
    );
    let saved = Permit::<Account>::unrestricted()
        .answers(limits)
        .compile(&query)
        .unwrap();
    assert_eq!(items(source.ask(&saved).unwrap()), expected);
    assert_eq!(
        items(rows.ask(&saved).unwrap())[0],
        json!({"id":1,"amount":0,"hidden":true})
    );
    let permit = Permit::from_guard(guard.clone(), String::from("0"));
    assert_eq!(
        items(
            rows.ask(&permit.answers(limits).compile(&query).unwrap())
                .unwrap()
        ),
        expected
    );
    let conflicting = Permit::from_guard(guard.clone(), String::from("***"));
    let masked = items(
        source
            .ask(&conflicting.answers(limits).compile(&query).unwrap())
            .unwrap(),
    );
    assert_eq!(masked[0]["amount"], "[REDACTED]");
}

#[test]
fn every_cursor_consumer_retains_the_implicit_key_until_binding() {
    #[derive(Queryable)]
    struct Row {
        #[linqr(key)]
        id: i64,
        points: i64,
    }
    struct HideKey;
    impl GuardContributor<()> for HideKey {
        fn check_column(&self, col: &ColumnDef, usage: ColumnUsage, _: &()) -> AccessDecision {
            if col.path == ["id"] && usage == ColumnUsage::Project {
                AccessDecision::Deny("hidden key".into())
            } else {
                AccessDecision::Abstain
            }
        }
    }
    let rows = vec![Row { id: 1, points: 5 }, Row { id: 2, points: 5 }];
    let guard = Guard::allow_unclassified().with(HideKey);
    let permit = Permit::from_guard(guard.clone(), ());
    let limits = WireLimits::default();
    let mut q = WireQuery::try_from(json!({
        "select":["points"], "order_by":[{"field":"points","dir":"asc"}], "take":1
    }))
    .unwrap();
    let cursor = page(
        rows.ask(
            &Permit::unrestricted()
                .answers(limits)
                .compile(&WireQuery {
                    page: true,
                    ..q.clone()
                })
                .unwrap(),
        )
        .unwrap(),
    )
    .next_cursor
    .unwrap();
    let bound = (&rows).under(&permit);
    q.cursor = Some(cursor.clone());
    for token in [cursor, "broken".into()] {
        q.cursor = Some(token);
        macro_rules! denied {
            ($result:expr) => {
                match $result {
                    Err(WireExecError::Wire(WireError::AccessDenied(d))) => {
                        assert_eq!((d.field.as_str(), d.usage), ("id", ColumnUsage::Project));
                    }
                    other => panic!("expected key denial, got {other:?}"),
                }
            };
        }
        let question = permit.answers(limits).compile(&q).unwrap();
        denied!(rows.ask(&question));
        let open = Permit::<Row>::unrestricted().answers(limits);
        let question = open.compile(&q).unwrap();
        denied!(bound.ask(&question));
        denied!(rows.under(&guard.on(&())).ask(&question.nested()));
        denied!(
            bound.ask(
                &open
                    .compile(&WireQuery {
                        page: true,
                        ..q.clone()
                    })
                    .unwrap()
            )
        );
    }
}

#[test]
fn projected_values_are_veiled_without_diagnostic_access() {
    use linqr::ir::Scalar;
    use std::sync::{Arc, Mutex};
    #[derive(Queryable)]
    struct Row {
        id: i64,
        points: i64,
    }
    struct Rule;
    type Log = Arc<Mutex<Vec<ColumnUsage>>>;
    impl GuardContributor<Log> for Rule {
        fn check_column(&self, _: &ColumnDef, usage: ColumnUsage, _: &Log) -> AccessDecision {
            if usage == ColumnUsage::Explain {
                AccessDecision::Deny("diagnostic".into())
            } else {
                AccessDecision::Abstain
            }
        }
        fn on_access(&self, _: &ColumnDef, usage: ColumnUsage, log: &Log) {
            log.lock().unwrap().push(usage);
        }
        fn veil(&self, col: &ColumnDef, _: &Log) -> Option<linqr::guard::Veil<Log>> {
            if col.path != ["id"] {
                return None;
            }
            Some(|_, _| "***".into())
        }
    }
    let log = Log::default();
    let rows = vec![Row { id: 1, points: 3 }, Row { id: 2, points: 5 }];
    let permit = Permit::from_guard(Guard::allow_unclassified().with(Rule), log.clone());
    let q = WireQuery::try_from(json!({"select":["id","points"]})).unwrap();
    let result = items(
        rows.ask(&permit.answers(WireLimits::default()).compile(&q).unwrap())
            .unwrap(),
    );
    assert_eq!(
        result,
        [
            json!({"id":"***","points":3}),
            json!({"id":"***","points":5})
        ]
    );
    assert_eq!(*log.lock().unwrap(), [ColumnUsage::Project; 2]);
    assert_eq!(
        permit.present(&Row::schema().columns[1], &Scalar::I64(3)),
        "[REDACTED]"
    );
}

#[test]
fn cursor_windows_only_require_keys_and_the_final_projection() {
    #[derive(Queryable)]
    struct Row {
        #[linqr(key)]
        id: i64,
        points: i64,
        internal: i64,
    }
    struct HideInternal;
    impl GuardContributor<()> for HideInternal {
        fn check_column(&self, col: &ColumnDef, usage: ColumnUsage, _: &()) -> AccessDecision {
            if col.path == ["internal"] && usage == ColumnUsage::Project {
                AccessDecision::Deny("private".into())
            } else {
                AccessDecision::Abstain
            }
        }
    }
    let rows = vec![
        Row {
            id: 1,
            points: 5,
            internal: 7,
        },
        Row {
            id: 2,
            points: 6,
            internal: 8,
        },
    ];
    let source = rows.under(&Permit::from_guard(
        Guard::allow_unclassified().with(HideInternal),
        (),
    ));
    let limits = WireLimits::default();
    let mut q = WireQuery::try_from(json!({
        "order_by": [{"field": "points", "dir": "asc"}], "take": 1
    }))
    .unwrap();
    let next = page(
        source
            .ask(
                &Permit::unrestricted()
                    .answers(limits)
                    .compile(&WireQuery {
                        page: true,
                        ..q.clone()
                    })
                    .unwrap(),
            )
            .unwrap(),
    )
    .next_cursor
    .unwrap();
    for (cursor, expected) in [(None, 5), (Some(next), 6)] {
        q.cursor = cursor;
        q.page = true;
        let question = Permit::<Row>::unrestricted()
            .answers(limits)
            .compile(&q)
            .unwrap();
        let got = page(source.ask(&question).unwrap());
        assert_eq!(got.items.len(), 1);
        assert_eq!(got.items[0]["points"], expected);
        assert!(got.items[0].get("internal").is_none());
    }
}

#[test]
fn runtime_keys_form_one_order_in_caller_order() {
    use linqr::ir::{ExprNode, FieldId, LogicalStage};
    let query = WireQuery::try_from(json!({
        "order_by": [
            {"field":"priority","dir":"desc"}, {"field":"title","dir":"asc"},
            {"field":"state","dir":"asc"}, {"field":"id","dir":"desc"}
        ],
        "select":["id"]
    }))
    .unwrap();
    let selection = Permit::<Ticket>::unrestricted()
        .answers(WireLimits::default())
        .compile(&query)
        .unwrap();
    let plan = selection.plan();
    let sorts: Vec<_> = plan
        .stages()
        .iter()
        .filter_map(|stage| match stage {
            LogicalStage::Sort(keys) => Some(keys),
            _ => None,
        })
        .collect();
    assert_eq!(sorts.len(), 1);
    let expected = [
        (3, SortDir::Desc),
        (2, SortDir::Asc),
        (4, SortDir::Asc),
        (0, SortDir::Desc),
    ];
    assert_eq!(sorts[0].len(), expected.len());
    for (key, (field, dir)) in sorts[0].iter().zip(expected) {
        assert_eq!(
            plan.arena().node(key.expr),
            &ExprNode::Field(FieldId(field))
        );
        assert_eq!(key.dir, dir);
    }
}

#[test]
fn binary_literals_decode_complete_ascii_pairs() {
    #[derive(Queryable)]
    struct Payload {
        bytes: Vec<u8>,
    }
    let query = |value| {
        WireQuery::try_from(json!({
            "filter": {"field": "bytes", "op": "eq", "value": value}
        }))
        .unwrap()
        .compile::<Payload>()
    };
    let rows = [Payload {
        bytes: vec![0, 255, 171],
    }];
    assert!(query("0x00ffAB").unwrap().matches(&rows[0]).unwrap());
    for value in ["0x0", "0xGG", "0xé"] {
        assert!(matches!(query(value), Err(WireError::TypeMismatch { .. })));
    }
}

#[test]
fn a_cursor_requires_public_keys_including_the_implicit_tie_breaker() {
    #[derive(Queryable)]
    struct Item {
        id: i64,
        rank: i64,
    }
    struct Visible;
    impl GuardContributor<()> for Visible {
        fn check_column(&self, _: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
            AccessDecision::Permit
        }
        fn veil(&self, col: &ColumnDef, _: &()) -> Option<linqr::guard::Veil<()>> {
            if col.path == ["id"] {
                Some(|_, _| "hidden".into())
            } else {
                None
            }
        }
    }
    let guarded = Guard::new().with(Visible);
    let ranked = Item::plan().order_by(|r| r.rank).select(|r| r.rank);
    assert!(Guard::new().on(&()).check(&ranked).is_err());
    guarded.on(&()).check(&ranked).unwrap();
    for key in ["id", "rank"] {
        let q = WireQuery::try_from(json!({
            "order_by": [{"field":key, "dir":"asc"}], "select":["rank"], "take":1
        }))
        .unwrap();
        let permit = Permit::<Item>::from_guard(guarded.clone(), ());
        match permit.answers(WireLimits::default()).compile(&WireQuery {
            page: true,
            ..q.clone()
        }) {
            Err(WireError::AccessDenied(d)) => {
                assert_eq!((d.field.as_str(), d.usage), ("id", ColumnUsage::Cursor));
            }
            Err(err) => {
                panic!("expected compile-time cursor denial on masked id for {key}, got {err:?}")
            }
            Ok(_) => panic!("expected compile-time cursor denial on masked id for {key}, got Ok"),
        }
    }
}

#[test]
fn a_row_object_names_each_field_once() {
    let limits = WireLimits::default();
    let query = WireQuery::try_from(json!({
        "order_by": [{"field": "id"}], "select": ["id", "title", "id"]
    }))
    .unwrap();
    let repeated = Some(WireError::DuplicateProjection("id".into()));
    assert_eq!(
        Permit::<Ticket>::unrestricted()
            .answers(limits)
            .compile(&query)
            .err(),
        repeated
    );
    assert_eq!(
        Permit::<Ticket>::unrestricted()
            .answers(limits)
            .compile(&WireQuery {
                page: true,
                ..query.clone()
            })
            .err(),
        repeated
    );

    let tool = Permit::<Ticket>::unrestricted()
        .answers(limits)
        .describe_tool("tickets");
    assert_eq!(
        tool["inputSchema"]["properties"]["select"]["uniqueItems"],
        json!(true)
    );
}

#[test]
fn a_filter_object_has_exactly_one_shape() {
    let leaf = json!({"field": "id", "op": "eq", "value": 1});
    for filter in [
        json!({"and": [], "field": "id", "op": "eq", "value": 1}),
        json!({"field": "id", "op": "eq", "value": 1, "extra": true}),
        json!({"not": leaf, "or": []}),
        json!({"and": [leaf], "or": [leaf]}),
    ] {
        let parsed = WireQuery::try_from(json!({ "filter": filter }));
        assert!(
            matches!(parsed, Err(WireError::Json(_))),
            "{filter} parsed as {parsed:?}"
        );
    }
    WireQuery::try_from(json!({ "filter": {"and": [leaf, {"not": leaf}]} })).unwrap();
}

#[test]
fn a_refused_column_reports_the_refusal_before_its_operand_is_read() {
    let permit = support_permit();
    let compile = |query: serde_json::Value, permit: Option<&Permit<'static, Ticket>>| {
        permit
            .cloned()
            .unwrap_or_else(Permit::unrestricted)
            .answers(WireLimits::default())
            .compile(&WireQuery::try_from(query).unwrap())
            .err()
    };
    let wrong_type = json!({"filter": {"field": "secret_token", "op": "eq", "value": 7}});
    for query in [
        wrong_type.clone(),
        json!({"filter": {"field": "secret_token", "op": "lt"}}),
        json!({"filter": {"field": "secret_token", "op": "in", "value": "not a list"}}),
        json!({"order_by": [{"field": "secret_token"}]}),
        json!({"select": ["secret_token"]}),
    ] {
        match compile(query.clone(), Some(&permit)) {
            Some(WireError::AccessDenied(denied)) => {
                assert_eq!(denied.reason, "secret_token is never exposed", "{query}");
            }
            other => panic!("{query} compiled to {other:?}"),
        }
    }
    // A grant is per use: this permit lets the caller filter by tenant, never project it.
    assert!(
        compile(
            json!({"filter": {"field": "tenant_id", "op": "eq", "value": 42}}),
            Some(&permit)
        )
        .is_none()
    );
    assert!(matches!(
        compile(json!({"select": ["tenant_id"]}), Some(&permit)),
        Some(WireError::AccessDenied(denied)) if denied.usage == ColumnUsage::Project
    ));
    // The operand is read once the column is granted, and a missing name stays a missing name.
    assert!(matches!(
        compile(wrong_type, None),
        Some(WireError::TypeMismatch { .. })
    ));
    assert!(matches!(
        compile(
            json!({"filter": {"field": "absent", "op": "eq", "value": 7}}),
            Some(&permit)
        ),
        Some(WireError::UnknownField(_))
    ));
}

/// A small entity for the request-size tests.
#[derive(Clone, Debug, Queryable)]
struct Line {
    id: i64,
    label: String,
}

fn lines(n: i64) -> Vec<Line> {
    (1..=n)
        .map(|id| Line {
            id,
            label: format!("line {id}"),
        })
        .collect()
}

#[test]
fn a_field_sorts_once() {
    let limits = WireLimits::default();
    // Each sort key costs memory for every visible row, so a request cannot repeat one.
    let repeated = WireQuery::try_from(json!({
        "order_by": [{"field": "id"}, {"field": "label"}, {"field": "id", "dir": "desc"}]
    }))
    .unwrap();
    let refused = Some(WireError::DuplicateSort("id".into()));
    assert_eq!(
        Permit::<Line>::unrestricted()
            .answers(limits)
            .compile(&repeated)
            .err(),
        refused
    );
    assert_eq!(
        Permit::<Line>::unrestricted()
            .answers(limits)
            .compile(&WireQuery {
                page: true,
                ..repeated.clone()
            })
            .err(),
        refused
    );
    let distinct = WireQuery::try_from(json!({
        "order_by": [{"field": "label", "dir": "desc"}, {"field": "id"}], "select": ["id"]
    }))
    .unwrap();
    assert_eq!(
        items(
            lines(3)
                .ask(
                    &Permit::unrestricted()
                        .answers(limits)
                        .compile(&distinct)
                        .unwrap()
                )
                .unwrap()
        ),
        [json!({"id": 3}), json!({"id": 2}), json!({"id": 1})]
    );

    let tool = Permit::<Line>::unrestricted()
        .answers(limits)
        .describe_tool("lines");
    assert_eq!(
        tool["inputSchema"]["$defs"]["row_order_by"]["maxItems"],
        json!(2)
    );
}

#[test]
fn a_filter_nests_to_a_stated_depth_and_reads_the_same_from_text_and_values() {
    let nested = |depth: usize| {
        let mut filter = json!({"field": "id", "op": "in", "value": [1, 2, 3]});
        for _ in 1..depth {
            filter = json!({"not": filter});
        }
        json!({ "filter": filter })
    };
    let ids = |q: &WireQuery| -> Vec<Value> {
        let question = Permit::unrestricted()
            .answers(WireLimits::default())
            .compile(q)
            .unwrap();
        let rows = items(lines(5).ask(&question).unwrap());
        rows.into_iter().map(|row| row["id"].clone()).collect()
    };

    let deepest = nested(MAX_FILTER_DEPTH);
    let from_value = WireQuery::try_from(deepest.clone()).unwrap();
    let from_text = WireQuery::try_from(deepest.to_string().as_str()).unwrap();
    assert_eq!(from_value, from_text);
    // What was read writes back as the request that was sent.
    assert_eq!(
        serde_json::to_value(&from_value).unwrap()["filter"],
        deepest["filter"]
    );
    // The deepest filter negates the list an odd number of times; one level less restores it.
    assert_eq!(MAX_FILTER_DEPTH % 2, 0);
    assert_eq!(ids(&from_value), [json!(4), json!(5)]);
    let restored = WireQuery::try_from(nested(MAX_FILTER_DEPTH - 1)).unwrap();
    assert_eq!(ids(&restored), [json!(1), json!(2), json!(3)]);

    for too_deep in [nested(MAX_FILTER_DEPTH + 1), nested(MAX_FILTER_DEPTH + 40)] {
        let parsed = WireQuery::try_from(too_deep.clone());
        let Err(WireError::Json(reason)) = parsed else {
            panic!("a filter nested too deep was read")
        };
        assert!(reason.contains("nests deeper than 64 levels"), "{reason}");
        assert!(matches!(
            WireQuery::try_from(too_deep.to_string().as_str()),
            Err(WireError::Json(_))
        ));
    }
    // Lists nest by the same count as `not`.
    let listed = |depth: usize| {
        let mut filter = json!({"field": "id", "op": "eq", "value": 1});
        for level in 1..depth {
            filter = if level % 2 == 0 {
                json!({"and": [filter]})
            } else {
                json!({"or": [filter]})
            };
        }
        json!({ "filter": filter })
    };
    assert_eq!(
        ids(&WireQuery::try_from(listed(MAX_FILTER_DEPTH)).unwrap()),
        [json!(1)]
    );
    assert!(matches!(
        WireQuery::try_from(listed(MAX_FILTER_DEPTH + 1)),
        Err(WireError::Json(_))
    ));

    // A key that appears twice is refused.
    let twice = r#"{"filter": {"not": {"field": "id", "op": "eq", "value": 1}, "not": {"field": "id", "op": "eq", "value": 2}}}"#;
    assert!(matches!(
        WireQuery::try_from(twice),
        Err(WireError::Json(_))
    ));
    // A present null `value` is kept apart from an absent one.
    for leaf in [
        json!({"field": "label", "op": "eq", "value": null}),
        json!({"field": "label", "op": "is_null"}),
    ] {
        let read = WireQuery::try_from(json!({ "filter": leaf })).unwrap();
        assert_eq!(serde_json::to_value(&read).unwrap()["filter"], leaf);
    }
}

#[test]
fn the_in_lists_of_a_filter_share_one_length_limit() {
    let limits = WireLimits::default();
    let list = |from: i64, len: usize| {
        json!({
            "field": "id", "op": "in", "value": (from..from + len as i64).collect::<Vec<_>>()
        })
    };
    let query =
        |filter: Value| WireQuery::try_from(json!({ "filter": filter, "take": 2 })).unwrap();
    let refused = WireError::TooManyListValues {
        field: "id".into(),
        max: MAX_IN_VALUES,
    };

    let rows = items(
        lines(5)
            .ask(
                &Permit::unrestricted()
                    .answers(limits)
                    .compile(&query(list(1, MAX_IN_VALUES)))
                    .unwrap(),
            )
            .unwrap(),
    );
    assert_eq!(rows.len(), 2);
    let one_over = query(list(1, MAX_IN_VALUES + 1));
    assert_eq!(
        Permit::<Line>::unrestricted()
            .answers(limits)
            .compile(&one_over)
            .err()
            .as_ref(),
        Some(&refused)
    );
    assert_eq!(
        WireQuery {
            filter: one_over.filter,
            ..Default::default()
        }
        .compile::<Line>()
        .err()
        .as_ref(),
        Some(&refused)
    );

    // A list is compared with every row, so several lists count as one total.
    let half = MAX_IN_VALUES / 2;
    let halves = query(json!({"or": [list(1, half), {"not": list(5_000, half)}]}));
    assert_eq!(
        items(
            lines(5)
                .ask(
                    &Permit::unrestricted()
                        .answers(limits)
                        .compile(&halves)
                        .unwrap()
                )
                .unwrap()
        )
        .len(),
        2
    );
    let over = query(json!({"or": [list(1, half), {"not": list(5_000, half + 1)}]}));
    assert_eq!(
        Permit::<Line>::unrestricted()
            .answers(limits)
            .compile(&over)
            .err()
            .as_ref(),
        Some(&refused)
    );
    assert_eq!(
        refused.to_string(),
        "the `in` lists of a filter hold more than 1024 values together (at `id`)"
    );

    let tool = Permit::<Line>::unrestricted()
        .answers(limits)
        .describe_tool("lines");
    assert!(tool.to_string().contains(r#""maxItems":1024"#));
    let note = tool["inputSchema"]["$defs"]["filter"]["description"]
        .as_str()
        .unwrap();
    assert!(note.contains("64 levels") && note.contains("1024 values"));
}

#[test]
fn every_request_has_a_row_limit() {
    let all = lines(40);
    let count = |request: Value, limits: WireLimits| -> Result<usize, WireExecError<EvalError>> {
        let q = Permit::unrestricted()
            .answers(limits)
            .compile(&WireQuery::try_from(request)?)?;
        Ok(items(all.ask(&q)?).len())
    };
    let limits = WireLimits {
        default_take: 5,
        max_take: 20,
    };
    assert_eq!(count(json!({}), limits).unwrap(), 5);
    assert_eq!(count(json!({"take": 20}), limits).unwrap(), 20);
    assert!(matches!(
        count(json!({"take": 21}), limits),
        Err(WireExecError::Wire(WireError::TakeExceedsLimit {
            requested: 21,
            max: 20
        }))
    ));
    // A default above the maximum counts as the maximum.
    let wide = WireLimits {
        default_take: 1_000,
        max_take: 20,
    };
    assert_eq!(count(json!({}), wide).unwrap(), 20);
    assert_eq!(count(json!({"skip": 30}), wide).unwrap(), 10);

    // A keyset page without `take` receives the same default.
    let request =
        WireQuery::try_from(json!({"page": true, "order_by": [{"field": "id"}]})).unwrap();
    let question = Permit::unrestricted()
        .answers(limits)
        .compile(&request)
        .unwrap();
    let page = page(all.ask(&question).unwrap());
    assert_eq!(page.items.len(), 5);
    assert!(page.has_more);
}

#[test]
fn an_error_message_escapes_and_shortens_request_text() {
    let limits = WireLimits::default();
    let refusal = |request: Value| {
        Permit::<Line>::unrestricted()
            .answers(limits)
            .compile(&WireQuery::try_from(request).unwrap())
            .err()
            .unwrap()
    };
    // Control characters cannot start a line or drive a terminal from a log.
    let forged = "id\nINFO forged\u{1b}[31m";
    let unknown = refusal(json!({"filter": {"field": forged, "op": "eq", "value": 1}}));
    assert_eq!(
        unknown.to_string(),
        r"unknown field `id\nINFO forged\u{1b}[31m`"
    );
    // The error value itself still holds the field as sent.
    assert_eq!(unknown, WireError::UnknownField(forged.into()));

    // Long text is cut, whether it is a field name or a refused value.
    let long_field =
        refusal(json!({"filter": {"field": "x".repeat(5_000), "op": "eq", "value": 1}}))
            .to_string();
    assert!(
        long_field.chars().count() < 200 && long_field.ends_with("…`"),
        "{long_field}"
    );
    let long_value =
        refusal(json!({"filter": {"field": "id", "op": "eq", "value": "y".repeat(5_000)}}))
            .to_string();
    assert!(
        long_value.chars().count() < 250 && long_value.ends_with('…'),
        "{long_value}"
    );
}

#[test]
fn analytical_wire_terminals_distinct_aggregate_group_by_and_mcp_output_schema() {
    let mk = |id, tenant_id, title: &str, priority, state| Ticket {
        id,
        tenant_id,
        title: title.into(),
        priority,
        state,
        secret_token: "top-secret".into(),
        customer_email: "alice@example.com".into(),
        note: None,
        meta: Meta {
            region: "us".into(),
        },
    };
    let rows = vec![
        mk(1, 42, "Login failure", 10, TicketState::Open),
        mk(2, 42, "CSV export", 20, TicketState::Closed),
        mk(3, 42, "Billing check", 30, TicketState::Open),
        mk(4, 99, "Other tenant", 99, TicketState::Open),
    ];
    let permit = support_permit();
    let limits = WireLimits::default();

    // 1. istarts_with & iends_with under Permit row scope (tenant_id == 42).
    let q_sw = WireQuery::try_from(json!({
        "filter": {"field": "title", "op": "istarts_with", "value": "login"},
        "terminal": "count"
    }))
    .unwrap();
    assert_eq!(
        rows.ask(&permit.answers(limits).compile(&q_sw).unwrap())
            .unwrap(),
        WireResponse::Count(1)
    );

    let q_ew = WireQuery::try_from(json!({
        "filter": {"field": "title", "op": "iends_with", "value": "EXPORT"},
        "terminal": "exists"
    }))
    .unwrap();
    assert_eq!(
        rows.ask(&permit.answers(limits).compile(&q_ew).unwrap())
            .unwrap(),
        WireResponse::Exists(true)
    );

    // 2. distinct projection under Permit.
    let q_dist = WireQuery::try_from(json!({
        "select": ["state"],
        "distinct": true
    }))
    .unwrap();
    let WireResponse::Rows(mut dist_rows) = rows
        .ask(&permit.answers(limits).compile(&q_dist).unwrap())
        .unwrap()
    else {
        panic!("expected Rows");
    };
    dist_rows.sort_by_key(|v| v["state"].as_str().unwrap().to_owned());
    assert_eq!(
        dist_rows,
        vec![json!({"state": "Closed"}), json!({"state": "Open"})]
    );

    // 3. aggregate under Permit row scope (tenant_id == 42 has priority 10, 20, 30 -> sum 60).
    let q_sum = WireQuery::try_from(json!({
        "aggregate": {
            "n": {"op": "count"},
            "total": {"op": "sum", "field": "priority"},
            "hi": {"op": "max", "field": "priority"}
        }
    }))
    .unwrap();
    let WireResponse::Summary(summary) = rows
        .ask(&permit.answers(limits).compile(&q_sum).unwrap())
        .unwrap()
    else {
        panic!("expected Summary");
    };
    assert_eq!(summary["n"], json!(3));
    assert_eq!(summary["total"], json!(60));
    assert_eq!(summary["hi"], json!(30));

    // The same measures become per-state answers when the caller adds keys.
    let mut q_grp = q_sum.clone();
    q_grp.group_by = Some(vec!["state".into()]);
    q_grp.order_by.push(WireSort {
        field: "total".into(),
        dir: WireSortDir::Desc,
    });
    let WireResponse::Groups(groups) = rows
        .ask(&permit.answers(limits).compile(&q_grp).unwrap())
        .unwrap()
    else {
        panic!("expected Groups");
    };
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0]["state"], json!("Open"));
    assert_eq!(groups[0]["total"], json!(40));
    assert_eq!(groups[1]["state"], json!("Closed"));
    assert_eq!(groups[1]["total"], json!(20));

    let mut duplicate = q_grp.clone();
    duplicate.order_by.push(duplicate.order_by[0].clone());
    assert!(matches!(
        permit.answers(limits).compile(&duplicate),
        Err(WireError::DuplicateSort(field)) if field == "total"
    ));

    // 5. Unpermitted column AND veiled column in group_by are denied.
    for col in ["secret_token", "customer_email"] {
        let q_denied = WireQuery::try_from(json!({
            "group_by": [col],
            "aggregate": {"n": {"op": "count"}}
        }))
        .unwrap();
        assert!(matches!(
            permit.answers(limits).compile(&q_denied),
            Err(WireError::AccessDenied(_))
        ));
    }

    // 6. MCP descriptor includes operator-discriminated filter branches and outputSchema.
    let tool = permit
        .answers(WireLimits {
            max_take: 50,
            ..Default::default()
        })
        .describe_tool("tickets");
    assert!(tool.get("outputSchema").is_some());
    assert!(tool["inputSchema"]["properties"].get("group_by").is_some());
    assert!(tool["inputSchema"]["properties"].get("aggregate").is_some());
    assert!(tool["inputSchema"]["properties"].get("terminal").is_some());
    assert!(tool["inputSchema"]["properties"].get("distinct").is_some());
}

#[test]
fn renamed_queryable_enum_flows_through_wire_schema_filters_and_output() {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Queryable)]
    #[linqr(rename_all = "snake_case")]
    enum LinkState {
        #[linqr(rename = "usb-c")]
        UsbC,
        Up,
        Down,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Queryable)]
    struct Nic {
        id: u64,
        state: LinkState,
    }

    let schema = Permit::<Nic>::unrestricted().schema();
    assert_eq!(
        schema["properties"]["state"]["enum"],
        json!(["usb-c", "up", "down"])
    );

    let rows = vec![
        Nic {
            id: 1,
            state: LinkState::Down,
        },
        Nic {
            id: 2,
            state: LinkState::UsbC,
        },
        Nic {
            id: 3,
            state: LinkState::Up,
        },
    ];
    let q = WireQuery::try_from(json!({
        "filter": { "field": "state", "op": "in", "value": ["usb-c", "up"] },
        "order_by": [{ "field": "state", "dir": "asc" }],
        "select": ["id", "state"]
    }))
    .unwrap();
    let out = items(
        rows.ask(
            &Permit::unrestricted()
                .answers(WireLimits::default())
                .compile(&q)
                .unwrap(),
        )
        .unwrap(),
    );
    // Declaration order: UsbC (ord 0, "usb-c") before Up (ord 1, "up") — NOT alphabetical!
    assert_eq!(
        out,
        vec![
            json!({ "id": 2, "state": "usb-c" }),
            json!({ "id": 3, "state": "up" }),
        ]
    );

    // Rust identifier is rejected when renamed.
    let bad = WireQuery::try_from(json!({
        "filter": { "field": "state", "op": "eq", "value": "UsbC" }
    }))
    .unwrap();
    assert!(matches!(
        Permit::<Nic>::unrestricted()
            .answers(WireLimits::default())
            .compile(&bad),
        Err(WireError::TypeMismatch { .. })
    ));
}

#[test]
fn veiled_columns_are_rejected_in_aggregate_distinct_and_group_by_without_spurious_explain_access()
{
    use std::sync::{Arc, Mutex};

    struct AuditGuard {
        events: Arc<Mutex<Vec<(String, ColumnUsage)>>>,
    }

    impl GuardContributor<()> for AuditGuard {
        fn check_column(&self, col: &ColumnDef, usage: ColumnUsage, _: &()) -> AccessDecision {
            // Deny `Explain` on `state`, while allowing Filter/Sort/Project.
            if col.path == ["state"] && usage == ColumnUsage::Explain {
                return AccessDecision::Deny("no explain".into());
            }
            if col.path == ["customer_email"] {
                return AccessDecision::Permit;
            }
            AccessDecision::Abstain
        }

        fn veil(&self, col: &ColumnDef, _: &()) -> Option<linqr::guard::Veil<()>> {
            if col.path == ["customer_email"] {
                Some(|_, _| "[MASKED]".into())
            } else {
                None
            }
        }

        fn on_access(&self, col: &ColumnDef, usage: ColumnUsage, _: &()) {
            self.events
                .lock()
                .unwrap()
                .push((col.path.join("."), usage));
        }
    }

    let events = Arc::new(Mutex::new(Vec::new()));
    let permit = Permit::new(
        Ticket::rule(|t| t.tenant_id == 42),
        Guard::allow_unclassified().with(AuditGuard {
            events: Arc::clone(&events),
        }),
        (),
    );
    let rows = vec![
        Ticket {
            id: 1,
            tenant_id: 42,
            title: "Alpha".into(),
            priority: 10,
            state: TicketState::Open,
            secret_token: "s1".into(),
            customer_email: "alice@example.com".into(),
            note: None,
            meta: Meta {
                region: "us".into(),
            },
        },
        Ticket {
            id: 2,
            tenant_id: 42,
            title: "Beta".into(),
            priority: 20,
            state: TicketState::Closed,
            secret_token: "s2".into(),
            customer_email: "bob@example.com".into(),
            note: None,
            meta: Meta {
                region: "eu".into(),
            },
        },
    ];
    let limits = WireLimits::default();

    // 1. `group_by: ["state"]` succeeds even though `state` denies `Explain`, and never fires
    // spurious `on_access(ColumnUsage::Explain)` callbacks.
    let grp = WireQuery::try_from(json!({
        "group_by": ["state"],
        "aggregate": { "n": { "op": "count" } }
    }))
    .unwrap();
    let WireResponse::Groups(groups) = rows
        .ask(&permit.answers(limits).compile(&grp).unwrap())
        .unwrap()
    else {
        panic!("expected Groups");
    };
    assert_eq!(groups.len(), 2);
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|(_, u)| *u == ColumnUsage::Explain),
        "group_by must not probe Explain access"
    );

    // 2. `aggregate` on a veiled column is refused even when Filter + Project are permitted.
    let sum_leak = WireQuery::try_from(json!({
        "aggregate": { "leak": { "op": "min", "field": "customer_email" } }
    }))
    .unwrap();
    assert!(matches!(
        permit.answers(limits).compile(&sum_leak),
        Err(WireError::AccessDenied(_))
    ));

    // 3. `distinct` on a veiled column is refused.
    let dist_leak = WireQuery::try_from(json!({
        "select": ["customer_email"],
        "distinct": true
    }))
    .unwrap();
    assert!(matches!(
        permit.answers(limits).compile(&dist_leak),
        Err(WireError::AccessDenied(_))
    ));

    // 4. `distinct` honors `order_by` on selected columns and rejects unselected `order_by`.
    let dist_ordered = WireQuery::try_from(json!({
        "select": ["state"],
        "distinct": true,
        "order_by": [{ "field": "state", "dir": "desc" }]
    }))
    .unwrap();
    assert_eq!(
        items(
            rows.ask(&permit.answers(limits).compile(&dist_ordered).unwrap())
                .unwrap()
        ),
        vec![json!({ "state": "Closed" }), json!({ "state": "Open" })]
    );

    let dist_bad_sort = WireQuery::try_from(json!({
        "select": ["state"],
        "distinct": true,
        "order_by": [{ "field": "priority", "dir": "asc" }]
    }))
    .unwrap();
    assert!(matches!(
        permit.answers(limits).compile(&dist_bad_sort),
        Err(WireError::TypeMismatch { .. })
    ));

    // 5. MCP descriptor omits veiled `customer_email` from `group_by` and aggregate field enums.
    let tool = permit
        .answers(WireLimits {
            max_take: 50,
            ..Default::default()
        })
        .describe_tool("t");
    let group_enum = tool["inputSchema"]["properties"]["group_by"]["items"]["enum"]
        .as_array()
        .unwrap();
    assert!(!group_enum.contains(&json!("customer_email")));
}

#[test]
fn vector_columns_schema_filter_and_presentation() {
    #[derive(Queryable, Clone)]
    struct VecRow {
        id: u64,
        embedding: linqr::Vector<3>,
        backup: Option<linqr::Vector<3>>,
    }

    let schema = Permit::<VecRow>::unrestricted().schema();
    assert_eq!(
        schema["properties"]["embedding"],
        json!({
            "type": "array",
            "items": { "type": "number" },
            "minItems": 3,
            "maxItems": 3,
            "x-linqr-usages": ["filter", "sort", "project"]
        })
    );
    assert_eq!(
        schema["properties"]["backup"],
        json!({
            "type": ["array", "null"],
            "items": { "type": "number" },
            "minItems": 3,
            "maxItems": 3,
            "x-linqr-usages": ["filter", "sort", "project"]
        })
    );

    let answers = Permit::<VecRow>::unrestricted().answers(WireLimits::default());
    let tool = answers.describe_tool("vectors");
    let input = &tool["inputSchema"];
    assert_eq!(
        input["x-linqr-entity"]["properties"]["embedding"]["x-linqr-usages"],
        json!(["filter", "project"])
    );
    assert!(
        input["properties"]["group_by"]["items"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("embedding"))
    );
    assert!(answers.json(json!({"group_by":["embedding"]})).is_ok());
    assert!(
        answers
            .json(json!({"order_by":[{"field":"embedding"}]}))
            .is_err()
    );

    let rows = vec![
        VecRow {
            id: 1,
            embedding: linqr::Vector::new([1.0, 0.0, 0.0]),
            backup: None,
        },
        VecRow {
            id: 2,
            embedding: linqr::Vector::new([0.0, 2.0, -1.5]),
            backup: Some(linqr::Vector::new([1.0, 0.0, 0.0])),
        },
    ];
    let limits = WireLimits::default();

    // `-0.0` normalizes to `0.0` and matches `Vector::new([1.0, 0.0, 0.0])`.
    let q_eq = WireQuery::try_from(json!({
        "filter": { "field": "embedding", "op": "eq", "value": [1.0, -0.0, 0.0] },
        "order_by": [{ "field": "id", "dir": "asc" }]
    }))
    .unwrap();
    assert_eq!(
        items(
            rows.ask(
                &Permit::unrestricted()
                    .answers(limits)
                    .compile(&q_eq)
                    .unwrap()
            )
            .unwrap()
        ),
        vec![json!({ "id": 1, "embedding": [1.0, 0.0, 0.0], "backup": null })]
    );

    // Optional vector equality.
    let q_opt = WireQuery::try_from(json!({
        "filter": { "field": "backup", "op": "eq", "value": [1.0, 0.0, 0.0] },
        "select": ["id", "backup"]
    }))
    .unwrap();
    assert_eq!(
        items(
            rows.ask(
                &Permit::unrestricted()
                    .answers(limits)
                    .compile(&q_opt)
                    .unwrap()
            )
            .unwrap()
        ),
        vec![json!({ "id": 2, "backup": [1.0, 0.0, 0.0] })]
    );

    // Wrong vector length is rejected.
    let q_dim = WireQuery::try_from(json!({
        "filter": { "field": "embedding", "op": "eq", "value": [1.0, 0.0] }
    }))
    .unwrap();
    assert!(matches!(
        Permit::<VecRow>::unrestricted()
            .answers(limits)
            .compile(&q_dim),
        Err(WireError::ValueOutOfRange { .. })
    ));

    // Ordered comparison and sorting on vectors are rejected.
    let q_ord = WireQuery::try_from(json!({
        "filter": { "field": "embedding", "op": "gt", "value": [1.0, 0.0, 0.0] }
    }))
    .unwrap();
    assert!(matches!(
        Permit::<VecRow>::unrestricted()
            .answers(limits)
            .compile(&q_ord),
        Err(WireError::TypeMismatch { .. })
    ));

    let q_sort = WireQuery::try_from(json!({
        "order_by": [{ "field": "embedding", "dir": "asc" }]
    }))
    .unwrap();
    assert!(matches!(
        Permit::<VecRow>::unrestricted()
            .answers(limits)
            .compile(&q_sort),
        Err(WireError::TypeMismatch { .. })
    ));
}

#[test]
fn m0_exhaustive_delivery_validation_never_drops_a_field() {
    use linqr_wire::WireDelivery;

    #[derive(Queryable, Clone)]
    struct Item {
        #[linqr(key)]
        id: u64,
        open: bool,
        points: i64,
        owner: String,
    }

    let rows = vec![
        Item {
            id: 42,
            open: true,
            points: 8,
            owner: "ada".into(),
        },
        Item {
            id: 43,
            open: true,
            points: 13,
            owner: "grace".into(),
        },
    ];
    let limits = WireLimits::default();

    // 1. A count request sent to row or seek or keyed delivery must be refused, never returning rows.
    let count_q = WireQuery::try_from(json!({
        "filter": { "field": "open", "op": "eq", "value": true },
        "terminal": "count"
    }))
    .unwrap();
    // And on `ask`, the exact same request returns `WireResponse::Count(2)`.
    assert_eq!(
        rows.ask(
            &Permit::unrestricted()
                .answers(limits)
                .compile(&count_q)
                .unwrap()
        )
        .unwrap(),
        WireResponse::Count(2)
    );

    // 2. Table-driven refusal of every ignored field on `terminal: count` and `aggregate` under `Answer`.
    let bad_count_cases: &[(&str, Value)] = &[
        (
            "order_by",
            json!({ "terminal": "count", "order_by": [{ "field": "id", "dir": "asc" }] }),
        ),
        ("select", json!({ "terminal": "count", "select": ["id"] })),
        ("distinct", json!({ "terminal": "count", "distinct": true })),
        ("skip", json!({ "terminal": "count", "skip": 1 })),
        ("take", json!({ "terminal": "count", "take": 1 })),
        ("cursor", json!({ "terminal": "count", "cursor": "abc" })),
    ];
    for (op, raw) in bad_count_cases {
        let q = WireQuery::try_from(raw.clone()).unwrap();
        assert!(
            matches!(
                Permit::<Item>::unrestricted().answers(limits).compile(&q),
                Err(WireError::UnsupportedOperation {
                    operation,
                    delivery: WireDelivery::Answer,
                    ..
                }) if operation == *op
            ),
            "expected UnsupportedOperation({op}) for count with {raw}"
        );
    }

    let bad_group_cases: &[(&str, Value)] = &[
        (
            "select",
            json!({ "group_by": ["owner"], "select": ["owner"] }),
        ),
        (
            "distinct",
            json!({ "group_by": ["owner"], "distinct": true }),
        ),
        ("cursor", json!({ "group_by": ["owner"], "cursor": "abc" })),
    ];
    for (op, raw) in bad_group_cases {
        let q = WireQuery::try_from(raw.clone()).unwrap();
        assert!(
            matches!(
                Permit::<Item>::unrestricted().answers(limits).compile(&q),
                Err(WireError::UnsupportedOperation {
                    operation,
                    delivery: WireDelivery::Answer,
                    ..
                }) if operation == *op
            ),
            "expected UnsupportedOperation({op}) for group_by with {raw}"
        );
    }

    for mut raw in [
        json!({"aggregate": {"n": {"op": "count"}}}),
        json!({"group_by": ["owner"]}),
    ] {
        raw["terminal"] = json!("count");
        let query = WireQuery::try_from(raw).unwrap();
        assert!(matches!(
            Permit::<Item>::unrestricted()
                .answers(limits)
                .compile(&query),
            Err(WireError::TypeMismatch { .. })
        ));
    }

    // 3. Table-driven refusal of every non-keyed field under `KeyedSnapshot`.
    let bad_keyed_cases: &[(&str, Value)] = &[
        (
            "order_by",
            json!({ "order_by": [{ "field": "id", "dir": "asc" }] }),
        ),
        ("distinct", json!({ "distinct": true })),
        ("terminal", json!({ "terminal": "exists" })),
        ("group_by", json!({ "group_by": ["owner"] })),
        (
            "aggregate",
            json!({ "aggregate": { "n": { "op": "count" } } }),
        ),
        ("skip", json!({ "skip": 1 })),
        ("take", json!({ "take": 1 })),
        ("page", json!({ "page": true })),
        ("cursor", json!({ "cursor": "abc" })),
    ];
    for (op, raw) in bad_keyed_cases {
        let q = WireQuery::try_from(raw.clone()).unwrap();
        assert!(
            matches!(q.compile::<Item>(), Err(WireError::UnsupportedOperation {
            operation, delivery: WireDelivery::Rule
        }) if operation == *op)
        );
        assert!(
            matches!(
                Permit::<Item>::unrestricted().answers(AllOrError { max_rows: 16 }).compile(&q),
                Err(WireError::UnsupportedOperation {
                    operation,
                    delivery: WireDelivery::KeyedSnapshot,
                    ..
                }) if operation == *op
            ),
            "expected UnsupportedOperation({op}) for KeyedSnapshot with {raw}"
        );
    }

    // 4. Discovery agrees with keyed execution: only `filter` and `select` are advertised.
    let desc = Permit::<Item>::unrestricted()
        .answers(AllOrError { max_rows: 64 })
        .describe_tool("watch_items");
    let props = desc["inputSchema"]["properties"].as_object().unwrap();
    assert_eq!(props.len(), 2);
    assert!(props.contains_key("filter"));
    assert!(props.contains_key("select"));
    assert_eq!(desc["inputSchema"]["x-linqr-key-fields"], json!(["id"]));
    assert_eq!(desc["inputSchema"]["x-linqr-max-rows"], json!(64));
    assert!(
        desc["inputSchema"]["description"]
            .as_str()
            .unwrap()
            .contains("If more than 64 match, the entire read fails.")
    );
}

#[test]
fn m1_reusable_prepared_answer_and_keyed_selection_enforce_current_authority_and_overflow() {
    use linqr::ir::Scalar;

    #[derive(Queryable, Clone)]
    struct Ticket {
        #[linqr(key)]
        tenant_id: u64,
        #[linqr(key)]
        id: u64,
        open: bool,
        points: i64,
        assignee: String,
    }

    struct VeilColumn(&'static str);
    impl GuardContributor<()> for VeilColumn {
        fn check_column(&self, _: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
            AccessDecision::Abstain
        }
        fn veil(&self, col: &ColumnDef, _: &()) -> Option<linqr::guard::Veil<()>> {
            (col.path == [self.0]).then_some(|_, _| "***".into())
        }
    }

    struct DenyColumn(&'static str);
    impl GuardContributor<()> for DenyColumn {
        fn check_column(&self, col: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
            if col.path == [self.0] {
                AccessDecision::Deny("revoked".into())
            } else {
                AccessDecision::Abstain
            }
        }
    }

    let snap_a = vec![
        Ticket {
            tenant_id: 1,
            id: 42,
            open: true,
            points: 8,
            assignee: "ada".into(),
        },
        Ticket {
            tenant_id: 1,
            id: 43,
            open: true,
            points: 13,
            assignee: "grace".into(),
        },
        Ticket {
            tenant_id: 2,
            id: 99,
            open: true,
            points: 21,
            assignee: "linus".into(),
        },
    ];
    let snap_b = vec![
        Ticket {
            tenant_id: 1,
            id: 41,
            open: true,
            points: 9,
            assignee: "ada".into(),
        },
        Ticket {
            tenant_id: 1,
            id: 43,
            open: true,
            points: 21,
            assignee: "grace".into(),
        },
        Ticket {
            tenant_id: 1,
            id: 44,
            open: true,
            points: 10,
            assignee: "ken".into(),
        },
    ];
    let limits = WireLimits::default();

    // 1. Compile a `PreparedAnswer` ONCE and run across different snapshots, tenants, and narrower grants.
    let sum_q = WireQuery::try_from(json!({
        "filter": { "field": "open", "op": "eq", "value": true },
        "aggregate": { "total": { "op": "sum", "field": "points" } }
    }))
    .unwrap();
    let prepared_sum = Permit::<Ticket>::unrestricted()
        .answers(limits)
        .compile(&sum_q)
        .unwrap();
    let tenant1 = Permit::from(Ticket::rule(|t| t.tenant_id == 1));
    let tenant2 = Permit::from(Ticket::rule(|t| t.tenant_id == 2));

    assert_eq!(
        (&snap_a).under(&tenant1).ask(&prepared_sum).unwrap(),
        WireResponse::Summary(serde_json::from_value(json!({ "total": 21 })).unwrap())
    );
    assert_eq!(
        (&snap_a).under(&tenant2).ask(&prepared_sum).unwrap(),
        WireResponse::Summary(serde_json::from_value(json!({ "total": 21 })).unwrap())
    );
    assert_eq!(
        (&snap_b).under(&tenant1).ask(&prepared_sum).unwrap(),
        WireResponse::Summary(serde_json::from_value(json!({ "total": 40 })).unwrap())
    );

    // Newly added veil on `points` at bind/run time must refuse reuse of the compiled summary.
    let veil_points = Guard::allow_unclassified().with(VeilColumn("points"));
    assert!(matches!(
        (&snap_a).under(&veil_points.on(&())).ask(&prepared_sum),
        Err(WireExecError::Wire(WireError::AccessDenied(d))) if d.field == "points"
    ));

    // 2. Compile a `KeyedSelection` ONCE (`max_rows = 2`): composite key `(tenant_id, id)`.
    let keyed_q = WireQuery::try_from(json!({
        "filter": { "field": "points", "op": "ge", "value": 8 },
        "select": ["id", "points", "tenant_id"]
    }))
    .unwrap();
    let keyed = Permit::<Ticket>::unrestricted()
        .answers(AllOrError { max_rows: 2 })
        .compile(&keyed_q)
        .unwrap();

    // Exact 2 rows for tenant 1 succeeds, preserving declared `HasKey` order `(tenant_id, id)`.
    let got_a = (&snap_a).under(&tenant1).ask(&keyed).unwrap();
    assert_eq!(
        &got_a[..],
        vec![
            (
                vec![Scalar::U64(1), Scalar::U64(42)],
                json!({ "id": 42, "points": 8, "tenant_id": 1 })
            ),
            (
                vec![Scalar::U64(1), Scalar::U64(43)],
                json!({ "id": 43, "points": 13, "tenant_id": 1 })
            ),
        ]
    );

    // 3 matching rows in `snap_b` exceeds `max_rows = 2` -> refuses with `SnapshotCapacityExceeded`
    // instead of returning a truncated 2-row snapshot!
    assert!(matches!(
        (&snap_b).under(&tenant1).ask(&keyed),
        Err(WireExecError::Wire(WireError::SnapshotCapacityExceeded {
            max_rows: 2
        }))
    ));

    // Missing a composite key column in explicit `select` is refused (never silently injected).
    let missing_key = WireQuery::try_from(json!({
        "select": ["id", "points"]
    }))
    .unwrap();
    assert!(matches!(
        Permit::<Ticket>::unrestricted().answers(AllOrError { max_rows: 16 }).compile(&missing_key),
        Err(WireError::MissingKeyColumn { ref field, .. }) if field == "tenant_id"
    ));

    // Bind source authority once for both acquisition paths. Hidden columns
    // disappear from implicit output and veiled changes compare equal.
    let narrower = Permit::new(
        Ticket::rule(|t| t.tenant_id == 1),
        Guard::allow_unclassified()
            .with(DenyColumn("open"))
            .with(VeilColumn("assignee")),
        (),
    );
    let all = Permit::<Ticket>::unrestricted()
        .answers(AllOrError { max_rows: 4 })
        .compile(&WireQuery::default())
        .unwrap();
    let expected = snap_a.under(&narrower).ask(&all).unwrap();
    let queue = all.under(&narrower).unwrap();
    assert_eq!(&snap_a.ask(&queue).unwrap()[..], &expected[..]);
    assert_eq!(
        queue.present(&snap_a[0]).unwrap().as_ref(),
        expected.first()
    );
    assert_eq!(queue.present(&snap_a[2]).unwrap(), None);
    assert!(!queue.columns().iter().any(|c| c.path == ["open"]));
    let mut edited = Ticket {
        assignee: "new".into(),
        open: false,
        ..snap_a[0].clone()
    };
    assert_eq!(queue.change(Some(&snap_a[0]), Some(&edited)).unwrap(), None);
    edited.id = 44;
    assert!(
        matches!(queue.change(Some(&snap_a[0]), Some(&edited)).unwrap(),
        Some(Delta::Modified { before, after })
            if before == expected[0] && after.0 == [Scalar::U64(1), Scalar::U64(44)]
                && after.1["assignee"] == "***")
    );
    assert!(matches!(
        queue.change(Some(&edited), None).unwrap(),
        Some(Delta::Exited(_))
    ));

    // Revoking or veiling a key column dynamically at bind time refuses immediately.
    let deny_id = Guard::allow_unclassified().with(DenyColumn("id"));
    assert!(matches!(
        (&snap_a).under(&deny_id.on(&())).ask(&keyed),
        Err(WireExecError::Wire(WireError::AccessDenied(d))) if d.field == "id"
    ));
    let veil_id = Guard::allow_unclassified().with(VeilColumn("id"));
    assert!(matches!(
        (&snap_a).under(&veil_id.on(&())).ask(&keyed),
        Err(WireExecError::Wire(WireError::MissingKeyColumn { ref field, .. })) if field == "id"
    ));
    assert!(matches!(keyed.under(&Permit::from_guard(veil_id, ())),
        Err(WireError::MissingKeyColumn { ref field, .. }) if field == "id"));
}

#[cfg(feature = "router")]
#[test]
fn router_and_full_refresh_apply_source_scope_before_compiled_scope() {
    use linqr::router::Router;

    #[derive(Queryable)]
    struct Reading {
        #[linqr(key)]
        id: i64,
        divisor: i64,
    }

    let rows = vec![Reading { id: 2, divisor: 0 }];
    let visible = Permit::from(Reading::rule(|r| r.id == 1));
    let fallible = Permit::from(Reading::rule(|r| 100 / r.divisor > 0));
    for (source, compiled, expect_error) in
        [(&visible, &fallible, false), (&fallible, &visible, true)]
    {
        let selection = compiled
            .answers(AllOrError { max_rows: 4 })
            .compile(&WireQuery::default())
            .unwrap();
        let full = rows.under(source).ask(&selection);
        let mut router = Router::new();
        let selection = selection.under(source).unwrap();
        assert_eq!(selection.present(&rows[0]).is_err(), expect_error);
        assert_eq!(
            selection.change(None, Some(&rows[0])).is_err(),
            expect_error
        );
        selection.subscribe(&mut router).unwrap();
        let routed = router.route(&rows[0]);
        let inserted = router.route_cdc(None, Some(&rows[0]));
        if expect_error {
            assert!(matches!(
                full,
                Err(WireExecError::Source(EvalError::DivisionByZero))
            ));
            assert!(matches!(routed, Err(EvalError::DivisionByZero)));
            assert!(matches!(inserted, Err(EvalError::DivisionByZero)));
        } else {
            assert!(full.unwrap().is_empty());
            assert!(routed.unwrap().is_empty());
            assert!(inserted.unwrap().is_empty());
        }
    }
}

#[test]
fn every_terminal_rechecks_authority_before_provider_reads() {
    use linqr::exec::SyncAdapter;
    use linqr::ir::LogicalPlan;
    use linqr::query::{Executor, Fetch, LinqSource};
    use linqr::question::{Measures, Question};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Queryable, Clone)]
    struct Metric {
        #[linqr(key)]
        id: u64,
        tenant: u64,
        grp: i64,
        n: i64,
    }

    /// Instrumented provider counting every execution call at the provider boundary.
    #[derive(Clone)]
    struct CountingSource {
        rows: Vec<Metric>,
        reads: Arc<AtomicUsize>,
    }

    impl CountingSource {
        fn new(rows: Vec<Metric>) -> (Self, Arc<AtomicUsize>) {
            let reads = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    rows,
                    reads: reads.clone(),
                },
                reads,
            )
        }
    }

    impl LinqSource for CountingSource {
        type Entity = Metric;
        type Family = SyncAdapter;
    }

    impl Executor for CountingSource {
        type Error = linqr::EvalError;

        fn exec_fetch<Out: linqr::FromRow>(
            &self,
            plan: &LogicalPlan<Metric>,
            fetch: Fetch,
        ) -> Result<Vec<Out>, linqr::EvalError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            (&self.rows).exec_fetch(plan, fetch)
        }

        fn exec_count(&self, plan: &LogicalPlan<Metric>) -> Result<usize, linqr::EvalError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            (&self.rows).exec_count(plan)
        }

        fn exec_aggregate<Out: linqr::FromRow>(
            &self,
            question: &Question<Metric, Measures<Out>>,
        ) -> Result<Out, linqr::EvalError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            (&self.rows).exec_aggregate(question)
        }
    }

    #[derive(Clone)]
    struct ScopedCounting {
        inner: CountingSource,
        scope: linqr::Rule<Metric>,
    }

    impl LinqSource for ScopedCounting {
        type Entity = Metric;
        type Family = SyncAdapter;
    }

    impl linqr::ScopeExt for CountingSource {
        type Scoped = ScopedCounting;
        fn seal(self, filter: &linqr::Rule<Metric>) -> Self::Scoped {
            ScopedCounting {
                inner: self,
                scope: filter.clone(),
            }
        }
    }

    impl linqr::ScopeExt for ScopedCounting {
        type Scoped = Self;
        fn seal(self, filter: &linqr::Rule<Metric>) -> Self::Scoped {
            linqr::scoped::NarrowScope::narrow(self, filter)
        }
    }

    impl linqr::scoped::NarrowScope for ScopedCounting {
        type Entity = Metric;
        type OwnedSource = Self;
        fn narrow(mut self, filter: &linqr::Rule<Metric>) -> Self {
            self.scope = self.scope.then(filter);
            self
        }
        fn into_owned_source(self) -> Self {
            self
        }
    }

    impl Executor for ScopedCounting {
        type Error = linqr::EvalError;

        fn exec_fetch<Out: linqr::FromRow>(
            &self,
            plan: &LogicalPlan<Metric>,
            fetch: Fetch,
        ) -> Result<Vec<Out>, linqr::EvalError> {
            self.inner.reads.fetch_add(1, Ordering::SeqCst);
            let scoped = (&self.inner.rows).under(&self.scope);
            (&scoped).exec_fetch(plan, fetch)
        }

        fn exec_count(&self, plan: &LogicalPlan<Metric>) -> Result<usize, linqr::EvalError> {
            self.inner.reads.fetch_add(1, Ordering::SeqCst);
            let scoped = (&self.inner.rows).under(&self.scope);
            (&scoped).exec_count(plan)
        }

        fn exec_aggregate<Out: linqr::FromRow>(
            &self,
            question: &Question<Metric, Measures<Out>>,
        ) -> Result<Out, linqr::EvalError> {
            self.inner.reads.fetch_add(1, Ordering::SeqCst);
            let scoped = (&self.inner.rows).under(&self.scope);
            (&scoped).exec_aggregate(question)
        }
    }

    struct DenyUsage(&'static str, ColumnUsage);
    impl GuardContributor<()> for DenyUsage {
        fn check_column(&self, col: &ColumnDef, usage: ColumnUsage, _: &()) -> AccessDecision {
            if col.path == [self.0] && usage == self.1 {
                AccessDecision::Deny("usage denied".into())
            } else {
                AccessDecision::Abstain
            }
        }
    }

    struct VeilCol(&'static str);
    impl GuardContributor<()> for VeilCol {
        fn check_column(&self, _: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
            AccessDecision::Abstain
        }
        fn veil(&self, col: &ColumnDef, _: &()) -> Option<linqr::guard::Veil<()>> {
            (col.path == [self.0]).then_some(|_, _| "***".into())
        }
    }

    struct AllowAndVeilCol(&'static str);
    impl GuardContributor<()> for AllowAndVeilCol {
        fn check_column(&self, col: &ColumnDef, usage: ColumnUsage, _: &()) -> AccessDecision {
            if col.path == [self.0] && usage != ColumnUsage::Explain {
                AccessDecision::Permit
            } else {
                AccessDecision::Abstain
            }
        }
        fn veil(&self, col: &ColumnDef, _: &()) -> Option<linqr::guard::Veil<()>> {
            (col.path == [self.0]).then_some(|_, _| "***".into())
        }
    }

    impl linqr::scoped::OneShotSource for ScopedCounting {}

    let seed = vec![
        Metric {
            id: 1,
            tenant: 1,
            grp: 10,
            n: 5,
        },
        Metric {
            id: 2,
            tenant: 1,
            grp: 10,
            n: 15,
        },
        Metric {
            id: 3,
            tenant: 1,
            grp: 20,
            n: 30,
        },
        Metric {
            id: 4,
            tenant: 2,
            grp: 10,
            n: 100,
        },
    ];
    let limits = WireLimits::default();

    // Denial at either boundary must precede the first provider read.
    let assert_access = |raw: Value,
                         guard: Option<&Guard<()>>,
                         permit: Option<&Permit<'static, Metric>>,
                         expect_denied: Option<(&str, ColumnUsage)>| {
        let q = WireQuery::try_from(raw.clone()).unwrap();
        let (src, reads) = CountingSource::new(seed.clone());
        let result = permit
            .cloned()
            .unwrap_or_else(Permit::unrestricted)
            .answers(limits)
            .compile(&q)
            .map_err(WireExecError::Wire)
            .and_then(|question| match guard {
                Some(g) => src.under(&g.on(&())).ask(&question),
                None => src.ask(&question),
            });
        match expect_denied {
            Some((field, usage)) => {
                let Err(WireExecError::Wire(WireError::AccessDenied(d))) = result else {
                    panic!("expected denial for {raw}, got {result:?}")
                };
                assert_eq!((d.field.as_str(), d.usage), (field, usage), "{raw}");
                assert_eq!(reads.load(Ordering::SeqCst), 0);
            }
            None => {
                result.unwrap();
                assert_eq!(reads.load(Ordering::SeqCst), 1);
            }
        }
    };

    let sum_n = json!({ "aggregate": { "total": { "op": "sum", "field": "n" } } });
    let count_only = json!({ "aggregate": { "c": { "op": "count" } } });
    let group_with_agg = json!({
        "group_by": ["grp"],
        "aggregate": { "total": { "op": "sum", "field": "n" }, "c": { "op": "count" } },
        "order_by": [{ "field": "grp", "dir": "asc" }]
    });
    let distinct_explicit = json!({ "distinct": true, "select": ["grp", "n"] });
    let rows_explicit = json!({
        "filter": { "field": "grp", "op": "eq", "value": 10 },
        "order_by": [{ "field": "n", "dir": "asc" }],
        "select": ["id", "n"]
    });
    let count_filtered = json!({
        "filter": { "field": "n", "op": "ge", "value": 10 },
        "terminal": "count"
    });
    let exists_filtered = json!({
        "filter": { "field": "n", "op": "ge", "value": 10 },
        "terminal": "exists"
    });

    // 1. Allowed controls (no guard)
    for raw in [
        &sum_n,
        &count_only,
        &group_with_agg,
        &distinct_explicit,
        &rows_explicit,
        &count_filtered,
        &exists_filtered,
    ] {
        assert_access(raw.clone(), None, None, None);
    }

    // 2. Aggregate operand `n`: Filter denied, Project denied, Sort denied (allowed!), veiled
    let deny_filter_n = Guard::allow_unclassified().with(DenyUsage("n", ColumnUsage::Filter));
    let deny_project_n = Guard::allow_unclassified().with(DenyUsage("n", ColumnUsage::Project));
    let deny_sort_n = Guard::allow_unclassified().with(DenyUsage("n", ColumnUsage::Sort));
    let veil_n = Guard::allow_unclassified().with(VeilCol("n"));
    let allow_and_veil_n = Guard::allow_unclassified().with(AllowAndVeilCol("n"));

    assert_access(
        sum_n.clone(),
        Some(&deny_filter_n),
        None,
        Some(("n", ColumnUsage::Filter)),
    );
    assert_access(
        sum_n.clone(),
        Some(&deny_project_n),
        None,
        Some(("n", ColumnUsage::Project)),
    );
    assert_access(sum_n.clone(), Some(&deny_sort_n), None, None); // Sort is not needed for sum(n)
    assert_access(
        sum_n.clone(),
        Some(&veil_n),
        None,
        Some(("n", ColumnUsage::Filter)),
    );
    assert_access(
        sum_n.clone(),
        Some(&allow_and_veil_n),
        None,
        Some(("n", ColumnUsage::Project)),
    );

    // Fieldless count remains allowed even when `n` is denied/veiled.
    assert_access(count_only.clone(), Some(&deny_filter_n), None, None);
    assert_access(count_only.clone(), Some(&veil_n), None, None);
    assert_access(count_only.clone(), Some(&allow_and_veil_n), None, None);

    // 3. Group key `grp` vs grouped aggregate operand `n`, each usage denied independently + veils
    let deny_filter_grp = Guard::allow_unclassified().with(DenyUsage("grp", ColumnUsage::Filter));
    let deny_sort_grp = Guard::allow_unclassified().with(DenyUsage("grp", ColumnUsage::Sort));
    let deny_project_grp = Guard::allow_unclassified().with(DenyUsage("grp", ColumnUsage::Project));
    let veil_grp = Guard::allow_unclassified().with(VeilCol("grp"));
    let allow_and_veil_grp = Guard::allow_unclassified().with(AllowAndVeilCol("grp"));

    assert_access(
        group_with_agg.clone(),
        Some(&deny_filter_grp),
        None,
        Some(("grp", ColumnUsage::Filter)),
    );
    assert_access(
        group_with_agg.clone(),
        Some(&deny_sort_grp),
        None,
        Some(("grp", ColumnUsage::Sort)),
    );
    assert_access(
        group_with_agg.clone(),
        Some(&deny_project_grp),
        None,
        Some(("grp", ColumnUsage::Project)),
    );
    assert_access(
        group_with_agg.clone(),
        Some(&veil_grp),
        None,
        Some(("grp", ColumnUsage::Filter)),
    );
    assert_access(
        group_with_agg.clone(),
        Some(&allow_and_veil_grp),
        None,
        Some(("grp", ColumnUsage::Filter)),
    );

    // Grouped aggregate operand `n` (separate from key `grp`):
    assert_access(
        group_with_agg.clone(),
        Some(&deny_filter_n),
        None,
        Some(("n", ColumnUsage::Filter)),
    );
    assert_access(
        group_with_agg.clone(),
        Some(&deny_project_n),
        None,
        Some(("n", ColumnUsage::Project)),
    );
    assert_access(group_with_agg.clone(), Some(&deny_sort_n), None, None);
    assert_access(
        group_with_agg.clone(),
        Some(&veil_n),
        None,
        Some(("n", ColumnUsage::Filter)),
    );
    assert_access(
        group_with_agg.clone(),
        Some(&allow_and_veil_n),
        None,
        Some(("n", ColumnUsage::Project)),
    );

    // 4. Rows, Count, Exists, and Distinct parity
    assert_access(
        distinct_explicit.clone(),
        Some(&deny_project_n),
        None,
        Some(("n", ColumnUsage::Project)),
    );
    assert_access(
        distinct_explicit.clone(),
        Some(&veil_n),
        None,
        Some(("n", ColumnUsage::Filter)),
    );
    assert_access(
        distinct_explicit.clone(),
        Some(&allow_and_veil_n),
        None,
        Some(("n", ColumnUsage::Filter)),
    );
    assert_access(
        rows_explicit.clone(),
        Some(&deny_filter_grp),
        None,
        Some(("grp", ColumnUsage::Filter)),
    );
    assert_access(
        rows_explicit.clone(),
        Some(&deny_sort_n),
        None,
        Some(("n", ColumnUsage::Sort)),
    );
    assert_access(
        rows_explicit.clone(),
        Some(&deny_project_n),
        None,
        Some(("n", ColumnUsage::Project)),
    );
    assert_access(
        count_filtered.clone(),
        Some(&deny_filter_n),
        None,
        Some(("n", ColumnUsage::Filter)),
    );
    assert_access(
        exists_filtered.clone(),
        Some(&deny_filter_n),
        None,
        Some(("n", ColumnUsage::Filter)),
    );

    // 5. Permit-only, source-only, and combined (permit + source) restrictions
    let tenant1_permit = Permit::from(Metric::rule(|m| m.tenant == 1));
    let permit_deny_filter_n = Permit::from_guard(deny_filter_n.clone(), ());
    assert_access(
        sum_n.clone(),
        None,
        Some(&permit_deny_filter_n),
        Some(("n", ColumnUsage::Filter)),
    );
    assert_access(
        group_with_agg.clone(),
        Some(&deny_filter_n),
        Some(&tenant1_permit),
        Some(("n", ColumnUsage::Filter)),
    );
    assert_access(group_with_agg.clone(), None, Some(&tenant1_permit), None);

    // 6. Reuse ONE prepared answer across allowed -> denied -> allowed AND across changed row scopes!
    let prepared = Permit::<Metric>::unrestricted()
        .answers(limits)
        .compile(&WireQuery::try_from(group_with_agg.clone()).unwrap())
        .unwrap();
    let (src, reads) = CountingSource::new(seed.clone());
    let tenant2_permit = Permit::from(Metric::rule(|m| m.tenant == 2));

    let r1 = src.clone().under(&tenant1_permit).ask(&prepared).unwrap();
    assert_eq!(
        r1,
        WireResponse::Groups(vec![
            json!({ "grp": 10, "c": 2, "total": 20 }),
            json!({ "grp": 20, "c": 1, "total": 30 }),
        ])
    );
    assert_eq!(reads.load(Ordering::SeqCst), 1);

    // Denied source: zero provider reads.
    let r2 = src.clone().under(&deny_filter_n.on(&())).ask(&prepared);
    assert!(matches!(
        r2,
        Err(WireExecError::Wire(WireError::AccessDenied(d)))
            if d.field == "n" && d.usage == ColumnUsage::Filter
    ));
    assert_eq!(reads.load(Ordering::SeqCst), 1);

    // Allowed again with a different row scope (tenant 2): reads once and obeys tenant 2 scope.
    let r3 = src.clone().under(&tenant2_permit).ask(&prepared).unwrap();
    assert_eq!(
        r3,
        WireResponse::Groups(vec![json!({ "grp": 10, "c": 1, "total": 100 })])
    );
    assert_eq!(reads.load(Ordering::SeqCst), 2);

    // 7. Implicit projection behavior:
    //    - Ordinary `Rows` (`select: None`) late-binds and narrows out newly denied `n` (matches direct).
    //    - `distinct: true` with `select: None` fixes its deduplication keyset at prepare time and
    //      SAFELY REFUSES if a later source denies or veils a fixed column (never succeeds unauthorized).
    let implicit_rows = WireQuery::try_from(json!({})).unwrap();
    assert_access(json!({}), Some(&deny_project_n), None, None);
    let prep_implicit_rows = Permit::<Metric>::unrestricted()
        .answers(limits)
        .compile(&implicit_rows)
        .unwrap();
    let WireResponse::Rows(narrowed) = src
        .clone()
        .under(&deny_project_n.on(&()))
        .ask(&prep_implicit_rows)
        .unwrap()
    else {
        panic!("expected Rows");
    };
    assert!(
        narrowed
            .iter()
            .all(|row| row.get("n").is_none() && row.get("id").is_some())
    );

    let implicit_distinct = WireQuery::try_from(json!({ "distinct": true })).unwrap();
    let prep_implicit_distinct = Permit::<Metric>::unrestricted()
        .answers(limits)
        .compile(&implicit_distinct)
        .unwrap();
    let before_reads = reads.load(Ordering::SeqCst);
    assert!(matches!(
        src.clone().under(&deny_project_n.on(&())).ask(&prep_implicit_distinct),
        Err(WireExecError::Wire(WireError::AccessDenied(d)))
            if d.field == "n" && d.usage == ColumnUsage::Project
    ));
    assert!(matches!(
        src.clone().under(&veil_n.on(&())).ask(&prep_implicit_distinct),
        Err(WireExecError::Wire(WireError::AccessDenied(d)))
            if d.field == "n" && d.usage == ColumnUsage::Filter
    ));
    assert_eq!(reads.load(Ordering::SeqCst), before_reads);

    // A folded predicate still requires every original column before a read.
    let simplified_filters = [
        // `true || (n == 1)` simplifies to constant `true`.
        json!({ "or": [{ "and": [] }, { "field": "n", "op": "eq", "value": 1 }] }),
        // `false && (n == 1)` simplifies to constant `false`.
        json!({ "and": [{ "or": [] }, { "field": "n", "op": "eq", "value": 1 }] }),
        // Nested dead branch inside `not(false && (id == 1 || n > 0))`.
        json!({
            "not": {
                "and": [
                    { "or": [] },
                    { "or": [
                        { "field": "id", "op": "eq", "value": 1 },
                        { "field": "n", "op": "gt", "value": 0 }
                    ]}
                ]
            }
        }),
        // Ordinary unsimplified control referencing `n`.
        json!({ "field": "n", "op": "ge", "value": 0 }),
    ];

    for flt in simplified_filters {
        // Exercise each terminal with both a denial and an allowed control.
        for body in [
            json!({ "filter": flt, "select": ["id"] }),
            json!({ "filter": flt, "terminal": "count" }),
            json!({ "filter": flt, "terminal": "exists" }),
            json!({ "filter": flt, "page": true, "order_by": [{"field":"id"}], "select":["id"] }),
            json!({ "filter": flt, "aggregate": { "c": { "op": "count" } } }),
            json!({ "filter": flt, "group_by": ["id"], "order_by": [{ "field": "id", "dir": "asc" }] }),
        ] {
            assert_access(
                body.clone(),
                Some(&deny_filter_n),
                None,
                Some(("n", ColumnUsage::Filter)),
            );
            assert_access(body, None, None, None);
        }

        // KeyedSelection selecting only `id`:
        let (k_src, k_reads) = CountingSource::new(seed.clone());
        let keyed_q = WireQuery::try_from(json!({ "filter": flt, "select": ["id"] })).unwrap();
        let keyed = Permit::<Metric>::unrestricted()
            .answers(AllOrError { max_rows: 16 })
            .compile(&keyed_q)
            .unwrap();
        assert!(matches!(
            k_src.clone().under(&deny_filter_n.on(&())).ask(&keyed),
            Err(WireExecError::Wire(WireError::AccessDenied(d))) if d.field == "n" && d.usage == ColumnUsage::Filter
        ));
        assert_eq!(k_reads.load(Ordering::SeqCst), 0);
        assert!(k_src.clone().ask(&keyed).is_ok());
        assert_eq!(k_reads.load(Ordering::SeqCst), 1);

        let predicate = WireQuery::try_from(json!({ "filter": flt })).unwrap();
        assert!(matches!(
            permit_deny_filter_n.compile(&predicate),
            Err(WireError::AccessDenied(_))
        ));
        let expected = predicate.compile::<Metric>().unwrap();
        let exists = WireQuery {
            terminal: Some(linqr_wire::WireTerminal::Exists),
            ..predicate
        };
        assert_eq!(
            seed.ask(
                &Permit::<Metric>::unrestricted()
                    .answers(limits)
                    .compile(&exists)
                    .unwrap()
            )
            .unwrap(),
            WireResponse::Exists(seed.iter().any(|row| expected.matches(row).unwrap()))
        );
    }
}

#[test]
fn rule_key_precedence_and_schema_runtime_agreement() {
    use linqr_wire::WireDelivery;

    #[derive(Queryable, Clone)]
    struct OnlyId {
        #[linqr(key)]
        id: u64,
    }

    #[derive(Queryable, Clone)]
    struct Composite {
        #[linqr(key)]
        k1: u64,
        #[linqr(key)]
        k2: u64,
        val: i64,
    }

    #[derive(Queryable, Clone)]
    struct NoKey {
        label: String,
    }

    struct DenyProject(&'static str);
    impl GuardContributor<()> for DenyProject {
        fn check_column(&self, col: &ColumnDef, usage: ColumnUsage, _: &()) -> AccessDecision {
            if col.path == [self.0] && usage == ColumnUsage::Project {
                AccessDecision::Deny("project denied".into())
            } else {
                AccessDecision::Abstain
            }
        }
    }

    struct VeilOnly(&'static str);
    impl GuardContributor<()> for VeilOnly {
        fn check_column(&self, _: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
            AccessDecision::Abstain
        }
        fn veil(&self, col: &ColumnDef, _: &()) -> Option<linqr::guard::Veil<()>> {
            (col.path == [self.0]).then_some(|_, _| "***".into())
        }
    }

    // Minimal JSON Schema Draft 2020-12 structural evaluator for the keywords our descriptors emit
    // (zero external dependencies).
    fn schema_accepts(root: &Value, schema: &Value, instance: &Value) -> bool {
        let Some(obj) = schema.as_object() else {
            return schema.as_bool().unwrap_or(false);
        };
        if let Some(reference) = obj.get("$ref").and_then(Value::as_str) {
            if let Some(def_name) = reference.strip_prefix("#/$defs/")
                && let Some(target) = root.get("$defs").and_then(|d| d.get(def_name))
            {
                return schema_accepts(root, target, instance);
            }
            return false;
        }
        if let Some(not_schema) = obj.get("not")
            && schema_accepts(root, not_schema, instance)
        {
            return false;
        }
        if let Some(all_of) = obj.get("allOf").and_then(Value::as_array)
            && !all_of.iter().all(|sub| schema_accepts(root, sub, instance))
        {
            return false;
        }
        if let Some(any_of) = obj.get("anyOf").and_then(Value::as_array)
            && !any_of.iter().any(|sub| schema_accepts(root, sub, instance))
        {
            return false;
        }
        if let Some(one_of) = obj.get("oneOf").and_then(Value::as_array)
            && one_of
                .iter()
                .filter(|sub| schema_accepts(root, sub, instance))
                .count()
                != 1
        {
            return false;
        }
        if let Some(if_schema) = obj.get("if")
            && schema_accepts(root, if_schema, instance)
            && let Some(then_schema) = obj.get("then")
            && !schema_accepts(root, then_schema, instance)
        {
            return false;
        }
        if let Some(c) = obj.get("const")
            && instance != c
        {
            return false;
        }
        if let Some(enum_vals) = obj.get("enum").and_then(Value::as_array)
            && !enum_vals.contains(instance)
        {
            return false;
        }
        if let Some(ty) = obj.get("type") {
            let matches_type = |t: &str| match t {
                "object" => instance.is_object(),
                "array" => instance.is_array(),
                "string" => instance.is_string(),
                "boolean" => instance.is_boolean(),
                "integer" => instance.as_i64().is_some() || instance.as_u64().is_some(),
                "number" => instance.is_number(),
                "null" => instance.is_null(),
                _ => true,
            };
            let ty_ok = match ty {
                Value::String(s) => matches_type(s),
                Value::Array(arr) => arr.iter().any(|v| v.as_str().is_some_and(matches_type)),
                _ => true,
            };
            if !ty_ok {
                return false;
            }
        }
        if let Some(min_n) = obj.get("minimum").and_then(Value::as_f64)
            && let Some(v) = instance.as_f64()
            && v < min_n
        {
            return false;
        }
        if let Some(max_n) = obj.get("maximum").and_then(Value::as_f64)
            && let Some(v) = instance.as_f64()
            && v > max_n
        {
            return false;
        }
        if let Some(s) = instance.as_str() {
            let len = s.chars().count() as u64;
            if obj
                .get("minLength")
                .and_then(Value::as_u64)
                .is_some_and(|min| len < min)
                || obj
                    .get("maxLength")
                    .and_then(Value::as_u64)
                    .is_some_and(|max| len > max)
            {
                return false;
            }
        }
        if let Some(map) = instance.as_object() {
            if let Some(req) = obj.get("required").and_then(Value::as_array)
                && !req
                    .iter()
                    .all(|k| k.as_str().is_some_and(|s| map.contains_key(s)))
            {
                return false;
            }
            if let Some(dep_req) = obj.get("dependentRequired").and_then(Value::as_object) {
                for (trigger, needed) in dep_req {
                    if map.contains_key(trigger)
                        && let Some(arr) = needed.as_array()
                        && !arr
                            .iter()
                            .all(|k| k.as_str().is_some_and(|s| map.contains_key(s)))
                    {
                        return false;
                    }
                }
            }
            if let Some(min_p) = obj.get("minProperties").and_then(Value::as_u64)
                && (map.len() as u64) < min_p
            {
                return false;
            }
            let props = obj.get("properties").and_then(Value::as_object);
            let addl = obj.get("additionalProperties");
            for (k, v) in map {
                if let Some(prop_schema) = props.and_then(|p| p.get(k)) {
                    if !schema_accepts(root, prop_schema, v) {
                        return false;
                    }
                } else if let Some(addl_schema) = addl
                    && !schema_accepts(root, addl_schema, v)
                {
                    return false;
                }
            }
        }
        if let Some(arr) = instance.as_array() {
            if let Some(min_i) = obj.get("minItems").and_then(Value::as_u64)
                && (arr.len() as u64) < min_i
            {
                return false;
            }
            if let Some(max_i) = obj.get("maxItems").and_then(Value::as_u64)
                && (arr.len() as u64) > max_i
            {
                return false;
            }
            if obj.get("uniqueItems").and_then(Value::as_bool) == Some(true) {
                for i in 0..arr.len() {
                    if arr[i + 1..].contains(&arr[i]) {
                        return false;
                    }
                }
            }
            if let Some(item_schema) = obj.get("items")
                && !arr.iter().all(|el| schema_accepts(root, item_schema, el))
            {
                return false;
            }
            if let Some(contains_schema) = obj.get("contains")
                && !arr
                    .iter()
                    .any(|el| schema_accepts(root, contains_schema, el))
            {
                return false;
            }
        }
        true
    }

    let limits = WireLimits::default();

    // 1. a predicate refuses explicit `select` (including unknown columns) rather than
    //    silently dropping it!
    for raw in [
        json!({ "select": ["k1"] }),
        json!({ "select": ["nonexistent_column"] }),
    ] {
        let q = WireQuery::try_from(raw).unwrap();
        assert!(matches!(
            q.compile::<Composite>(),
            Err(WireError::UnsupportedOperation {
                operation: "select",
                delivery: WireDelivery::Rule,
                ..
            })
        ));
    }

    // 2. Key-only entity (`OnlyId`) with implicit selection and denied `Project` yields
    //    `AccessDenied("id", Project)` instead of `EmptyProjection` at both compile and bind!
    let deny_id = Guard::allow_unclassified().with(DenyProject("id"));
    let deny_id_permit = Permit::<OnlyId>::from_guard(deny_id.clone(), ());
    let implicit_q = WireQuery::try_from(json!({})).unwrap();
    assert!(matches!(
        deny_id_permit.answers(AllOrError { max_rows: 8 }).compile(&implicit_q),
        Err(WireError::AccessDenied(d)) if d.field == "id" && d.usage == ColumnUsage::Project
    ));
    let compiled_only_id = Permit::<OnlyId>::unrestricted()
        .answers(AllOrError { max_rows: 8 })
        .compile(&implicit_q)
        .unwrap();
    let only_rows = vec![OnlyId { id: 1 }];
    assert!(matches!(
        (&only_rows).under(&deny_id.on(&())).ask(&compiled_only_id),
        Err(WireExecError::Wire(WireError::AccessDenied(d))) if d.field == "id" && d.usage == ColumnUsage::Project
    ));

    // 3. Composite key precedence: missing `k1` + denied `k2` => `AccessDenied("k2", Project)`;
    //    veiled `k1` + denied `k2` => `AccessDenied("k2", Project)` at both compile and bind!
    let deny_k2 = Guard::allow_unclassified().with(DenyProject("k2"));
    let deny_k2_permit = Permit::<Composite>::from_guard(deny_k2.clone(), ());
    let veil_k1_deny_k2 = Guard::allow_unclassified()
        .with(VeilOnly("k1"))
        .with(DenyProject("k2"));
    let veil_k1_deny_k2_permit = Permit::<Composite>::from_guard(veil_k1_deny_k2.clone(), ());

    let missing_k1 = WireQuery::try_from(json!({ "select": ["k2", "val"] })).unwrap();
    assert!(matches!(
        deny_k2_permit.answers(AllOrError { max_rows: 8 }).compile(&missing_k1),
        Err(WireError::AccessDenied(d)) if d.field == "k2" && d.usage == ColumnUsage::Project
    ));
    assert!(matches!(
        Permit::<Composite>::unrestricted().answers(AllOrError { max_rows: 8 }).compile(&missing_k1),
        Err(WireError::MissingKeyColumn { ref field, .. }) if field == "k1"
    ));

    let explicit_all = WireQuery::try_from(json!({ "select": ["k1", "k2", "val"] })).unwrap();
    assert!(matches!(
        veil_k1_deny_k2_permit.answers(AllOrError { max_rows: 8 }).compile(&explicit_all),
        Err(WireError::AccessDenied(d)) if d.field == "k2" && d.usage == ColumnUsage::Project
    ));
    let prepared_comp = Permit::<Composite>::unrestricted()
        .answers(AllOrError { max_rows: 8 })
        .compile(&explicit_all)
        .unwrap();
    let comp_rows = vec![Composite {
        k1: 1,
        k2: 2,
        val: 3,
    }];
    assert!(matches!(
        (&comp_rows).under(&veil_k1_deny_k2.on(&())).ask(&prepared_comp),
        Err(WireExecError::Wire(WireError::AccessDenied(d))) if d.field == "k2" && d.usage == ColumnUsage::Project
    ));

    // 4. Keyed discovery refuses unusable identities without disclosing hidden key names.
    let no_key_desc = Permit::<NoKey>::unrestricted()
        .answers(AllOrError { max_rows: 16 })
        .describe_tool("watch_nk");
    assert_eq!(
        no_key_desc["inputSchema"]["x-linqr-keyed-available"],
        json!(false)
    );
    assert_eq!(no_key_desc["inputSchema"]["x-linqr-key-fields"], json!([]));
    assert!(!schema_accepts(
        &no_key_desc["inputSchema"],
        &no_key_desc["inputSchema"],
        &json!({})
    ));

    struct DenyAll(&'static str);
    impl GuardContributor<()> for DenyAll {
        fn check_column(&self, col: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
            if col.path == [self.0] {
                AccessDecision::Deny("all usages denied".into())
            } else {
                AccessDecision::Abstain
            }
        }
    }

    let deny_all_k2_permit =
        Permit::<Composite>::from_guard(Guard::allow_unclassified().with(DenyAll("k2")), ());
    let hidden_key_desc = deny_all_k2_permit
        .answers(AllOrError { max_rows: 16 })
        .describe_tool("watch_comp");
    assert_eq!(
        hidden_key_desc["inputSchema"]["x-linqr-keyed-available"],
        json!(false)
    );
    assert_eq!(
        hidden_key_desc["inputSchema"]["x-linqr-key-fields"],
        json!([])
    );
    // Hidden key `k2` must not appear anywhere in the descriptor!
    assert!(
        !hidden_key_desc.to_string().contains("\"k2\""),
        "hidden key name must not be disclosed in descriptor: {hidden_key_desc}"
    );
    assert!(!schema_accepts(
        &hidden_key_desc["inputSchema"],
        &hidden_key_desc["inputSchema"],
        &json!({})
    ));

    let denied_key_desc = deny_k2_permit
        .answers(AllOrError { max_rows: 16 })
        .describe_tool("watch_comp");
    assert_eq!(
        denied_key_desc["inputSchema"]["x-linqr-keyed-available"],
        json!(false)
    );
    assert_eq!(
        denied_key_desc["inputSchema"]["x-linqr-key-fields"],
        json!([])
    );
    assert!(!schema_accepts(
        &denied_key_desc["inputSchema"],
        &denied_key_desc["inputSchema"],
        &json!({})
    ));

    let veil_k1_permit =
        Permit::<Composite>::from_guard(Guard::allow_unclassified().with(VeilOnly("k1")), ());
    let veiled_key_desc = veil_k1_permit
        .answers(AllOrError { max_rows: 16 })
        .describe_tool("watch_comp");
    assert_eq!(
        veiled_key_desc["inputSchema"]["x-linqr-keyed-available"],
        json!(false)
    );
    assert_eq!(
        veiled_key_desc["inputSchema"]["x-linqr-key-fields"],
        json!([])
    );
    assert!(!schema_accepts(
        &veiled_key_desc["inputSchema"],
        &veiled_key_desc["inputSchema"],
        &json!({})
    ));

    // 5. Usable keyed discovery agrees strictly with runtime keyed compilation.
    let keyed_desc = Permit::<Composite>::unrestricted()
        .answers(AllOrError { max_rows: 16 })
        .describe_tool("watch_comp");
    let keyed_schema = &keyed_desc["inputSchema"];
    assert_eq!(keyed_schema["x-linqr-keyed-available"], json!(true));
    assert_eq!(keyed_schema["x-linqr-key-fields"], json!(["k1", "k2"]));

    let keyed_cases: &[(Value, bool)] = &[
        (json!({}), true),                                   // valid implicit selection
        (json!({ "select": ["k1", "k2"] }), true),           // exact composite key
        (json!({ "select": ["k2", "val", "k1"] }), true),    // keys in any order
        (json!({ "select": ["k1"] }), false),                // missing k2
        (json!({ "select": ["k2", "val"] }), false),         // missing k1
        (json!({ "select": ["val"] }), false),               // missing both keys
        (json!({ "order_by": [{ "field": "k1" }] }), false), // unsupported order_by
        (json!({ "take": 5 }), false),                       // unsupported take
        (json!({ "terminal": "count" }), false),             // unsupported terminal
    ];
    for (raw, expect_ok) in keyed_cases {
        let s_ok = schema_accepts(keyed_schema, keyed_schema, raw);
        let r_ok = WireQuery::try_from(raw.clone())
            .and_then(|q| {
                Permit::<Composite>::unrestricted()
                    .answers(AllOrError { max_rows: 16 })
                    .compile(&q)
                    .map(|_| ())
            })
            .is_ok();
        assert_eq!(
            (s_ok, r_ok),
            (*expect_ok, *expect_ok),
            "keyed schema vs runtime mismatch for {raw}"
        );
    }

    // 6. Query tool descriptor rejects analytical contradictions identically to `ask`.
    let query_desc = Permit::<Composite>::unrestricted()
        .answers(limits)
        .describe_tool("query_comp");
    let query_schema = &query_desc["inputSchema"];
    let answers = Permit::<Ticket>::unrestricted().answers(limits);
    let schema = &answers.describe_tool("tickets")["inputSchema"];
    for op in ["eq", "ne", "lt", "le", "gt", "ge"] {
        let raw = json!({"filter":{"field":"note", "op":op, "value":null}});
        let request = WireQuery::try_from(raw.clone()).unwrap();
        let expected = matches!(op, "eq" | "ne");
        assert_eq!(answers.compile(&request).is_ok(), expected, "{raw}");
        assert_eq!(schema_accepts(schema, schema, &raw), expected, "{raw}");
    }

    let query_cases: &[(Value, bool)] = &[
        (json!({"page":false}), true),
        (json!({"page":false, "terminal":"count"}), true),
        (json!({"page":true, "order_by":[]}), false),
        (json!({"cursor":"abc"}), false),
        (
            json!({"page":true,"order_by":[{"field":"k1"}],"take":0}),
            false,
        ),
        (json!({ "take": 0 }), true),
        (
            json!({ "page": true, "order_by": [{"field": "k1"}], "take": 1 }),
            true,
        ),
        (json!({ "page": true, "skip": 1 }), false),
        (json!({ "page": true, "terminal": "count" }), false),
        (json!({ "select": ["k1"] }), true),
        (
            json!({ "order_by": [{ "field": "k1", "dir": "asc" }] }),
            true,
        ),
        (
            json!({ "order_by": [{ "field": "nonexistent", "dir": "asc" }] }),
            false,
        ),
        (json!({ "terminal": "count" }), true),
        (json!({ "terminal": "count", "take": 1 }), false),
        (json!({ "terminal": "count", "skip": 1 }), false),
        (
            json!({ "terminal": "count", "order_by": [{ "field": "k1" }] }),
            false,
        ),
        (json!({ "terminal": "count", "select": ["k1"] }), false),
        (
            json!({ "terminal": "exists", "aggregate": { "n": { "op": "count" } } }),
            false,
        ),
        (json!({ "aggregate": { "n": { "op": "count" } } }), true),
        (
            json!({ "aggregate": { "n": { "op": "count" } }, "take": 2 }),
            false,
        ),
        (json!({ "aggregate": {} }), false),
        (
            json!({ "group_by": [], "aggregate": { "n": { "op": "count" } } }),
            false,
        ),
        (json!({ "group_by": ["k1"], "aggregate": {} }), false),
        (
            json!({ "group_by": ["k1"], "aggregate": { "n": { "op": "count" } } }),
            true,
        ),
        (
            json!({ "group_by": ["k1"], "aggregate": { "n": { "op": "count" } }, "take": 2 }),
            true,
        ),
        (
            json!({
                "group_by": ["k1"],
                "aggregate": { "total": { "op": "sum", "field": "val" } },
                "order_by": [{ "field": "total", "dir": "desc" }]
            }),
            true,
        ),
        (json!({ "group_by": ["k1"], "select": ["k1"] }), false),
        (json!({ "group_by": ["k1"], "cursor": "abc" }), false),
        (json!({ "cursor": "abc", "skip": 1 }), false),
        (json!({ "cursor": "abc", "distinct": true }), false),
    ];
    for (raw, expect_ok) in query_cases {
        let s_ok = schema_accepts(query_schema, query_schema, raw);
        let r_ok = WireQuery::try_from(raw.clone())
            .and_then(|q| {
                Permit::<Composite>::unrestricted()
                    .answers(limits)
                    .compile(&q)
                    .map(|_| ())
            })
            .is_ok();
        assert_eq!(
            (s_ok, r_ok),
            (*expect_ok, *expect_ok),
            "query schema vs runtime mismatch for {raw}"
        );
    }

    // 7. Verify actual serialized `WireResponse` outputs validate against `outputSchema` under
    //    full rows, partial projection (`select: ["k1"]`), veiled non-string columns, and
    //    narrowed project grants!
    let output_schema = &query_desc["outputSchema"];
    let sample_rows = vec![
        Composite {
            k1: 1,
            k2: 2,
            val: 10,
        },
        Composite {
            k1: 3,
            k2: 4,
            val: 20,
        },
    ];
    for req in [
        json!({}),
        json!({ "page": true, "order_by": [{"field": "k1"}], "take": 1 }),
        json!({ "select": ["k1"] }),
        json!({ "take": 0 }),
        json!({ "terminal": "count" }),
        json!({ "terminal": "exists" }),
        json!({ "aggregate": { "total": { "op": "sum", "field": "val" } } }),
        json!({
            "group_by": ["k1"],
            "aggregate": { "total": { "op": "sum", "field": "val" } },
            "order_by": [{ "field": "total", "dir": "desc" }]
        }),
    ] {
        let question = Permit::unrestricted()
            .answers(limits)
            .compile(&WireQuery::try_from(req.clone()).unwrap())
            .unwrap();
        let resp = sample_rows.ask(&question).unwrap();
        let resp_json = serde_json::to_value(&resp).unwrap();
        assert!(
            schema_accepts(output_schema, output_schema, &resp_json),
            "outputSchema rejected valid response {resp_json} for request {req}"
        );
    }

    // Veiled numeric column (`val` veiled as "***") validates against veiled `outputSchema`:
    let veil_val_permit =
        Permit::<Composite>::from_guard(Guard::allow_unclassified().with(VeilOnly("val")), ());
    let veiled_desc = veil_val_permit
        .answers(limits)
        .describe_tool("query_veiled");
    let question = veil_val_permit
        .answers(limits)
        .compile(&WireQuery::try_from(json!({ "select": ["k1", "val"] })).unwrap())
        .unwrap();
    let veiled_resp = sample_rows.ask(&question).unwrap();
    let veiled_json = serde_json::to_value(&veiled_resp).unwrap();
    assert!(
        schema_accepts(
            &veiled_desc["outputSchema"],
            &veiled_desc["outputSchema"],
            &veiled_json
        ),
        "veiled outputSchema rejected valid veiled response {veiled_json}"
    );

    // A character's storage length does not constrain the string returned by a veil.
    #[derive(Queryable)]
    struct Letter {
        id: u64,
        letter: char,
    }
    let letters = vec![Letter { id: 1, letter: 'x' }];
    let mask =
        Permit::<Letter>::from_guard(Guard::allow_unclassified().with(VeilOnly("letter")), ());
    let masked = letters
        .ask(&mask.answers(limits).compile(&WireQuery::default()).unwrap())
        .unwrap();
    let payload = serde_json::to_value(masked).unwrap();
    assert_eq!(payload["data"][0]["letter"], "***");
    for (permit, valid) in [(Some(&mask), true), (None, false)] {
        let desc = permit
            .cloned()
            .unwrap_or_else(Permit::unrestricted)
            .answers(limits)
            .describe_tool("letters");
        let output = &desc["outputSchema"];
        assert_eq!(schema_accepts(output, output, &payload), valid);
    }

    // Narrowed grant denying Project on `k2`: implicit response omits `k2` and validates,
    // while an illegal response containing `k2` is rejected by `outputSchema`!
    let narrowed_desc = deny_k2_permit.answers(limits).describe_tool("query_narrow");
    let question = deny_k2_permit
        .answers(limits)
        .compile(&WireQuery::try_from(json!({})).unwrap())
        .unwrap();
    let narrowed_resp = sample_rows.ask(&question).unwrap();
    let narrowed_json = serde_json::to_value(&narrowed_resp).unwrap();
    assert!(
        schema_accepts(
            &narrowed_desc["outputSchema"],
            &narrowed_desc["outputSchema"],
            &narrowed_json
        ),
        "narrowed outputSchema rejected valid narrowed response {narrowed_json}"
    );
    let leaked_json = json!({ "kind": "rows", "data": [{ "k1": 1, "k2": 2, "val": 10 }] });
    assert!(
        !schema_accepts(
            &narrowed_desc["outputSchema"],
            &narrowed_desc["outputSchema"],
            &leaked_json
        ),
        "narrowed outputSchema must reject unprojectable column `k2`"
    );
}

#[test]
fn narrowing_and_explicit_projection_agree_on_skipped_and_visible_errors() {
    #[derive(Queryable)]
    struct Reading {
        id: i64,
        value: f64,
        private: bool,
    }
    struct Private;
    impl GuardContributor<()> for Private {
        fn check_column(&self, col: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
            if col.path == ["private"] {
                AccessDecision::Deny("hidden".into())
            } else {
                AccessDecision::Abstain
            }
        }
    }
    let guard = Guard::allow_unclassified().with(Private);
    let grant = guard.on(&());
    let answers = Permit::<Reading>::unrestricted().answers(WireLimits::default());
    let request = WireQuery {
        skip: Some(1),
        take: Some(1),
        ..WireQuery::default()
    };
    let implicit = answers.compile(&request).unwrap();
    let explicit = answers
        .compile(&WireQuery {
            select: Some(vec!["id".into(), "value".into()]),
            ..request
        })
        .unwrap();
    for value in [1.0, f64::INFINITY] {
        let seed = vec![
            Reading {
                id: 1,
                value: f64::NAN,
                private: true,
            },
            Reading {
                id: 2,
                value,
                private: false,
            },
        ];
        let source = (&seed).under(&grant);
        let narrowed = (&source).ask(&implicit);
        let direct = (&source).ask(&explicit);
        assert_eq!(format!("{narrowed:?}"), format!("{direct:?}"));
        if value.is_finite() {
            assert_eq!(items(narrowed.unwrap()), [json!({"id":2, "value":1.0})]);
        } else {
            assert!(narrowed.is_err());
        }
    }
}

#[test]
fn invalid_pages_are_refused_at_compile_time() {
    let answers = Permit::<Ticket>::unrestricted().answers(WireLimits::default());
    for raw in [
        json!({"page": true}),
        json!({"cursor":"abc", "order_by":[]}),
        json!({"page": true, "order_by":[{"field":"id"}], "take":0}),
    ] {
        let request = WireQuery::try_from(raw.clone()).unwrap();
        assert!(
            matches!(answers.compile(&request), Err(WireError::InvalidCursor(_))),
            "{raw}"
        );
    }
}

#[test]
fn host_descriptions_only_change_the_mcp_description() {
    let permit = Permit::<Ticket>::unrestricted();
    let rows = permit.answers(WireLimits::default());
    let changes = permit.answers(AllOrError { max_rows: 16 });
    for (mut default, custom) in [
        (
            rows.describe_tool("query"),
            rows.describe_tool_with("query", "Review incidents"),
        ),
        (
            changes.describe_tool("watch"),
            changes.describe_tool_with("watch", "Review incidents"),
        ),
    ] {
        default["description"] = json!("Review incidents");
        assert_eq!(default, custom);
    }
}

#[test]
fn selection_changes_compare_only_the_authorized_presentation() {
    use linqr::ir::Delta;
    #[derive(Queryable)]
    struct Row {
        #[linqr(key)]
        id: u64,
        tenant: u64,
        label: String,
        private: f64,
    }
    let permit: Permit<'static, Row> = Row::rule(|r| r.tenant == 1).into();
    let query = WireQuery::try_from(json!({"select":["id", "label"]})).unwrap();
    let watch = permit
        .answers(AllOrError { max_rows: 4 })
        .compile(&query)
        .unwrap();
    let row = |tenant, label: &str, private| Row {
        id: 1,
        tenant,
        label: label.into(),
        private,
    };
    let hidden = row(2, "b", 0.0);
    let a = row(1, "a", 0.0);
    let b = row(1, "b", 0.0);
    let change = |before, after| watch.change(Some(before), Some(after)).unwrap();
    assert!(matches!(change(&hidden, &a), Some(Delta::Entered(_))));
    assert!(matches!(change(&a, &b), Some(Delta::Modified { .. })));
    assert!(matches!(change(&b, &hidden), Some(Delta::Exited(_))));
    assert!(change(&hidden, &hidden).is_none());
    let unseen = row(1, "a", f64::NAN);
    assert!(change(&a, &unseen).is_none());
    let all = WireQuery::try_from(json!({"select":["id", "label", "private"]})).unwrap();
    let detailed = permit
        .answers(AllOrError { max_rows: 4 })
        .compile(&all)
        .unwrap();
    assert!(detailed.change(Some(&a), Some(&unseen)).is_err());
    #[cfg(feature = "router")]
    {
        let mut router = linqr::router::Router::new();
        let id = watch.subscribe(&mut router).unwrap();
        // A whole-entity comparison rejects the non-finite float. The listener never reads it.
        assert_eq!(
            router.route_cdc(Some(&a), Some(&unseen)).err(),
            Some(linqr::EvalError::NonFiniteFloat)
        );
        let pairs = router.route_pair(Some(&a), Some(&unseen)).unwrap();
        assert_eq!(pairs.len(), 1);
        let (hit, before, after) = pairs[0];
        assert_eq!(hit, id);
        assert!(before.is_some() && after.is_some());
        assert!(watch.change(before, after).unwrap().is_none());
        let moved = Row {
            id: 2,
            ..row(1, "a", f64::NAN)
        };
        assert!(matches!(change(&a, &moved), Some(Delta::Modified { .. })));
    }
}

#[test]
fn cursor_usage_is_checked_at_compile_and_reflected_in_schema() {
    #[derive(Queryable)]
    struct Item {
        id: i64,
        rank: i64,
    }
    struct NoCursorOnRank;
    impl GuardContributor<()> for NoCursorOnRank {
        fn check_column(&self, col: &ColumnDef, usage: ColumnUsage, _: &()) -> AccessDecision {
            if col.path == ["rank"] && usage == ColumnUsage::Cursor {
                AccessDecision::Deny("rank cannot be used in cursor".into())
            } else {
                AccessDecision::Permit
            }
        }
    }
    let permit = Permit::<Item>::from_guard(Guard::new().with(NoCursorOnRank), ());
    let answers = permit.answers(WireLimits::default());
    let req = WireQuery::try_from(json!({
        "page": true,
        "order_by": [{"field": "rank", "dir": "asc"}],
        "take": 1
    }))
    .unwrap();
    assert!(matches!(
        answers.compile(&req),
        Err(WireError::AccessDenied(d)) if d.field == "rank" && d.usage == ColumnUsage::Cursor
    ));
    let tool = answers.describe_tool("items");
    let cursor_enum =
        &tool["inputSchema"]["$defs"]["cursor_order_by"]["items"]["properties"]["field"]["enum"];
    assert_eq!(cursor_enum, &json!(["id"]));
}

#[test]
fn grouped_order_by_rejects_vector_group_key() {
    #[derive(Queryable)]
    struct Doc {
        id: i64,
        embedding: linqr::Vector<2>,
    }
    let answers = Permit::<Doc>::unrestricted().answers(WireLimits::default());
    let req = WireQuery::try_from(json!({
        "group_by": ["embedding"],
        "aggregate": {"n": {"op": "count"}},
        "order_by": [{"field": "embedding", "dir": "asc"}]
    }))
    .unwrap();
    assert!(
        matches!(answers.compile(&req), Err(WireError::TypeMismatch { ref field, .. }) if field == "embedding")
    );
}

#[test]
fn per_group_top_k_respects_bounds_veils_and_tool_schema() {
    let permit = support_permit();
    let answers = permit
        .answers(WireLimits {
            default_take: 10,
            max_take: 20,
        })
        .with_max_per_group(2);

    // Tool schema exposes per_group with bounded take maximum and non-veiled fields only.
    let tool = answers.describe_tool("query_tickets");
    let pg_schema = &tool["inputSchema"]["properties"]["per_group"];
    assert_eq!(pg_schema["properties"]["take"]["maximum"], json!(2));
    let pg_keys = pg_schema["properties"]["group_by"]["items"]["enum"]
        .as_array()
        .unwrap();
    assert!(pg_keys.contains(&json!("state")));
    assert!(!pg_keys.contains(&json!("customer_email")));
    assert!(!pg_keys.contains(&json!("secret_token")));
    let pg_sort = pg_schema["properties"]["order_by"]["items"]["properties"]["field"]["enum"]
        .as_array()
        .unwrap();
    assert!(!pg_sort.contains(&json!("customer_email")));

    let tickets = vec![
        Ticket {
            id: 1,
            tenant_id: 42,
            title: "a".into(),
            priority: 1,
            state: TicketState::Open,
            secret_token: "s1".into(),
            customer_email: "a@x.test".into(),
            note: None,
            meta: Meta {
                region: "us".into(),
            },
        },
        Ticket {
            id: 2,
            tenant_id: 42,
            title: "b".into(),
            priority: 5,
            state: TicketState::Open,
            secret_token: "s2".into(),
            customer_email: "b@x.test".into(),
            note: None,
            meta: Meta {
                region: "us".into(),
            },
        },
        Ticket {
            id: 3,
            tenant_id: 42,
            title: "c".into(),
            priority: 9,
            state: TicketState::Open,
            secret_token: "s3".into(),
            customer_email: "c@x.test".into(),
            note: None,
            meta: Meta {
                region: "us".into(),
            },
        },
        Ticket {
            id: 4,
            tenant_id: 42,
            title: "d".into(),
            priority: 4,
            state: TicketState::Closed,
            secret_token: "s4".into(),
            customer_email: "d@x.test".into(),
            note: None,
            meta: Meta {
                region: "eu".into(),
            },
        },
        Ticket {
            id: 5,
            tenant_id: 99,
            title: "other-tenant".into(),
            priority: 99,
            state: TicketState::Open,
            secret_token: "s5".into(),
            customer_email: "e@x.test".into(),
            note: None,
            meta: Meta {
                region: "us".into(),
            },
        },
    ];

    // Valid bounded per_group top-2 by priority desc per state, ordered by id asc.
    let q = answers
        .json(json!({
            "per_group": {
                "group_by": ["state"],
                "order_by": [{ "field": "priority", "dir": "desc" }],
                "take": 2
            },
            "order_by": [{ "field": "id", "dir": "asc" }],
            "select": ["id", "state", "priority"]
        }))
        .unwrap();
    let rows = items(tickets.ask(&q).unwrap());
    assert_eq!(
        rows,
        vec![
            json!({"id": 2, "state": "Open", "priority": 5}),
            json!({"id": 3, "state": "Open", "priority": 9}),
            json!({"id": 4, "state": "Closed", "priority": 4}),
        ]
    );

    // Exceeding max_per_group is refused upfront.
    assert!(matches!(
        answers.json(json!({
            "per_group": {
                "group_by": ["state"],
                "order_by": [{ "field": "priority", "dir": "desc" }],
                "take": 3
            }
        })),
        Err(WireError::PerGroupExceedsLimit {
            requested: 3,
            max: 2
        })
    ));

    // Veiled column refused as partition key AND as sort key.
    assert!(matches!(
        answers.json(json!({
            "per_group": {
                "group_by": ["customer_email"],
                "order_by": [{ "field": "priority", "dir": "desc" }],
                "take": 1
            }
        })),
        Err(WireError::AccessDenied(_))
    ));
    assert!(matches!(
        answers.json(json!({
            "per_group": {
                "group_by": ["state"],
                "order_by": [{ "field": "customer_email", "dir": "asc" }],
                "take": 1
            }
        })),
        Err(WireError::AccessDenied(_))
    ));
}

#[test]
fn array_columns_schema_contains_filter_and_presentation() {
    #[derive(Queryable, Clone, Debug)]
    struct Tagged {
        id: u64,
        tags: Vec<String>,
        scores: Vec<i64>,
    }

    let rows = vec![
        Tagged {
            id: 1,
            tags: vec!["rust".into(), "sql".into()],
            scores: vec![10, 20],
        },
        Tagged {
            id: 2,
            tags: vec!["docs".into()],
            scores: vec![5],
        },
    ];
    let answers = Permit::<Tagged>::unrestricted().answers(WireLimits::default());
    let tool = answers.describe_tool("search_tagged");
    let props = &tool["inputSchema"]["x-linqr-entity"]["properties"];
    assert_eq!(props["tags"]["type"], json!("array"));
    assert_eq!(props["tags"]["items"]["type"], json!("string"));
    assert_eq!(props["scores"]["items"]["format"], json!("int64"));

    // Filter with `contains` on an array column and project array columns as JSON arrays.
    let q = answers
        .json(json!({
            "filter": { "field": "tags", "op": "contains", "value": "rust" },
            "select": ["id", "tags", "scores"]
        }))
        .unwrap();
    assert_eq!(
        items(rows.ask(&q).unwrap()),
        vec![json!({"id": 1, "tags": ["rust", "sql"], "scores": [10, 20]})]
    );

    // Whole-array equality works, while sort/group/ordered-cmp on arrays are refused.
    let q_eq = answers
        .json(json!({
            "filter": { "field": "tags", "op": "eq", "value": ["docs"] },
            "select": ["id"]
        }))
        .unwrap();
    assert_eq!(items(rows.ask(&q_eq).unwrap()), vec![json!({"id": 2})]);

    assert!(
        answers
            .json(json!({ "order_by": [{ "field": "tags", "dir": "asc" }] }))
            .is_err()
    );
    assert!(answers.json(json!({ "group_by": ["tags"] })).is_err());
    assert!(
        answers
            .json(json!({ "filter": { "field": "scores", "op": "gt", "value": [1] } }))
            .is_err()
    );
}

#[test]
fn whole_row_json_omits_ignored_and_skipped_fields() {
    #[derive(Queryable)]
    struct Record {
        id: i64,
        #[linqr(ignore)]
        token: String,
        #[linqr(skip)]
        cache: String,
    }
    let rows = vec![Record {
        id: 7,
        token: "private".into(),
        cache: "runtime".into(),
    }];
    let permit = Permit::<Record>::unrestricted();
    let plan = permit
        .answers(WireLimits::default())
        .compile(&WireQuery::try_from("{}").unwrap())
        .unwrap();
    assert_eq!(items(rows.ask(&plan).unwrap()), [json!({"id": 7})]);
    assert_eq!((&*rows[0].token, &*rows[0].cache), ("private", "runtime"));
}
