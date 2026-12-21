//! Meaningful end-to-end tests for `linqr-wire`: `Permit`-filtered JSON Schemas,
//! MCP tool descriptors, parameterized `WireQuery` compilation, `WireLimits`,
//! cursor seek plans, and veiled `ScalarRow` JSON encoding.

use linqr::guard::{GuardedError, AccessDecision, ColumnUsage, Guard, GuardContributor, Permit};
use linqr::ir::ColumnDef;
use linqr::prelude::*;
use linqr_wire::{
    entity_json_schema, mcp_query_tool_descriptor, WireError, WireExecError, WireLimits, WireQuery,
    WireResponse, MAX_FILTER_DEPTH, MAX_IN_VALUES,
};
use serde_json::{json, Value};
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

    fn veil(&self, col: &ColumnDef, _: &()) -> Option<linqr::guard::Veil<()>> {
        if col.path != ["customer_email"] { return None; }
        Some(|value, _| match value {
            Scalar::Str(s) => format!("***@{}", s.split('@').nth(1).unwrap_or("***")),
            _ => "***".into(),
        })
    }
}

fn support_permit() -> Permit<Ticket> {
    Permit::new(
        Ticket::filter(|t| t.tenant_id == 42),
        Guard::allow_unclassified().with(SupportGuard),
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
        default_take: 10,
        max_take: 20,
    };

    // The caller's permit refuses a column while compiling. A restriction that only the
    // source carries is checked when the compiled query is bound to it.
    let denied_q = WireQuery::from_json_value(json!({
        "filter": { "field": "secret_token", "op": "eq", "value": "leak" }
    }))
    .unwrap();
    assert!(matches!(
        denied_q.compile_filter::<Ticket>(Some(&permit)),
        Err(WireError::AccessDenied(_))
    ));
    let tickets = Vec::<Ticket>::new();
    assert!(matches!(
        denied_q.compile_filter::<Ticket>(None).unwrap().bind((&tickets).permit(&permit)).exists().run(),
        Err(GuardedError::Denied(_))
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

    let plan = query
        .compile_scalar_plan::<Ticket>(Some(&permit), limits)
        .unwrap();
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

    // Even against a raw `(&seed)` source (without manually calling `.permit(&permit)`),
    // `compile_scalar_plan` binds `permit`'s mandatory row scope ahead of stage 0!
    let raw_rows = plan.bind(&seed).unwrap().run().unwrap();
    assert_eq!(raw_rows.len(), 1);

    // Atomic `execute_sync` / `execute_nested_sync` / `execute_async` enforce row scope,
    // column guards, limits, and scalar veiling in one step — even when the Permit's
    // mandatory row scope references a column (`secret_token`) denied to user filters!
    let strict_permit = Permit::new(
        Ticket::filter(|t| t.tenant_id == 42 && t.secret_token == "tok-1"),
        Guard::allow_unclassified().with(SupportGuard),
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

    let flat_json = plan.bind(seed.permit(&permit)).unwrap().run().unwrap();
    assert_eq!(
        flat_json,
        vec![json!({
            "id": 1,
            "title": "Billing webhook timeout",
            "customer_email": "***@acme.io",
            "meta.region": "us-east"
        })]
    );

    let nested_json = plan.bind(seed.permit(&permit)).unwrap().nested().run().unwrap()[0].clone();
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
    let question = seek_q
        .compile_seek_plan::<Ticket>(Some(&permit), limits)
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
    let permit = Permit::new(Item::filter(|i| i.id > 1), Guard::allow_unclassified(), ());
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
    let denied = Permit::new(Item::filter(|_| true), Guard::allow_unclassified().with(DenyId), ());
    assert!(matches!(
        wire.compile_seek_plan(Some(&denied), limits).unwrap().bind(&items).unwrap().run(),
        Err(GuardedError::Denied(d)) if d.field == "id"
    ));
    let first = wire
        .execute_seek_sync(&items, Some(&permit), limits)
        .unwrap();
    assert_eq!(first.items, [json!({"label":"r2"}), json!({"label":"r3"})]);
    assert!(first.has_more);
    wire.cursor = Some(first.next_cursor.unwrap());
    let next = wire.compile_seek_plan(Some(&permit), limits).unwrap();
    let page = next.bind(&items).unwrap().run().unwrap();
    assert_eq!(page.items, [json!({"label":"r4"})]);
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
        wire.compile_scalar_plan(Some(&denied), limits).unwrap().bind(&items).unwrap().run(),
        Err(GuardedError::Denied(d)) if d.field == "id"
    ));
    assert!(!last.has_more);
    assert!(last.next_cursor.is_none());
}

#[test]
fn layered_permits_keep_user_fields_scopes_and_presentation_separate() {
    use std::future::IntoFuture;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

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
            if col.path != ["name"] { return None; }
            Some(|_, _| "***".into())
        }
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let permit = Permit::new(
        Row::filter(|r| !r.hidden),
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
    let source = || (&seed).permit(&permit);
    let wire = WireQuery::from_json_value(json!({
        "select": ["name"], "order_by": [{"field":"id","dir":"asc"}], "take":1
    }))
    .unwrap();
    let limits = WireLimits::default();
    let expected = vec![json!({"name":"***"})];
    let compiled = wire.compile_scalar_plan(Some(&permit), limits).unwrap();
    assert!(!compiled.plan().describe().contains("hidden"));
    drop(compiled.bind(source()).unwrap().into_future());
    let never = Monitor::lifecycle().on_start(|_| panic!("unpolled denial started"));
    drop(source().all().monitor(never).into_future());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        wire.execute_sync(source(), Some(&permit), limits).unwrap(),
        expected
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2); // sort and projection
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
    let saved = wire.compile_seek_plan(Some(&permit), limits).unwrap();
    assert_eq!(
        saved.bind(&seed).unwrap().run().unwrap().items,
        saved.bind(source()).unwrap().run().unwrap().items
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
    let mut direct_bound = Box::pin(compiled.bind(source()).unwrap().into_future());
    let std::task::Poll::Ready(Ok(direct_rows)) = direct_bound.as_mut().poll(&mut cx) else {
        panic!("expected direct bound rows")
    };
    assert_eq!(direct_rows, expected);
    let implicit = WireQuery {
        select: None,
        ..wire.clone()
    };
    assert_eq!(
        implicit.execute_sync(source(), None, limits).unwrap(),
        [json!({"id":2,"name":"***"})]
    );
    let guard = Guard::allow_unclassified().with(Private(calls.clone()));
    let ctx = ();
    let borrowed = (&seed).guarded(&guard, &ctx);
    let restricted = borrowed.permit(&permit);
    let first = vec![json!({"id":2,"name":"***"})];
    assert_eq!(
        implicit.execute_sync(&restricted, None, limits).unwrap(),
        first
    );
    let selection = implicit.compile_scalar_plan::<Row>(None, limits).unwrap();
    let page = implicit.compile_seek_plan::<Row>(None, limits).unwrap();
    for binding in [source(), restricted.clone()] {
        assert_eq!(selection.bind(&binding).unwrap().run().unwrap(), first);
        assert_eq!(
            page.bind(&binding).unwrap().run().unwrap(),
            implicit.execute_seek_sync(&binding, None, limits).unwrap()
        );
    }
    assert_eq!((&restricted).count().run().unwrap(), 2);
    assert_eq!(
        (&restricted).select(|r| r.id).rows().next_sync().unwrap(),
        Some(2)
    );
    let mut count = Box::pin((&restricted).count().into_future());
    assert!(matches!(
        count.as_mut().poll(&mut cx),
        std::task::Poll::Ready(Ok(2))
    ));

    let narrowed = permit.and_filter(&Row::filter(|r| r.id > 2));
    calls.store(0, Ordering::SeqCst);
    let names = WireQuery::from_json_value(json!({"select":["name"]})).unwrap();
    assert_eq!(
        names
            .execute_sync(source(), Some(&narrowed), limits)
            .unwrap(),
        expected
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1); // one projection
    let filter = WireQuery::from_json_value(json!({
        "filter":{"field":"id","op":"gt","value":1}
    }))
    .unwrap()
    .compile_filter(Some(&narrowed))
    .unwrap();
    for row in &seed {
        let result = filter.matches(row).unwrap();
        assert_eq!(result, row.id == 3);
        assert_eq!(
            result,
            filter
                .bind(std::slice::from_ref(row))
                .exists()
                .run()
                .unwrap()
        );
    }
    let second = Permit::from_filter(Row::filter(|r| r.hidden));
    assert!(wire
        .execute_sync(source(), Some(&second), limits)
        .unwrap()
        .is_empty());
    let wrapped = source().permit(&permit);
    assert_eq!(wrapped.sum(|r| r.id).run().unwrap(), 5);
    let narrow = source().permit(&second);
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
            if col.path != ["amount"] { return None; }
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
    let source = (&rows).guarded(&guard, &ctx);
    let query =
        WireQuery::from_json_value(json!({"order_by":[{"field":"id","dir":"asc"}]})).unwrap();
    let limits = WireLimits::default();
    let expected = vec![json!({"id":1,"amount":"0"}), json!({"id":2,"amount":"0"})];
    assert_eq!(query.execute_sync(&source, None, limits).unwrap(), expected);
    assert_eq!(
        query.execute_nested_sync(&source, None, limits).unwrap(),
        expected
    );
    assert_eq!(
        query
            .execute_seek_sync(&source, None, limits)
            .unwrap()
            .items,
        expected
    );
    let saved = query.compile_scalar_plan::<Account>(None, limits).unwrap();
    assert_eq!(saved.bind(&source).unwrap().run().unwrap(), expected);
    assert_eq!(
        saved.bind(&rows).unwrap().run().unwrap()[0],
        json!({"id":1,"amount":0,"hidden":true})
    );
    let permit = Permit::from_guard(guard.clone(), String::from("0"));
    assert_eq!(
        query.execute_sync(&rows, Some(&permit), limits).unwrap(),
        expected
    );
    let conflicting = Permit::from_guard(guard.clone(), String::from("***"));
    let masked = query
        .execute_sync(&source, Some(&conflicting), limits)
        .unwrap();
    assert_eq!(masked[0]["amount"], "[REDACTED]");
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    let mut pending = std::pin::pin!(query.execute_async(&source, None, limits));
    assert!(
        matches!(pending.as_mut().poll(&mut cx), std::task::Poll::Ready(Ok(rows)) if rows == expected)
    );
    let mut pending = std::pin::pin!(query.execute_seek_async(&source, None, limits));
    assert!(
        matches!(pending.as_mut().poll(&mut cx), std::task::Poll::Ready(Ok(page)) if page.items == expected)
    );
}

#[test]
fn every_cursor_consumer_retains_the_implicit_key_until_binding() {
    #[derive(Queryable)]
    struct Row { #[linqr(key)] id: i64, points: i64 }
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
    let mut q = WireQuery::from_json_value(json!({
        "select":["points"], "order_by":[{"field":"points","dir":"asc"}], "take":1
    })).unwrap();
    let cursor = q.execute_seek_sync(&rows, None, limits).unwrap().next_cursor.unwrap();
    let bound = (&rows).permit(&permit);
    q.cursor = Some(cursor.clone());
    let whole = q.compile_whole_plan::<Row>(None, limits).unwrap();
    let saved = whole.bind(&bound).unwrap().plan();
    assert!(matches!((&bound).apply(&saved).count().run(),
        Err(GuardedError::Denied(d)) if d.field == "id" && d.usage == ColumnUsage::Project));
    assert_eq!(rows.apply(&saved).count().run().unwrap(), 1);

    for token in [cursor, "broken".into()] {
        q.cursor = Some(token);
        macro_rules! denied {
            ($result:expr) => {
                match $result {
                    Err(WireExecError::Wire(WireError::AccessDenied(d)))
                    | Err(WireExecError::Source(GuardedError::Denied(d))) => {
                        assert_eq!((d.field.as_str(), d.usage), ("id", ColumnUsage::Project));
                    }
                    other => panic!("expected key denial, got {other:?}"),
                }
            };
        }
        denied!(q.execute_sync(&rows, Some(&permit), limits));
        denied!(q.execute_sync(&bound, None, limits));
        denied!(q.execute_nested_sync((&rows).guarded(&guard, &()), None, limits));
        denied!(q.execute_seek_sync(&bound, None, limits));
        let compiled = q.compile_whole_plan::<Row>(None, limits).unwrap();
        match compiled.bind(&bound) {
            Ok(query) => assert!(matches!(query.count().run(), Err(GuardedError::Denied(d)) if d.field == "id")),
            Err(WireError::AccessDenied(d)) => assert_eq!(d.field, "id"),
            Err(other) => panic!("expected key denial, got {other:?}"),
        }
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let mut fut = Box::pin(q.execute_async(&bound, None, limits));
        let std::task::Poll::Ready(result) = fut.as_mut().poll(&mut cx) else { panic!("expected ready") };
        denied!(result);
    }
}

#[test]
fn projected_values_are_veiled_without_diagnostic_access() {
    use std::sync::{Arc, Mutex};
    use linqr::ir::Scalar;
    #[derive(Queryable)]
    struct Row { id: i64, points: i64 }
    struct Rule;
    type Log = Arc<Mutex<Vec<ColumnUsage>>>;
    impl GuardContributor<Log> for Rule {
        fn check_column(&self, _: &ColumnDef, usage: ColumnUsage, _: &Log) -> AccessDecision {
            if usage == ColumnUsage::Explain { AccessDecision::Deny("diagnostic".into()) }
            else { AccessDecision::Abstain }
        }
        fn on_access(&self, _: &ColumnDef, usage: ColumnUsage, log: &Log) {
            log.lock().unwrap().push(usage);
        }
        fn veil(&self, col: &ColumnDef, _: &Log) -> Option<linqr::guard::Veil<Log>> {
            if col.path != ["id"] { return None; }
            Some(|_, _| "***".into())
        }
    }
    let log = Log::default();
    let rows = vec![Row { id: 1, points: 3 }, Row { id: 2, points: 5 }];
    let permit = Permit::from_guard(Guard::allow_unclassified().with(Rule), log.clone());
    let q = WireQuery::from_json_value(json!({"select":["id","points"]})).unwrap();
    let result = q.execute_sync(&rows, Some(&permit), WireLimits::default()).unwrap();
    assert_eq!(result, [json!({"id":"***","points":3}), json!({"id":"***","points":5})]);
    assert_eq!(*log.lock().unwrap(), [ColumnUsage::Project; 2]);
    assert_eq!(permit.present(&Row::schema().columns[1], &Scalar::I64(3)), "[REDACTED]");
}

#[test]
fn cursor_windows_only_require_keys_and_the_final_projection() {
    #[derive(Queryable)]
    struct Row { #[linqr(key)] id: i64, points: i64, internal: i64 }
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
    let rows = vec![Row { id: 1, points: 5, internal: 7 }, Row { id: 2, points: 6, internal: 8 }];
    let source = rows.permit(&Permit::from_guard(Guard::allow_unclassified().with(HideInternal), ()));
    let limits = WireLimits::default();
    let mut q = WireQuery::from_json_value(json!({
        "order_by": [{"field": "points", "dir": "asc"}], "take": 1
    })).unwrap();
    let next = q.execute_seek_sync(&source, None, limits).unwrap().next_cursor.unwrap();
    for (cursor, expected) in [(None, 5), (Some(next), 6)] {
        q.cursor = cursor;
        let page = q.compile_whole_plan::<Row>(None, limits).unwrap();
        assert_eq!(page.bind(&source).unwrap().count().run().unwrap(), 1);
        assert_eq!(page.bind(&source).unwrap().select(|t| t.points).all().run().unwrap(), [expected]);
        assert!(matches!(page.bind(&source).unwrap().all().run(),
            Err(GuardedError::Denied(d)) if d.field == "internal"));
    }
}

#[test]
fn runtime_keys_form_one_order_in_caller_order() {
    use linqr::ir::{ExprNode, FieldId, LogicalStage};
    let query = WireQuery::from_json_value(json!({
        "order_by": [
            {"field":"priority","dir":"desc"}, {"field":"title","dir":"asc"},
            {"field":"state","dir":"asc"}, {"field":"id","dir":"desc"}
        ],
        "select":["id"]
    })).unwrap();
    let selection = query.compile_scalar_plan::<Ticket>(None, WireLimits::default()).unwrap();
    let plan = selection.plan();
    let sorts: Vec<_> = plan.stages().iter().filter_map(|stage| match stage {
        LogicalStage::Sort(keys) => Some(keys),
        _ => None,
    }).collect();
    assert_eq!(sorts.len(), 1);
    let expected = [(3, SortDir::Desc), (2, SortDir::Asc), (4, SortDir::Asc), (0, SortDir::Desc)];
    assert_eq!(sorts[0].len(), expected.len());
    for (key, (field, dir)) in sorts[0].iter().zip(expected) {
        assert_eq!(plan.arena().node(key.expr), &ExprNode::Field(FieldId(field)));
        assert_eq!(key.dir, dir);
    }
}

#[test]
fn binary_literals_decode_complete_ascii_pairs() {
    #[derive(Queryable)]
    struct Payload { bytes: Vec<u8> }
    let query = |value| WireQuery::from_json_value(json!({
        "filter": {"field": "bytes", "op": "eq", "value": value}
    })).unwrap().compile_filter::<Payload>(None);
    let rows = vec![Payload { bytes: vec![0, 255, 171] }];
    assert!(query("0x00ffAB").unwrap().bind(&rows).exists().run().unwrap());
    for value in ["0x0", "0xGG", "0xé"] {
        assert!(matches!(query(value), Err(WireError::TypeMismatch { .. })));
    }
}

#[test]
fn a_cursor_requires_public_keys_including_the_implicit_tie_breaker() {
    #[derive(Queryable)]
    struct Item { id: i64, rank: i64 }
    struct Visible;
    impl GuardContributor<()> for Visible {
        fn check_column(&self, _: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
            AccessDecision::Permit
        }
        fn veil(&self, col: &ColumnDef, _: &()) -> Option<linqr::guard::Veil<()>> {
            if col.path == ["id"] { Some(|_, _| "hidden".into()) } else { None }
        }
    }
    let guarded = Guard::new().with(Visible);
    let ranked = Item::plan().order_by(|r| r.rank).select(|r| r.rank);
    assert!(Guard::new().check(&ranked, &()).is_err());
    guarded.check(&ranked, &()).unwrap();
    for key in ["id", "rank"] {
        let q = WireQuery::from_json_value(json!({
            "order_by": [{"field":key, "dir":"asc"}], "select":["rank"], "take":1
        })).unwrap();
        let permit = Permit::<Item>::from_guard(guarded.clone(), ());
        let rows = Vec::<Item>::new();
        assert!(q.execute_seek_sync(&rows, Some(&permit), WireLimits::default()).is_err());
    }
}

#[test]
fn a_row_object_names_each_field_once() {
    let limits = WireLimits::default();
    let query = WireQuery::from_json_value(json!({
        "order_by": [{"field": "id"}], "select": ["id", "title", "id"]
    })).unwrap();
    let repeated = Some(WireError::DuplicateProjection("id".into()));
    assert_eq!(query.compile_scalar_plan::<Ticket>(None, limits).err(), repeated);
    assert_eq!(query.compile_seek_plan::<Ticket>(None, limits).err(), repeated);

    let tool = mcp_query_tool_descriptor::<Ticket>("tickets", "Query tickets", None, limits.max_take);
    assert_eq!(tool["inputSchema"]["properties"]["select"]["uniqueItems"], json!(true));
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
        let parsed = WireQuery::from_json_value(json!({ "filter": filter }));
        assert!(matches!(parsed, Err(WireError::Json(_))), "{filter} parsed as {parsed:?}");
    }
    WireQuery::from_json_value(json!({ "filter": {"and": [leaf, {"not": leaf}]} })).unwrap();
}

#[test]
fn a_refused_column_reports_the_refusal_before_its_operand_is_read() {
    let permit = support_permit();
    let compile = |query: serde_json::Value, permit: Option<&Permit<Ticket>>| {
        WireQuery::from_json_value(query).unwrap()
            .compile_scalar_plan::<Ticket>(permit, WireLimits::default())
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
    assert!(compile(json!({"filter": {"field": "tenant_id", "op": "eq", "value": 42}}), Some(&permit)).is_none());
    assert!(matches!(
        compile(json!({"select": ["tenant_id"]}), Some(&permit)),
        Some(WireError::AccessDenied(denied)) if denied.usage == ColumnUsage::Project
    ));
    // The operand is read once the column is granted, and a missing name stays a missing name.
    assert!(matches!(compile(wrong_type, None), Some(WireError::TypeMismatch { .. })));
    assert!(matches!(
        compile(json!({"filter": {"field": "absent", "op": "eq", "value": 7}}), Some(&permit)),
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
    (1..=n).map(|id| Line { id, label: format!("line {id}") }).collect()
}

#[test]
fn a_field_sorts_once() {
    let limits = WireLimits::default();
    // Each sort key costs memory for every visible row, so a request cannot repeat one.
    let repeated = WireQuery::from_json_value(json!({
        "order_by": [{"field": "id"}, {"field": "label"}, {"field": "id", "dir": "desc"}]
    })).unwrap();
    let refused = Some(WireError::DuplicateSort("id".into()));
    assert_eq!(repeated.compile_scalar_plan::<Line>(None, limits).err(), refused);
    assert_eq!(repeated.compile_seek_plan::<Line>(None, limits).err(), refused);
    assert!(matches!(
        repeated.execute_sync(&lines(3), None, limits),
        Err(WireExecError::Wire(WireError::DuplicateSort(_)))
    ));

    let distinct = WireQuery::from_json_value(json!({
        "order_by": [{"field": "label", "dir": "desc"}, {"field": "id"}], "select": ["id"]
    })).unwrap();
    assert_eq!(
        distinct.execute_sync(&lines(3), None, limits).unwrap(),
        [json!({"id": 3}), json!({"id": 2}), json!({"id": 1})]
    );

    let tool = mcp_query_tool_descriptor::<Line>("lines", "Query lines", None, limits.max_take);
    assert_eq!(tool["inputSchema"]["properties"]["order_by"]["maxItems"], json!(2));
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
        let rows = q.execute_sync(&lines(5), None, WireLimits::default()).unwrap();
        rows.into_iter().map(|row| row["id"].clone()).collect()
    };

    let deepest = nested(MAX_FILTER_DEPTH);
    let from_value = WireQuery::from_json_value(deepest.clone()).unwrap();
    let from_text = WireQuery::from_json_str(&deepest.to_string()).unwrap();
    assert_eq!(from_value, from_text);
    // What was read writes back as the request that was sent.
    assert_eq!(serde_json::to_value(&from_value).unwrap()["filter"], deepest["filter"]);
    // The deepest filter negates the list an odd number of times; one level less restores it.
    assert_eq!(MAX_FILTER_DEPTH % 2, 0);
    assert_eq!(ids(&from_value), [json!(4), json!(5)]);
    let restored = WireQuery::from_json_value(nested(MAX_FILTER_DEPTH - 1)).unwrap();
    assert_eq!(ids(&restored), [json!(1), json!(2), json!(3)]);

    for too_deep in [nested(MAX_FILTER_DEPTH + 1), nested(MAX_FILTER_DEPTH + 40)] {
        let parsed = WireQuery::from_json_value(too_deep.clone());
        let Err(WireError::Json(reason)) = parsed else { panic!("a filter nested too deep was read") };
        assert!(reason.contains("nests deeper than 64 levels"), "{reason}");
        assert!(matches!(WireQuery::from_json_str(&too_deep.to_string()), Err(WireError::Json(_))));
    }
    // Lists nest by the same count as `not`.
    let listed = |depth: usize| {
        let mut filter = json!({"field": "id", "op": "eq", "value": 1});
        for level in 1..depth {
            filter = if level % 2 == 0 { json!({"and": [filter]}) } else { json!({"or": [filter]}) };
        }
        json!({ "filter": filter })
    };
    assert_eq!(ids(&WireQuery::from_json_value(listed(MAX_FILTER_DEPTH)).unwrap()), [json!(1)]);
    assert!(matches!(WireQuery::from_json_value(listed(MAX_FILTER_DEPTH + 1)), Err(WireError::Json(_))));

    // A key that appears twice is refused.
    let twice = r#"{"filter": {"not": {"field": "id", "op": "eq", "value": 1}, "not": {"field": "id", "op": "eq", "value": 2}}}"#;
    assert!(matches!(WireQuery::from_json_str(twice), Err(WireError::Json(_))));
    // A present null `value` is kept apart from an absent one.
    for leaf in [
        json!({"field": "label", "op": "eq", "value": null}),
        json!({"field": "label", "op": "is_null"}),
    ] {
        let read = WireQuery::from_json_value(json!({ "filter": leaf })).unwrap();
        assert_eq!(serde_json::to_value(&read).unwrap()["filter"], leaf);
    }
}

#[test]
fn the_in_lists_of_a_filter_share_one_length_limit() {
    let limits = WireLimits::default();
    let list = |from: i64, len: usize| json!({
        "field": "id", "op": "in", "value": (from..from + len as i64).collect::<Vec<_>>()
    });
    let query = |filter: Value| WireQuery::from_json_value(json!({ "filter": filter, "take": 2 })).unwrap();
    let refused = WireError::TooManyListValues { field: "id".into(), max: MAX_IN_VALUES };

    let rows = query(list(1, MAX_IN_VALUES)).execute_sync(&lines(5), None, limits).unwrap();
    assert_eq!(rows.len(), 2);
    let one_over = query(list(1, MAX_IN_VALUES + 1));
    assert_eq!(one_over.compile_scalar_plan::<Line>(None, limits).err().as_ref(), Some(&refused));
    assert_eq!(one_over.compile_filter::<Line>(None).err().as_ref(), Some(&refused));

    // A list is compared with every row, so several lists count as one total.
    let half = MAX_IN_VALUES / 2;
    let halves = query(json!({"or": [list(1, half), {"not": list(5_000, half)}]}));
    assert_eq!(halves.execute_sync(&lines(5), None, limits).unwrap().len(), 2);
    let over = query(json!({"or": [list(1, half), {"not": list(5_000, half + 1)}]}));
    assert_eq!(over.compile_scalar_plan::<Line>(None, limits).err().as_ref(), Some(&refused));
    assert_eq!(
        refused.to_string(),
        "the `in` lists of a filter hold more than 1024 values together (at `id`)"
    );

    let tool = mcp_query_tool_descriptor::<Line>("lines", "Query lines", None, limits.max_take);
    assert!(tool.to_string().contains(r#""maxItems":1024"#));
    let note = tool["inputSchema"]["$defs"]["filter"]["description"].as_str().unwrap();
    assert!(note.contains("64 levels") && note.contains("1024 values"));
}

#[test]
fn every_request_has_a_row_limit() {
    let all = lines(40);
    let count = |request: Value, limits: WireLimits| {
        WireQuery::from_json_value(request).unwrap().execute_sync(&all, None, limits).map(|rows| rows.len())
    };
    let limits = WireLimits { default_take: 5, max_take: 20 };
    assert_eq!(count(json!({}), limits).unwrap(), 5);
    assert_eq!(count(json!({"take": 20}), limits).unwrap(), 20);
    assert!(matches!(
        count(json!({"take": 21}), limits),
        Err(WireExecError::Wire(WireError::TakeExceedsLimit { requested: 21, max: 20 }))
    ));
    // A default above the maximum counts as the maximum.
    let wide = WireLimits { default_take: 1_000, max_take: 20 };
    assert_eq!(count(json!({}), wide).unwrap(), 20);
    assert_eq!(count(json!({"skip": 30}), wide).unwrap(), 10);

    // A keyset page without `take` receives the same default.
    let page = WireQuery::from_json_value(json!({"order_by": [{"field": "id"}]})).unwrap()
        .execute_seek_sync(&all, None, limits).unwrap();
    assert_eq!(page.items.len(), 5);
    assert!(page.has_more);
}

#[test]
fn an_error_message_escapes_and_shortens_request_text() {
    let limits = WireLimits::default();
    let refusal = |request: Value| {
        WireQuery::from_json_value(request).unwrap().compile_scalar_plan::<Line>(None, limits).err().unwrap()
    };
    // Control characters cannot start a line or drive a terminal from a log.
    let forged = "id\nINFO forged\u{1b}[31m";
    let unknown = refusal(json!({"filter": {"field": forged, "op": "eq", "value": 1}}));
    assert_eq!(unknown.to_string(), r"unknown field `id\nINFO forged\u{1b}[31m`");
    // The error value itself still holds the field as sent.
    assert_eq!(unknown, WireError::UnknownField(forged.into()));

    // Long text is cut, whether it is a field name or a refused value.
    let long_field = refusal(json!({"filter": {"field": "x".repeat(5_000), "op": "eq", "value": 1}})).to_string();
    assert!(long_field.chars().count() < 200 && long_field.ends_with("…`"), "{long_field}");
    let long_value = refusal(json!({"filter": {"field": "id", "op": "eq", "value": "y".repeat(5_000)}})).to_string();
    assert!(long_value.chars().count() < 250 && long_value.ends_with('…'), "{long_value}");
}

#[test]
fn analytical_wire_terminals_distinct_summarize_group_by_and_mcp_output_schema() {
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
    let q_sw = WireQuery::from_json_value(json!({
        "filter": {"field": "title", "op": "istarts_with", "value": "login"},
        "terminal": "count"
    }))
    .unwrap();
    assert_eq!(
        q_sw.answer_sync(&rows, Some(&permit), limits).unwrap(),
        WireResponse::Count(1)
    );

    let q_ew = WireQuery::from_json_value(json!({
        "filter": {"field": "title", "op": "iends_with", "value": "EXPORT"},
        "terminal": "exists"
    }))
    .unwrap();
    assert_eq!(
        q_ew.answer_sync(&rows, Some(&permit), limits).unwrap(),
        WireResponse::Exists(true)
    );

    // 2. distinct projection under Permit.
    let q_dist = WireQuery::from_json_value(json!({
        "select": ["state"],
        "distinct": true
    }))
    .unwrap();
    let WireResponse::Rows(mut dist_rows) =
        q_dist.answer_sync(&rows, Some(&permit), limits).unwrap()
    else {
        panic!("expected Rows");
    };
    dist_rows.sort_by_key(|v| v["state"].as_str().unwrap().to_owned());
    assert_eq!(
        dist_rows,
        vec![json!({"state": "Closed"}), json!({"state": "Open"})]
    );

    // 3. summarize under Permit row scope (tenant_id == 42 has priority 10, 20, 30 -> sum 60).
    let q_sum = WireQuery::from_json_value(json!({
        "summarize": {
            "n": {"op": "count"},
            "total": {"op": "sum", "field": "priority"},
            "hi": {"op": "max", "field": "priority"}
        }
    }))
    .unwrap();
    let WireResponse::Summary(summary) =
        q_sum.answer_sync(&rows, Some(&permit), limits).unwrap()
    else {
        panic!("expected Summary");
    };
    assert_eq!(summary["n"], json!(3));
    assert_eq!(summary["total"], json!(60));
    assert_eq!(summary["hi"], json!(30));

    // 4. group_by + aggregates + post-group order_by.
    let q_grp = WireQuery::from_json_value(json!({
        "group_by": ["state"],
        "aggregates": {
            "n": {"op": "count"},
            "pts": {"op": "sum", "field": "priority"}
        },
        "order_by": [{"field": "pts", "dir": "desc"}]
    }))
    .unwrap();
    let WireResponse::Groups(groups) =
        q_grp.answer_sync(&rows, Some(&permit), limits).unwrap()
    else {
        panic!("expected Groups");
    };
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0]["state"], json!("Open"));
    assert_eq!(groups[0]["pts"], json!(40));
    assert_eq!(groups[1]["state"], json!("Closed"));
    assert_eq!(groups[1]["pts"], json!(20));

    // 5. Unpermitted column AND veiled column in group_by are denied.
    for col in ["secret_token", "customer_email"] {
        let q_denied = WireQuery::from_json_value(json!({
            "group_by": [col],
            "aggregates": {"n": {"op": "count"}}
        }))
        .unwrap();
        assert!(matches!(
            q_denied.answer_sync(&rows, Some(&permit), limits),
            Err(WireExecError::Wire(WireError::AccessDenied(_)))
        ));
    }

    // 6. MCP descriptor includes operator-discriminated filter branches and outputSchema.
    let tool = mcp_query_tool_descriptor::<Ticket>("tickets", "Query tickets", Some(&permit), 50);
    assert!(tool.get("outputSchema").is_some());
    assert!(tool["inputSchema"]["properties"].get("group_by").is_some());
    assert!(tool["inputSchema"]["properties"].get("summarize").is_some());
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

    let schema = entity_json_schema::<Nic>(None);
    assert_eq!(schema["properties"]["state"]["enum"], json!(["usb-c", "up", "down"]));

    let rows = vec![
        Nic { id: 1, state: LinkState::Down },
        Nic { id: 2, state: LinkState::UsbC },
        Nic { id: 3, state: LinkState::Up },
    ];
    let q = WireQuery::from_json_value(json!({
        "filter": { "field": "state", "op": "in", "value": ["usb-c", "up"] },
        "order_by": [{ "field": "state", "dir": "asc" }],
        "select": ["id", "state"]
    }))
    .unwrap();
    let out = q.execute_sync(&rows, None, WireLimits::default()).unwrap();
    // Declaration order: UsbC (ord 0, "usb-c") before Up (ord 1, "up") — NOT alphabetical!
    assert_eq!(
        out,
        vec![
            json!({ "id": 2, "state": "usb-c" }),
            json!({ "id": 3, "state": "up" }),
        ]
    );

    // Rust identifier is rejected when renamed.
    let bad = WireQuery::from_json_value(json!({
        "filter": { "field": "state", "op": "eq", "value": "UsbC" }
    }))
    .unwrap();
    assert!(matches!(
        bad.execute_sync(&rows, None, WireLimits::default()),
        Err(WireExecError::Wire(WireError::TypeMismatch { .. }))
    ));
}

#[test]
fn veiled_columns_are_rejected_in_summarize_distinct_and_group_by_without_spurious_explain_access() {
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
        Ticket::filter(|t| t.tenant_id == 42),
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
            meta: Meta { region: "us".into() },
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
            meta: Meta { region: "eu".into() },
        },
    ];
    let limits = WireLimits::default();

    // 1. `group_by: ["state"]` succeeds even though `state` denies `Explain`, and never fires
    // spurious `on_access(ColumnUsage::Explain)` callbacks.
    let grp = WireQuery::from_json_value(json!({
        "group_by": ["state"],
        "aggregates": { "n": { "op": "count" } }
    }))
    .unwrap();
    let WireResponse::Groups(groups) = grp.answer_sync(&rows, Some(&permit), limits).unwrap() else {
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

    // 2. `summarize` on a veiled column is refused even when Filter + Project are permitted.
    let sum_leak = WireQuery::from_json_value(json!({
        "summarize": { "leak": { "op": "min", "field": "customer_email" } }
    }))
    .unwrap();
    assert!(matches!(
        sum_leak.answer_sync(&rows, Some(&permit), limits),
        Err(WireExecError::Wire(WireError::AccessDenied(_)))
    ));

    // 3. `distinct` on a veiled column is refused.
    let dist_leak = WireQuery::from_json_value(json!({
        "select": ["customer_email"],
        "distinct": true
    }))
    .unwrap();
    assert!(matches!(
        dist_leak.execute_sync(&rows, Some(&permit), limits),
        Err(WireExecError::Wire(WireError::AccessDenied(_)))
    ));

    // 4. `distinct` honors `order_by` on selected columns and rejects unselected `order_by`.
    let dist_ordered = WireQuery::from_json_value(json!({
        "select": ["state"],
        "distinct": true,
        "order_by": [{ "field": "state", "dir": "desc" }]
    }))
    .unwrap();
    assert_eq!(
        dist_ordered.execute_sync(&rows, Some(&permit), limits).unwrap(),
        vec![json!({ "state": "Closed" }), json!({ "state": "Open" })]
    );

    let dist_bad_sort = WireQuery::from_json_value(json!({
        "select": ["state"],
        "distinct": true,
        "order_by": [{ "field": "priority", "dir": "asc" }]
    }))
    .unwrap();
    assert!(matches!(
        dist_bad_sort.execute_sync(&rows, Some(&permit), limits),
        Err(WireExecError::Wire(WireError::TypeMismatch { .. }))
    ));

    // 5. MCP descriptor omits veiled `customer_email` from `group_by` and aggregate field enums.
    let tool = mcp_query_tool_descriptor::<Ticket>("t", "d", Some(&permit), 50);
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

    let schema = entity_json_schema::<VecRow>(None);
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
    let q_eq = WireQuery::from_json_value(json!({
        "filter": { "field": "embedding", "op": "eq", "value": [1.0, -0.0, 0.0] },
        "order_by": [{ "field": "id", "dir": "asc" }]
    }))
    .unwrap();
    assert_eq!(
        q_eq.execute_sync(&rows, None, limits).unwrap(),
        vec![json!({ "id": 1, "embedding": [1.0, 0.0, 0.0], "backup": null })]
    );

    // Optional vector equality.
    let q_opt = WireQuery::from_json_value(json!({
        "filter": { "field": "backup", "op": "eq", "value": [1.0, 0.0, 0.0] },
        "select": ["id", "backup"]
    }))
    .unwrap();
    assert_eq!(
        q_opt.execute_sync(&rows, None, limits).unwrap(),
        vec![json!({ "id": 2, "backup": [1.0, 0.0, 0.0] })]
    );

    // Wrong vector length is rejected.
    let q_dim = WireQuery::from_json_value(json!({
        "filter": { "field": "embedding", "op": "eq", "value": [1.0, 0.0] }
    }))
    .unwrap();
    assert!(matches!(
        q_dim.execute_sync(&rows, None, limits),
        Err(WireExecError::Wire(WireError::ValueOutOfRange { .. }))
    ));

    // Ordered comparison and sorting on vectors are rejected.
    let q_ord = WireQuery::from_json_value(json!({
        "filter": { "field": "embedding", "op": "gt", "value": [1.0, 0.0, 0.0] }
    }))
    .unwrap();
    assert!(matches!(
        q_ord.execute_sync(&rows, None, limits),
        Err(WireExecError::Wire(WireError::TypeMismatch { .. }))
    ));

    let q_sort = WireQuery::from_json_value(json!({
        "order_by": [{ "field": "embedding", "dir": "asc" }]
    }))
    .unwrap();
    assert!(matches!(
        q_sort.execute_sync(&rows, None, limits),
        Err(WireExecError::Wire(WireError::TypeMismatch { .. }))
    ));
}
