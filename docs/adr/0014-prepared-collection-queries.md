# ADR 0014: Prepare collection queries and reuse saved plans

## Status

Accepted and implemented.

## Context

The expression interpreter made a 100,000-row no-match search cost 4.4–4.8 ms. Applying a
saved filter still cost about 4.2 ms. Both had to interpret the comparison for every row.
Typed field readers reduced that scan cost, but a first-row match exposed the remaining
cost of constructing the expression and selecting an execution path.

## Decision

- A saved plan shares an immutable snapshot with copy-on-write mutation. Its collection
  scan recipe prepares predicates and stages once. Counters, cursor state, errors and sort
  buffers belong to an execution. Every execution reads the current input.
- A direct flag or integer comparison can hold its field identity and bound value inline.
  The full expression tree is built on demand. The syntax-aware frontends can use this
  representation where the receiver and field semantics are known. Custom fields must opt
  into direct access so their proxy semantics are preserved.
- Use the same selection logic for queries and terminals. Typed predicates select rows in
  64-row masks, a leading eligible predicate can seek the first candidate, and a checked
  fold visits selected rows in encounter order.
- Reuse compilation and preparation independently of data. Ordinary closure invocations
  bind their current values. Adapters own their artifact caches and receive parameters
  separately from the value-free template.

## Consequences

On the 100,000-ticket benchmark, first-hit medians fell from 843 to 58 ns for
`#[queries]`, 346 to 62 ns for `q!`, and 246 to 36 ns for a saved filter. The ordinary
closure went from 851 to 886 ns. The open-ticket sum stayed within 1% for these paths.
The in-memory sum remained slower than the native Rust control. The current benchmark
commands and absolute measurements are in the [benchmark guide](../VERIFICATION.md#the-open-tickets-benchmark).
