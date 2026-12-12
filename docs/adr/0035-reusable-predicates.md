# 0035. Reuse the expression model for parameters, relationships and proofs

**Status** Accepted

## Context

A caller may want to vary a threshold, qualify a related population or ask
whether two filters admit different rows. Each operation needs the same typed
expressions, checked arithmetic and null semantics as an ordinary query.

Rust can infer the proxy on the left of `orders.with(items.on(...))` because
`with` gives the closure its signature. Placing another method after `on`
interrupts that inference. A type annotation on every join would make the
feature harder to use than the unqualified relationship.

## Decision

* `q!(Ticket => |t, min: i64| t.points >= min)` captures the expression once.
  The resulting callable produces a filter with independent bindings. Reserve
  positional argument slots before lowering helpers and constants. Two slots
  with the same value and a literal of that value remain distinct. Ordinary
  source binding and template caches apply after a call.
* Put group qualification before `on`. The right input runs its own stages,
  groups by its equality key, tests a measure and exposes the key. Reuse
  membership for `with` and `without`. This defines the population over
  which a checked measure can fail. Count and checked sum use ordinary aggregate
  operations. `every` tests the minimum of a 1/0 predicate over a nonempty
  group. Without a matching key there is no group. A left row occurs at most
  once per original occurrence, irrespective of right-side multiplicity.
* Keep proofs in `linqr-verify`. Partition supported integer domains at bound
  values, include the neighboring values, both boolean states and null where
  applicable. Intersect each partition with the declared Rust column type.
  Evaluate representatives with the existing filter evaluator. Comparisons
  against constants are invariant within each partition. Unsupported expressions,
  capture errors and products above 65,536 return `Unknown`. A witness contains
  values only for referenced columns. Application invariants remain external.
* Bind infallible text, nullable and pair operations to existing prepared scans.
  Read text by reference. Erase one reader of a field pair to avoid generating
  a distinct loop for every pair of columns. Use the same checked fold for
  immediate sums, saved sums and count/sum summaries. Preserve the native
  boolean exploration bound. A direct selector under `#[queries]` resolves
  the field without exploring the other columns.

## Consequences

No database-specific predicate, verification interpreter or separate join
terminal enters core. Providers must compile the grouped right side and read
the projected key. The conformance fixture checks a non-leading key and an
independent Rust oracle. Projecting a witness can disclose the compared values,
so witnesses are an explicit result and are never added to plan descriptions.
