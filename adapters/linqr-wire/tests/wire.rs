//! Meaningful end-to-end tests for `linqr-wire`: `Permit`-filtered JSON Schemas,
//! MCP tool descriptors, parameterized `WireQuery` compilation, `WireLimits`,
//! cursor seek plans, and veiled `ScalarRow` JSON encoding.

use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, Permit};
use linqr::ir::ColumnDef;
use linqr::prelude::*;
use linqr_wire::{
    entity_json_schema, mcp_query_tool_descriptor, rows_to_json, scalar_row_to_nested_json,
    WireError, WireExecError, WireLimits, WireQuery,
};
use serde_json::json;
use std::future::Future;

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

    fn veil_scalar(&self, col: &ColumnDef, value: &Scalar, _: &()) -> Option<String> {
        if col.path == ["customer_email"] {
            if let Scalar::Str(s) = value {
                let domain = s.split('@').nth(1).unwrap_or("***");
                return Some(format!("***@{domain}"));
            }
        }
        None
    }
}

fn support_permit() -> Permit<Ticket> {
    Permit::new(
        Ticket::filter(|t| t.tenant_id == 42),
        Guard::new().with(SupportGuard),
        (),
    )
}

#[test]
fn permit_filtered_json_schema_and_mcp_tool_descriptor_hide_denied_columns() {
    let permit = support_permit();
    let schema = entity_json_schema::<Ticket>(Some(&permit));
    let props = schema["properties"].as_object().unwrap();

    // `secret_token` is denied across all usages -> completely omitted from schema.
    assert!(!props.contains_key("secret_token"));
    // `tenant_id` allows filter & sort, but not project.
    assert_eq!(props["tenant_id"]["x-linqr-usages"], json!(["filter", "sort"]));
    // Enum variants are surfaced in declaration order.
    assert_eq!(
        props["state"]["enum"],
        json!(["Open", "Triaged", "Closed"])
    );
    // Nested path uses dotted notation.
    assert!(props.contains_key("meta.region"));
    // Narrow integer `priority: u8` carries authoritative [0, 255] bounds from `ColumnDef::domain`.
    assert_eq!(props["priority"]["minimum"], json!(0));
    assert_eq!(props["priority"]["maximum"], json!(255));

    let mcp = mcp_query_tool_descriptor::<Ticket>(
        "query_tickets",
        "Search authorized support tickets",
        Some(&permit),
        25,
    );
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
        default_take: Some(10),
        max_take: 20,
    };

    // Denied column in filter or projection is rejected before touching any store.
    let denied_q = WireQuery::from_json_value(json!({
        "filter": { "field": "secret_token", "op": "eq", "value": "leak" }
    }))
    .unwrap();
    assert!(matches!(
        denied_q.compile_filter::<Ticket>(Some(&permit)),
        Err(WireError::AccessDenied(_))
    ));

    // Out-of-range narrow integer `u8` literal (300 > 255) is refused before touching any store.
    let out_of_range = WireQuery::from_json_value(json!({
        "filter": { "field": "priority", "op": "eq", "value": 300 }
    }))
    .unwrap();
    assert!(matches!(
        out_of_range.compile_filter::<Ticket>(Some(&permit)),
        Err(WireError::ValueOutOfRange { ref field, .. }) if field == "priority"
    ));

    // Over-limit `take` is refused.
    let over_limit = WireQuery::from_json_str(r#"{"take": 25}"#).unwrap();
    assert!(matches!(
        over_limit.compile_scalar_plan::<Ticket>(Some(&permit), limits),
        Err(WireError::TakeExceedsLimit {
            requested: 25,
            max: 20
        })
    ));

    // Valid compound wire query with case-folding, enum membership, null check, and nested path:
    let query = WireQuery::from_json_value(json!({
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

    let (cols, plan) = query.compile_scalar_plan::<Ticket>(Some(&permit), limits).unwrap();
    // All string literals travel as bound parameters in `PlanArena`, never interpolated.
    assert!(plan.plan().arena().params.len() >= 3);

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

    // Even against a raw `(&seed)` source (without manually calling `.permit(&permit)`),
    // `compile_scalar_plan` binds `permit`'s mandatory row scope ahead of stage 0!
    let raw_rows = plan.bind(&seed).all().run().unwrap();
    assert_eq!(raw_rows.len(), 1);

    // Atomic `execute_sync` / `execute_nested_sync` / `execute_async` enforce row scope,
    // column guards, limits, and scalar veiling in one step — even when the Permit's
    // mandatory row scope references a column (`secret_token`) denied to user filters!
    let strict_permit = Permit::new(
        Ticket::filter(|t| t.tenant_id == 42 && t.secret_token == "tok-1"),
        Guard::new().with(SupportGuard),
        (),
    );
    let atomic_flat = query
        .execute_sync(&seed, Some(&strict_permit), limits)
        .unwrap();
    assert_eq!(
        atomic_flat,
        vec![json!({
            "id": 1,
            "title": "Billing webhook timeout",
            "customer_email": "***@acme.io",
            "meta.region": "us-east"
        })]
    );

    let atomic_nested = query
        .execute_nested_sync(&seed, Some(&strict_permit), limits)
        .unwrap();
    assert_eq!(
        atomic_nested,
        vec![json!({
            "id": 1,
            "title": "Billing webhook timeout",
            "customer_email": "***@acme.io",
            "meta": { "region": "us-east" }
        })]
    );

    // Polling `execute_async` directly verifies async parity on the same atomic pipeline.
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    let mut fut = Box::pin(query.execute_async(&seed, Some(&strict_permit), limits));
    let async_out = match fut.as_mut().poll(&mut cx) {
        std::task::Poll::Ready(res) => res.unwrap(),
        std::task::Poll::Pending => panic!("in-memory execute_async must resolve immediately"),
    };
    assert_eq!(async_out, atomic_flat);

    assert!(matches!(
        denied_q.execute_sync(&seed, Some(&strict_permit), limits),
        Err(WireExecError::Wire(WireError::AccessDenied(_)))
    ));

    let rows = plan.bind(seed.permit(&permit)).all().run().unwrap();
    assert_eq!(rows.len(), 1);

    let flat_json = rows_to_json(&cols, &rows, Some(&permit));
    assert_eq!(
        flat_json,
        vec![json!({
            "id": 1,
            "title": "Billing webhook timeout",
            "customer_email": "***@acme.io",
            "meta.region": "us-east"
        })]
    );

    let nested_json = scalar_row_to_nested_json(&cols, &rows[0], Some(&permit));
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

    let bad = WireQuery::from_json_value(json!({
        "order_by": [{ "field": "id", "dir": "asc" }],
        "skip": 5,
        "cursor": "v1:1:u64=1"
    }))
    .unwrap();
    assert!(matches!(
        bad.compile_seek_plan::<Ticket>(Some(&permit), limits),
        Err(WireError::InvalidCursor(_))
    ));

    let seek_q = WireQuery::from_json_value(json!({
        "order_by": [{ "field": "id", "dir": "asc" }],
        "select": ["id", "title"],
        "take": 2
    }))
    .unwrap();
    let (cols, question) = seek_q
        .compile_seek_plan::<Ticket>(Some(&permit), limits)
        .unwrap();
    assert_eq!(cols.len(), 2);
    assert!(matches!(
        question.plan().stages().last(),
        Some(linqr::ir::LogicalStage::Take(3))
    ));
    assert_eq!(question.plan().projections().len(), cols.len() + 1);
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
        WireQuery::from_json_str(&query.to_string())
            .unwrap()
            .compile_filter::<Reading>(None)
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
            let result = WireQuery::from_json_str(&raw)
                .unwrap()
                .compile_filter::<Reading>(None);
            assert!(
                matches!(result, Err(WireError::ValueOutOfRange { .. })),
                "{raw}"
            );
        }
    }
    bind("gain", "eq", json!(16777218)).unwrap();
    bind("wide", "eq", json!(9007199254740994_i64)).unwrap();
    let narrow = bind("gain", "eq", json!(0.1)).unwrap();
    let typed = Reading::filter(|r| r.gain == 0.1_f32);
    assert_eq!(narrow.plan().params_unredacted(), typed.params_unredacted());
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
    let permit = Permit::new(Item::filter(|i| i.id > 1), Guard::for_entity::<Item>(), ());
    let limits = WireLimits::default();
    let mut wire = WireQuery::from_json_value(json!({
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
    let denied = Permit::new(Item::filter(|_| true), Guard::new().with(DenyId), ());
    assert!(matches!(
        wire.compile_seek_plan(Some(&denied), limits),
        Err(WireError::AccessDenied(d)) if d.field == "id"
    ));
    let first = wire
        .execute_seek_sync(&items, Some(&permit), limits)
        .unwrap();
    assert_eq!(first.items, [json!({"label":"r2"}), json!({"label":"r3"})]);
    assert!(first.has_more);
    wire.cursor = Some(first.next_cursor.unwrap());
    let (columns, next) = wire.compile_seek_plan(Some(&permit), limits).unwrap();
    let rows = next.bind(&items).run().unwrap();
    assert_eq!(
        rows_to_json(&columns, &rows.items, Some(&permit)),
        [json!({"label":"r4"})]
    );
    let mut fut = Box::pin(wire.execute_seek_async(&items, Some(&permit), limits));
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    let std::task::Poll::Ready(Ok(last)) = fut.as_mut().poll(&mut cx) else {
        panic!("in-memory seek must complete on first poll")
    };
    assert_eq!(last.items, [json!({"label":"r4"})]);
    assert_eq!(
        wire.execute_sync(&items, Some(&permit), limits).unwrap(),
        last.items
    );
    assert!(matches!(
        wire.compile_scalar_plan(Some(&denied), limits),
        Err(WireError::AccessDenied(d)) if d.field == "id"
    ));
    assert!(!last.has_more);
    assert!(last.next_cursor.is_none());
}

#[test]
fn layered_permits_keep_user_fields_scopes_and_presentation_separate() {
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
    use std::future::IntoFuture;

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
        fn veil_scalar(&self, col: &ColumnDef, _: &Scalar, _: &()) -> Option<String> {
            (col.path == ["name"]).then(|| "***".into())
        }
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let permit = Permit::new(
        Row::filter(|r| !r.hidden),
        Guard::new().with(Private(calls.clone())),
        (),
    );
    let seed: Vec<_> = (1..=3)
        .map(|id| Row {
            id,
            hidden: id == 1,
            name: format!("n{id}"),
        })
        .collect();
    let source = || (&seed).permit(&permit);
    let wire = WireQuery::from_json_value(json!({
        "select": ["name"], "order_by": [{"field":"id","dir":"asc"}], "take":1
    }))
    .unwrap();
    let limits = WireLimits::default();
    let expected = vec![json!({"name":"***"})];
    let (_, compiled) = wire.compile_scalar_plan(Some(&permit), limits).unwrap();
    assert!(!compiled.plan().describe().contains("hidden"));
    drop(compiled.bind(source()).all().into_future());
    let never = Monitor::lifecycle().on_start(|_| panic!("unpolled denial started"));
    drop(source().all().monitor(never).into_future());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        wire.execute_sync(source(), Some(&permit), limits).unwrap(),
        expected
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3); // sort, projection and egress
    assert_eq!(wire.execute_sync(source(), None, limits).unwrap(), expected);
    assert_eq!(
        wire.execute_nested_sync(source(), None, limits).unwrap(),
        expected
    );
    let page = wire
        .execute_seek_sync(source(), Some(&permit), limits)
        .unwrap();
    assert_eq!(page.items, expected);
    assert!(page.has_more);
    let (_, saved) = wire.compile_seek_plan(Some(&permit), limits).unwrap();
    assert_eq!(
        saved.bind(&seed).run().unwrap().items,
        saved.bind(source()).run().unwrap().items
    );
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    let mut work = Box::pin(wire.execute_seek_async(source(), Some(&permit), limits));
    let std::task::Poll::Ready(Ok(page)) = work.as_mut().poll(&mut cx) else {
        panic!("expected page")
    };
    assert_eq!(page.items, expected);
    let mut work = Box::pin(wire.execute_async(source(), Some(&permit), limits));
    let std::task::Poll::Ready(Ok(rows)) = work.as_mut().poll(&mut cx) else {
        panic!("expected rows")
    };
    assert_eq!(rows, expected);
    let implicit = WireQuery {
        select: None,
        ..wire.clone()
    };
    assert_eq!(
        implicit.execute_sync(source(), None, limits).unwrap(),
        [json!({"id":2,"name":"***"})]
    );
    let second = Permit::from_filter(Row::filter(|r| r.hidden));
    assert!(wire
        .execute_sync(source(), Some(&second), limits)
        .unwrap()
        .is_empty());
    let wrapped = linqr::guard::Permitted::new(source(), permit.clone());
    assert_eq!(wrapped.sum(|r| r.id).run().unwrap(), 5);
    let narrow = linqr::guard::Permitted::new(source(), second);
    assert!(narrow
        .select(|r| r.id)
        .rows()
        .pull_sync(1)
        .unwrap()
        .is_none());
    let forbidden = WireQuery::from_json_value(json!({
        "select":["name"], "filter":{"field":"hidden","op":"eq","value":false}
    }))
    .unwrap();
    assert!(forbidden.execute_sync(source(), None, limits).is_err());
}
