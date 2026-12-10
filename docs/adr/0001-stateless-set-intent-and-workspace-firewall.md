# ADR 0001: Stateless set intent and the workspace firewall

## Status

Accepted.

## Context

Rust has mature ORMs and SQL builders. Each binds query code to one storage family, and most
bring a driver, an async runtime or a serialization framework into every crate that states a
query. A domain crate that only wants to say "open tickets, newest first" then compiles a C
library.

Three concerns are being mixed: how a query is written, what it means, and how an engine runs it.

## Decision

1. **LinqR is a stateless set layer, not an ORM.** A query reads a set and returns values. There
   is no identity map, change tracking, lazy loading, relationship graph or DDL.

2. **Three parts, one-way dependencies.**
   - Frontend: derives, the unadorned-closure capture and `q!`. Produces a `Plan<T>`.
   - Plan: `Plan<T>` and the value-free `PhysicalTemplate` with its parameter slice. Defines the
     meaning, together with the reference evaluators.
   - Driver: `PlanCompiler` and `DriverSource`. Consumes a template; never sees a closure.

3. **A `serde`-style crate split.**
   - `linqr`: frontend, plan, in-memory execution, driver contract. Depends on `linqr-macros` only.
   - `linqr-sqlite`, `linqr-jsondoc`: one crate per provider, each owning its engine dependency.
   - `linqr-conformance`: the meaning as an executable kit, used as a dev-dependency.
   - `linqr-macros`: proc macros, re-exported by `linqr`.

## Consequences and evidence

- `cargo tree -p linqr -e normal` lists `linqr-macros`, `syn`, `quote`, `proc-macro2` and their
  dependencies. `rusqlite`, `serde` and `serde_json` appear only under the provider crates.
- `linqr-conformance` compiles against the public API of `linqr` alone. The kit needed no
  crate-private item, which is the test that a third-party driver author has what they need.
- Both providers are built on the same two traits. The orphan rule forces this shape: a provider
  cannot add methods or `IntoFuture` to `linqr::Query`, so `linqr` implements awaiting and
  collection once for every `DriverSource`, and a provider supplies `fetch`, `count`, `exists`.
- One template runs on a relational engine and a document engine with no change to its
  expression nodes (`integration/tests/portability.rs`).
- Cost: provider handles are separate types (`AsyncSqliteDb`, `AsyncJsonDocDb`), and entity types
  need `serde` derives only when they are stored as documents.
- Cost: `linqr` uses the conformance fixtures in its own tests, a dev-dependency cycle that Cargo
  permits for integration tests but that rules out unit tests inside `linqr` using those fixtures.
