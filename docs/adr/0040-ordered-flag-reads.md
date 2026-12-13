# ADR 0040 — Observe native Boolean reads at the proxy

Accepted

Supersedes the static capture budget in [ADR 0023](0023-unified-column-protocol-and-single-pass-rule-lowering.md)
and the ambiguous flag binding rule in [ADR 0039](0039-composition-and-observation.md).

## Context

`valid && high` and `high && valid` have the same truth table. They can have
different answers after a projection defines `high` using checked division.
Enumerating every flag combination lost the read order and charged every
closure for unused fields. A separate limit applied to joined bindings.
The binder could detect some consequential ambiguity but could never recover
the missing evidence.

## Decision

Capture the read at the boundary where it is visible. `q!` has the syntax.
Ordinary closures have Rust field lookup. Generated views expose one field
at a time through `Deref`. Walking past a flag refines a candidate read.
The destination of a lookup supplies its field ID. A symbolic destination
cancels the candidate. A probe supplies concrete Boolean values for the
current path. The field protocol identifies native flags through Rust type
resolution, including aliases on queryable entities.

Both native flags and comparisons enter one ordered decision path. Reuse
answers for repeated tests. Keep the entire suffix observed during one call
and replay only unexplored branches. Lower the resulting choices through
the same logical operators as `q!`. A Boolean equality is a comparison even
when the input was a pair of opposite choices. That makes it available as
a join key without involving join execution in capture.

The plan retains the order and the expressions. It needs no record of the
capture spelling, guessed flag order, dimensions or state products.

## Consequences

* A predicate with `n` short-circuited flags joined by `&&` takes `n + 1`
  calls. A branch-free selector takes one. Exhaustive independent choices
  can still grow exponentially. Decision, diagram and arena budgets bound
  this work. A pure, terminating closure remains a requirement.
* A proxy has one inline view per field using the field protocol. Very wide
  rows can require a higher Rust recursion limit. A field near the end of
  a row can take more lookup steps. Benchmark sparse reads and full chains
  separately. No view participates in scanning a materialized row.
* The [capture tests](../../core/linqr/tests/capture.rs) cover calls, drift,
  nested captures, aliases in the [column protocol](../../core/linqr/tests/column_protocol.rs)
  and Boolean join keys. [Composition tests](../../integration/tests/algebra/composed.rs)
  check both orders on the same provider inputs.

## Evidence

The same Windows machine and Rust 1.98.1 ran `frontends` before and after the
change. The baseline is one process. The new numbers are medians of three
processes. Treat small differences as inconclusive.

| Predicate or stage | Calls before → after | Plain before | Plain after | `q!` after |
| --- | ---: | ---: | ---: | ---: |
| Price comparison | 8 → 2 | 2.05 µs | 946 ns | 48 ns |
| Two flags and one comparison | 5 → 4 | 1.66 µs | 1.72 µs | 921 ns |
| Two flags and three comparisons | 7 → 6 | 3.07 µs | 3.18 µs | 1.83 µs |
| Four comparisons with disjunctions | 32 → 11 | 9.94 µs | 5.08 µs | 1.79 µs |
| Conditional price projection | Uncounted | 9.02 µs | 3.06 µs | 1.58 µs |

An isolated lookup experiment alternated five runs of each build. On a
128-flag row the median last-field capture took 1.79 µs without hints,
1.52 µs with `#[inline]` on the lookup and flag handle functions, and 1.56 µs
with forced lookup inlining. The ordinary hint preserves compiler discretion.
See [verification](../VERIFICATION.md#measured-cost-of-capture) for the
repeatable application workloads and end-to-end figures.
