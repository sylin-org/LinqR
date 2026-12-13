# ADR 0041 — Keep a single expression inline until a consumer needs its tree

Accepted

## Context

[Ordered reads](0040-ordered-flag-reads.md) let the ordinary closure frontend discover
exactly which decisions a predicate made. It still allocated column nodes before the
closure ran and built a diagram and an expression arena for a single read. The macro
could defer one expression. The two representations for a direct integer comparison
also repeated the decision about when a bound value could use a typed reader.

## Decision

A symbolic column starts as a field ID. Both inputs can supply the same `KnownExpr`
for a field or a comparison with a bound, non-null integer. The typed expression
builder normalizes the threshold before replay or binding. If an integer has no
successor, its original operator and value survive.

Syntax supplies the evidence for `q!`. Ordinary capture records both outcomes of a
Boolean decision. The replay path and decision diagram each hold their first entry
inline and grow on demand. The diagram uses fixed identifiers for true and false.
A result with no branch can pass through directly. A decision can pass through
when its false edge returns false and its true edge returns true. Equal outcomes
still demand the condition because a projection may bind it to checked arithmetic.

Predicates, sort keys, projections and measures share the same reduction. When an
operation needs an arena, the driver lowers any earlier pending decisions in order
before binding the operation's parameters. Replaying another path reuses interned
nodes. A source measure can use the field ID directly. After a projection the same
field ID selects the corresponding projected expression.

## Consequences

- The caller keeps the same syntax. A fresh direct predicate owns the value
  supplied on that invocation. No closure identity, source data or replay result
  enters a global cache.
- The Vec reader can use the inline form. Composition, inspection and provider
  translation can request ordinary typed nodes. Adapters need no capture logic.
- A plain Boolean predicate still runs twice, even for one field. One invocation
  cannot distinguish an identity from a constant or an inverted answer.
- The low-level `Val<T>` handle can name a field before an expression ID exists.
  Custom field implementations can supply `Val::field` or an existing `Val::new`
  expression. Query code has no reason to request a node ID.
- The allocation probe runs in a separate executable to keep its counter out of
  timed runs. [Verification](../VERIFICATION.md#measured-cost-of-capture) separates
  capture costs from execution and reports compound queries alongside direct ones.

## Measurements

Median time to build a plan over three release processes on Windows with
Rust 1.98.1. Each shape ran 100,000 times per process. The baseline is
[ordered flag capture](0040-ordered-flag-reads.md) on the same machine.
These are separate runs. Small timing differences can reflect host load.

| Plan | Previous plain | Inline capture, plain | `q!` |
| --- | ---: | ---: | ---: |
| One native flag | 691 ns | 185 ns | 44 ns |
| One integer comparison | 946 ns | 190 ns | 48 ns |
| Two flags and a comparison | 1.72 µs | 1.35 µs | 879 ns |
| First of twelve flags | 494 ns | 175 ns | 44 ns |
| Twelve flags and a comparison | 7.97 µs | 7.65 µs | 3.21 µs |
| Conditional price projection | 3.06 µs | 2.67 µs | 1.55 µs |
