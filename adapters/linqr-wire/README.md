# linqr-wire

Accept a query as JSON from an untrusted client and run it as a typed
[`linqr`](https://crates.io/crates/linqr) plan.

`WireQuery` deserializes a filter, an order, a projection and a window, then
compiles them against an entity's schema. Values bind as parameters. A
`Permit` decides which columns a request can filter, sort and return, and a
refused column reports the refusal and nothing about its type. Rows come back
as JSON objects, with veiled columns already replaced.

`entity_json_schema` and `mcp_query_tool_descriptor` describe the permitted
surface as JSON Schema and as an MCP tool, for REST endpoints and agents.

## Documentation

[Binding a wire query](https://github.com/sylin-org/LinqR/blob/main/docs/ADAPTERS.md#binding-a-wire-query) ·
[Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md)

## Versions

Every LinqR crate in a build has the same version. During
[LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude), which covers every release before
`1.0.0`, an API can change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
