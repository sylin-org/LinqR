# Compatibility and adoption

Start with the `linqr` crate to run queries, domain policies, and guards on Rust collections. The [standalone ticket example](../examples/tickets/Cargo.toml) depends only on `linqr` by default; its `sqlite` feature adds the SQLite adapter and an async runtime.

Check the [provider table](PROVIDERS.md#choose-an-adapter) for the minimum Rust version and runtime your adapter needs. CI builds each workspace crate and standalone example with the `rust-version` in its manifest. LinqR uses Rust 2024 and tests its macros in projects on both the 2021 and 2024 editions.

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

[From five numbers to a live monitor](wiki/From-five-numbers-to-a-live-monitor.md) uses `linqr-fs` to watch a temporary log file. See the [example manifest](../examples/disk_monitor/Cargo.toml) for its Rust requirement.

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

- For collections, policies (`policy`, default), guards (`guard`, default), static filter proofs (`verify`), and standing-query routing (`router`), `linqr` depends only on the `linqr-macros` proc-macro crate at build time. The [optional type bridges](../core/linqr/README.md#features) each pull in their own crate.
- Add the [adapter for your data source](PROVIDERS.md) only in the crate that uses it. Managed SQLite runs on a worker by default. Use `db.blocking()` for synchronous queries. Neither mode requires Tokio. Streaming examples use `linqr-stream`, plus `futures-util` for `TryStreamExt` on open-ended feeds.
- For text consoles or JSON endpoints, [`linqr-codec`](../adapters/linqr-codec/README.md) parses text into wire requests plus custom flags, and [`linqr-wire`](../adapters/linqr-wire/README.md) binds JSON requests to typed operations under explicit grants.
- To write a [new database adapter](ADAPTERS.md), enable the compiler features you need in `linqr-store`. Add [`linqr-conformance` as a dev dependency](ADAPTERS.md#out-of-tree-adapter-certification) from the same release or checkout.

## What to pin

Use stable Rust. If a compiler diagnostic differs from a snapshot, check
the toolchain in the [workspace job](../.github/workflows/ci.yml). Extra
features and a different lockfile can raise the minimum compiler version.

The [database job](../.github/workflows/ci.yml) specifies the server images
for PostgreSQL with `pgvector`, MongoDB and Qdrant. Managed SQLite bundles
its own engine. Run your queries against the versions, indexes, collation
and data distribution you deploy. Check the [provider matrix](PROVIDERS.md#conformance-matrix)
for tested capabilities and known limits.

Use the [public query API](QUICKSHEET.md) in your application. Keep expression
nodes, physical templates, parameter slots and compiled artifacts inside one
process and build. For JSON requests from external clients, use `linqr-wire`
with a guarded schema.

## Upgrading

We treat the public query syntax as a working baseline. During
[LinqR:Prelude](../VISION.md#prelude), releases before `1.0.0` can still
change signatures, adapter contracts and storage mappings without a
deprecation period. Pin an exact version or Git revision in `Cargo.toml`.
Use the documentation for that revision. The [migration table](ROADMAP.md#m124--one-predicate-vocabulary)
covers named conditions and frozen rules.

Run `python -B scripts/check-upgrade.py` to exercise the [downstream reader](../integration/upgrade/main.rs)
and its [external adapter](../integration/upgrade/adapter.rs). The script
builds the same Rust sources against published crates and this checkout.
Pass `--baseline 0.4.1` to select a specific published version.

Each build opens a managed SQLite file created by the other, resumes its
cursor, checks the permitted IDs and appends a row. The reader also checks a
denied column, division by zero, a strict native refusal, bounded completion,
candidate counts and early drop. The script uses temporary data under
`target/` and leaves your databases alone.

After upgrading, rebuild your queries and compare returned rows, ordering, empty inputs, and errors against your fixtures, including scoped handles and database pushdown. Unsupported shapes return typed errors, while index selection, cache residency, and timings can change independently of query results.
