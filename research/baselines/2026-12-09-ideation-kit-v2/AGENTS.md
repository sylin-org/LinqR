# AGENTS.md — Engineering Mandate, Invariants & Guardrails for LinqR

This document governs autonomous coding agents and human contributors working in `sylin-org/LinqR`. Every architectural decision, prototype spike, and pull request must uphold LinqR's semantic compression goals while maintaining strict systems-engineering honesty.

---

## 1. North-Star Mandate

1. **Attention Conservation Above All:** Boilerplate is recurring cognitive debt even when generating it is free. Whenever internal engine machinery (concolic MDD tracing, `LinqField` associated-type normalization, `#[track_caller]` caching, RFC 2451 `From` bridges) can absorb mechanism complexity safely inside `linqr` so domain code remains concise and readable, **the engine absorbs the complexity**.
2. **Modular Decoupling of the Three Core Innovations:** Keep **Frontend Capture** (concolic MDD tracer / optional fallback macros), **Destination-Directed Demand** (`IntoFuture` / `From` + `Demand` hints), and **`PlanIR`** (arena AST, wire codecs, capability contract) cleanly decoupled. `PlanIR` must never depend on how a query was constructed.
3. **Standalone & Runtime-Agnostic:** `LinqR` will power a future Rust-native Koan Framework, **and** must stand on its own in any Rust project. Never leak Koan-specific types, `tokio`, `sqlx`, or `mongodb` into `linqr-ir` or `linqr-engine`.

---

## 2. Five Non-Negotiable Core Invariants

| # | Invariant | Architectural Requirement |
|---|---|---|
| **I1** | **`#![no_std]` + `alloc` `linqr-ir`** | The flat arena AST, scalar types, canonicalizer, capability splitter, and reference single-record evaluator must compile on `wasm32-unknown-unknown` and bare-metal `#![no_std]` targets with zero `std` I/O or async runtime dependencies. |
| **I2** | **Formal Canonicalization Pipeline** | Before hashing or signing `PlanIR`, predicates MUST pass through theory-atom normalization (operand orientation, negation pushdown, discrete integer bound normalization, `InSet` sorting) followed by **global lexicographic MDD variable reordering**—never relying on closure discovery order. |
| **I3** | **`Strict` Pushdown Default + `ResidualBudget`** | Remote / I/O providers MUST default to `PushdownMode::Strict` (returning `Err(PushdownError)` on unpushable nodes). Client-side residual evaluation requires explicit opt-in with a bounded `ResidualBudget` (`max_scanned_rows`, `max_transferred_bytes`, `timeout`) and column-permit intersection. |
| **I4** | **First-Class Field & Projection Bitmasks** | Every `PlanIR` maintains precomputed field-usage and projection masks (`u64` inline + overflow bitset for `>64` columns) enabling `O(1)` `.mentions()`, column-level `Permit<T>` enforcement, and columnar Arrow/Parquet pruning. |
| **I5** | **Zero-Cost Test-Time `PlanObserver` Hook** | Executing a query against an in-memory `Vec<T>` or `&[T]` constructs the exact same `PlanIR` as remote DB providers and passes it through an optional observer hook, enabling Zero-DB CI pushdown verification and composite index synthesis. |

---

## 3. Tempered Claims & Communication Discipline

Contributors and agents authoring documentation, doc comments, or benchmarks MUST adhere to precise technical claims:
- **DO NOT claim** *"type-checking guarantees query validity or purity."* State accurately that type-checking against `T::Proxy` enforces **schema and `Val<T>` algebra membership**, while closure determinism is guarded at capture time by the **Determinism Canary** and provider compatibility is checked via CI `PlanObserver` or runtime `Result`.
- **DO NOT claim** *"zero scaffolding or zero rewrites everywhere."* State accurately that `#[derive(Queryable)]` defines schema metadata once and **query expressions require zero rewrites across providers**, while sync/async (`.into()` vs `.await`) and fallibility (`Result`) transitions remain intentionally explicit.
- **DO NOT claim** *"100% semantic equivalence across all databases."* Reference **`docs/architecture/semantic-contract.md`**: `PlanIR` specifies a two-valued Rust baseline (`IS DISTINCT FROM` in SQL) validated via differential property testing against explicit **Provider Conformance Profiles** (documenting collation, `NaN`, overflow, and precision bounds).

---

## 4. Hard Prohibitions (Anti-Patterns)

- **NO Nightly Features in Core Crates:** `linqr-ir`, `linqr-derive`, `linqr-engine`, and `linqr-wire` must compile on **stable Rust (Edition 2021 / 2024)**.
- **NO Diesel-Style Type-State AST Explosion:** Do not encode every `.query()`, `.order_by()`, and `.take()` step into nested generic types. Dynamic composition (`.when()`, middleware rewriting, wire deserialization) requires `QueryPlan<T>` to have a uniform, compact Rust type.
- **NO `Box<Expr>` Pointer Trees:** Store AST nodes in a contiguous index-addressed arena (`ExprId(u16)`).
- **NO Unbounded or Undetected Impure Concolic Probing:** Enforce `max_probes` (default `256`), cache active proxy-field bitmasks per `#[track_caller]`, bind closures strictly as `Fn(&T::Proxy) -> Out` (never `FnMut`), and run the **Determinism Canary** replay check to catch interior mutability or RNG side effects.
- **NO Unvalidated Wire Deserialization:** External inputs (`from_json`, `from_bson`, `from_query_string`, `from_bytes`) MUST traverse Stage 1 (`RawPlan` + `QueryPolicy` depth/node/take limits) and Stage 2 (`T::SCHEMA` binding enforcing `#[linq(internal)]` and `#[linq(skip)]`).
