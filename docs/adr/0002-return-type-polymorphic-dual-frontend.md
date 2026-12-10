# ADR 0002: Two frontends selected by the closure's return type

## Status

Accepted.

## Context

Two ways of capturing a query are useful.

- An unadorned closure (`|p| p.open && p.points >= min`) is ordinary Rust: completion, `rustfmt`,
  refactoring and type errors all work. Capturing it means running it against a recording proxy
  once per branch combination.
- A macro (`q!(|p| ..)`) is rewritten at compile time and runs once, but accepts a defined
  grammar and is opaque to some tooling.

Users should not learn two APIs, and an untyped `|p|` must keep working. That last requirement
constrains the signature: rustc infers a closure parameter's type only from an expected type that
carries an `Fn` bound. It does not look through a user trait.

## Decision

`.query`, `.order_by` and `.select` each take one closure and are generic over its return type:

```text
fn query<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(self, f: F) -> Self
```

- `R = bool`: the closure is probed (`capture_predicate`).
- `R = Q<Ex<bool>>`: the closure came from `q!` and is run once (`run_explicit`).

`IntoOrder` and `IntoSelect` do the same for sort keys and projections. `q!(|p| ..)` expands to a
closure, so both frontends satisfy the same `Fn` bound.

`q!(Entity => |p| ..)` annotates the parameter as `&<Entity as Queryable>::Proxy`, which lets a
specification be bound to a `let` and reused. `ProxyOf<Entity>` names that type in helper
function signatures, so generated proxy names stay out of user code.

## Consequences and evidence

- The alternative fails to compile. With the trait on the argument (`A: IntoFilter<T>`, one impl
  for closures and one for a macro value), `|p| p.available` is rejected with `E0282`:
  `crates/linqr/tests/ui/naive_arg_trait_loses_closure_inference.rs` records the diagnostic.
- A `q!` closure bound to a `let` without an entity has no expected type and is rejected:
  `crates/linqr/tests/ui/q_bound_to_let_needs_type.rs`. The entity form is the remedy.
- A filter returning something else gets a dedicated message
  (`crates/linqr/tests/ui/filter_returns_non_bool.rs`).
- Both frontends produce equal plans for the same body, checked on every generated pipeline of
  the property tests and in `integration/tests/frontends.rs`
  (`one_predicate_body_five_agreeing_evaluations`).
- `user_code_runs_once_under_q_and_many_times_under_concolic` counts closure invocations.

Measured capture cost (release build, per call, spread of three runs on one machine):

| | Unadorned closure | `q!` |
| --- | --- | --- |
| filter, 1 comparison | 9 µs | 0.27 µs |
| filter, 2 bools + 3 comparisons | 12 µs | 2.5 µs |
| `order_by`, 3 keys | 8–10 µs | 0.3 µs |

Trade-offs:

- Closures accept any pure control flow; `q!` accepts `if`, `match` on unit enums and literals,
  `let` and helper calls. Each further form needs a rewrite rule.
- A closure's cost grows with the entity's native `bool` / enum fields (capped at 64
  combinations, enforced at compile time: `crates/linqr/tests/ui/too_many_native_fields.rs`).
  `q!` cost does not.
- Closures observe side effects many times and panic on a value that changes between runs
  (`traps_inline_nondeterministic_value_drift_across_replay`). That check is a detector, not a
  proof of purity. `q!` evaluates each captured expression once, eagerly, including operands a
  short-circuit would have skipped.
- Blanket impls that make closures ergonomic cost diagnostic precision: a wrong projection slot in
  an unadorned closure is reported against `QueryableEnum`
  (`crates/linqr/tests/ui/projection_wrong_shape.rs`); the `q!` error for the same mistake names
  the projection.
