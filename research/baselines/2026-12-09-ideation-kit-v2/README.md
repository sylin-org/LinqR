# LinqR — Language Integrated Query for Rust

*One query algebra. Explicit effects. Any conforming provider.*

> *"The cost of generating complexity has collapsed. The cost of understanding it has not."*

**Scope: Initial Feasibility & Baseline Architecture · Research Phase · No production or compatibility claims.**

LinqR explores a standalone, Rust-native set-intent query architecture inspired by Microsoft's Language Integrated Query (LINQ) — built not as iterator aliases or another SQL-locked ORM, but as a **universal set-intent substrate** for stable Rust.

A LinqR query is a **first-class, inspectable, rewritable, and serializable `PlanIR` value** representing set intent independently of where or when it executes. Query expressions stay portable across native Rust slices and `Vec<T>`, async streams, relational databases, document stores, vector engines, and columnar Arrow/Parquet files—while keeping Rust's sync/async effect boundaries and error handling completely explicit.

LinqR is motivated by a future Rust-native [Koan Framework](https://github.com/sylin-org/koan-framework), while remaining 100% standalone and runtime-agnostic.

---

## Target Developer Experience (Feasibility Prototype Surface)

```rust
use linqr::prelude::*;
use SortDir::Desc;

// 1. Unadorned Rust closures + composite optional-direction sorting + async destination materialization
let top_picks: Vec<Product> = db.products
    .query(|p| p.available && matches!(p.tier, Tier::Clearance | Tier::Vip))
    .when(min_price, |p, min| p.price - p.discount >= min)
    .order_by(|p| (p.category, (p.price, Desc)))
    .take(25)
    .await?;

// 2. Destination-directed demand pushes cardinality/aggregation hints without terminal-verb clutter
let first: Option<Product> = db.products.query(|p| p.id == target_id).await?; // Demand::First -> LIMIT 1
let count: usize           = db.products.query(|p| p.available).await?;       // Demand::Count -> SELECT COUNT(*)
let exists: bool           = db.products.query(|p| p.available).await?;       // Demand::Exists -> SELECT EXISTS(...)

// 3. Native Rust `match` inside `.select()` lowers to `CaseWhen` and streams straight into `HashMap`
let price_book: HashMap<Uuid, i64> = db.products
    .query(|p| p.available)
    .select(|p| {
        let net = match p.tier {
            Tier::Clearance => p.price / 2,
            Tier::Vip if p.featured => p.price - p.discount - 500,
            _ => p.price - p.discount,
        };
        (p.id, net)
    })
    .await?;

// 4. Synchronous in-memory slices share the exact same query expressions with explicit sync materialization
let local: Vec<Product> = catalog
    .query(|p| p.available && p.price <= 500)
    .order_by(|p| p.price)
    .into();
```

---

## Baseline Documentation Suite

- **[VISION.md](VISION.md)** — Why attention conservation, semantic compression, and an "LLVM for Data Intent" (`PlanIR`) matter in human-agent engineering.
- **[Documentation Index & Architecture Map](docs/INDEX.md)** — Three-layer architecture diagram, decoupled value propositions, and reading order.
- **[Initial Feasibility Charter](docs/initial-feasibility.md)** — Problem statement, candidate frontend tradeoffs, risk register, workspace topology, and Phase-1 spikes (`E1`–`E6`).
- **Design Specifications**
  - **[Semantic Density & Destination Demand](docs/design/semantic-density.md)** — Separating Source, Intent, Effect (`.await?` vs `.into()`), and Destination (`Demand` pushdown) on stable Rust (`IntoFuture` & RFC 2451 `From`).
  - **[Complete Operator Semantics](docs/design/operator-semantics.md)** — `.query()`, `.and()`/`.or()`/`.unless()`/`.when()`, composite `.order_by()`, `Copy` `Val<T>` projections, `.aggregate()`, `.group_by()`, flat-tuple `.join()` / null-safe `.left_join()`, subqueries, `.top_per()` windows, and `.update()`/`.delete()` mutations.
- **Core Architecture & Formal Contracts**
  - **[Concolic MDD Engine & Flat Arena PlanIR](docs/architecture/concolic-engine-and-ir.md)** — Multi-Valued Decision Diagram (MDD) closure capture, Determinism Canary, `#[track_caller]` caching, `SmallVec` flat arena ASTs, `O(1)` `.mentions()`, bottom-up `.rewrite()`, and `Strict`-by-default capability negotiation.
  - **[Semantic, Canonicalization & Residual Contract](docs/architecture/semantic-contract.md)** — Bag/ordering/2VL-null semantics, theory-atom normalization, global lexicographic MDD variable ordering, Provider Conformance Profiles, and bounded `ResidualBudget` security rules.
  - **[Procedural Macro Expansion (`linqr-derive`)](docs/architecture/derive-and-macro-expansion.md)** — `#[derive(Queryable)]`, `#[derive(QueryableEnum)]`, and `#[derive(Projection)]` using `LinqField` associated-type projection to defeat proc-macro type blindness.
  - **[Wire Codecs, Schema Binding & Query Permits](docs/architecture/wire-codecs-and-security.md)** — JSON, BSON, URL Querystring, and `#![no_std]` binary codecs, two-stage `RawPlan -> QueryPolicy -> SchemaBinder` validation, `#[linq(internal)]` exposure rules, and signed `Permit<T>` Query Macaroons.
- **Strategic Multipliers**
  - **[Emergent Capabilities Beyond Classic LINQ](docs/strategy/emergent-capabilities.md)** — Algebraic contradiction/subsumption solvers, fixture synthesis, Zero-DB CI pushdown & index synthesis, differential `LiveSet<T>`, Arrow/Parquet SIMD, `#![no_std]` edge pushdown, and MCP agent schemas.
- **[Agent & Contributor Instructions](AGENTS.md)** — Engineering invariants, tempered technical claims, hard prohibitions, and verification standards.
- **[Compilable Stable-Rust Prototype](examples/linqr_spike.rs)** — Zero-dependency `std` Rust proof-of-concept demonstrating canonical atom reordering, Determinism Canary checks, `Strict` vs `ResidualBudget` pushdown, `CaseWhen` projections, and destination materialization (`rustc --edition 2021 examples/linqr_spike.rs`).
