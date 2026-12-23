# linqr-codec

Text query parser, formatter, and multi-format row encoder for [`linqr`](https://crates.io/crates/linqr), letting operators query registered entities from a CLI or console:

```text
tickets where open = true and points >= 8 orderby points desc select id, points
```

```sh
cargo add linqr linqr-codec linqr-wire
```

Minimum supported Rust version: `1.89` (no async runtime required).

Register an entity once with `Codec::builder()`, and `decode` validates field names and literal types and returns a [`WireQuery`](https://github.com/sylin-org/LinqR/tree/main/adapters/linqr-wire) together with the entity name and any host-defined trailing clauses.

[Build a console from scratch](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Build-a-query-language.md) · [Choose compatible crates](https://github.com/sylin-org/LinqR/blob/main/docs/COMPATIBILITY.md#choose-dependencies)

## Decoding and answering a console query

The code below uses the `serde_json::json!` macro. Add its crate to the example project.

```sh
cargo add serde_json
```

This example decodes a text query for open tickets worth at least 8 points and executes it under a tenant `Permit` (hiding ticket 44, which belongs to tenant 2):

```rust
use linqr::prelude::*;
use linqr_codec::Codec;
use linqr_wire::{WireLimits, WireResponse};
use serde_json::json;

#[derive(Queryable)]
struct Ticket {
    id: i64,
    tenant: i64,
    open: bool,
    points: i64,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let codec = Codec::builder().entity::<Ticket>("tickets").build()?;
    let command = codec.decode(
        "tickets where open = true and points >= 8 orderby points desc select id, points"
    )?;
    assert_eq!(command.entity, "tickets");
    assert!(command.clauses.is_empty());

    let rows = vec![
        Ticket { id: 42, tenant: 1, open: true, points: 8 },
        Ticket { id: 43, tenant: 1, open: true, points: 13 },
        Ticket { id: 44, tenant: 2, open: true, points: 21 },
    ];
    let permit = Permit::from_filter(Ticket::filter(|t| t.tenant == 1));
    let limits = WireLimits { default_take: 10, max_take: 50 };
    let answer = command.query.answer_sync(&rows, Some(&permit), limits)?;
    assert_eq!(answer, WireResponse::Rows(vec![
        json!({"id": 43, "points": 13}),
        json!({"id": 42, "points": 8}),
    ]));

    let text = codec.encode(&command);
    assert_eq!(codec.decode(&text)?, command);
    Ok(())
}
```

Use `answer_sync` or `answer_async` to dispatch whichever terminal the command requested (for example, `tickets where open = true count` returns `WireResponse::Count`). For private columns or veiled values, pass a `Permit::new(...)` with column grants (see [`linqr-wire`'s column-grant example](https://github.com/sylin-org/LinqR/blob/main/adapters/linqr-wire/README.md#column-grants-and-veiling)) and expose only permitted fields in help and diagnostics.

## Supported syntax

`Codec` checks field names and literal types, reports UTF-8 byte spans, enforces the same nesting depth (64) and `in`-list value cap (1,024) as `linqr-wire`, and suggests nearby field names on typos. Use `Codec::describe` for grammar discovery and `Codec::encode` to format a parsed command back to text.

| Category | Accepted tokens |
| --- | --- |
| Clauses | `where`, `orderby` (`order_by`, `sortby`, `sort_by`), `select` (`fields`), `distinct`, `skip`, `take`, `count`, `exists` |
| Comparisons | `=` / `==` / `eq`, `!=` / `<>` / `ne`, `<` / `lt`, `<=` / `le` / `lte`, `>` / `gt`, `>=` / `ge` / `gte`, `in (...)` |
| Text & null checks | `contains` / `~` / `like`, `starts_with`, `ends_with`, `icontains` / `ilike`, `istarts_with`, `iends_with`, `ieq`, `is null` / `is_null`, `is not null` / `is_not_null` |
| Combinators | `and`, `or`, `not`, parentheses `(...)` |

## Application-specific clauses

`Codec::builder()` can register custom flags, keyword values, key-value pairs, and nested queries while checking for collisions with the relational grammar. The host interprets those clauses:

```rust
use linqr::prelude::*;
use linqr_codec::{Codec, HotCodecCache};

#[derive(Queryable)]
struct Ticket { id: i64, open: bool }

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let codec = Codec::builder()
        .entity_with_aliases::<Ticket>("tickets", &["queue"])
        .keyword("as", &[])
        .clause_values("as", &["json", "table"])
        .build()?;
    let cache = HotCodecCache::new(codec, 64);
    let request = cache.decode_command_hot("queue where open = true count as table", 1)?;
    assert_eq!(request.entity, "tickets");
    assert_eq!(request.clauses.value("as"), Some("table"));
    assert_eq!(request.query.terminal, Some(linqr_wire::WireTerminal::Count));
    Ok(())
}
```

`HotCodecCache` stores input text and decoded literal values up to its configured capacity, so advance the epoch whenever schema or host context changes and always apply current caller permissions at execution time.

## Output formats

This crate also holds multi-format row encoding for wire responses: `WireFormat::parse` and `WireFormat::from_accept_header` select JSON, NDJSON, CBOR, CBOR sequences, or Protobuf; `encode_rows` serializes result rows; and `proto_schema` generates a Protobuf schema without invoking `protoc`.

## Documentation

[API docs](https://docs.rs/linqr-codec) · [Build a query language](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Build-a-query-language.md) · [`linqr-wire`](https://github.com/sylin-org/LinqR/blob/main/adapters/linqr-wire/README.md)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
