# Design Specification: Hyper-Terse, Hyper-Semantic Density

---

## 1. Core Thesis: Four Concerns, Four Native Positions

Most data libraries force developers and AI agents to repeat ceremonial scaffolding because they entangle four orthogonal concerns. `LinqR` assigns each concern to a single, predictable syntactic slot:

```rust
let top_picks: Vec<Product> = db.products
//  ─────────  ────────────   ───────────
//  Binding    4. Destination 1. Source (WHERE data lives)
    .query(|p| p.available && p.price >= min)
    .order_by(|p| (p.category, (p.price, Desc)))
    .take(25)
//  ────────────────────────────────────────────
//  2. Set Intent (WHAT relation holds — pure, sync, provider-portable)
    .await?;
//  ───────
//  3. Explicit Effect & Error Boundary (WHEN I/O or background compute executes)
```

1. **Source-Directed Execution:** The receiver (`catalog_slice`, `event_rx`, `db.products`, `parquet_batch`) determines the execution substrate, error type, and capability profile.
2. **Portable Intent Pipeline:** Operators construct an immutable, inspectable `PlanIR` synchronously with zero hidden network calls. Moving logic from an in-memory `Vec<T>` prototype to Postgres or MongoDB requires **zero rewrites to the query expressions themselves**.
3. **Explicit Rust Effects & Fallibility:** LinqR never disguises network I/O as synchronous memory access. Transitioning from an infallible local slice to a remote database intentionally transitions the terminal boundary from `.into()` (`Vec<T>`) to `.await?` (`Result<Vec<T>, ProviderError>`).
4. **Destination-Directed Demand:** The left-hand type annotation replaces C# LINQ's sprawling terminal verb vocabulary (`.ToList()`, `.ToArray()`, `.ToHashSet()`, `.ToDictionary()`, `.FirstOrDefault()`, `.Single()`, `.Count()`, `.Any()`) while feeding concrete optimization hints directly into the planner.

---

## 2. Crossing Rust's Type-Inference Boundary (`E0282`)

If `.query()` returned a bare unconstrained generic type `Dest`, a multi-step chain like `products.query(...).order_by(...).take(10)` would fail with `error[E0282]: type annotations needed`, because `rustc` must know the concrete receiver struct of `.query(...)` before resolving `.order_by(...)`.

`LinqR` crosses this boundary cleanly on stable Rust across all three execution modes:

### A. Async Pipelines: Zero Terminal Verb via `core::future::IntoFuture`
`BoundQuery<S, T, Dest>` is a concrete struct carrying an unconstrained phantom type parameter `Dest`. Every chained operator preserves `BoundQuery` while keeping `Dest` open. Implementing `core::future::IntoFuture` (from `core`, requiring zero dependency on Tokio or `std`) unifies `Dest` directly against the `let` binding type annotation at `.await`:

```rust
let all: Vec<Product>         = db.products.query(|p| p.available).take(25).await?;
let unique: HashSet<Uuid>     = db.products.query(|p| p.available).select(|p| p.id).await?;
let map: HashMap<Uuid, i64>   = db.products.query(|p| p.available).select(|p| (p.id, p.price)).await?;
let one: Option<Product>      = db.products.query(|p| p.id == id).await?;
let strict: ExactOne<Product> = db.products.query(|p| p.sku == sku).await?;
let total: usize              = db.products.query(|p| p.available).await?;
let exists: bool              = db.products.query(|p| p.available).await?;
```

### B. Sync Multi-Step Pipelines: RFC 2451 `From` Coherence (`.into()`)
Under Rust's RFC 2451 orphan/coherence rules, implementing foreign `From<BoundQuery<S, T, Dest>>` on standard library containers is **100% legal on stable Rust** whenever any generic parameter (`T`, `K`, `V`) is covered by the target container before the local `BoundQuery` type appears:

- Legal & supported: `Vec<T>`, `VecDeque<T>`, `HashSet<T>`, `BTreeSet<T>`, `HashMap<K, V>`, `BTreeMap<K, V>`, `Option<T>`, `ExactOne<T>`, tuples `(A, B)`, `usize`, `u64`, `bool`.
- Intentionally disallowed by RFC 2451: bare uncovered domain structs (`let p: Product = ...`), which forces callers to write `Option<Product>` or `ExactOne<Product>`—making empty/duplicate cardinality explicit in the type signature.

```rust
let top: Vec<Product>  = catalog.query(|p| p.available).order_by(|p| p.price.desc()).take(5).into();
let match_count: usize = catalog.query(|p| p.available).into();
let has_vip: bool      = catalog.query(|p| p.tier == Tier::Vip).into();
```

### C. Detached First-Class Plans (Zero Execution)
When constructing reusable query specifications, middleware rules, or wire payloads without a data source:

```rust
let spec: QueryPlan<Product> = Product::plan()
    .query(|p| p.available && p.price <= 5000)
    .order_by(|p| p.price);
```

---

## 3. Destination `Demand` Pushdown

Destination types supply an explicit `Demand` hint to the planner *before* execution:

| Destination Type | Planner `Demand` | Concrete Execution Effect |
|---|---|---|
| `Vec<T>` | `Demand::AllBag` | Batch fetch preserving multiset duplicates; pre-allocates buffer when `take(n)` is set. |
| `HashSet<T>` / `BTreeSet<T>` | `Demand::AllDistinct` | Pushes `SELECT DISTINCT` when supported and deduplicates into set container. |
| `HashMap<K, V>` / `BTreeMap<K, V>` | `Demand::KeyedAll` | Inserts `(K, V)` pairs straight into map buckets during cursor deserialization (zero intermediate `Vec`). |
| `Option<T>` | `Demand::First` | Injects `LIMIT 1` / `$limit: 1`; halts in-memory scan on first match. |
| `ExactOne<T>` | `Demand::Single` | Injects `LIMIT 2`; returns `CardinalityError::Empty` on 0 rows or `CardinalityError::Multiple` on 2 rows. |
| `usize` / `u64` | `Demand::Count` | Rewrites projection to `SELECT COUNT(*)` / `countDocuments` / zero-alloc counter loop. |
| `bool` | `Demand::Exists` | Rewrites query to `SELECT EXISTS(SELECT 1 ...)` / short-circuits scan on first match with zero entity hydration. |
| `QueryStream<T>` | `Demand::Cursor` | Opens an async backpressured server cursor (`O(1)` memory footprint). |
| `LiveSet<T>` | `Demand::Continuous` | Attaches differential CDC / mutation listener emitting `SetDelta<T>` events. |

---

## 4. The Async Resource Bridge (Native Rust <-> Remote Capabilities)

Treating `.await` as a capability bridge rather than ceremony unlocks controlled composition across native Rust memory and asynchronous resources:

1. **Explicit Hybrid Cross-Source Joins:**
   ```rust
   // `fx_rates` is a local Rust `HashMap<Currency, Decimal>` in RAM; `db.orders` is Postgres/Mongo.
   // Planner pushes `WHERE open = true` remotely, streams matching rows within configured budget,
   // and hash-joins with `fx_rates` locally.
   let converted: Vec<(Order, Rate)> = db.orders
       .query(|o| o.open)
       .join_local(&fx_rates, |o, r| o.currency == r.currency)
       .await?;
   ```
2. **Querying Native Async Channels & Streams:**
   ```rust
   let alerts: Vec<TelemetryEvent> = rx
       .query(|e| e.temp_c >= 85 && !e.acknowledged)
       .take(10)
       .await;
   ```
3. **Explicit Background Compute Offload (`ParSlice<T>`):**
   Wrapping a multi-million-row in-memory dataset in `ParSlice(&huge_cache)` turns `.await` into a non-blocking dispatch onto a SIMD/Rayon background pool so latency-sensitive async request handlers never stall executor threads.
