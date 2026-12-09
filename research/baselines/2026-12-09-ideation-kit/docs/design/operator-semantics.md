# Complete Semantic Operator Specification & Pitfall Elimination

---

## 1. Core Design Philosophy

1. **`.query()` as the Canonical Entry Stem:**
   Rust reserves `where` as a hard grammar keyword (`items.where(...)` is a lexer error, and `items.r#where(...)` is unacceptably noisy). `.query(|p| ...)` reads naturally, matches entity-level `Product::query(|p| ...)`, and avoids trait-lookup collisions with `Iterator::filter` on native collections. (`.where_(f)` and `.filter(f)` remain supported aliases.)
2. **Tuples as the Universal Multi-Expression Composer:**
   Standard Rust tuples `(a, b, c)` replace C# LINQ's `.ThenBy()` / `.ThenByDescending()` chains, compiler-magic anonymous classes, multi-round-trip scalar aggregations, nested `((A, B), C)` join pyramids, and verbose builder mutations.
3. **Compile-Time Algebra Enforcement:**
   In C# EF Core, calling an untranslatable C# helper inside an expression tree compiles cleanly and crashes in production at runtime. In `LinqR`, `T::Proxy` fields only expose operations belonging to the query algebra—invalid operations fail at **compile time**.

---

## 2. Filtering & Dynamic Composition (`.query()`, `.and()`, `.or()`, `.unless()`, `.when()`)

In classic LINQ, chaining `.Where(A).Where(B)` only expresses `AND`; dynamic `OR` composition requires external `PredicateBuilder` utilities, and optional search parameters break fluent pipelines into imperative `if` blocks.

`LinqR` makes full boolean and conditional composition native to the fluent pipeline:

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
- **Polymorphic `.when()` on Stable Rust:** Implemented via a `WhenFilter<Proxy, F>` trait specialized for `Option<V>` (invoking `Fn(&Proxy, V) -> bool` when `Some`) and `bool` (invoking `Fn(&Proxy) -> bool` when `true`), preserving 100% closure parameter inference.

---

## 3. Sorting & Pagination (`.order_by()`, `.reorder_by()`, `.skip()`, `.take()`, `.after()`)

Rust does not have optional positional parameters, and overloading a closure parameter against `(Closure, SortDir)` triggers trait coherence conflicts. `LinqR` places polymorphism on the **closure's return type** via `IntoSortKeys`, keeping `|p|` parameter inference unambiguous across every form:

```rust
use SortDir::{Asc, Desc};

// 1. Default ascending (zero direction noise)
let q1 = db.products.order_by(|p| p.price);

// 2. Explicit tuple direction
let q2 = db.products.order_by(|p| (p.price, Desc));

// 3. Fluent expression modifier (supports computed arithmetic sort keys)
let q3 = db.products.order_by(|p| (p.price - p.discount).desc());

// 4. Multi-column sort in ONE call — eliminates .then_by() / .then_by_descending()
let q4 = db.products.order_by(|p| (p.category, (p.price, Desc), p.id));
```

- **Fixing C# LINQ's Silent Overwrite Bug:** In C#, `.OrderBy(a).OrderBy(b)` silently discards `a`. In `LinqR`, chained `.order_by()` calls **append** secondary tie-breakers monotonically. Middleware that intentionally wants to replace existing sort keys calls **`.reorder_by(...)`**.
- **Offset vs. Keyset Pagination:** `.skip(n)` and `.take(n)` provide standard windowing (flagging unordered `.skip()` in strict lints), while **`.after((last_cat, last_price, last_id))`** synthesizes lexicographic keyset predicates for $O(1)$ indexed cursor pagination.

---

## 4. Projections (`.select()` & Auto-Projected DTOs via `Copy` `Val<T>` Handles)

### Tier A — Zero-`.select()` Destination Column Pruning
When hydrating a narrower view struct, destination-directed materialization prunes unreferenced wide columns (blobs, embeddings, audit payloads) without writing `.select()` at all:

```rust
#[derive(Projection)]
#[linq(from = Product)]
pub struct ProductCard {
    pub id: Uuid,
    pub name: String,
    #[linq(expr = |p: &ProductProxy| p.price - p.discount)]
    pub net_price: i64,
}

// Emits `SELECT id, name, (price - discount) FROM products WHERE available = TRUE`
let cards: Vec<ProductCard> = db.products.query(|p| p.available).await?;
```

### Tier B — Ad-Hoc `.select()` with Native `match` (`CaseWhen` Synthesis) & Direct Maps
Every non-boolean scalar field on `ProductProxy` is a **2-byte `Copy` handle `Val<T>`** (`ExprId(u16)` + `PhantomData<fn() -> T>`). Arithmetic operators on `Val<T>` intern an `ExprNode::Arith` node into the thread-local arena and return the **exact same `Val<T>` type**.

Because `p.price` and `p.price / 2` have identical types and implement `Copy`, native Rust `if / else` and `match` blocks compile seamlessly inside `.select()` and trace directly into `ExprNode::CaseWhen`:

```rust
// 1. Any 2-tuple `.select(|p| (k, v))` materializes directly into `HashMap<K, V>` or `BTreeMap<K, V>`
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
| **Multi-Metric `.aggregate()`** | Calling `.CountAsync()`, `.SumAsync()`, `.MaxAsync()` fires 3 DB round-trips unless hacked via `.GroupBy(_ => 1)`; `.Max()` throws on empty sets. | Single-pass tuple `.aggregate(\|o\| (o.count(), o.total.sum(), o.total.max()))`; `.min()`/`.max()`/`avg()` return `Option<T>` so empty tables never panic. |
| **Pushable `.group_by()` vs Local `.partition_by()`** | C# `GroupBy` returns `IGrouping<K, Row>`, pretending child row lists exist in RAM and causing ORM crashes or catastrophic full-table fetches. | `.group_by(key, agg)` is strictly relational and 100% server-pushable (materializing straight into `HashMap<K, Metrics>` or `Vec<(K, Metrics)>`); `.partition_by(key)` explicitly buckets full rows in memory. |
| **Deduplication** | `.Distinct()` on wide rows is expensive and lacks top-1-per-group semantics. | `.distinct()` deduplicates projected outputs; `.distinct_by(\|p\| p.category)` paired with `.order_by()` compiles to `DISTINCT ON` / `$first` / single-pass key set. |
| **Flattening (`SelectMany`)** | Two-lambda `SelectMany` is cryptic and silently drops parents whose child array is empty unless paired with `DefaultIfEmpty()`. | `.flatten(\|o\| o.items)` yields `Item`; `.unroll(\|o\| o.items)` yields `(Order, Item)`; `.unroll_left(\|o\| o.items)` yields `(Order, Option<Item>)` preserving empty parents. |

```rust
// Single round-trip multi-aggregation
let (count, revenue, peak): (usize, i64, Option<i64>) = db.orders
    .query(|o| o.paid)
    .aggregate(|o| (o.count(), o.total.sum(), o.total.max()))
    .await?;

// Server-side grouped aggregation straight into a Rust HashMap
let by_region: HashMap<Region, (usize, i64)> = db.orders
    .query(|o| o.paid)
    .group_by(|o| o.region, |o| (o.count(), o.total.sum()))
    .await?;
```

---

## 6. Relational Joins (Flat Tuples, Range Joins & Compile-Time Nullable Left Joins)

Classic C# LINQ `.Join()` requires four positional lambdas, supports only strict single-key equality, lacks ergonomic outer joins, and nests multi-table joins into `((A, B), C)` tuple pyramids.

`LinqR` models joins with natural predicate closures, flat tuple extension (up to arity 8), and compile-time null promotion:

```rust
let fulfillment: Vec<(Uuid, String, Option<String>)> = db.orders
    .query(|o| o.open)
    .join(&db.customers, |o, c| o.customer_id == c.id && c.active)
    .left_join(&db.shipments, |o, _c, s| s.order_id == o.id)
    // `s` is `&ShipmentNullableProxy` — `s.tracking_no` is `Val<Option<String>>` at compile time!
    .select(|o, c, s| (o.id, c.name, s.tracking_no))
    .await?;
```

- **Automatic Equi-Join Key Extraction:** The planner factors top-level `lhs_expr == rhs_expr` conjuncts out of the join `PlanIR` into hash-join keys (or SQL `ON` / Mongo `$lookup`) and evaluates residual range predicates (such as temporal band joins `o.created_at >= promo.start && o.created_at <= promo.end`) per bucket.
- **Compile-Time Outer-Join Null Safety:** `#[derive(Queryable)]` emits `T::NullableProxy`, wrapping every non-optional field in `Val<Option<FieldTy>>` so `.left_join()` projections cannot suffer runtime null-deserialization panics.

---

## 7. Correlated Subqueries & Set Membership (`.any()`, `.none()`, `.exists()`, `.in_set()`)

```rust
// 1. Child-collection quantifiers -> SQL `EXISTS` / Mongo `$elemMatch`
let bulk_orders: Vec<Order> = db.orders
    .query(|o| o.items.any(|i| i.qty >= 10) && o.items.none(|i| i.cancelled))
    .await?;

// 2. Cross-source correlated subquery -> automatically decorrelated into a semi-join
let active_buyers: Vec<Customer> = db.customers
    .query(|c| db.orders.exists(|o| o.customer_id == c.id && o.paid))
    .await?;

// 3. First-class composable subquery set membership (`WHERE customer_id IN (SELECT id ...)`)
let vip_ids = db.customers.query(|c| c.tier == Tier::Vip).select(|c| c.id);
let vip_orders: Vec<Order> = db.orders
    .query(|o| o.customer_id.in_set(&vip_ids))
    .await?;
```

---

## 8. Window Functions & Top-N-Per-Group (`.top_per()`, `.select_window()`)

```rust
// 1. Top-N-Per-Group in one declarative operator
//    SQL: `QUALIFY ROW_NUMBER() OVER (PARTITION BY assignee_id ORDER BY priority DESC) <= 3`
//    In-memory: O(N log K) bounded binary heap per partition key
let urgent_per_owner: Vec<Ticket> = db.tickets
    .query(|t| !t.resolved)
    .top_per(3, |t| t.assignee_id, |t| (t.priority, Desc))
    .await?;

// 2. Analytic window expressions returning `Val<T>` handles
let leaderboard: Vec<(Uuid, i64, usize, i64)> = db.sales
    .query(|s| s.quarter == "2026-Q4")
    .select_window(|s, w| (
        s.rep_id,
        s.amount,
        w.rank().partition_by(s.region).order_by((s.amount, Desc)),
        w.sum(s.amount).partition_by(s.rep_id).order_by(s.closed_at),
    ))
    .await?;
```

---

## 9. Set-Oriented Mutations (`.update()`, `.delete()`)

```rust
// `PatchProxy` omits `.set()` on `#[linq(readonly)]` primary/immutable keys at compile time.
// Executes in-place on `&mut Vec<Product>` and emits a single `UPDATE` on remote databases.
let updated: usize = db.products
    .query(|p| p.available && p.stock >= 100)
    .update(|p| (
        p.discount.set(p.price / 10),
        p.featured.set(true),
    ))
    .await?;

// Compiles to `Vec::retain` in memory and `DELETE FROM sessions WHERE ...` on SQL/Mongo
let pruned: usize = db.sessions
    .query(|s| s.expires_at <= now)
    .delete()
    .await?;
```
