# Core Engine Architecture: Concolic MDD Tracer, Flat Arena `PlanIR` & Capability Negotiation

---

## 1. Concolic Multi-Valued Decision Diagram (MDD) Closure Tracer

Because stable Rust mandates `fn eq(&self, other: &Rhs) -> bool` on `PartialEq` / `PartialOrd` and builds short-circuit `&&` / `||` directly into MIR control flow, single-pass proxy evaluation cannot inspect compound boolean closures.

`LinqR` solves this via **deterministic concolic replay into a hash-consed Multi-Valued Decision Diagram (MDD)**.

### A. Proxy Field Taxonomy
For any `#[derive(Queryable)]` struct `T`, its generated `T::Proxy` classifies fields into three representations via `<FieldTy as LinqField>::Proxy`:

1. **Native `bool` fields (`pub available: bool`):** Passed as literal Rust `bool` values so `!p.available`, `p.available && p.featured`, and `if p.featured { ... }` use 100% native Rust syntax.
2. **Native C-like enums (`#[derive(QueryableEnum)]` -> `pub tier: Tier`):** Passed as literal Rust enum values so `match p.tier` and `matches!(p.tier, Tier::Clearance | Tier::Vip)` compile natively.
3. **2-byte `Copy` `Val<T>` handles (`pub price: Val<i64>`):** Wraps `ExprId(u16)` + `PhantomData<fn() -> T>`. Arithmetic (`+`, `-`, `*`, `/`) interns a new arena node and returns `Val<T>`; comparisons (`==`, `!=`, `<`, `<=`, `>`, `>=`) and domain predicates (`.starts_with()`, `.contains()`, `.is_some()`) harvest live captured RHS references into `Scalar` literals, intern a comparison atom, and query the thread-local Concolic Driver for the current probe's boolean branch decision.

### B. Compile-Time Purity Guarantee (`Fn` vs `FnMut`)
Every query operator binds closures as `Fn(&T::Proxy) -> Out` (shared immutable environment reference). Rust's borrow checker statically forbids mutating captured variables across probes (unless wrapped in interior mutability, which is documented as unsupported).

### C. Unified MDD Reduction Across Both `.query()` and `.select()`
1. **Static Proxy Branching with Active-Field Narrowing:**
   - Rather than blindly enumerating $2^B \times \prod E_i$ combinations when a struct has many `bool` or `enum` columns, `LinqR` caches the **active proxy-field mask** per call site (or discovers unread proxy fields lazily). Unused variables collapse immediately via MDD uniqueness rules (`low == high => low`).
   - Enum fields branch $K$-way across `Enum::VARIANTS`, guaranteeing mutually exclusive states and grouping identical child `MddId`s directly into `ExprNode::InSet(field, [V1, V2, ...])`.
2. **Dynamic Comparison Prefix Stack:**
   - Within a given proxy assignment, the first probe defaults every encountered `Val<T>` comparison atom to `false` while recording the sequence of reached `ExprId` atoms.
   - Recursive replay splits strictly on reached decision depths—**never probing atoms inside short-circuited dead branches**.
   - Incidentally, captured option guards like `min_opt.is_none() || p.price >= min_opt.unwrap()` evaluate `min_opt.is_none() == true` on every probe when `min_opt` is `None`, short-circuiting `||` so `.unwrap()` is never reached and constant-folding the entire guard out of `PlanIR`.
3. **Value Factoring in `.select()` (`CaseWhen` Synthesis):**
   - For `.select()` closures returning an $M$-tuple of `Val<T>` handles, the MDD tracks $M$ roots ending in `MddNode::ExprTerm(ExprId)`.
   - Any tuple slot with a single unique terminal emits that `ExprId` directly.
   - Any tuple slot with $k > 1$ terminals selects the highest-frequency terminal as `else_expr`, projects each remaining terminal `T_i` to a boolean MDD (`term == T_i`), factors that boolean MDD into a minimal predicate `C_i`, and emits `ExprNode::CaseWhen { arms: [(C_1, T_1), ...], else_expr }`.

### D. Nested `ProbeFrame` Stack for Correlated Subqueries
When an outer closure calls `db.orders.exists(|o| o.customer_id == c.id && o.paid)`, the driver pushes a child `ProbeFrame` (incrementing `scope_depth` from `0` to `1`). Outer `Val<T>` handles carry their `scope_depth`, allowing the inner frame to record `ExprNode::OuterField { scope: 0, field: Customer::F_ID }`, complete its inner MDD reduction into an `ExprNode::ExistsSubquery(Box<SubPlan>)`, pop the child frame, and feed that single boolean atom back into the parent frame's decision stream.

---

## 2. `#[track_caller]` Call-Site Plan & Bitmask Caching

Closures borrowing local stack references (`prefix: &str`) are non-`'static`, which prevents keying a cache by `core::any::TypeId`.

Annotating `.query()`, `.and()`, `.or()`, `.when()`, `.order_by()`, and `.select()` with **`#[track_caller]`** gives the engine `core::panic::Location::caller()`—a static `(file_ptr, line, col)` key valid for **every** lifetime:

- **Zero-capture closures (`|p| p.available && !p.deleted`):** When a probe sequence interns zero external `ExprNode::Lit` values from dynamic comparisons, the complete `PlanIR` fragment is cached permanently in a lock-free call-site table (~2 ns lookup on every subsequent call).
- **Variable-capturing closures (`|p| p.available && p.price >= min`):** Caches the `active_proxy_mask` so wide entities with 25 boolean flags only toggle the single `available` bit on subsequent executions (~40–150 ns total capture time).
- **Optional `linqr-build` Static Pre-Indexer:** For latency-critical embedded or ultra-wide schemas, an optional `build.rs` helper scans `src/**/*.rs` with `syn` to pre-populate call-site active masks at compile time.

---

## 3. Flat Inline Arena `PlanIR` & Ergonomic AST Rewriting

### A. Contiguous `SmallVec` Arena Layout
Unlike C# `System.Linq.Expressions` (heap-allocated OOP node graphs polluted with closure display-class reflection handles and implicit `Convert` casts) or recursive Rust `Box<Expr>` trees (which cannot use nested pattern matching on stable Rust), `PlanIR` uses a hash-consed flat inline arena:

```rust
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct ExprId(pub u16);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct FieldId(pub u16);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ExprNode {
    ConstBool(bool),
    Field(FieldId),
    OuterField { scope_delta: u8, field: FieldId },
    Lit(Scalar),
    Not(ExprId),
    And(SmallVec<[ExprId; 4]>),
    Or(SmallVec<[ExprId; 4]>),
    Cmp { op: CmpOp, lhs: ExprId, rhs: ExprId },
    Arith { op: ArithOp, lhs: ExprId, rhs: ExprId },
    StrOp { op: StrOp, target: ExprId, pattern: ExprId },
    InSet { field: FieldId, values: SmallVec<[Scalar; 8]> },
    InSubquery { target: ExprId, subquery: u16 },
    ExistsSubquery { subquery: u16 },
    CaseWhen { arms: SmallVec<[(ExprId, ExprId); 4]>, else_expr: ExprId },
}
```

With an inline capacity of 16 nodes (`SmallVec<[ExprNode; 16]>`), ~95% of real-world business queries construct, inspect, rewrite, and clone with **zero heap allocations**.

### B. Refactor-Safe Inspection (`.mentions()`) & Mutation (`.rewrite()`)
1. **Compile-Time `FieldId` Extraction:** `Product::field(|p| p.deleted)` extracts `Product::F_DELETED` via the `FieldSelector` trait. Renaming `deleted` in Rust fails compilation across all middleware rules immediately.
2. **Single-Instruction `O(1)` Inspection:** Every `QueryPlan<T>` maintains a 64-bit `field_mask: u64` (plus overflow bitset when field count exceeds 64). `plan.mentions(Product::field(|p| p.deleted))` executes a single bitwise `AND`—solving EF Core's `IgnoreQueryFilters()` trap by letting middleware inject `!p.deleted` **only** when the caller hasn't explicitly filtered on `deleted`, while always enforcing `p.tenant_id == ctx.tenant_id`.
3. **Allocation-Free Bottom-Up Rewriting:** `plan.rewrite(|arena, node| ...)` folds the arena in topological index order (`0..len`), re-interning rewritten children automatically. Uses include zero-downtime migration of persisted JSON views, virtual computed column expansion, federated Vector + SQL splitting, and PII parameter scrubbing for OpenTelemetry spans.

---

## 4. Provider Capability Negotiation (`PushedPlan` + `ResidualPlan`)

Providers implement `CapabilityProfile` advertising supported operators, pushable `FieldId` sets, sort/limit pushdown, and join capabilities. Given a top-level `And([c1, c2, ..., cn])` predicate, the capability splitter classifies each conjunct:

1. **Adaptive Mode (default for polyglot stores, caches, Redis, REST APIs):**
   Pushes all supported conjuncts into `PushedPlan` to minimize network/disk I/O, and compiles unsupported conjuncts into `ResidualPlan` executed natively by `linqr-ir`'s Rust evaluator over streaming rows. *(Note: when `ResidualPlan` is non-empty, `take(n)` / `skip(k)` and aggregations automatically defer from `PushedPlan` to the post-filter stage to preserve exact set semantics!)*
2. **Strict Mode (`db.strict()` / production SQL guardrails):**
   Fails immediately before opening a connection whenever `ResidualPlan` is non-empty, returning `PushdownError { field, operator, provider }` pinpointing the exact unpushable expression.
