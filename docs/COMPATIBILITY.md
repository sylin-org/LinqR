# Compatibility and adoption

Start with the `linqr` crate to run queries, domain policies and guards on Rust
collections. The [standalone consumer](../examples/tickets/Cargo.toml) uses just
that dependency by default. Its `sqlite` feature adds the managed SQLite driver
and a runtime.

The core, the storage tier and most adapters require Rust 1.89 or later. An
adapter built on a driver declares that driver's minimum: `linqr-fs` requires
1.91 (`notify`), `linqr-sqlx` 1.94 (`sqlx`) and `linqr-mongodb` 1.94.1
(`mongodb`). CI checks every workspace package on the compiler version its
manifest declares. The crates are written in the 2024 edition and your crate
can use the 2021 or the 2024 edition: the workspace tests the macros from both.

LinqR is available under your choice of [MIT](../LICENSE-MIT) or
[Apache-2.0](../LICENSE-APACHE). Each adapter requires the core release it was
built with, so Cargo keeps the engine and adapters on one release. Commit your
application's lockfile.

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

For a sibling application beside a `LinqR` checkout, use both crates from that tree.
The `linqr` prelude includes the derive macros, `Exec`, `Rows` and `Monitor`.

```toml
[dependencies]
linqr = { path = "../LinqR/core/linqr" }
linqr-sqlite = { path = "../LinqR/adapters/linqr-sqlite" }
```

## Choose dependencies

Start with the [core dependency](../README.md#quick-start) from crates.io. To
build from a checkout or from Git instead, take every LinqR crate from the same place.

- For collections, policies (`policy` default), guards (`guard` default), static
  filter proofs (`verify`) and standing-query routing (`router`), `linqr`
  depends only on the `linqr-macros` procedural macro crate at build time.
  Optional type integrations add their own dependencies.
- Add the [adapter for your source](PROVIDERS.md) in the crate that uses it.
  `linqr-sqlite` runs synchronously or asynchronously without requiring Tokio.
  Feed examples use `linqr-stream`. Add `futures-util` to read a feed that does not end
  with `TryStreamExt`.
- For a console or tool, [`linqr-codec`](../adapters/linqr-codec/README.md)
  turns text into a request and host clauses. [`linqr-wire`](../adapters/linqr-wire/README.md)
  accepts JSON requests and binds typed operations under the supplied grants.
  Take the codec and its dependencies from the same revision. This branch
  includes adapters beyond the published RC.2 release even where manifest
  versions match. Pin a Git revision or use the same checkout for all of them.
- For a [new database adapter](ADAPTERS.md), depend on `linqr-store` (`features = ["sql"]`,
  `["doc"]`, `["columnar"]`, `["kv"]`, or `["vector"]`) and put `linqr-conformance` under `[dev-dependencies]`.
  The conformance kit is not published to a registry. Take it from the same
  checkout or Git revision as `linqr` and `linqr-store`. Cargo treats a registry
  `linqr` and a Git `linqr` as two different crates, and the kit then certifies
  neither.

## What to pin

- **Rust.** Use stable Rust. The [workspace job](../.github/workflows/ci.yml) pins
  1.100.1 for reproducible compiler diagnostics on Windows and Linux. The live job
  follows stable. The minimum-version job checks each package of the locked
  workspace on the version its manifest declares.
  A different dependency resolution or extra features may require a newer compiler.
- **Database.** The live jobs target PostgreSQL 19 and standalone MongoDB 9.0.
  SQLite uses the bundled library. Test the plans with your own indexes, engine
  version, collation and data distribution. A planner can choose a different plan
  for the next request. The [adapter matrix](PROVIDERS.md#conformance-matrix)
  records the tested capabilities and limitations.
- **Application.** Use the [operator sheet](QUICKSHEET.md) for the public query
  surface. Keep expression nodes, physical templates, parameter slots and compiled
  artifacts inside one process and revision. Use `linqr-wire` if external clients
  or agents submit JSON queries against a guarded schema.

## Upgrading

[LinqR:Prelude](../VISION.md#prelude) covers every release before `1.0.0`,
including patch releases. LinqR makes no backward compatibility guarantees
during Prelude. Public query signatures, adapter contracts and storage mappings
can change without a deprecation period.

Rebuild the standalone example and your application's queries, then compare
selected rows, ordering, empty inputs and errors against your fixtures. Exercise
scoped handles and pushdown against the databases you deploy. Unsupported shapes return
a typed error. Index selection, cache residency and timing are observations and
can vary independently of results.
