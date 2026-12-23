# linqr-wire

JSON query boundary for [`linqr`](https://crates.io/crates/linqr): deserialize client or tool requests, enforce row scopes, column permits, and row limits, and return presented JSON results.

```sh
cargo add linqr linqr-wire
```

Minimum supported Rust version: `1.89` (no async runtime required; supports both sync and async sources).

## Executing a guarded JSON query

The code below uses the `serde_json::json!` macro. Add its crate to the example project.

```sh
cargo add serde_json
```

In this example, a client requests open tickets sorted by points descending, while the application restricts execution to tenant 42 (hiding ticket 43):

```rust
use linqr::guard::Permit;
use linqr::prelude::*;
use linqr_wire::{WireLimits, WireQuery};
use serde_json::json;

#[derive(Queryable)]
struct Ticket {
    id: u64,
    tenant_id: u64,
    open: bool,
    points: i64,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let tickets = vec![
        Ticket { id: 41, tenant_id: 42, open: true, points: 3 },
        Ticket { id: 42, tenant_id: 42, open: true, points: 8 },
        Ticket { id: 43, tenant_id: 7, open: true, points: 13 },
    ];

    // A request as a client or an agent sends it.
    let request = WireQuery::from_json_value(json!({
        "filter": { "field": "open", "op": "eq", "value": true },
        "order_by": [{ "field": "points", "dir": "desc" }],
        "select": ["id", "points"]
    }))?;

    // The caller sees tenant 42 only, whatever the request asks for.
    let permit = Permit::from_filter(Ticket::filter(|t| t.tenant_id == 42));
    let limits = WireLimits { default_take: 10, max_take: 50 };
    let rows = request.execute_sync(&tickets, Some(&permit), limits)?;

    assert_eq!(rows, [json!({ "id": 42, "points": 8 }), json!({ "id": 41, "points": 3 })]);
    Ok(())
}
```

Even an unfiltered request stays restricted to tenant 42.

## Column grants and veiling

`Permit::from_filter` restricts rows while leaving columns readable. To refuse private columns or veil sensitive values before they reach JSON or schema discovery, pair the row filter with a `GuardContributor` in `Permit::new`:

```rust
use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, Permit, Veil};
use linqr::ir::ColumnDef;
use linqr::prelude::*;
use linqr_wire::{entity_json_schema, WireError, WireExecError, WireLimits, WireQuery};
use serde_json::json;

#[derive(Queryable)]
struct Ticket {
    id: u64,
    tenant_id: u64,
    secret_token: String,
    customer_email: String,
}

struct SupportGuard;

impl GuardContributor<()> for SupportGuard {
    fn check_column(&self, col: &ColumnDef, _usage: ColumnUsage, _: &()) -> AccessDecision {
        if col.path == ["secret_token"] {
            AccessDecision::Deny("secret_token is private".into())
        } else {
            AccessDecision::Abstain
        }
    }

    fn veil(&self, col: &ColumnDef, _: &()) -> Option<Veil<()>> {
        if col.path != ["customer_email"] {
            return None;
        }
        Some(|value, _| match value {
            Scalar::Str(s) => format!("***@{}", s.split('@').nth(1).unwrap_or("***")),
            _ => "***".into(),
        })
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let permit = Permit::new(
        Ticket::filter(|t| t.tenant_id == 42),
        Guard::allow_unclassified().with(SupportGuard),
        (),
    );

    // Denied columns disappear from generated JSON Schemas and MCP descriptors.
    let schema = entity_json_schema::<Ticket>(Some(&permit));
    assert!(schema["properties"].get("secret_token").is_none());

    let tickets = vec![Ticket {
        id: 1,
        tenant_id: 42,
        secret_token: "tok_live".into(),
        customer_email: "alice@example.com".into(),
    }];
    let limits = WireLimits::default();

    // Touching a denied column fails with AccessDenied before reading operands.
    let bad = WireQuery::from_json_value(json!({
        "filter": { "field": "secret_token", "op": "eq", "value": "tok_live" }
    }))?;
    assert!(matches!(
        bad.execute_sync(&tickets, Some(&permit), limits),
        Err(WireExecError::Wire(WireError::AccessDenied(_)))
    ));

    // Veiled columns are masked in JSON output.
    let ok = WireQuery::from_json_value(json!({ "select": ["id", "customer_email"] }))?;
    let rows = ok.execute_sync(&tickets, Some(&permit), limits)?;
    assert_eq!(rows, [json!({ "id": 1, "customer_email": "***@example.com" })]);
    Ok(())
}
```

## Wire JSON reference

`WireQuery` accepts the following top-level JSON fields (`deny_unknown_fields`):

| Field | Shape | Purpose |
| --- | --- | --- |
| `filter` | Predicate object or `{"and": [...]}` / `{"or": [...]}` / `{"not": {...}}` | Filter expression (`{"field", "op", "value"}`, omitting `value` for `is_null` / `is_not_null`) |
| `order_by` | `[{"field": "...", "dir": "asc" \| "desc"}]` | Sort keys (each field at most once) |
| `select` | `["field1", "nested.field2"]` | Projected columns (each field at most once) |
| `distinct` | `bool` | Deduplicate projected rows |
| `skip` / `take` | `usize` | Window offset and row limit (capped by `WireLimits::max_take`) |
| `cursor` | `string` | Opaque keyset token for `execute_seek_*` |
| `terminal` | `"count"` \| `"exists"` | Whole-query scalar terminal (dispatched via `answer_*`) |
| `summarize` | `{"alias": {"op": "count"\|"sum"\|"avg"\|"min"\|"max", "field": "..."}}` | Whole-query multi-measure summary (`answer_*`) |
| `group_by` / `aggregates` | `["key"]` + `{"alias": {"op": ..., "field": ...}}` | Grouped aggregation (`answer_*`) |

Supported filter `op` values: `eq`, `ne`, `lt`, `le`, `gt`, `ge`, `in`, `contains`, `starts_with`, `ends_with`, `icontains`, `istarts_with`, `iends_with`, `ieq`, `is_null`, `is_not_null`.

- Use `execute_sync` / `execute_async` when the endpoint only serves row lists (`Vec<serde_json::Value>`), or `execute_seek_sync` / `execute_seek_async` for stateless keyset pages (`WireSeekPage`).
- Use `answer_sync` / `answer_async` (or reusable `compile_answer`) when requests may return any `WireResponse` (`Rows`, `Count`, `Exists`, `Summary`, `Groups`).
- Pair with [`linqr-codec`](https://github.com/sylin-org/LinqR/blob/main/adapters/linqr-codec/README.md) to parse console text into `WireQuery`, or to encode `WireResponse` rows into NDJSON, CBOR, or Protobuf (`WireFormat`, `encode_rows`, `proto_schema`).

## Validation, limits, and encoding

`WireQuery` compiles filters, sorting, projections, and windows against the entity schema and binds all values as parameters. A `Permit` controls which columns may be filtered, sorted, or returned; refused columns return `WireError::AccessDenied` without disclosing their type. The `execute_*` and `answer_*` methods check both the permit and any source grants before reading operands, and return JSON objects with veiled columns already masked.

Every request runs under `WireLimits`. Each field may appear at most once in `order_by`, filters nest up to 64 levels (63 levels when parsed from JSON text because of the JSON reader's own nesting limit), and `in` lists hold at most 1,024 values in total. Error messages escape control characters and truncate long snippets; enforce request body size limits and execution timeouts at your HTTP or RPC layer.

Output values round-trip as valid request literals: byte strings use hex (with or without `0x`) or `base64:`-prefixed base64; dates use `YYYY-MM-DD` (signed outside 0000 to 9999, such as `-0044-03-15` or `+10000-01-01`); unit enums use their canonical `QueryableEnum::VARIANTS` names (customizable via `#[linqr(rename_all = "...")]` / `#[linqr(rename = "...")]`). For floating-point parameters, integer literals must be exactly representable at the field's width (for `f32`, `16777216` is accepted while `16777217`, `16777217.0`, and `1.6777217e7` are rejected), fractional values round at the target width, and nonzero values that underflow to zero are rejected. Veiled columns are masked in row projections and rejected in `distinct`, `group_by`, and `summarize`/`aggregates` so raw values cannot leak through grouping or reductions.

`entity_json_schema` and `mcp_query_tool_descriptor` describe the permitted query surface as JSON Schema and as an MCP tool definition.

## Documentation

[API docs](https://docs.rs/linqr-wire) · [Binding a wire query](https://github.com/sylin-org/LinqR/blob/main/docs/ADAPTERS.md#binding-a-wire-query) · [Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
