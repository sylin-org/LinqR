# ADR 0019: Composable business-rule validation and domain vocabulary (`linqr-rules`)

> [Current API](../QUICKSHEET.md) · Use `Policy::<T>::new().must(code, message, &ready)?` or `.warn(code, message, &ready)?`. Select a rule with `policy.passing()` or `policy.failing()`. Call `policy.validate(value)?` to check one input.
>
> The decision below retains its original terminology.

## Status

Accepted and implemented.

## Context

Applications state the same domain rules in several places: validation checks on incoming commands, single-record authorization guards, collection filters in tests, and database or stream queries in production. Standalone Rust validation crates check structs in memory and cannot lower rules to database queries or stream watchers. Query builders and ORMs translate expressions for databases and bury domain predicates in storage types and trait bounds.

`linqr` already captures pure Rust expressions into a canonical, parameter-separated `Plan<T>` and exposes `LogicalPlan<T>`, `Schema`, `Note`, and `eval_expr` publicly ([ADR 0013](0013-an-agnostic-core.md)). Three gaps keep `Plan<T>` from serving directly as a business-rule engine:

1. Named helper predicates and scalar calculations expose capture plumbing (`ProxyOf<T>`, `Val<T>`, `Pred`, `Q<Ex<T>>`) and cannot be called as ordinary methods on `&T`.
2. `PlanArena` normalizes comparisons (`x > 100` becomes `x >= 101`) and sorts infallible conjuncts by `FieldId` for cache hits. Fusing rules early erases rule codes, severities, and human labels needed when explaining why a single record failed.
3. Detached `Plan<T>` supports conjunction (`.then`) and disjunction (`.or_plan`), while public set complementation (`.not`) is absent, and entities with many `bool` and enum fields hit the 64-state concolic limit at derive time even when queried through `q!` or `#[linqr::queries]`.

## Decision

1. **A peer tier, `linqr-rules`, depending only on `linqr`.** Rule validation, diagnostics, policy composition, and rule attributes live outside `core/linqr` and `storage/linqr-storage`. Database and stream adapters remain unaware of `linqr-rules`.

2. **Shared domain vocabulary (`#[rules]`).** An attribute macro on `impl Entity` in the domain crate emits:
   - the ordinary `&self` method on `Entity` for standard Rust callers;
   - the matching inherent method on the generated proxy for unadorned closures;
   - the helper binding for `q!`, paired with row-receiver method routing (`p.rule_name(args)`) in `linqr-macros`.

   Domain signatures use plain Rust column types (`&self -> bool`, `&self -> i64`, unit enums, strings, options, timestamps) with no proxy or expression types visible.

3. **Unfused named rules inside `Policy<T>`, fused on demand.** A `Policy<T>` holds ordered rule entries (registered directly from closures via `.must` / `.warn` or from saved plans via `.must_plan` / `.warn_plan` / `.with_rule`), each with a stable code, severity (`Must` or `Warn`), description, and its own filter-only `Plan<T, T, WholeRow>`.
   - Single-item and batch checks evaluate each entry separately so `explain(&item)` reports exact rule codes, clause outcomes, expected parameters, and actual field values.
   - `#[rule(label = "...")]` rewrites to `Note { owner: "rules", .. }` on the schema ([ADR 0012](0012-storage-names-belong-to-adapters.md)). `explain` reads those notes to label fields and accepts a pluggable value presenter so restricted-data governance (`linqr-guard`, [ADR 0022](0022-contributor-driven-data-guard.md)) can veil or mask classified values without coupling `linqr-rules` to governance policies.
   - `PlanArena::cmp_canonical` detects duplicate rule predicates within a policy.
   - `policy.compliant_plan() -> Plan<T>` folds `Must` rules by conjunction. `policy.violating_plan() -> Plan<T>` takes the logical complement through `Plan::not(self)` in `linqr`. Both return ordinary `linqr::Plan<T>` values that any collection, database adapter, or stream feed executes unchanged.

4. **Pass-through railway validation (`Validate<T>`) and batch `triage`.**
   - `Validate<T>` is implemented for types borrowing `&T` or `&[T]` and returns `Result<Self, Rejected<Self>>`. On `Ok`, the caller receives `Self` untouched so domain methods cascade directly (`orders.validate(&billing)?.validate(&compliance)?.save()`). On `Err`, `Rejected<Self>` retains the rejected value alongside structured `Violations` so owned batches can be quarantined without cloning up front.
   - `triage(&policy)` partitions a slice or vector into accepted items and indexed `Violation` records in one pass, using the 64-row bitmask executor ([ADR 0014](0014-prepared-collection-queries.md)) for block acceptance and running the AST explanation walk only on failing rows.

5. **Pure row invariants vs. store-dependent state.** `Policy<T>` accepts pure single-row predicates only (rejecting `Sort`, `Skip`, `Take`, and multi-source stages at construction). Uniqueness (`is_unique()`) and cross-source relationships (`.with`, `.without`, universal quantifiers) depend on concurrent store state and remain on source execution paths rather than pre-write memory gates, avoiding time-of-check to time-of-use races.

6. **Symmetric scoping for authorization and writes.** A `Plan<T>` describing row visibility (`visible_to(actor)`) validates single records in memory via `linqr-rules` and seals list queries ahead of stage 0 via `Scoped*` handles, eliminating drift between item and list authorization. Where a scoped adapter handle exposes writes, validating incoming rows against its private `mandatory_scope` enforces symmetric read/write tenant isolation (`WITH CHECK OPTION`).

7. **Core prerequisites kept minimal and core-justified.**
   - Save and restore thread-local `DriverCtx` across nested concolic captures.
   - Defer the 64-state static branch ceiling from `#[derive(Queryable)]` to concolic probe entry, and extend `#[linqr::queries]` to lower compatible unadorned closures onto the single-run path.
   - Expose `Plan::not(self)` on filter-only plans and encode filter-only compatibility so invalid `.or` / `.or_plan` / `.not` compositions fail without runtime stage panics.

## Consequences

- Domain crates that only query sets continue to depend on `linqr` alone. Crates that validate commands, explain rejections, or audit databases add `linqr-rules`.
- Auditing a database for policy violations pushes `policy.violating_plan()` down to the engine and runs `policy.explain(&row)` only on the returned anomalies.
- Normalized leaf comparisons in `explain` reflect canonical truth conditions (such as `>= 101` for `> 100`) alongside the rule's own code and human description.
- Cross-record invariants under concurrent writes still require database constraints or transactions; `linqr-rules` does not mask that boundary.
