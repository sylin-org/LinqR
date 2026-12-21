# linqr-codec

Build a load-once, zero-HTTP, zero-tokio, `#![forbid(unsafe_code)]` query-language codec and host dialect bootloader on top of [`linqr`](https://crates.io/crates/linqr) and [`linqr-wire`](https://crates.io/crates/linqr-wire).

Register your `#[derive(Queryable)]` entities and declarative host clauses **once** at boot into an immutable, `Send + Sync` `Codec` (or `HotCodecCache`), and get:

- **Full LinqR relational text grammar** (`where`, `orderby`, `select`, `distinct`, `skip`, `take`, `count`, `exists`) compiled directly into `linqr_wire::WireQuery` with schema-typed literals, exact UTF-8 byte spans, and closest-field typo suggestions.
- **Declarative host clauses** (`Flag`, `KeywordValue`, `KeyValue`, `NestedQuery`) checked at boot against reserved LinqR keywords so host dialects expand cleanly without polluting `linqr` core.
- **Bidirectional canonical formatting** (`encode` / `encode_clauses`) and **self-describing grammar export** (`describe`) for CLI help, Web UI autocomplete, and MCP prompts.
- **Hot prepared decode cache** (`HotCodecCache`) keyed by `(entity, input, epoch)` with hit/miss/eviction telemetry and instant epoch invalidation on `Permit` or policy changes.

## Build your own hot LinqR codec in 25 lines

```rust
use linqr::guard::Permit;
use linqr::prelude::*;
use linqr_codec::{Codec, HotCodecCache};
use linqr_wire::WireLimits;
use serde_json::json;

#[derive(Queryable)]
struct Process {
    pid: u64,
    name: String,
    working_set_mb: u64,
    protected: bool,
}

#[derive(Queryable)]
struct Handle {
    pid: u64,
    kind: String,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 1. Boot once: register entities + declarative host clauses.
    let codec = Codec::builder()
        .entity_with_aliases::<Process>("processes", &["procs"])
        .entity::<Handle>("handles")
        .keyword("every", &[])
        .keyword("as", &[]).clause_values("as", &["json", "table", "ndjson"])
        .nested_query("having", &[])
        .build()?;

    // 2. Keep hot in memory with epoch-keyed invalidation.
    let cache = HotCodecCache::new(codec, HotCodecCache::DEFAULT_CAPACITY);
    let epoch = 1;
    let decoded = cache.decode_command_hot(
        r#"procs where working_set_mb >= 500 and name contains "chrome" orderby working_set_mb desc select pid, name every .5s as json having handles where kind=file"#,
        epoch,
    )?;

    // 3. Execute the genuine WireQuery against any LinqSource with a Permit.
    let rows = vec![
        Process { pid: 10, name: "chrome-main".into(), working_set_mb: 720, protected: false },
        Process { pid: 11, name: "chrome-sys".into(), working_set_mb: 900, protected: true },
    ];
    let permit = Permit::from_filter(Process::filter(|p| p.protected == false));
    let out = decoded.query.execute_sync(&rows, Some(&permit), WireLimits::default())?;

    assert_eq!(out, [json!({ "pid": 10, "name": "chrome-main" })]);
    assert_eq!(decoded.clauses.value("every"), Some(".5s"));
    assert_eq!(decoded.clauses.value("as"), Some("json"));
    assert_eq!(decoded.clauses.nested("having").unwrap().target, "handles");

    // 4. Round-trip back to canonical text & export grammar manifest.
    let canonical = cache.codec().encode(&decoded);
    assert_eq!(*cache.decode_command_hot(&canonical, epoch)?, *decoded);
    assert_eq!(cache.codec().describe().entities.len(), 2);

    // 5. Emit zero-dependency binary wire output (CBOR, CBOR-Seq, Protobuf v3) + `.proto` schema.
    let cbor_bytes = cache.codec().encode_rows("processes", &out, linqr_codec::WireFormat::Cbor)?;
    let pb_bytes = cache.codec().encode_rows("processes", &out, linqr_codec::WireFormat::Protobuf)?;
    let proto = cache.codec().proto_schema("processes", Some("demo.v1")).unwrap();
    assert!(!cbor_bytes.is_empty() && !pb_bytes.is_empty());
    assert!(proto.contains("message ProcessBatch"));
    Ok(())
}
```

## Zero-dependency binary wire output (`linqr_codec::wire`)

Encode query rows directly into **JSON**, **NDJSON**, **RFC 8949 CBOR**, **RFC 8742 CBOR Sequences**, **Protobuf v3** (driven by LinqR's `Schema`, zero `protoc`), or generate a live `.proto` contract via `codec.proto_schema(entity, package)`. Negotiate formats from CLI flags or HTTP headers with `WireFormat::parse` and `WireFormat::from_accept_header`.

## Versions

Every LinqR crate in a build has the same version. During
[LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude), which covers every release before
`1.0.0`, an API can change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
