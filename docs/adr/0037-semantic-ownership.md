# ADR 0037 — Preserve intent through binding and share evaluation requirements

Accepted

## Context

A filter on a pair can be saved before either field is defined. The predicate
`p.1 != 0 && p.0 > 0` guards division if the pair later becomes
`(9 / t.points, t.points)`. Sorting those operands while they still looked like
plain fields lost the guard. Both capture frontends and every executor could
agree on the same wrong answer.

A second failure occurred when a database proved that a later predicate could
never match. A sort key or checked predicate in the preceding block then went
unevaluated. Explicit empty windows preserved the work, but equivalent empty
filters did not. The capture and execution failures share a cause. An
optimization discarded information before the inputs needed to justify that
decision were available.

## Decision

Establish each semantic fact where the information first becomes available.
Consumers choose a strategy that preserves it.

1. A refused capture keeps its first error. The common stage builder returns
   `Result` internally. It stops before invoking another predicate, projection
   or ordering closure on a failed plan. A changing sort direction produces
   `CaptureError::RowDependentDirection`. Both filter modes share one
   implementation for complement and disjunction.
2. Keep reachable symbolic decisions in evaluation order through capture and
   composition. Shared traces factor out an unconditional decision before a
   native flag. A symbolic decision with equal outcomes can still fail when
   bound. The decision diagram no longer rebuilds variable order by cofactors.
3. Intern static `Effects` alongside `ValueType`. Checked computation and input
   validation are distinct because an executor can already have validated its
   inputs. Actual parameter validity belongs to the current execution.
   `ExprNode::visit_children` supplies the operand edges for effects, field
   discovery and guard traversal. `InSet` holds an expression and a list slot.
   Rebinding uses ordinary expression import, including for group slots.
4. `PreparedPlan` gates binding. Its execution arena normalizes safe Boolean
   operands as they enter the bound representation, before numbering parameters.
   The collection executor retains the compact path and caches its recipe on the
   immutable snapshot. No extra materialized plan or result cache is needed.
5. Storage separates checked stages and computes `QueryBlock::requires_input`
   across blocks and groups. The relational compiler consumes this fact.
   A row-dependent window guard fences a subsequent predicate, even when it is
   constant after binding. PostgreSQL uses a scalar array comparison for checked
   membership operands because an empty `IN` subquery can skip the operand.
   The document compiler uses a field predicate where possible and an expression
   for computed values. An adapter that cannot translate a value must refuse it.

## Consequences

A checked boundary can require another subquery and window evaluation.
Simple fields retain direct membership and scan paths. Capture order is part
of a composable plan. Canonical display and cache keys can still use an
equivalent order when the bound expressions permit it.

The direct Rust oracle covers both field layouts, exposure versus guarding,
constant and contradictory filters, reversed stage order and empty membership.
[Short stage sequences](../../integration/tests/algebra/stage_sequences.rs)
compare fetch, count and existence against the unfused interpreter over
18 + 18² + 18³ pipelines. This complements the Rust oracle since the interpreter
uses the captured plan too.

## Verification

The workspace and the standalone tests use the same query syntax as before.
An independent short-sequence probe found 195 SQLite discrepancies before the
change, including 183 silent empty answers. All 6,174 sequences now agree with
the unfused interpreter on Vec, SQLite and JsonDoc.

The paired `frontends` benchmark alternated the working builds immediately
before and after this decision. These are per-call medians of three release
processes on the same Windows host during the live suite. Concurrent database
work makes small timing differences hard to interpret.

| Plain capture | Before | After |
| --- | ---: | ---: |
| Single comparison | 1.75 µs | 1.88 µs |
| Two flags and three comparisons | 5.37 µs | 3.55 µs |
| Enum alternatives via disjunction | 11.64 µs | 6.91 µs |
| Enum alternatives via membership | 7.42 µs | 4.74 µs |
| Four comparisons with disjunctions | 16.17 µs | 11.89 µs |
| Conditional projection | 9.12 µs | 8.13 µs |

The live release suite required PostgreSQL and MongoDB throughout. All eight
properties passed 20,000 generated cases each. The MongoDB live suite passed 20
tests and the SQLx live and transaction suites passed 15 tests in total.

With normal scheduling, `open_tickets --plan-reuse` over 100,000 tickets measured
the following medians across three processes per build. Every sum was checked
against 412,899. The native no-match control ranged from 24.98 to 46.62 µs in
the second build, so the timing spread can mask small effects.

| Operation | Before | After |
| --- | ---: | ---: |
| First hit, fresh closure | 1.062 µs | 1.125 µs |
| First hit, saved | 46.5 ns | 42.7 ns |
| Miss, fresh closure | 22.69 µs | 22.22 µs |
| Miss, saved | 20.69 µs | 21.42 µs |
| Sum, fresh closure | 91.44 µs | 94.04 µs |
| Sum, saved | 93.23 µs | 93.25 µs |
| Native checked sum | 43.71 µs | 40.86 µs |

### Fixed CPU affinity

For a second set of three alternating pairs, the benchmark processes inherited
Windows affinity mask `0x40` on the same i7-12700KF. The databases were stopped.
The Rust no-match control for the new build ranged from 24.36 to 25.33 µs.

| Operation | Before | After |
| --- | ---: | ---: |
| First hit, fresh closure | 982.4 ns | 924.7 ns |
| First hit, `q!` | 389.7 ns | 438.2 ns |
| First hit, `#[queries]` | 402.3 ns | 444.8 ns |
| First hit, saved | 41.7 ns | 40.5 ns |
| Miss, fresh closure | 20.70 µs | 21.36 µs |
| Miss, saved | 19.93 µs | 19.60 µs |
| Miss, native Rust | 24.62 µs | 25.06 µs |
| Sum, fresh closure | 86.02 µs | 88.65 µs |
| Sum, `q!` | 83.81 µs | 88.44 µs |
| Sum, `#[queries]` | 83.28 µs | 88.63 µs |
| Sum, saved | 83.22 µs | 89.29 µs |
| Native checked sum | 40.93 µs | 40.15 µs |

The pinned saved sum took 7.3% longer. The two fresh macro first-hit paths also
took longer under both scheduling policies. The measurements do not isolate
the cause. The faster compound capture times do not imply a faster scan.

As a separate control under the same mask, .NET 10.0.12 measured 32.5 ns for
`Any(predicate)` on a first hit and 43.86 µs on a miss. `Where().Sum()` took
431.77 µs and checked `foreach` took 86.81 µs. The first-hit result was sensitive
to affinity. [Verification](../VERIFICATION.md#saved-plans-and-typed-expressions-on-vec)
reports the normal scheduler results and commands.
