# LinqR Baseline Architecture & Ideation Kit — Master Index

This directory contains the complete foundational specification suite for **LinqR**: a provider-agnostic, first-class set-intent query engine for stable Rust.

---

## 1. Architectural Big Picture

```text
  User Code (Zero Call-Site Macros)
  db.products.query(|p| p.available && p.price >= min)
             .order_by(|p| (p.category, (p.price, Desc)))
             .take(25)
             .await?   // <-- Destination LHS (`Vec<Product>`, `Option<Product>`, `usize`, `bool`, `HashMap<K,V>`)
        │
        ▼
┌─────────────────────────────────────────────────────────────────────────┐
│ LAYER 1: INTENT FRONTEND (`linqr-derive` + `linqr-engine`)              │
│  • `#[derive(Queryable)]` emits `Proxy`, `NullableProxy`, `PatchProxy`  │
│    using `<FieldTy as LinqField>::Proxy` associated-type normalization  │
│  • 2-byte `Copy` `Val<T>` handles unify fields, arithmetic & `match`    │
│  • Thread-local Concolic Driver + Hash-Consed MDD reconstructs `!`,     │
│    `&&`, `||`, `>=`, `==`, `matches!()` (`IN`), and `select` `CaseWhen` │
│  • `#[track_caller]` caches plans (~2 ns) and active field bitmasks     │
└──────────────────────────────────┬──────────────────────────────────────┘
                                   │ Produces `#![no_std]` Flat Arena `PlanIR`
                                   ▼
┌─────────────────────────────────────────────────────────────────────────┐
│ LAYER 2: ALGEBRAIC CORE, WIRE & POLICY (`linqr-ir` + `linqr-wire`)      │
│  • Contiguous `SmallVec<[ExprNode; 16]>` arena + `u64` `field_mask`     │
│  • `O(1)` `.mentions(FieldId)` & allocation-free bottom-up `.rewrite()` │
│  • Wire codecs: JSON, BSON, URL Querystring, `#![no_std]` binary        │
│  • Two-stage `RawPlan -> QueryPolicy -> SchemaBinder` security gate     │
│  • Cryptographic `Permit<T>` (Query Macaroons) & Subsumption Solver     │
│  • Capability Negotiator: splits `PlanIR` into `(PushedPlan, Residual)` │
└──────────────────────────────────┬──────────────────────────────────────┘
                                   │ Binds Destination `Demand` (`First`, `Count`, `Exists`, `All`, `Cursor`)
                                   ▼
┌─────────────────────────────────────────────────────────────────────────┐
│ LAYER 3: RESOURCE & EFFECT BRIDGE (`IntoFuture` / RFC 2451 `From`)      │
│  • Sync Memory (`&[T]`, `Vec<T>`, `HashMap`): `.into()` / direct eval   │
│  • Async DBs (Postgres, Mongo, Weaviate, Redis): `.await?`              │
│  • Native Async Streams (`mpsc::Receiver`, `Stream`, `LiveSet<T>`)      │
│  • Columnar & Edge (Apache Arrow / Parquet SIMD, `#![no_std]` firmware) │
└─────────────────────────────────────────────────────────────────────────┘
```

---

## 2. Recommended Reading Order

1. **[Initial Feasibility Charter (`docs/initial-feasibility.md`)](initial-feasibility.md)** — Core feasibility thesis, candidate evaluation, risk register, workspace topology, and Phase-1 spikes (`E1`–`E6`).
2. **[Semantic Density & Destination Materialization (`docs/design/semantic-density.md`)](design/semantic-density.md)** — Killing terminal boilerplate via `IntoFuture`, RFC 2451 `From`, `Demand` pushdown, and native-to-async resource bridges.
3. **[Complete Operator Semantics (`docs/design/operator-semantics.md`)](design/operator-semantics.md)** — `.query()`, boolean combinators, composite `.order_by()`, `Copy` `Val<T>` projections, `.aggregate()`, `.group_by()`, flat-tuple joins, subqueries, windows, and set mutations.
4. **[Concolic MDD Engine & Flat Arena PlanIR (`docs/architecture/concolic-engine-and-ir.md`)](architecture/concolic-engine-and-ir.md)** — Concolic driver mechanics, Multi-Valued Decision Diagrams (MDD), `#[track_caller]` caching, flat arena ASTs, `.mentions()`, `.rewrite()`, and capability negotiation.
5. **[Procedural Macro Expansion (`docs/architecture/derive-and-macro-expansion.md`)](architecture/derive-and-macro-expansion.md)** — `#[derive(Queryable)]`, `#[derive(QueryableEnum)]`, and `#[derive(Projection)]` using `LinqField` associated types to defeat proc-macro type blindness.
6. **[Wire Codecs, Schema Binding & Query Permits (`docs/architecture/wire-codecs-and-security.md`)](architecture/wire-codecs-and-security.md)** — JSON/BSON/URL/Binary serialization, two-stage untrusted validation, `#[linq(internal)]`, and attenuated cryptographic Query Macaroons (`Permit<T>`).
7. **[Emergent Strategic Capabilities (`docs/strategy/emergent-capabilities.md`)](strategy/emergent-capabilities.md)** — Algebraic solvers, fixture synthesis, Zero-DB CI audits, composite index generation, differential `LiveSet<T>`, Arrow/Parquet SIMD, `#![no_std]` edge pushdown, and MCP agent tooling.
8. **[Runnable Stable-Rust Spike (`examples/linqr_spike.rs`)](../examples/linqr_spike.rs)** — Zero-dependency `std` Rust proof-of-concept demonstrating the core engine loop end-to-end.
