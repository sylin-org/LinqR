# Compatibility and adoption

Start with the `linqr` crate to run queries, domain policies and guards on Rust
collections. The [standalone consumer](../examples/tickets/Cargo.toml) uses just
that dependency by default. Its `sqlite` feature adds the managed SQLite driver
and a runtime.

The workspace requires Rust 1.89 or later. CI checks every workspace library on
the compiler version declared in the [workspace manifest](../Cargo.toml).

LinqR is available under your choice of [MIT](../LICENSE-MIT) or
[Apache-2.0](../LICENSE-APACHE). Pin the engine and adapters to the same
release and commit your application's lockfile.

## Try it locally

Run the [ticket search](../examples/tickets/src/main.rs) from the repository root.
It ranks open login fixes and checks a saved sum against an independent Rust
calculation. Expect `Open ticket points = 8`. With SQLite enabled, the same
question runs on a database. The example checks the total and the IDs observed
by `Monitor` during collection, then prints the plan and number of delivered rows.

```sh
cargo run --locked --manifest-path examples/tickets/Cargo.toml
cargo run --locked --manifest-path examples/tickets/Cargo.toml --features sqlite
```

The [rule change example](../examples/tickets/examples/rule_change.rs) finds a
newly eligible ticket, then counts how many sample tickets the new rule
admits. Vec and SQLite return `2`. The feed emits `[1, 2]` as the two tickets
arrive. The example also checks the workload in points against a Rust loop.
It runs entirely in memory.

```sh
cargo run --locked --manifest-path examples/tickets/Cargo.toml --example rule_change --features rule-change
```

To use Vec and SQLite in a separate application, add both crates from crates.io.
The `linqr` prelude includes the derive macros, `Exec`, `Rows` and `Monitor`.

```toml
[dependencies]
linqr = "=0.2.0-rc.1"
linqr-sqlite = "=0.2.0-rc.1"
```

## Choose dependencies

Start with the [core dependency](../README.md#quick-start). Use a local path or
pin the same Git revision for every LinqR crate.

- For collections, policies (`policy` default), guards (`guard` default), static
  filter proofs (`verify`) and standing-query routing (`router`), `linqr`
  supplies everything with zero external dependencies.
- Add the [adapter for your source](PROVIDERS.md) in the crate that uses it.
  `linqr-sqlite` runs synchronously or asynchronously without requiring Tokio.
  Feed examples use `linqr-stream` and `futures-util` for stream construction
  and `TryStreamExt`.
- For a [new database adapter](ADAPTERS.md), depend on `linqr-store` (`features = ["sql"]`
  or `features = ["doc"]`) and put `linqr-conformance` under `[dev-dependencies]`.

## What to pin

- **Rust.** Use stable Rust. The [workspace job](../.github/workflows/ci.yml) pins
  1.98.1 for reproducible compiler diagnostics on Windows and Linux. The live job
  follows stable. The standalone Vec and SQLite example also runs on 1.95.0.
  Individual manifests declare a language floor. Optional features,
  adapters and the resolved dependency graph can require newer compilers. The full
  workspace includes Cedar, which requires at least 1.89.
- **Database.** The live jobs target PostgreSQL 17 and standalone MongoDB 8.0+.
  SQLite uses the bundled library. Test the plans with your own indexes, engine
  version, collation and data distribution. A planner can choose a different plan
  for the next request. The [adapter matrix](PROVIDERS.md#conformance-matrix)
  records the tested capabilities and limitations.
- **Application.** Use the [operator sheet](QUICKSHEET.md) for the public query
  surface. Keep expression nodes, physical templates, parameter slots and compiled
  artifacts inside one process and revision. Use `linqr-wire` if external clients
  or agents submit JSON queries against a guarded schema.

## Upgrading

During pre-release, LinqR provides no backward compatibility guarantees. Public query
signatures, adapter contracts and storage mappings can change between revisions without
a deprecation period. See the [design principles](../VISION.md#principles).

Rebuild the standalone example and your application's queries, then compare
selected rows, ordering, empty inputs and errors against your fixtures. Exercise
scoped handles and pushdown against the databases you deploy. Unsupported shapes return
a typed error. Index selection, cache residency and timing are observations and
can vary independently of results.
