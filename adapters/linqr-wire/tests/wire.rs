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
    assert!(plan.arena().params.len() >= 3);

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
    // `compile_scalar_plan` already embedded `permit`'s mandatory row scope ahead of stage 0!
    let raw_rows = (&seed).apply(&plan).all().run().unwrap();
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

    let rows = seed.permit(&permit).apply(&plan).all().run().unwrap();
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
    let (cols, projected, cursor, limit) = seek_q
        .compile_seek_plan::<Ticket>(Some(&permit), limits)
        .unwrap();
    assert_eq!(cols.len(), 2);
    assert!(cursor.is_none());
    assert_eq!(limit, 2);
    assert!(projected.prepare_seek(None, limit).is_ok());
}
