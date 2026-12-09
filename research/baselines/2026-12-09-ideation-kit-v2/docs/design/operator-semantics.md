# Complete Semantic Operator Specification & Pitfall Elimination

---

## 1. Core Design Philosophy

1. **`.query()` as the Canonical Entry Stem:**
   Rust reserves `where` as a lexical keyword (`items.where(...)` fails at the lexer, and `items.r#where(...)` is noisy). `.query(|p| ...)` reads naturally, matches entity-level `Product::query(|p| ...)`, and avoids trait-lookup collisions with `Iterator::filter` on native collections. (`.where_(f)` and `.filter(f)` remain supported aliases.)
2. **Tuples as the Universal Multi-Expression Composer:**
   Standard Rust tuples `(a, b, c)` replace C# LINQ's `.ThenBy()` / `.ThenByDescending()` chains, compiler-magic anonymous classes, multi-round-trip scalar aggregations, nested `((A, B), C)` join pyramids, and verbose builder mutations.
3. **Compile-Time Algebra Membership (Distinct from Provider Pushdown):**
   In C# EF Core, calling an arbitrary helper `p => CustomHash(p.Name)` inside an expression tree compiles cleanly and crashes in production. In `LinqR`, `T::Proxy` scalar fields are sealed `Val<T>` handles that only expose operations belonging to `LinqR`'s set algebra—untranslatable host functions on `Val<T>` fail at **compile time**, while target-provider pushdown support is verified offline via `PlanObserver` in CI or returned as a typed `Result<_, PushdownError>` at execution.

---

## 2. Filtering & Dynamic Composition (`.query()`, `.and()`, `.or()`, `.unless()`, `.when()`)

```rust
let products: Vec<Product> = db.products
    .query(|p| p.available && matches!(p.tier, Tier::Clearance | Tier::Vip))
    .and(|p| p.stock > 0)                           // Explicit AND (alias: .where_() / .filter())
    .or(|p| p.backorder_allowed && p.featured)      // Explicit OR without PredicateBuilder
    .unless(|p| p.discontinued)                     // Explicit AND NOT (...)
    .when(min_price, |p, min| p.price >= min)       // Applied ONLY when `min_price` is `Some(min)`
    .when(safe_mode, |p| !p.adult_only)             // Applied ONLY when `safe_mode` is `true`
    .await?;
```

- **Unfiltered Entry:** `.order_by()`, `.select()`, `.aggregate()`, `.group_by()`, `.top_per()`, `.skip()`, and `.take()` are implemented directly on `LinqSource`, so unfiltered queries never need `.query(|_| true)`.
- **Polymorphic `.when()` on Stable Rust:** Implemented via a `WhenFilter<Proxy, F>` trait specialized for `Option<V>` (invoking `Fn(&Proxy, V) -> bool` when `Some`) and `bool` (invoking `Fn(&Proxy) -> bool` when `true`), preserving closure parameter inference without `if let` ceremony.

---

## 3. Sorting & Pagination (`.order_by()`, `.reorder_by()`, `.skip()`, `.take()`, `.after()`)

Polymorphism lives on the **closure's return type** via `IntoSortKeys`, keeping `|p|` parameter inference instantaneous across every form while eliminating `.ThenBy()` / `.ThenByDescending()`:

```rust
use SortDir::{Asc, Desc};

let q1 = db.products.order_by(|p| p.price);                                  // Default Asc
let q2 = db.products.order_by(|p| (p.price, Desc));                          // Explicit tuple direction
let q3 = db.products.order_by(|p| (p.price - p.discount).desc());            // Computed arithmetic sort key
let q4 = db.products.order_by(|p| (p.category, (p.price, Desc), p.id));      // Composite multi-sort
```

- **Monotonic Sort Appending:** In C#, `.OrderBy(a).OrderBy(b)` silently overwrites `a`. In `LinqR`, chained `.order_by()` calls **append** secondary tie-breakers monotonically. Middleware that intentionally wants to replace existing sort keys calls **`.reorder_by(...)`**.
- **Deterministic Ordering Rule:** Tie-breaking across equal sort keys is unspecified unless the sort key list ends in a unique key (e.g., `p.id`). **`.after((last_cat, last_price, last_id))`** requires a unique terminal sort key and synthesizes lexicographic keyset predicates for $O(1)$ indexed cursor pagination.

---

## 4. Projections (`.select()` & Auto-Projected DTOs via `Copy` `Val<T>` Handles)

### Tier A — Zero-`.select()` Destination Column Pruning
When hydrating a narrower view struct, destination-directed materialization prunes unreferenced wide columns (blobs, embeddings, audit payloads) without writing `.select()`:

```rust
#[derive(Projection)]
#[linq(from = Product)]
pub struct ProductCard {
    pub id: Uuid,
    pub name: String,
    #[linq(expr = |p: &ProductProxy| p.price - p.discount)]
    pub net_price: i64,
}

let cards: Vec<ProductCard> = db.products.query(|p| p.available).await?;
```

### Tier B — Ad-Hoc `.select()` with Native `match` (`CaseWhen` Synthesis) & Direct Maps
Every non-boolean scalar field on `ProductProxy` is a **2-byte `Copy` handle `Val<T>`** (`ExprId(u16)` + `PhantomData<fn() -> T>`). Arithmetic operators on `Val<T>` intern an `ExprNode::Arith` node into the thread-local arena and return the **exact same `Val<T>` type**.

Because `p.price` and `p.price / 2` share the same Rust type and implement `Copy`, native Rust `if / else` and `match` blocks compile inside `.select()` and lower directly into `ExprNode::CaseWhen`:

```rust
// 1. Any 2-tuple `.select(|p| (k, v))` materializes straight into `HashMap<K, V>` or `BTreeMap<K, V>`
let price_book: HashMap<Uuid, i64> = db.products
    .query(|p| p.available)
    .select(|p| (p.id, p.price - p.discount))
    .await?;

// 2. Native Rust `match` with guards -> SQL `CASE WHEN ... THEN ... ELSE ... END` / Mongo `$switch`
let effective: Vec<(Uuid, i64)> = db.products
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
```

---

## 5. Aggregations, Grouping, Deduplication & Child Flattening

| Operation | Classic C# LINQ Defect | Upgraded `LinqR` Semantics |
|---|---|---|
| **Multi-Metric `.aggregate()`** | Calling `.CountAsync()`, `.SumAsync()`, `.MaxAsync()` fires 3 DB round-trips unless hacked via `.GroupBy(_ => 1)`; `.Max()` throws on empty sets. | Single-pass tuple `.aggregate(\|o\| (o.count(), o.total.sum(), o.total.max()))`; `.min()`/`.max()`/`.avg()` return `Option<T>` so empty sets never panic. |
| **Pushable `.group_by()` vs Local `.partition_by()`** | C# `GroupBy` returns `IGrouping<K, Row>`, pretending child row lists exist in RAM and causing ORM failures or full-table memory pulls. | `.group_by(key, agg)` is strictly relational and server-pushable (materializing straight into `HashMap<K, Metrics>` or `Vec<(K, Metrics)>`); `.partition_by(key)` is available only on in-memory sources (or explicit `ResidualBudget` fetches). |
| **Deduplication** | `.Distinct()` on wide rows is expensive and lacks top-1-per-group semantics. | `.distinct()` switches plan semantics from bag to set; `.distinct_by(\|p\| p.category)` paired with `.order_by()` lowers to `DISTINCT ON` / `$first`. |
| **Flattening (`SelectMany`)** | Two-lambda `SelectMany` silently drops parents whose child array is empty unless paired with `DefaultIfEmpty()`. | `.flatten(\|o\| o.items)` yields `Item`; `.unroll(\|o\| o.items)` yields `(Order, Item)`; `.unroll_left(\|o\| o.items)` yields `(Order, Option<Item>)` preserving empty parents. |

---

## 6. Relational Joins (Flat Tuples, Range Joins & Compile-Time Nullable Left Joins)

```rust
let fulfillment: Vec<(Uuid, String, Option<String>)> = db.orders
    .query(|o| o.open)
    .join(&db.customers, |o, c| o.customer_id == c.id && c.active)
    .left_join(&db.shipments, |o, _c, s| s.order_id == o.id)
    // `s` is `&ShipmentNullableProxy` — `s.tracking_no` is `Val<Option<String>>` at compile time!
    .select(|o, c, s| (o.id, c.name, s.tracking_no))
    .await?;
```

- **Automatic Equi-Join Key Extraction:** Top-level `lhs_expr == rhs_expr` conjuncts are factored into hash-join keys (or SQL `ON` / Mongo `$lookup`), while residual range predicates (e.g., temporal band joins) evaluate per bucket.
- **Compile-Time Outer-Join Null Safety:** `#[derive(Queryable)]` emits `T::NullableProxy`, promoting every non-optional field to `Val<Option<FieldTy>>` so `.left_join()` projections cannot trigger runtime null-deserialization crashes.

---

## 7. Correlated Subqueries, Windows & Set-Oriented Mutations

```rust
// 1. Correlated subqueries & child quantifiers
let repeat_buyers: Vec<Customer> = db.customers
    .query(|c| db.orders.exists(|o| o.customer_id == c.id && o.paid))
    .await?;

// 2. Top-N-Per-Group windowing (`QUALIFY ROW_NUMBER() OVER (...) <= 3`)
let urgent_per_owner: Vec<Ticket> = db.tickets
    .query(|t| !t.resolved)
    .top_per(3, |t| t.assignee_id, |t| (t.priority, Desc))
    .await?;

// 3. Set-oriented mutations (`PatchProxy` omits `#[linq(readonly)]` keys at compile time)
let updated: usize = db.products
    .query(|p| p.available && p.stock >= 100)
    .update(|p| (
        p.discount.set(p.price / 10),
        p.featured.set(true),
    ))
    .await?;

let pruned: usize = db.sessions.query(|s| s.expires_at <= now).delete().await?;
```
