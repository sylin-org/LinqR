# linqr-codec

Give your Rust application a query language. A teammate can ask a
support console for the biggest open tickets in one line.

```text
tickets where open = true and points >= 8 orderby points desc select id, points
```

Register `Ticket` once. The codec checks the fields and values and returns
a [`WireQuery`](https://github.com/sylin-org/LinqR/tree/main/adapters/linqr-wire)
along with the entity name and any clauses your application defines.

[Build a console from scratch](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Build-a-query-language.md) · [Choose compatible crates](https://github.com/sylin-org/LinqR/blob/main/docs/COMPATIBILITY.md#choose-dependencies)

## A review queue in a support console

The command asks for open tickets worth eight points or more. The host
also restricts the source to the caller's tenant. Ticket 44 scores highest
but belongs to a different tenant.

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

Use `answer_sync` or `answer_async` to dispatch the requested terminal.
For example, `tickets where open = true count` produces a scalar count. The
example restricts rows. Applications that restrict columns should use
column grants as well and expose only the permitted fields in help and
diagnostics. The codec's grammar descriptor describes the registered schema.

## Which commands are available?

The codec checks field names and literal types, reports UTF-8 byte spans
and suggests nearby field names. It supports `where`, `orderby`, `select`,
`distinct`, `skip`, `take`, `count` and `exists`. Use `Codec::describe` for
grammar discovery and `Codec::encode` to format a parsed command.

## Add application syntax

The builder accepts flags, keyword values, key-value pairs and nested
queries. It checks for collisions with the relational grammar. The host
owns the meaning of every additional clause. In this example the console
uses the requested format when it renders the result.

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

A cache entry contains the input text and decoded values. Use a bounded
capacity and choose the cache lifetime accordingly. Changing the caller's
epoch bypasses older entries. Always apply current permissions at execution.

## Output formats

Use `WireFormat::parse` or `WireFormat::from_accept_header` to select
JSON, NDJSON, CBOR, CBOR sequences or Protobuf. `encode_rows` encodes
the result rows and `proto_schema` generates a Protobuf schema without
running `protoc`. Choose a schema appropriate for the recipient.

## Versions

Every LinqR crate in a build has the same version. During
[LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude), which covers every release before
`1.0.0`, an API can change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
