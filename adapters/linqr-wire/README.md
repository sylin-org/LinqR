# linqr-wire

Accept a query as JSON from an untrusted client and run it as a typed
[`linqr`](https://crates.io/crates/linqr) plan.

`WireQuery` deserializes a filter, an order, a projection and a window, then
compiles them against an entity's schema. Values bind as parameters. A
`Permit` decides which columns a request can filter, sort and return, and a
refused column reports the refusal and nothing about its type. The `execute_*`
methods ask the permit and any grant the source carries before they read an
operand. Rows come back as JSON objects, with veiled columns already replaced.

A request is bounded whatever it holds. `WireLimits` gives every request a row
limit. A field sorts once, a filter nests at most 64 levels, and its `in` lists
hold at most 1,024 values together. Read from text, a chain of `and` or `or`
meets the JSON reader's own nesting limit first and reads to 63 levels. An error
message escapes control characters and shortens long request text. Limit the
size of the request body where you receive it.

A value a row returns is a literal a request can send back. A byte string is
hex, with or without `0x`; base64 is read only after `base64:`. A day is
`YYYY-MM-DD`, and a year outside 0000 to 9999 carries its sign: `-0044-03-15`,
`+10000-01-01`. Unit enums use their canonical `QueryableEnum::VARIANTS` names
(customizable with `#[linqr(rename_all = "...")]` / `#[linqr(rename = "...")]`).
Veiled columns are masked in row projections and refused in `distinct`,
`group_by`, and `summarize`/`aggregates` so masked values cannot leak through
grouping or reductions.

`entity_json_schema` and `mcp_query_tool_descriptor` describe the permitted
surface as JSON Schema and as an MCP tool, for REST endpoints and agents.

## Example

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

## Documentation

[Binding a wire query](https://github.com/sylin-org/LinqR/blob/main/docs/ADAPTERS.md#binding-a-wire-query) ·
[Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md)

## Versions

Every LinqR crate in a build has the same version. During
[LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude), which covers every release before
`1.0.0`, an API can change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
