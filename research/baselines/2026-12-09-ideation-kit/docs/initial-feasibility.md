# Initial Feasibility Charter — LinqR

**Status:** Baseline Architecture & Feasibility Phase
**Target:** Stable Rust (Edition 2021 / 2024)

---

## 1. Mission & Core Research Question

Business applications are overwhelmingly set algebra: filtering, sorting, projecting, joining, aggregating, and mutating sets of domain entities. Today, Rust fragments that single mental model across four incompatible dialects (`Iterator`, `futures::Stream`, SQL/ORM builders like `SeaORM`/`Diesel`, and hand-written `serde`/map loops). Moving a domain query from an in-memory `Vec<T>` prototype to Postgres, MongoDB, Weaviate, or a REST boundary forces a complete rewrite.

**Central Hypothesis:**
> Stable Rust can represent set queries as **first-class, composable, inspectable, serializable `PlanIR` values** captured directly from **unadorned Rust closures** (`.query(|p| p.available && p.price >= min)`) and materialized via **destination-directed return types**—without nightly compiler plugins, call-site macro noise, or Diesel-style generic type explosion.

---

## 2. Why Naive Rust Approaches Fail (The Compiler Boundary)

In C#, assigning a lambda to `Expression<Func<T, bool>>` causes Roslyn to emit an inspectable runtime AST instead of IL bytecode. In Rust, closures compile to opaque anonymous structs implementing `Fn`/`FnMut`/`FnOnce` with **zero runtime reflection**.

Furthermore, naive single-pass symbolic execution (passing a proxy struct `T::Proxy` to the closure once) hits two hard stable-Rust walls:
1. **`PartialEq` and `PartialOrd` Return-Type Lock:** `core::cmp::PartialOrd::ge(&self, other: &Rhs) -> bool` forces a primitive `bool` return value—you cannot overload `p.price >= min` to return an `Expr<bool>` AST struct.
2. **Non-Overloadable Short-Circuit Control Flow:** `&&` and `||` are compiler control-flow intrinsics operating strictly on primitive `bool` and cannot be overloaded via `core::ops`.

---

## 3. Candidate Architectures Evaluated

| Candidate | User Syntax | AST Extraction Mechanism | Verdict |
|---|---|---|---|
| **A. Call-Site Proc-Macro** | `src.query(q!(\|p\| p.available && p.price >= min))` | Macro rewrites operators to `.and()` / `.ge()` tokens before type-checking. | **Rejected as primary surface** (adds macro friction at every call site; can exist only as optional compile-time pre-index optimization). |
| **B. Method-DSL Proxy** | `src.query(\|p\| p.available.and(p.price.ge(min)))` | Single-pass proxy with custom builder methods instead of native Rust operators. | **Rejected** (high cognitive load; breaks normal Rust boolean, `if/else`, and `match` syntax; frequent LLM/human syntax errors). |
| **C. Concolic Multi-Probe Proxy + MDD Reduction** | `src.query(\|p\| p.available && p.price >= min)` | `#[derive(Queryable)]` emits `T::Proxy` (`bool` stays `bool`, enums stay enums, scalars become 2-byte `Copy` `Val<T>`). A thread-local Concolic Driver probes reachable branches and factors the Multi-Valued Decision Diagram (MDD) into canonical `PlanIR`. | **Selected Architecture.** Achieves 100% unadorned Rust syntax, supports `matches!()` and `match` inside `.select()`, rejects untranslatable functions at compile time, and caches plans in ~2 ns via `#[track_caller]`. |

---

## 4. Technical Risk Register & Mitigations

| Risk | Failure Mode | Concrete Architectural Mitigation |
|---|---|---|
| **R1. Concolic Path Explosion** | Entity with 30 `bool` fields ($2^{30}$) or pathological chained `(A1 \|\| B1) && ...` causes exponential probing latency. | 1) Lazy bit-reading / active-field bitmask cached per `#[track_caller]` call site so unreferenced `bool`/`enum` fields are never toggled after probe 1.<br>2) Deterministic `max_probes` cap (default 256) with explicit diagnostic.<br>3) Optional `linqr-build` `syn` static pre-indexer for zero-probe startup. |
| **R2. Closure Side Effects** | User closure mutates external counter across multiple concolic probes. | Bind all query closures strictly to immutable `Fn(&T::Proxy) -> Out` (never `FnMut`). Rust's borrow checker rejects outer state mutation at compile time. |
| **R3. Chained Method Inference (`E0282`)** | Returning unconstrained generic `Dest` on `.query()` prevents `rustc` from resolving `.order_by().take()` on intermediate values. | Intermediate methods return concrete `BoundQuery<S, T, Dest>` carrying phantom `Dest`. Async pipelines unify `Dest` at `.await?` via `core::future::IntoFuture`; sync multi-step pipelines unify `Dest` via RFC 2451 `From` (`.into()`). |
| **R4. Proc-Macro Type Blindness** | `#[derive(Queryable)]` sees field token `status: Status` and cannot tell if `Status` is a `QueryableEnum`, nested `Queryable` struct, or opaque scalar. | Emit `<FieldTy as LinqField>::Proxy` associated-type projections instead of guessing inside `syn`. Rust's trait solver resolves `bool`, `QueryableEnum`, `Val<T>`, and nested proxies seamlessly. |
| **R5. Wire Deserialization DoS / Injection** | Public querystring sends 10,000-node AST, `OR true` tenant escape, or filters on `password_hash`. | Two-stage `RawPlan -> QueryPolicy -> T::SCHEMA` binding (`max_depth`, `max_nodes`, `max_take`, `#[linq(internal)]` / `#[linq(skip)]`), plus mandatory root `And(server_scope, client_plan)` envelope merging. |
| **R6. Small-Slice Interpreter Overhead** | Interpreting `PlanIR` over a 10-element in-memory slice is slower than an LLVM-inlined `.iter().filter()` loop. | `#[track_caller]` caches `PlanIR` construction (~2 ns), and batch evaluation runs tight flat-array dispatch (with columnar SIMD path for large slices / Arrow batches). |

---

## 5. Proposed Workspace Crate Topology

```text
linqr/
├── linqr-ir          # #![no_std] + alloc: Flat Arena PlanIR, Scalar, MDD reducer, Evaluator, Capability splitter
├── linqr-derive      # Proc-macros: #[derive(Queryable)], #[derive(QueryableEnum)], #[derive(Projection)]
├── linqr-engine      # Concolic Driver, Val<T>, LinqField, #[track_caller] cache, BoundQuery, IntoFuture & From
├── linqr-wire        # RawPlan, QueryPolicy, SchemaBinder, JSON / BSON / Querystring / Binary codecs, Permit<T>
├── linqr             # User-facing facade & prelude re-exporting core traits and macros
└── providers/
    ├── linqr-postgres
    ├── linqr-mongo
    ├── linqr-weaviate
    └── linqr-arrow
```

---

## 6. Sequenced Phase-1 Feasibility Spikes & Exit Criteria

| Spike | Scope | Measurable Exit Criterion |
|---|---|---|
| **E1: Concolic MDD & `Val<T>`** | Unadorned closures with `!`, `&&`, `||`, `>=`, `==`, `matches!()`, arithmetic, captured locals, and `match` inside `.select()`. | 100% AST fidelity across truth-table fuzzing; `<10 ns` cached / `<500 ns` uncached capture latency. |
| **E2: Semantic Surface & Destinations** | `.query()`, `.or()`, `.unless()`, `.when()`, optional-direction `.order_by()`, `.aggregate()`, sync `From` & async `IntoFuture`. | Compiles on stable Rust with zero closure parameter type annotations into `Vec`, `Option`, `HashMap`, `usize`, and `bool`. |
| **E3: `linqr-derive` & `LinqField`** | Procedural macros generating `Proxy`, `NullableProxy`, `PatchProxy`, and `SCHEMA` via `LinqField` associated types. | Handles primitives, `Option<T>`, `#[derive(QueryableEnum)]`, nested structs, and `#[linq(skip/internal/readonly)]` cleanly. |
| **E4: Joins, Subqueries & Windows** | Flat-tuple `.join()`, nullable `.left_join()`, nested `.exists()` / `.any()` scopes, and `.top_per()`. | Outer-joined fields enforce `Val<Option<T>>` at compile time; nested scopes decorrelate accurately. |
| **E5: Arena Rewriting & Capabilities** | `O(1)` `.mentions()`, bottom-up `.rewrite()`, and Adaptive vs Strict `(PushedPlan, ResidualPlan)` partitioning. | Smart soft-delete middleware and partial-capability mock provider pass full equivalence tests. |
| **E6: Wire Codecs & Permits** | JSON / BSON / URL Querystring round-trip through `RawPlan` + `QueryPolicy` + `SchemaBinder`, plus signed `Permit<T>`. | Rejects `#[linq(internal)]` fields, enforces node budgets, and verifies attenuated Ed25519/HMAC permits. |
