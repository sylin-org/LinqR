# Security policy

## Reporting a vulnerability

Email **security@sylin.org**. Please do not open a public issue, pull request or
discussion for a suspected vulnerability.

Include what you can of:

- the crate and its version, and the engine and its version if an adapter is involved;
- the smallest query, plan or request that shows the problem;
- what you expected and what happened;
- whether the problem is already public.

## What counts

A caller relies on LinqR for these. A way to break one is a vulnerability:

- A mandatory row scope applies ahead of every stage a caller writes. A query,
  a cursor or a saved plan that skips it, runs it after a window or evaluates it
  on the client breaks that. So does an error that a caller's expression raises
  on a row the scope hides.
- A guard decides which columns a query can filter, sort and return. A read of a
  refused column, or a veiled column returned in the clear, breaks that.
- A value in a query reaches an engine as a bound parameter, never as query text.
- A `linqr-wire` request stays inside its `WireLimits` and its `Permit`,
  whatever the JSON holds.
- No query, row or request leads to memory unsafety.

A wrong result that crosses none of these is a bug. Open an
[issue](https://github.com/sylin-org/LinqR/issues).

## Supported versions

A fix is released as a new version on crates.io. During
[LinqR:Prelude](VISION.md#prelude), the period before 1.0, only the latest
release receives fixes.
