# linqr-codec

Text query parser, formatter, and multi-format row encoder for [`linqr`](https://crates.io/crates/linqr), letting operators query registered entities from a CLI or console:

```text
tickets where open = true and points >= 8 orderby points desc select id, points
```

```sh
cargo add linqr linqr-codec linqr-wire
```

Minimum supported Rust version: `1.89` (no async runtime required).

Bind `Console::new("tickets", &answers)?` once per audience. Its `parse` and `parse_tokens` return questions ready for `source.ask`. A permit alone accepts predicates. Use `permit.answers(limits)` for bounded reads or `permit.answers(AllOrError { max_rows })` for complete keyed selections. Import `linqr_wire::AllOrError` for the latter. If too many rows match, `ask` fails without delivering a partial snapshot.

[Build a console from scratch](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Build-a-query-language.md) · [Choose compatible crates](https://github.com/sylin-org/LinqR/blob/main/docs/COMPATIBILITY.md#choose-dependencies)

## Decoding and answering a console query

The code below uses the `serde_json::json!` macro. Add its crate to the example project.

```sh
cargo add serde_json
```

This example decodes a text query for open tickets worth at least 8 points and executes it under a tenant `Permit` (hiding ticket 44, which belongs to tenant 2):

```rust
use linqr::prelude::*;
use linqr_codec::Console;
use linqr_wire::{Questions, WireLimits, WireResponse};
use serde_json::json;

#[derive(Queryable)]
struct Ticket {
    id: i64,
    tenant: i64,
    open: bool,
    points: i64,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rows = vec![
        Ticket { id: 42, tenant: 1, open: true, points: 8 },
        Ticket { id: 43, tenant: 1, open: true, points: 13 },
        Ticket { id: 44, tenant: 2, open: true, points: 21 },
    ];
    let permit = Permit::from(Ticket::rule(|t| t.tenant == 1));
    let limits = WireLimits { default_take: 10, max_take: 50 };
    let answers = permit.answers(limits);
    let console = Console::new("tickets", &answers)?;
    let question = console.parse(
        "tickets where open = true and points >= 8 orderby points desc select id, points"
    )?;
    let answer = rows.ask(&question)?;
    let mut bytes = Vec::new();
    linqr_codec::WireFormat::Json.write(&answer, &mut bytes)?;
    assert_eq!(answer, WireResponse::Rows(vec![
        json!({"id": 43, "points": 13}),
        json!({"id": 42, "points": 8}),
    ]));

    let count = answers.json(json!({"terminal":"count"}))?;
    assert_eq!(rows.ask(&count)?, WireResponse::Count(2));
    Ok(())
}
```

Ask for `tickets orderby id take 10 page` to receive the first page. Continue with `tickets orderby id take 10 cursor "TOKEN"` using the returned token.

Use `source.ask(&question)` to obtain the requested answer (for example, `tickets where open = true count` returns `WireResponse::Count`). For private columns or veiled values, pass a `Permit::new(...)` with column grants (see [`linqr-wire`'s column-grant example](https://github.com/sylin-org/LinqR/blob/main/adapters/linqr-wire/README.md#column-grants-and-veiling)) and expose only permitted fields in help and diagnostics.

`console.describe()` lists fields, their uses and supported keywords.
`answers.describe_tool("search")` offers the JSON form. A syntax error
keeps its byte span. `CodecError::Refused` carries the compiler’s `WireError`.
Use its `Display` message for operators. The underlying error can include
policy details and key names. Rebuild the console when grants change so
help and suggestions reflect the new audience. Compilation and execution
each check current authority.

For aliases, multiple entities or custom clauses, register
`Codec::builder().questions("tickets", &["t"], &answers)`. A built `Codec`
parses to a command for host dispatch. `parse` refuses extensions. Use
`decode` and `command.clauses.reject_unhandled(&handled)?` when implementing
extensions. Compile the decoded request with `answers.compile(&command.query)?`.
Reserve `.schema("tickets", &[], Ticket::schema())` for a trusted dialect.
It exposes all declared fields.

Declare each host clause once. The parser and `codec.describe()` share
its aliases, allowed values and help text. `Clause::key_value("width")`
requires `width=256`. `Clause::keyword("mode")` accepts `mode gray` or
`mode=gray` and formats both as `mode gray`. Use `Clause::flag("watch")`
for a switch and `Clause::nested("having")` for a nested query.

If the host already knows the entity, use `parse_for` or
`parse_tokens_for`. The cache offers `parse_hot` for a known entity and
`parse_command_hot` for a complete command. Both return `CodecError::UnhandledClause`
for host clauses. Rejected parses leave cached entries and hit counts unchanged.
Change the cache epoch and rebuild the field list when authority changes.

## Supported syntax

`Codec` checks field names and literal types, reports UTF-8 byte spans, enforces the same nesting depth (64) and `in`-list value cap (1,024) as `linqr-wire`, and suggests nearby field names on typos. Use `Codec::describe` for grammar discovery and `Codec::encode` to format a parsed command back to text.

| Category | Accepted tokens |
| --- | --- |
| Clauses | `where`, `orderby` (`order_by`, `sortby`, `sort_by`), `select` (`fields`), `distinct`, `skip` (`offset`), `take` (`limit`, `top`), `page`, `cursor`, `count`, `exists` |
| Comparisons | `=` / `==` / `eq`, `!=` / `<>` / `ne`, `<` / `lt`, `<=` / `le` / `lte`, `>` / `gt`, `>=` / `ge` / `gte`, `in (...)` |
| Text & null checks | `contains` / `~` / `like`, `starts_with`, `ends_with`, `icontains` / `ilike`, `istarts_with`, `iends_with`, `ieq`, `is null` / `is_null`, `is not null` / `is_not_null` |
| Combinators | `and`, `or`, `not`, parentheses `(...)` |

## Opt-in text conventions

The default grammar leaves `groupby`, `group_by` and `aggregate` available to host clauses.
Enable `analytics` to parse these words into `WireQuery` instead. The builder rejects
collisions with registered host keywords when this option is on.

```rust
use linqr::prelude::*;
use linqr_codec::{Codec, CodecErgonomics};
use linqr_wire::WireAggOp;

#[derive(Queryable)]
struct Ticket { team: String, points: u64 }

let codec = Codec::builder()
    .schema("tickets", &[], Ticket::schema())
    .column_alias("tickets", "score", "points")
    .ergonomics(CodecErgonomics {
        analytics: true,
        merge_multiple_where: true,
        ..Default::default()
    })
    .build()?;
let decoded = codec.decode("tickets where score > 0 where score < 10 groupby team aggregate count")?;
assert_eq!(decoded.query.aggregate.as_ref().unwrap()["count"].op, WireAggOp::Count);
assert_eq!(codec.decode(&codec.encode(&decoded))?, decoded);
# Ok::<(), Box<dyn std::error::Error>>(())
```

Use `aggregate count` for a single count or pass a shell-quoted JSON measure map
such as `aggregate '{"total":{"op":"sum","field":"score"}}' orderby total desc`.
Each alias resolves to its canonical field on one entity. A measure operand needs
filter and projection access. A group key also needs sort access. Compile with the
same permit for type checks, veiling and row scope.

Each switch is independent. `merge_multiple_where` joins filters with AND while
preserving OR groups. `case_insensitive_string_ops` maps contains, starts-with
and ends-with to their insensitive forms. `normalize_enum_hyphens` accepts
`in-progress` for `in_progress` without changing text literals. Exact enum
spellings take precedence. Ambiguous normalized spellings are rejected.

## Application-specific clauses

`Codec::builder()` can register custom flags, keyword values, key-value pairs, and nested queries while checking for collisions with the relational grammar. The host interprets those clauses:

```rust
use linqr::prelude::*;
use linqr_codec::{Clause, Codec, HotCodecCache};

#[derive(Queryable)]
struct Ticket { id: i64, open: bool }

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let codec = Codec::builder()
        .schema("tickets", &["queue"], Ticket::schema())
        .clause(Clause::keyword("as").values(&["json", "table"]))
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

### Separating callers in a shared cache

Use `cache.scoped("team-a", revision).decode_for("tickets", input)?` to reuse a
decoded command for the same canonical entity, scope, epoch and exact text.
Use `parse_for` to reject host clauses, or `decode` and `parse` for full commands.
Unscoped entries and the empty scope are distinct. The capacity and FIFO order
are shared across all scopes. Zero capacity disables retention.

Pass a non-secret scope identifier and the current revision on each request.
A revision change bypasses earlier entries. `clear()` removes every partition
and prevents in-flight decodes from repopulating it. Concurrent cold lookups can
each count as a miss. Scope keys partition reuse only. Build a separate codec
for each different field catalog and compile under the current permit.

## Output formats

`format.write(&answer, sink)?` writes one complete answer per record in JSON, NDJSON, CBOR, CBOR sequence or SSE. Each record preserves the answer kind and any cursor. Negotiate with `WireFormat::from_accept_header`. Protobuf rows require a matching schema and `wire::protobuf::encode_protobuf_rows`. Generate their schema with `codec.proto_schema`. A multipart stream needs a host-supplied boundary. These schema- and transport-specific formats reject a generic answer before writing.

Use `write_rows` when a peer expects a bare collection. JSON and CBOR write
one array, including an empty array for no rows. NDJSON, CBOR sequence and
SSE write one record per row. `write_with` applies the same choice to rows
and groups while keeping pages, summaries, counts and existence answers tagged.

```rust
use linqr_codec::{WireFormat, WireFraming};
use linqr_wire::WireResponse;
use serde_json::json;

let rows = vec![json!({"id": 7})];
let mut out = Vec::new();
WireFormat::Ndjson.write_rows(&rows, &mut out)?;
assert_eq!(out, b"{\"id\":7}\n");
let mut array = Vec::new();
WireFormat::Json.write_with(&WireResponse::Rows(rows), WireFraming::BareRows, &mut array)?;
assert_eq!(array, br#"[{"id":7}]"#);
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Documentation

[API docs](https://docs.rs/linqr-codec) · [Build a query language](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Build-a-query-language.md) · [`linqr-wire`](https://github.com/sylin-org/LinqR/blob/main/adapters/linqr-wire/README.md)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
