# Compatibility and adoption

Start with the `linqr` crate to run queries, domain policies, and guards on Rust collections. The [standalone ticket example](../examples/tickets/Cargo.toml) depends only on `linqr` by default; its `sqlite` feature adds the SQLite adapter and an async runtime.

The core, storage tier, and most adapters require Rust 1.89 or later. Adapters built on external drivers inherit those drivers' minimums: `linqr-fs` requires 1.91 (`notify`), `linqr-sqlx` requires 1.94 (`sqlx`), and `linqr-mongodb` requires 1.94.1 (`mongodb`). CI checks the declared minimum for each workspace crate and standalone example. The crates use Rust 2024, and downstream crates on either the 2021 or 2024 edition are tested against the macros.

LinqR is dual-licensed under [MIT](../LICENSE-MIT) or [Apache-2.0](../LICENSE-APACHE). Each adapter pins the matching core release so Cargo keeps engine and adapters aligned; commit your application's `Cargo.lock`.

The [quicksheet](QUICKSHEET.md) describes the API in this checkout.
For the exact code used by the examples, use [path dependencies](#using-this-checkout)
or pin all LinqR crates to the same Git revision.

## Running the local examples

From the repository root, run the [ticket search example](../examples/tickets/src/main.rs). It ranks open login fixes and checks a saved sum against a plain Rust loop, printing `Open ticket points = 8`. Enabling `--features sqlite` runs the same query on SQLite, verifies the total and IDs observed by `Monitor`, and prints the plan and delivered row count:

```sh
cargo run --locked --manifest-path examples/tickets/Cargo.toml
cargo run --locked --manifest-path examples/tickets/Cargo.toml --features sqlite
```

[From five numbers to a live monitor](wiki/From-five-numbers-to-a-live-monitor.md) uses `linqr-fs` to watch a temporary log file. The full tour needs Rust 1.91 or later.

```sh
cargo run --locked --manifest-path examples/disk_monitor/Cargo.toml
```

The [rule change example](../examples/tickets/examples/rule_change.rs) finds a newly eligible ticket, counts how many sample tickets the new rule admits (2 on `Vec` and SQLite, emitting `[1, 2]` on a `Feed`), and checks the point total against a plain Rust loop in memory:

```sh
cargo run --locked --manifest-path examples/tickets/Cargo.toml --example rule_change --features rule-change
```

## Using this checkout

To use a local `LinqR` checkout from a sibling project, point both crates at that tree (`linqr::prelude::*` re-exports the derive macros, `Question`, `Rows`, and `Monitor`):

```toml
[dependencies]
linqr = { path = "../LinqR/core/linqr" }
linqr-sqlite = { path = "../LinqR/adapters/linqr-sqlite" }
```

## Choose dependencies

Start with `linqr` from crates.io (see [Run your first query](wiki/Run-the-example.md)). If you build from a local checkout or Git, pull every LinqR crate from the same source.

- For collections, policies (`policy`, default), guards (`guard`, default), static filter proofs (`verify`), and standing-query routing (`router`), `linqr` depends only on the `linqr-macros` proc-macro crate at build time. Optional external type bridges (`uuid`, `chrono`, `time`, `rust_decimal`) pull in their own crates.
- Add the [adapter for your data source](PROVIDERS.md) only in the crate that uses it. Managed SQLite runs on a worker by default. Use `db.blocking()` for synchronous queries. Neither mode requires Tokio. Streaming examples use `linqr-stream`, plus `futures-util` for `TryStreamExt` on open-ended feeds.
- For text consoles or JSON endpoints, [`linqr-codec`](../adapters/linqr-codec/README.md) parses text into wire requests plus custom flags, and [`linqr-wire`](../adapters/linqr-wire/README.md) binds JSON requests to typed operations under explicit grants.
- To write a [new database adapter](ADAPTERS.md), depend on `linqr-store` (`features = ["sql"]`, `["doc"]`, `["columnar"]`, `["kv"]`, or `["vector"]`) and add `linqr-conformance` under `[dev-dependencies]`. Because `linqr-conformance` is not published to crates.io, pull it from the same checkout or Git revision as `linqr` and `linqr-store` so Cargo does not link two separate copies of `linqr`.

## What to pin

- Rust: use stable Rust. The [workspace CI job](../.github/workflows/ci.yml) pins 1.100.1 for stable compiler diagnostic snapshots on Windows and Linux, while the live database job tracks stable and the MSRV job checks each package's declared `rust-version`. Different dependency resolutions or extra features may require a newer compiler.
- Databases: live CI tests target PostgreSQL 17 with `pgvector`, standalone MongoDB 9.0 and Qdrant, and `linqr-sqlite` uses bundled SQLite. Generated SQL and aggregation pipelines avoid engine-preview-only syntax, but always run your application's query suite against your deployed engine version, indexes, collation, and data distribution; see the [adapter matrix](PROVIDERS.md#conformance-matrix) for tested capabilities and known limits.
- Application boundaries: stick to the public query surface in the [operator cheat sheet](QUICKSHEET.md). Keep expression nodes, physical templates, parameter slots, and compiled artifacts within a single process and build; use `linqr-wire` when external clients or agents submit JSON queries against a guarded schema.

## Upgrading

We treat the public query syntax as a working baseline. During
[LinqR:Prelude](../VISION.md#prelude), releases before `1.0.0` can still
change signatures, adapter contracts and storage mappings without a
deprecation period. Pin an exact version or Git revision in `Cargo.toml`.
Use the documentation for that revision. The [migration table](ROADMAP.md#m124--one-predicate-vocabulary)
covers named conditions and frozen rules.

After upgrading, rebuild your queries and compare returned rows, ordering, empty inputs, and errors against your fixtures, including scoped handles and database pushdown. Unsupported shapes return typed errors, while index selection, cache residency, and timings can change independently of query results.
