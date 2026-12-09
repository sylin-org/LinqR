# Core Engine Architecture: Concolic MDD Tracer, Flat Arena `PlanIR` & Capability Negotiation

---

## 1. Concolic Multi-Valued Decision Diagram (MDD) Closure Tracer

Because stable Rust mandates `fn eq(&self, other: &Rhs) -> bool` on `PartialEq` / `PartialOrd` and builds short-circuit `&&` / `||` directly into MIR control flow, single-pass proxy evaluation cannot inspect compound boolean closures.

`LinqR` solves this via **deterministic concolic replay into a canonical Multi-Valued Decision Diagram (MDD)**, backed by a **Determinism Canary** and **post-probe global variable reordering**.

### A. Proxy Field Taxonomy
For any `#[derive(Queryable)]` struct `T`, its generated `T::Proxy` classifies fields into three representations via `<FieldTy as LinqField>::Proxy`:

1. **Native `bool` fields (`pub available: bool`):** Passed as literal Rust `bool` values so `!p.available`, `p.available && p.featured`, and `if p.featured { ... }` use native Rust syntax.
2. **Native C-like enums (`#[derive(QueryableEnum)]` -> `pub tier: Tier`):** Passed as literal Rust enum values so `match p.tier` and `matches!(p.tier, Tier::Clearance | Tier::Vip)` compile natively.
3. **2-byte `Copy` `Val<T>` handles (`pub price: Val<i64>`):** Wraps `ExprId(u16)` + `PhantomData<fn() -> T>`. Arithmetic (`+`, `-`, `*`, `/`) interns an arena node and returns `Val<T>`; comparisons (`==`, `!=`, `<`, `<=`, `>`, `>=`) and domain predicates (`.starts_with()`, `.is_some()`) normalize and intern the comparison atom while querying the thread-local Concolic Driver for the current probe's boolean branch assignment.

### B. Purity Enforcement: `Fn` Bound + Runtime Determinism Canary
- **Static Guard:** Query closures bind strictly as `Fn(&T::Proxy) -> Out` (never `FnMut`), preventing `&mut` mutation of captured stack variables at compile time.
- **Dynamic Guard (Determinism Canary):** Because Rust's `Fn` trait cannot statically forbid interior mutability (`Cell`, `AtomicUsize`, `Mutex`), thread-local RNG (`rand::random()`), or wall-clock syscalls (`Instant::now()`), the Concolic Driver **re-executes the initial baseline probe** at the conclusion of capture and compares its recorded atom sequence and return value against probe 0. Any discrepancy aborts capture immediately with `CaptureError::NonDeterministicClosure` rather than emitting a corrupted `PlanIR`.

### C. Post-Probe Global Canonicalization (Eliminating Discovery-Order Drift)
During concolic exploration, dynamic `Val<T>` comparisons are discovered in whatever sequence the closure evaluates them (e.g., `p.price >= 100 && p.discount == 0` discovers `price` before `discount`, whereas `p.discount == 0 && p.price >= 100` discovers `discount` before `price`).

An MDD is canonical **only** under a fixed total variable order. Therefore, immediately after probing finishes:
1. Every discovered comparison atom is normalized into canonical theory-atom form (see `docs/architecture/semantic-contract.md` §3: `FieldId` oriented left, negations pushed into complementary operators, discrete integer bounds normalized so `price > 99` becomes `price >= 100`).
2. All referenced proxy variables and normalized theory atoms are sorted under a **global lexicographic key**: `(field_mask, primary_field_id, op_rank, canonical_rhs_bytes)`.
3. The raw truth/expression decision graph is reduced into a canonical MDD under that global variable order—guaranteeing **byte-identical `PlanIR`** regardless of clause order or De Morgan rewrites.

### D. Value Factoring in `.select()` (`CaseWhen` Synthesis)
- For `.select()` closures returning an $M$-tuple of `Val<T>` handles, the MDD tracks $M$ roots terminating in `MddNode::ExprTerm(ExprId)`.
- Slots with a single terminal emit that `ExprId` directly; slots with multiple terminals select the highest-frequency terminal as `else_expr`, project each remaining terminal `T_i` to its exact canonical boolean MDD condition `C_i`, and emit `ExprNode::CaseWhen { arms, else_expr }`.

---

## 2. `#[track_caller]` Call-Site Caching & Probe Budgets

Closures borrowing local stack variables (`prefix: &str`) are non-`'static`, preventing `core::any::TypeId` lookup. Annotating operators with **`#[track_caller]`** yields `core::panic::Location::caller()`—a static `(file_ptr, line, col)` key valid for **any** lifetime:

- **Zero-capture closures (`|p| p.available && !p.deleted`):** Complete canonical `PlanIR` cached permanently in a lock-free call-site map (~2 ns lookup thereafter).
- **Variable-capturing closures:** First call discovers and caches the `active_proxy_mask` so wide entities (e.g., 25 boolean flags) only toggle the 1–2 flags actually read by that closure (~40–150 ns total capture time).
- **Hard Probe Budget:** Exploration enforces `max_probes` (default `256`). Pathological closures exceeding the budget fail deterministically with `CaptureError::ProbeBudgetExceeded` (and can always target `PlanIR` directly via the optional `q!()` macro or builder API).

---

## 3. Flat Inline Arena `PlanIR` & Ergonomic AST Rewriting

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
    Ext { namespace: &'static str, op: &'static str, version: u16, args: SmallVec<[ExprId; 4]> },
}
```

- **Zero Heap Allocations for Typical Queries:** Inline `SmallVec<[ExprNode; 16]>` storage keeps ~95% of queries stack/struct-inline.
- **Single-Instruction `O(1)` `.mentions()`:** `plan.mentions(Product::field(|p| p.deleted))` checks `field_mask: u64` in one bitwise `AND`, letting middleware inject `!p.deleted` only when `deleted` isn't already constrained while unconditionally enforcing `tenant_id`.
- **Bottom-Up `.rewrite()`:** Traverses `0..nodes.len()` without `Box` pointers or visitor classes.

---

## 4. Capability Negotiation: `Strict` by Default + Bounded `ResidualBudget`

To prevent the operational disaster of silent full-table client scans (the EF Core 2.x failure mode), capability splitting enforces strict resource and security boundaries:

1. **`PushdownMode::Strict` (Default for All Remote / I/O Providers):**
   The planner checks every predicate, sort, projection, and join against the provider's `CapabilityProfile`. If `ResidualPlan` is non-empty, execution aborts **before opening a socket or cursor**, returning `Err(PushdownError { field, operator, provider })`.
2. **`PushdownMode::BoundedResidual(ResidualBudget)` (Explicit Opt-In Only):**
   Callers opt in per query or adapter via `.allow_residual(ResidualBudget { max_scanned_rows: 10_000, max_transferred_bytes: 8 << 20, timeout: Duration::from_secs(2) })`:
   - Pushes all supported conjuncts into `PushedPlan` to narrow I/O at the source.
   - Automatically **defers `skip` / `take` and aggregations** until after `ResidualPlan` executes in Rust so pagination and counts remain semantically exact.
   - Enforces the row/byte/time budget on the incoming cursor—aborting with `Err(ResidualBudgetExceeded)` the instant a scan exceeds limits.
   - Intersects any extra columns required by `ResidualPlan` against the active `Permit<T>` / `#[linq(internal)]` authorization mask so restricted columns never cross a trust boundary for client-side filtering.
