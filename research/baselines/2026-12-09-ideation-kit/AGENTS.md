# AGENTS.md — Engineering Mandate & Guardrails for LinqR

This document governs autonomous coding agents and human contributors working in `sylin-org/LinqR`. Every architectural decision, prototype spike, and pull request must preserve the core thesis of LinqR while respecting hard Rust compiler realities.

---

## 1. North-Star Mandate

1. **Cognitive Ease Above All:** If an internal engine technique (concolic MDD tracing, `LinqField` associated-type projection, `#[track_caller]` caching, RFC 2451 `From` bridges) can absorb complexity inside `linqr` so user code stays free of call-site macros, builder ceremony, and terminal-verb clutter, **the engine absorbs the complexity**.
2. **Evidence Over Folklore:** Claims like *"Rust cannot extract `&&` or `match` from a normal closure"* or *"method chains cannot infer destination types"* must be tested against concrete stable-Rust mechanisms (`Fn` multi-probe concolic replay, `IntoFuture` phantom parameters, RFC 2451 coherence). Never rely on nightly-only compiler internals or undefined behavior.
3. **Standalone & Runtime-Agnostic:** `LinqR` is designed to power a future Rust-native Koan Framework, **and** to stand completely on its own in any Rust project. Never leak Koan-specific types, `tokio`, `sqlx`, or `mongodb` into `linqr-ir` or `linqr-engine`.

---

## 2. Four Non-Negotiable Core Invariants

Every change to `linqr-ir` and `linqr-engine` must uphold these four invariants from day one:

| # | Invariant | Why It Is Non-Negotiable |
|---|---|---|
| **I1** | **`#![no_std]` + `alloc` `linqr-ir`** | The AST arena, scalar representation, MDD reducer, capability splitter, and single-record evaluator must compile on `wasm32-unknown-unknown` and bare-metal `#![no_std]` targets without `std` I/O or async runtimes. |
| **I2** | **Canonical MDD & Deterministic `FieldId` Ordering** | Equivalent boolean expressions (`a && b` vs `b && a`) must normalize to identical canonical forms so binary serialization produces deterministic `blake3` cache keys and verifiable cryptographic `Permit<T>` signatures. |
| **I3** | **First-Class Field-Usage & Projection Bitmasks** | Every `PlanIR` maintains precomputed field-usage and projection masks (`u64` inline + overflow bitset for `>64` columns) enabling `O(1)` `.mentions()`, column-level security permits, and columnar Arrow/Parquet late materialization. |
| **I4** | **Zero-Cost Test-Time `PlanObserver` Hook** | Executing a query against an in-memory `Vec<T>` or `&[T]` must construct the exact same `PlanIR` as remote DB providers and pass it through an optional observer hook, enabling Zero-DB CI pushdown verification and composite index synthesis. |

---

## 3. Hard Prohibitions (Anti-Patterns)

- **NO Nightly Features in Core Crates:** Everything in `linqr-ir`, `linqr-derive`, `linqr-engine`, and `linqr-wire` must compile on **stable Rust (Edition 2021 / 2024)**. Do not require `#![feature(fn_traits)]`, `#![feature(box_patterns)]`, or `rustc_private`.
- **NO Diesel-Style Type-State AST Explosion:** Do not encode every `.query()`, `.order_by()`, and `.take()` node into nested generic types (`Take<Order<Filter<...>>>`). Dynamic conditional composition (`if` branches, `.when()`, middleware enrichment, wire deserialization) requires `QueryPlan<T>` to have a stable, compact Rust type backed by a flat inline arena (`SmallVec`).
- **NO `Box<Expr>` Pointer Trees:** Store AST nodes in a flat index-addressed arena (`ExprId(u16)`). Heap-allocated recursive `Box` trees fragment cache locality and make stable-Rust pattern matching brittle.
- **NO Unbounded Concolic Exploration:** Every concolic closure probe loop MUST enforce a deterministic `max_probes` budget (default: `256`), narrow active proxy fields via `#[track_caller]` bitmask caching, and fail closed with a clear diagnostic if a pathological closure exceeds budget.
- **NO Direct Deserialization into Executable Plans:** Wire codecs (`from_json`, `from_bson`, `from_query_string`, `from_bytes`) MUST parse into `RawPlan`, enforce `QueryPolicy` complexity budgets (`max_depth`, `max_nodes`, `max_take`, operator allowlist), and pass through `T::SCHEMA` binding (`#[linq(internal)]` / `#[linq(skip)]` enforcement).
- **NO `FnMut` Closure Bounds on Query Operators:** Query closures (`.query()`, `.select()`, `.order_by()`) MUST bind `Fn(&T::Proxy) -> Out` (shared immutable borrow), letting Rust's borrow checker guarantee at compile time that concolic multi-probing cannot mutate captured user state.

---

## 4. Verification Standard for Feasibility Spikes

When implementing or extending any spike (`E1`–`E6` in `docs/initial-feasibility.md`):
1. Prove **type inference & IDE ergonomics**: User closures must not require parameter type annotations (`|p|` infers `&ProductProxy` cleanly).
2. Prove **semantic equivalence**: Every query tested against a SQL/Mongo/mock translator must produce the exact same row set and ordering as the reference in-memory `linqr-ir` evaluator over adversarial edge cases (empty sets, `NULL`/`Option::None` outer joins, negative integers, duplicate sort keys, short-circuited `Option::unwrap()` guards).
3. Measure **capture latency**: Benchmark both first-call uncached concolic probing and subsequent `#[track_caller]`-cached invocations.
