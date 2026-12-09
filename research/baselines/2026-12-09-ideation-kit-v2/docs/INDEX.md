# LinqR Baseline Architecture & Ideation Kit (v2) — Master Index

This directory contains the complete foundational specification suite for **LinqR**: a provider-agnostic, first-class set-intent query architecture and intermediate representation (`PlanIR`) for stable Rust.

---

## 1. Three Decoupled Innovations, One Three-Layer Engine

```text
  PRODUCERS (Set-Intent Frontends)
  ├── Native Rust Unadorned Closures: db.products.query(|p| p.available && p.price >= min)
  ├── Wire Codecs: REST URL Querystrings · JSON AST · Lossless BSON · #![no_std] Binary
  └── Structured AI / MCP Agent Tool Payloads (validated against T::SCHEMA + Permit<T>)
        │
        ▼
┌──────────────────────────────────────────────────────────────────────────────┐
│ LAYER 1: INTENT FRONTEND (`linqr-derive` + `linqr-engine`)                   │
│  [Innovation 1: Semantic Compression]                                        │
│  • `#[derive(Queryable)]` emits `Proxy`, `NullableProxy`, `PatchProxy`       │
│    using `<FieldTy as LinqField>::Proxy` associated-type normalization       │
│  • 2-byte `Copy` `Val<T>` handles unify fields, arithmetic & `match`         │
│  • Concolic Driver + Determinism Canary + MDD captures `!`, `&&`, `||`,      │
│    `>=`, `==`, `matches!()` (`IN`), and `.select()` `CaseWhen`               │
│  • `#[track_caller]` caches plans (~2 ns) and active proxy-field bitmasks    │
└───────────────────────────────────────┬──────────────────────────────────────┘
                                        │ Lowers into Canonical `#![no_std]` `PlanIR`
                                        ▼
┌──────────────────────────────────────────────────────────────────────────────┐
│ LAYER 2: UNIVERSAL SET-INTENT IR & CONTRACT (`linqr-ir` + `linqr-wire`)      │
│  [Innovation 3: Universal Query Representation — "LLVM for Data Intent"]     │
│  • Contiguous `SmallVec<[ExprNode; 16]>` flat arena + `u64` `field_mask`     │
│  • Formal Canonicalizer: theory-atom normalization + global MDD reordering   │
│  • Authoritative 2VL Rust semantic contract + Provider Conformance Profiles  │
│  • `O(1)` `.mentions(FieldId)` & allocation-free bottom-up `.rewrite()`      │
│  • Two-stage `RawPlan -> QueryPolicy -> SchemaBinder` & signed `Permit<T>`   │
│  • Capability Splitter: `Strict` by default; opt-in bounded `ResidualBudget` │
└───────────────────────────────────────┬──────────────────────────────────────┘
                                        │ Binds Destination `Demand` (`First`, `Count`, `Exists`, `All`, `Cursor`)
                                        ▼
┌──────────────────────────────────────────────────────────────────────────────┐
│ LAYER 3: DESTINATION DEMAND & EFFECT BRIDGE (`IntoFuture` / RFC 2451 `From`) │
│  [Innovation 2: Destination-Directed Execution]                              │
│  • Sync Memory (`&[T]`, `Vec<T>`, `HashMap`): explicit `.into()`             │
│  • Async DBs (Postgres, Mongo, Weaviate, Redis): explicit `.await?`          │
│  • Native Async Streams (`mpsc::Receiver`, `QueryStream<T>`, `LiveSet<T>`)   │
│  • Columnar & Edge (Apache Arrow / Parquet SIMD, `#![no_std]` firmware)      │
└──────────────────────────────────────────────────────────────────────────────┘
```

---

## 2. Recommended Reading Order

1. **[VISION.md (`../VISION.md`)](../VISION.md)**
   The philosophical and strategic foundation: attention conservation in human-agent workflows, boilerplate as recurring cognitive debt, `PlanIR` as "LLVM for Data Intent," the three decoupled innovations, and tempered engineering boundaries.
2. **[Initial Feasibility Charter (`docs/initial-feasibility.md`)](initial-feasibility.md)**
   Core compiler problem statement, candidate frontend comparison (including fallback safety), technical risk register, workspace topology, and Phase-1 spikes (`E1`–`E6`).
3. **[Semantic Density & Destination Demand (`docs/design/semantic-density.md`)](design/semantic-density.md)**
   Separating Source, Intent, explicit Effect (`.await?` vs `.into()`), and Destination (`Demand` pushdown) within stable Rust's type-inference rules.
4. **[Complete Operator Semantics (`docs/design/operator-semantics.md`)](design/operator-semantics.md)**
   Full user-facing operator catalog: `.query()`, `.and()`/`.or()`/`.unless()`/`.when()`, composite `.order_by()`, `Copy` `Val<T>` projections, `.aggregate()`, `.group_by()`, flat-tuple `.join()` / null-safe `.left_join()`, subqueries, `.top_per()` windows, and `.update()`/`.delete()` mutations.
5. **[Concolic MDD Engine & Flat Arena PlanIR (`docs/architecture/concolic-engine-and-ir.md`)](architecture/concolic-engine-and-ir.md)**
   Concolic probing mechanics, the Determinism Canary, Multi-Valued Decision Diagram (MDD) factoring, `#[track_caller]` caching, flat `SmallVec` arena ASTs, `.mentions()`, `.rewrite()`, and `Strict`-by-default capability negotiation.
6. **[Semantic, Canonicalization & Residual Contract (`docs/architecture/semantic-contract.md`)](architecture/semantic-contract.md)** *(New in v2)*
   Formal specification of bag/ordering/2VL-null semantics, post-probe theory-atom normalization, global lexicographic MDD variable ordering, Provider Conformance Profiles, and `ResidualBudget` security rules.
7. **[Procedural Macro Expansion (`docs/architecture/derive-and-macro-expansion.md`)](architecture/derive-and-macro-expansion.md)**
   `#[derive(Queryable)]`, `#[derive(QueryableEnum)]`, and `#[derive(Projection)]` codegen using `LinqField` associated-type projections to solve proc-macro type blindness.
8. **[Wire Codecs, Schema Binding & Query Permits (`docs/architecture/wire-codecs-and-security.md`)](architecture/wire-codecs-and-security.md)**
   JSON, BSON, URL querystring, and `#![no_std]` binary serialization, two-stage untrusted input hardening, `#[linq(internal)]`, and attenuated cryptographic `Permit<T>` tokens.
9. **[Emergent Strategic Capabilities (`docs/strategy/emergent-capabilities.md`)](strategy/emergent-capabilities.md)**
   Algebraic contradiction/subsumption solvers, test-fixture synthesis, Zero-DB CI pushdown & index synthesis, continuous differential `LiveSet<T>`, Arrow/Parquet SIMD, `#![no_std]` edge pushdown, and MCP agent query schemas.
10. **[Runnable Stable-Rust Prototype (`../examples/linqr_spike.rs`)](../examples/linqr_spike.rs)**
    Zero-dependency `std` Rust proof-of-concept verifying Concolic MDD capture, order-independent canonicalization (`p.price > 99 && p.discount == 0` == `p.discount == 0 && !(p.price < 100)`), the Determinism Canary, `Strict` vs `ResidualBudget` pushdown, `CaseWhen` projections, and sync/async destination materialization.
