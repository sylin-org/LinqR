# ADR 0024: Typed predicates, demand pruning, and unified item-flow execution

> [Current API](../QUICKSHEET.md) · Build `Rule<T>` with `T::rule(&ready)`. Use `rows.query(&ready)` for current inputs or `rows.query(rule.test())` for frozen inputs. Use `rows.audit(&policy)?` for an audit.
>
> The decision below retains its original terminology.

## Status

Accepted.

## Context

Five separate layers currently police whether a `Plan<T>` contains only filters at runtime (`PlanAlgebraError`, `RuleError::ExpectedFilterOnly`, `SqliteRefusal::ScopePlanShape`, `MongoRefusal::FilterPlanRequired`, and `CedarEmitRefusal`), and `Guard::check` treats `projections.is_empty()` as projecting every leaf of `T`, falsely rejecting `.count()` and `.exists()` over entities with restricted columns.

On the execution side, sources split one query lifecycle across seven traits (`Executor`, `Terminals`, `CardinalitySource`, `SumSource`, `SummarySource`, `WatchSource`, `PagingSource`) and four adapter-specific `Scoped*` wrapper structs:

- `Query::IntoFuture` wraps synchronous `Executor` calls in `std::future::Ready`, blocking async runtime threads when synchronous handles perform network I/O, while native async handles (`AsyncMongoCollection`) cannot use `.all().await`, `.one().await`, `.count().await`, `.exists().await`, or `.sum(..).await`.
- `Feed` (`linqr-stream`) supports only `.watch()` and bounded cardinality, not `.first()`, `.all()`, `.count()`, `.sum()`, or `.paging()`.
- Attaching `.on_start`, `.on_each`, or `.on_percent` traps a query in `Watched`, preventing progress taps from composing with container collection or paging.
- `Policy<T>` allocates a separate `PlanArena` per rule, short-circuits `And` clause tracing on the first failed conjunct, and formats actual values with raw `Scalar` `Debug`.

## Decision

1. **First-class typed predicates (`Filter<T> = Plan<T, T, Predicate>`).**
   - Add the `Predicate` mode marker alongside `WholeRow` and `Projected`. `T::filter(f)` and `Filter::new()` start in `Predicate` mode; filter combinators (`.query`, `.and`, `.or`, `.unless`, `.when`, `.not()`, `.or_plan()`) preserve `Predicate` without runtime shape errors.
   - Adding `.order_by`, `.skip`, or `.take` transitions `Predicate` to `WholeRow`; `.select` transitions to `Projected`. Both `Predicate` and `WholeRow` implement `WholeRowMode` so in-memory scans borrow `&'a T`.

2. **Two-pass negotiation: upstream demand pruning, downstream `RunFacts` + items.**
   - Lowering prunes dead work from `TerminalDemand` before governance and compilation: `Count`, `Exists`, and bounded `Cardinality` drop infallible projections to empty and strip trailing unwindowed infallible `Sort` stages.
   - `Guard<Ctx>` checks column touches *after* demand pruning (`check_for`), so scalar count and existence terminals do not trigger `ColumnUsage::Project` on unprojected restricted fields.
   - Provide universal `Scoped<S>` (in `linqr`) and `Guarded<S, Ctx>` (in `linqr-guard`) source wrappers so sealed mandatory row scopes and contributor checks/audits wrap any source (`Vec`, `Feed`, SQLite, MongoDB) uniformly ahead of stage 0.

3. **Composable tap observers and unified async/stream materializers.**
   - Allow `on_start`, `on_each`, and `on_percent` taps to attach to flows that materialize into containers (`Vec`, `Option`, sets, maps), `Pager`, or `.watch()` (`Discard -> Progress`), pre-allocating container capacity when `RunFacts::output_total` is known.
   - Back async sources (`AsyncMongoCollection`, `AsyncSqliteDb`, `Feed`) with real `core::future::Future` execution over cursor opening and scalar demands (`linqr` remains free of async-runtime dependencies), giving `AsyncMongoCollection`, `AsyncSqliteDb`, and `Feed` full terminal parity (`.all()`, `.one()`, `.count()`, `.exists()`, `.at_least()`, `.is_unique()`, `.sum()`, `.aggregate()`, `.paging()`, `.watch()`).

4. **Shared-arena `Policy<T>` and streaming `audit`.**
   - Store all rules of a `Policy<T>` in one shared `PlanArena` so common subexpressions hash-cons once, add `Policy::merge`, retain `&'static ColumnDef` references on traced `Clause`s with human scalar formatting, and trace all non-fallible-guarded `And` conjuncts so multi-field validation (`explain` and `linqr-garde`) reports every broken field in one pass.
   - Expose streaming/paged `audit(&policy)` across collections, `Feed`, and database handles, pushing `violating_plan()` down to engines and enriching failing items with `Vec<Violation>` in constant memory.

## Consequences

- Invalid predicate compositions fail at compile time on `Filter<T>`, and third-party adapters inherit sealed row scoping from `core` without re-implementing `Scoped*` boilerplate.
- Async database handles never disguise blocking I/O inside `Ready`, and `Feed` streams gain micro-batch `.paging()`, `.first()`, `.sum()`, and live policy auditing from the shared flow machinery.
