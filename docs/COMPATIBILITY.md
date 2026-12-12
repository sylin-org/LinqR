# Compatibility and adoption

LinqR 0.1 is a pre-1.0 Rust workspace. Choose either [MIT](../LICENSE-MIT) or
[Apache-2.0](../LICENSE-APACHE). Distribution is by source. Keep all LinqR crates
on the same checkout or Git revision and commit your application's lockfile.
The [standalone consumer](../examples/tickets/Cargo.toml) needs only core by default.
Its `sqlite` feature adds the managed driver and a runtime.

## What to pin

- **Rust.** Use stable Rust. The [workspace job](../.github/workflows/ci.yml) pins
  1.98.1 for reproducible compiler diagnostics on Windows and Linux. The live job
  follows stable. The standalone Vec and SQLite example also runs on 1.95.0.
  Individual manifests declare a language floor. Optional features,
  adapters and the resolved dependency graph can require newer compilers. The full
  workspace includes Cedar, which requires at least 1.89.
- **Database.** The live jobs target PostgreSQL 17 and standalone MongoDB 8.0.
  SQLite uses the bundled library. Test the plans with your own indexes, engine
  version, collation and data distribution. A planner can choose a different plan
  for the next request. The [adapter matrix](../README.md#core-storage-and-adapters)
  records the tested capabilities and limitations.
- **Application.** Use the [operator sheet](QUICKSHEET.md) for the public query
  surface. Keep expression nodes, physical templates, parameter slots and compiled
  artifacts inside one process and revision. Store application inputs if queries
  need to survive a restart.

## Upgrading

During pre-release, LinqR provides no backward compatibility guarantees. Public query
signatures, adapter contracts and storage mappings can change between revisions without
a deprecation period. See the [design principles](../VISION.md#principles).

Rebuild the standalone example and your application's queries, then compare
selected rows, ordering, empty inputs and errors against your fixtures. Exercise
scoped handles and pushdown against the actual engines. Unsupported shapes return
a typed error. Index selection, cache residency and timing are observations and
can vary independently of results.
