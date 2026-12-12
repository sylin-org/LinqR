# 0032. Semantic authority and provider adherence

**Status** Accepted

## Context

A group slot is a read of an already computed value. The final projection checks in
[ADR 0031](0031-observable-query-semantics.md) could therefore be empty even when a
group had to divide by zero. SQL optimizers could drop the aggregate under a count,
and a limit could stop a pipeline before it evaluated another group's fold.
A computed distinct key exposed the same problem. Separately, an average over an
integer field could change when the selector added zero. Different evaluation
strategies rounded the inputs at different times.

## Decision

1. Core describes checked work. One expression traversal distinguishes operations
   that fail on valid inputs from reads that also need validation. Folds describe
   their own ability to fail. A group consumes its input, including keys and measures,
   before exposing any slots. Distinct is the key-only case of that rule.
2. Lowering records the requirement on the producing `GroupSegment`. A later operation
   may read one, all or none of its outputs. It cannot cancel earlier checked work.
   Two checked filters retain their stage boundary so their failures cannot interleave.
   A final projection still checks only the prefix the terminal consumes.
3. Relational compilation consumes checked group output columns in a full-frame window.
   Document compilation reuses the full-frame counted row envelope. Each topology
   applies the same rule in a nested source and the root. Plain groups and counts
   retain their direct forms.
4. Integer means use widened accumulation before converting the total and count for
   floating division. A selector's ability to fail cannot change this choice. Real
   and decimal means are approximate. Use a running mean with scaled terms or a
   widened native aggregate when a finite mean could overflow an intermediate sum.
   Managed SQLite shares the core accumulator. Headless SQLite refuses integer
   means because it lacks that implementation.
5. Rust defines whitespace. A topology that takes an explicit trim alphabet uses
   the core alphabet, checked against Rust over every Unicode scalar. PostgreSQL
   integer widths and their lossless decoding belong to the SQLx adapter.

## Consequences

A checked group may require a complete pass and buffering at the engine. A scalar
terminal still returns one scalar. A caller can filter invalid inputs before grouping.
A predicate on the grouped result cannot suppress an input failure.

Certification exercises projection, count and existence on failing groups and
distinct keys, widened means and computed text outputs. The independent
[Rust oracle](../../integration/tests/algebra/observable.rs) varies stage placement,
values, windows and the consuming terminal. An optimizer must preserve reachable
failures as well as answers. For example, adding zero to an integer preserves its
value while adding one and subtracting one may overflow.
