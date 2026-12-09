# LinqR — Language Integrated Query for Rust

*One query. Any provider.*

**Scope: Initial Feasibility & Baseline Architecture · Research Phase · No compatibility claims.**

LinqR explores a standalone, Rust-native implementation of the capabilities and semantics of Language Integrated Query (LINQ) — not as a mechanical C# port, nor as iterator aliases or another SQL-coupled ORM, but as a **universal set-intent algebra** for Rust.

The central premise is that a query is a **first-class, strongly typed, inspectable, and serializable value** representing set intent, independent of how, where, or when it is executed. A single query value can be composed, inspected, rewritten, transmitted over the wire, and executed across interchangeable providers: native Rust slices and `Vec<T>`, async streams and channels, relational databases, document stores, vector stores, and columnar Arrow/Parquet files.

The motivating downstream consumer is a Rust-native [Koan Framework](https://github.com/sylin-org/koan-framework), while keeping `linqr` 100% standalone and runtime-agnostic.

---

## Target Developer Experience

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

// 2. Destination-directed materialization eliminates .to_list(), .first_or_default(), .count(), .any()
let first: Option<Product> = db.products.query(|p| p.id == target_id).await?; // Pushes LIMIT 1
let count: usize           = db.products.query(|p| p.available).await?;       // Pushes SELECT COUNT(*)
let exists: bool           = db.products.query(|p| p.available).await?;       // Pushes SELECT EXISTS(...)

// 3. Native Rust `match` inside `.select()` compiles to SQL `CASE WHEN` and streams straight into `HashMap`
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

// 4. Synchronous in-memory slices use the exact same query algebra
let local: Vec<Product> = catalog
    .query(|p| p.available && p.price <= 500)
    .order_by(|p| p.price)
    .into();
```

---

## Baseline Specification Suite

- **[Documentation Index & Architecture Map](docs/INDEX.md)** — Reading order, three-layer diagram, and cross-cutting invariants.
- **[Initial Feasibility Charter](docs/initial-feasibility.md)** — Problem statement, candidate architectures, risk register, workspace topology, and Phase-1 spikes (`E1`–`E6`).
- **Design Specifications**
  - **[Semantic Density & Destination Materialization](docs/design/semantic-density.md)** — Separating Source, Intent, Effect (`.await` vs `.into()`), and Destination (`Demand` pushdown) within stable Rust's type-inference rules (`IntoFuture` & RFC 2451 `From`).
  - **[Complete Operator Semantics](docs/design/operator-semantics.md)** — `.query()`, `.and()`/`.or()`/`.unless()`/`.when()`, composite `.order_by()`, `Copy` `Val<T>` projections, `.aggregate()`, `.group_by()`, flat-tuple `.join()` / null-safe `.left_join()`, subqueries, `.top_per()` windows, and `.update()`/`.delete()` mutations.
- **Core Architecture**
  - **[Concolic MDD Engine & Flat Arena PlanIR](docs/architecture/concolic-engine-and-ir.md)** — Capturing unadorned Rust closures via Multi-Valued Decision Diagrams (MDD), `#[track_caller]` caching, `SmallVec` flat arena ASTs, `O(1)` `.mentions()`, bottom-up `.rewrite()`, and capability negotiation.
  - **[Procedural Macro Expansion (`linqr-derive`)](docs/architecture/derive-and-macro-expansion.md)** — `#[derive(Queryable)]`, `#[derive(QueryableEnum)]`, and `#[derive(Projection)]` using `LinqField` associated-type projection to defeat proc-macro type blindness and emit `Proxy`, `NullableProxy`, `PatchProxy`, and `SCHEMA`.
  - **[Wire Codecs, Schema Binding & Query Permits](docs/architecture/wire-codecs-and-security.md)** — JSON, BSON, URL Querystring, and `#![no_std]` binary codecs, two-stage `RawPlan -> SchemaBinder` validation, `#[linq(internal)]` exposure rules, `QueryPolicy` DoS budgets, and cryptographic `Permit<T>` attenuation.
- **Strategic Multipliers**
  - **[Emergent Capabilities Beyond Classic LINQ](docs/strategy/emergent-capabilities.md)** — Algebraic contradiction/subsumption solvers, inverse test-fixture synthesis, Zero-DB CI pushdown & index synthesis, differential `LiveSet<T>`, Arrow/Parquet SIMD, `#![no_std]` edge pushdown, and MCP agent schemas.
- **[Agent & Contributor Instructions](AGENTS.md)** — Engineering invariants, non-negotiable constraints, and spike verification rules.
- **[Compilable Stable-Rust Prototype](examples/linqr_spike.rs)** — Zero-dependency `std` Rust proof-of-concept (`rustc --edition 2021 examples/linqr_spike.rs`).
