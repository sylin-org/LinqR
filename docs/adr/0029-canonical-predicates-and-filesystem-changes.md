# ADR 0029 — One intent, one plan

Accepted for Epic 09.

## Context

File selection reads naturally at three levels. A caller may name a path, ask whether
an entry matches, or select matching files from a source. If the last form configured
the walker directly, a saved query would lose its filter. A window followed by a mask
could also return different rows depending on the spelling.

## Decision

**A shorthand must construct the same ordinary plan in the same position as its full
expression.** Introduce shorthand only for a frequent intent with an unambiguous expansion.
Prove equivalence at capture and execution. A provider can optimize the resulting expression
regardless of how the caller wrote it.

```rust
fs.files("src").query(|f| f.path.matches("**/*.rs"));
fs.files("src").query(|f| f.matches("**/*.rs"));
let rust = FileEntry::value(|f| f.matches("**/*.rs"));
fs.files("src").query(&rust);
```

Both `f.matches(pattern)` and `f.path.matches(pattern)` build the same predicate.
The entry's natural field is its relative path. The file source owns the literal root,
which kinds to enumerate, path normalization and the choice of separator. The plan owns
the predicate and its captured value. Core defines a whole-text, case-sensitive operation
over Unicode scalar values. `?` consumes one scalar and `*` consumes zero or more.
With a component separator, those wildcards stay inside a component and a whole `**`
matches zero or more components. Other characters are literal. This also works on plain
text or dot-separated names, independently of files.

A source can answer `count()` and `exists()` with no predicate. Both are defaults on
`LinqSource` and dispatch an empty plan to the existing implementation. The same rule
applies to a collection, a feed and a directory.

A filesystem walk is a finite metadata source. The filesystem adapter controls traversal,
errors and scheduling. A filter-only selection can produce a stream of changes to set
membership keyed by relative path. The adapter subscribes before recording its baseline,
uses the same filters on every scan, and emits typed rows through `linqr-stream::Feed`.
`including_current()` asks for initial additions. A removal carries the previous matched
entry. A change of path is a removal and an addition if both paths match.

`changes()` selects a live source. `watch()` observes an execution. `on_start` marks
readiness, `on_each` observes each delivered row, and paging pulls from that execution.
A fallible input can report startup and read errors to any terminal. Cancellation releases
the input. Fixed-schema source tests cover these lifecycle guarantees. The storage
conformance kit verifies the generic text operation wherever an engine claims it.

## Consequences

- A saved selection can run on another root, a Vec of entries or a feed. Patterns remain
  parameters and descriptions redact their values.
- Filters before `changes()` decide membership. Filters and windows after it process event
  rows in delivery order. Maintaining a sorted window would require a separate membership
  definition, so such a subscription is refused.
- Comparing successive inventories tolerates duplicated or missed notifications. It costs
  a tree walk per reconciliation, holds matching metadata in memory and can coalesce
  transient changes. It makes no guarantee of a complete history or an atomic snapshot.
- A live source cannot offer a meaningful total. A finite run that buffers its result for
  sorting or grouping can report its exact selected count.
