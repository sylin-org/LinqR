# Initial Feasibility Charter — LinqR

**Status:** Baseline Architecture & Feasibility Phase (v2 — Hardened)
**Target:** Stable Rust (Edition 2021 / 2024)

---

## 1. Mission & Architectural Decoupling

Business software is overwhelmingly set algebra—filtering, sorting, projecting, joining, aggregating, and mutating sets of domain entities. Today, Rust fragments that single mental model across incompatible dialects (`Iterator`, `futures::Stream`, nested-generic ORM builders, and provider-locked query strings).

**Central Hypothesis:**
> Stable Rust can represent set queries as **first-class, composable, inspectable, serializable `PlanIR` values** captured directly from **unadorned Rust closures** (`.query(|p| p.available && p.price >= min)`) and executed via **destination-directed demand**—without nightly compiler plugins, call-site macro noise, or Diesel-style generic type explosion.

**Strategic Resilience (Three Independently Valuable Innovations):**
Crucially, LinqR's architecture separates three innovations so the initiative's viability never hinges on a single mechanism:
1. **Semantic Compression (Frontend):** Concolic Multi-Valued Decision Diagram (MDD) closure capture (backed by optional thin macro or builder frontends for any closure exceeding probe budgets).
2. **Destination-Directed Demand (Execution Bridge):** Return-type-driven `Demand` pushdown (`LIMIT 1`, `COUNT(*)`, `EXISTS`, `HashMap` streaming, `QueryStream` cursors) via `IntoFuture` and RFC 2451 `From`.
3. **Universal Set-Intent Representation (`PlanIR`):** A `#![no_std]`-compatible, flat-arena, canonically normalized IR acting as an "LLVM for Data Intent" between frontends (Rust, JSON, URLs, MCP agents) and storage providers.

---

## 2. Why Naive Rust Approaches Hit the Compiler Wall

In C#, assigning a lambda to `Expression<Func<T, bool>>` instructs Roslyn to emit an AST rather than IL bytecode. In Rust, closures compile to opaque anonymous structs with **zero runtime reflection**.

Naive single-pass symbolic execution (passing a proxy struct `T::Proxy` once) fails on two hard stable-Rust constraints:
1. **`PartialEq` and `PartialOrd` Return-Type Lock:** `core::cmp::PartialOrd::ge(&self, other: &Rhs) -> bool` mandates a primitive `bool` return value—you cannot overload `p.price >= min` to return an `Expr<bool>` struct.
2. **Non-Overloadable Short-Circuit Control Flow:** `&&` and `||` are compiler control-flow intrinsics operating strictly on primitive `bool` and cannot be overloaded via `core::ops`.

---

## 3. Candidate Frontend Architectures Evaluated

| Candidate | User Syntax | AST Extraction Mechanism | Verdict |
|---|---|---|---|
| **A. Call-Site Proc-Macro** | `src.query(q!(\|p\| p.available && p.price >= min))` | Macro rewrites operators to `.and()` / `.ge()` tokens before type-checking. | **Retained as optional fallback/zero-probe escape hatch**, rejected as mandatory default (adds macro noise at every call site). |
| **B. Method-DSL Proxy** | `src.query(\|p\| p.available.and(p.price.ge(min)))` | Single-pass proxy with custom builder methods instead of native Rust operators. | **Rejected** (high cognitive load; breaks normal Rust boolean, `if/else`, and `match` syntax; frequent human/agent syntax friction). |
| **C. Concolic Multi-Probe Proxy + Canonical MDD** | `src.query(\|p\| p.available && p.price >= min)` | `#[derive(Queryable)]` emits `T::Proxy` (`bool` stays `bool`, enums stay enums, scalars become 2-byte `Copy` `Val<T>`). Concolic Driver probes reachable branches, verifies determinism, normalizes theory atoms, and builds a canonical MDD -> `PlanIR`. | **Selected Primary Frontend.** Achieves 100% unadorned Rust syntax, supports `matches!()` and `match` inside `.select()`, enforces `Val<T>` algebra membership at compile time, and caches plans in ~2 ns via `#[track_caller]`. |

---

## 4. Technical Risk Register & Hardened Mitigations

| Risk | Failure Mode | Hardened Architectural Mitigation |
|---|---|---|
| **R1. Concolic Path Explosion** | Entity with 30 `bool` fields ($2^{30}$) or pathological chained `(A1 \|\| B1) && ...` causes exponential probing latency. | 1) Active proxy-field bitmask cached per `#[track_caller]` site so unreferenced `bool`/`enum` fields are never toggled after probe 1.<br>2) Deterministic `max_probes` cap (default 256) failing closed to `q!()` fallback advice.<br>3) Optional `linqr-build` static pre-indexer. |
| **R2. Impure / Nondeterministic Closures** | `Fn` prevents `&mut` mutation, *not* interior mutability (`Cell`/`Atomic`), RNG (`rand::random()`), or wall-clock reads inside closures. | **Concolic Determinism Canary:** Re-executes the baseline probe after capture and verifies identical atom trace and output; returns/panics with `CaptureError::NonDeterministicClosure` on mismatch. |
| **R3. Discovery-Order MDD Non-Canonicality** | Ordering dynamic MDD nodes by closure execution order makes `a && b` and `b && a` produce different AST bytes, breaking cache keys and `Permit<T>` signatures. | **Post-Probe Theory-Atom Normalization + Global Lexicographic Reordering:** Normalizes `!(x < 10)` / `x > 9` -> `x >= 10`, sorts all atoms by `(field_mask, field_id, op_rank, rhs)`, and rebuilds the MDD under that fixed global order. |
| **R4. Silent Client-Side Residual OOM** | "Transparent" fallback pulls 50M rows across the network when one clause cannot push down (the EF Core 2.x disaster) or leaks unauthorized columns. | **`Strict` Pushdown by Default** on all remote/I/O providers (`Err(PushdownError)`). Residual evaluation requires explicit `.allow_residual(ResidualBudget)` with `max_scanned_rows`, `max_transferred_bytes`, `timeout`, and `Permit<T>` column-mask enforcement. |
| **R5. Cross-Database Semantic Drift** | SQL 3-valued `NULL` (`NULL != 'VIP'` is falsy), ICU collations, float `NaN`, and integer overflow diverge from native Rust behavior. | Authoritative **2-valued Rust baseline** in `semantic-contract.md` (mandating `IS DISTINCT FROM` SQL lowering) paired with explicit **Provider Conformance Profiles** verified via differential property testing. |
| **R6. Chained Method Inference (`E0282`)** | Returning unconstrained generic `Dest` on `.query()` prevents `rustc` from resolving `.order_by().take()` on intermediate values. | Concrete `BoundQuery<S, T, Dest>` carries phantom `Dest`. Async pipelines unify `Dest` at `.await?` via `core::future::IntoFuture`; sync pipelines unify `Dest` via RFC 2451 `From` (`.into()`). |
| **R7. Proc-Macro Type Blindness** | `#[derive(Queryable)]` sees token `status: Status` and cannot tell if `Status` is a `QueryableEnum`, nested struct, or scalar. | Emit `<FieldTy as LinqField>::Proxy` associated-type projections so `rustc`'s trait solver resolves `bool`, `QueryableEnum`, `Val<T>`, and nested proxies accurately. |

---

## 5. Proposed Workspace Crate Topology

```text
linqr/
├── linqr-ir          # #![no_std] + alloc: Arena PlanIR, Canonicalizer, 2VL Evaluator, Capability & Residual Splitter
├── linqr-derive      # Proc-macros: #[derive(Queryable)], #[derive(QueryableEnum)], #[derive(Projection)]
├── linqr-engine      # Concolic Driver + Canary, Val<T>, LinqField, #[track_caller] cache, BoundQuery, Demand bridges
├── linqr-wire        # RawPlan, QueryPolicy, SchemaBinder, JSON / BSON / Querystring / Binary codecs, Permit<T>
├── linqr             # User-facing facade & prelude
└── providers/        # Independently versioned storage adapters implementing `PlanIR` + `CapabilityProfile`
    ├── linqr-postgres
    ├── linqr-mongo
    ├── linqr-weaviate
    └── linqr-arrow
```

---

## 6. Sequenced Phase-1 Feasibility Spikes & Exit Criteria

| Spike | Scope | Measurable Exit Criterion |
|---|---|---|
| **E1: Concolic MDD, Canary & Canonicalizer** | Unadorned closures (`!`, `&&`, `||`, `>=`, `==`, `matches!()`, `match` in `.select()`), Determinism Canary, and global atom reordering. | `a && b` and `b && !(a_neg)` produce byte-identical canonical `PlanIR`; impure closures trip Canary; `<10 ns` cached / `<500 ns` uncached latency. |
| **E2: Semantic Surface & Destination Demand** | `.query()`, `.or()`, `.unless()`, `.when()`, composite `.order_by()`, `.aggregate()`, sync `From` & async `IntoFuture`. | Compiles on stable Rust with zero closure type annotations into `Vec`, `Option`, `HashMap`, `usize`, and `bool`. |
| **E3: `linqr-derive` & `LinqField`** | Procedural macros generating `Proxy`, `NullableProxy`, `PatchProxy`, and `SCHEMA` via `LinqField` associated types. | Handles primitives, `Option<T>`, `#[derive(QueryableEnum)]`, nested structs, and `#[linq(skip/internal/readonly)]`. |
| **E4: Joins, Subqueries & Windows** | Flat-tuple `.join()`, nullable `.left_join()`, nested `.exists()` / `.any()` scopes, and `.top_per()`. | Outer-joined columns enforce `Val<Option<T>>` at compile time; nested scopes decorrelate cleanly. |
| **E5: `Strict` Pushdown & `ResidualBudget`** | `O(1)` `.mentions()`, bottom-up `.rewrite()`, `Strict` rejection, and budgeted residual execution. | Remote mock rejects unpushable ops in `Strict` mode, enforces `max_scanned_rows` in budgeted mode, and defers `take(n)` post-filter. |
| **E6: Wire Codecs, Conformance & Permits** | JSON / BSON / URL round-trip through `RawPlan` + `QueryPolicy` + `SchemaBinder`, plus signed `Permit<T>` and 2VL SQL lowering. | Rejects `#[linq(internal)]` fields, enforces AST budgets, verifies attenuated permits, and passes 2VL `NULL` differential suite. |
