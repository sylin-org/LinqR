# 0030. Execution confidence

> [Current API](../QUICKSHEET.md) · Use `tickets.query(&is_urgent)` for a named closure, `tickets.query(urgent.test())` for a captured rule and `plan.on(&tickets)` for an ordered selection.
>
> The decision below retains its original terminology.

**Status** Accepted

## Context

The staff review found four surprises in a small ticket search. Probing a closure
that counted substring matches could panic at seven terms. Changing a page offset
created a new compiled statement. A saved filter and a named closure shared the same
example variable even though they have different types. The logical plan could
describe a ranking but could not show whether the database would sort it.

The 100,000-ticket SQLite experiment also exposed a cost of predicate spelling.
With two percent open tickets, the bare flag required 316,503 VM instructions on
the composite index. A manual equality predicate required 192. The bare flag won
on a partial index defined with the bare flag.

## Decision

1. Capture records the first refusal in the expression arena. Checked construction
   exposes it immediately. Ordinary execution, scope composition and lowering
   propagate it before reading data or creating a cache key. A failed capture cannot
   become a valid filter. User panics retain Rust's normal behavior.
2. `contains_at_least` builds ordinary substring tests, cases, a balanced sum and a
   comparison. No extra node or backend operator is required. A term contributes
   once per input position, including repeated and empty terms.
3. Keep the direct `Fn` bound for closure inference. A named callable uses
   `query(&is_urgent)`. A captured `Filter` uses `apply(&urgent)`, the same operation
   as a multi-stage plan. An argument conversion trait loses the inferred proxy
   type on stable Rust.
4. Bind positive offsets and limits in the ordinary scalar sidecar. Cache up to
   256 shapes per instance by default. Compile outside the lock and evict by
   recency. A concurrent miss can compile twice. Count successes, misses, evictions
   and failed compilations without retaining user values.
5. `ExplainSource` carries logical intent. The storage layer defines the common
   evidence, and adapters use their normal row preparation and native planner.
   Include only chosen operations. Do not log server replies or query text.
   `on_finish` measures successful delivery through the existing run observer.
6. SQLite Boolean fields have a 0/1 storage contract. In predicate positions the
   relational renderer exposes both the flag and equality to one. SQLite can
   match the leading equality of a composite index and either partial-index
   predicate. Keep computed, nullable and projected expressions unchanged.
7. Filesystem subscriptions share OS observation per canonical root. Each keeps
   its own filter, membership and delivery queue. Reconcile the affected paths
   and recover with a full scan on overflow or periodically.

## Consequences

Plan inspection issues a separate request. The result is advisory and can change
between inspection and execution. Logical window sizes remain visible. Engine
stages and the LinqR artifact cache answer different questions. Run timings include
client scheduling, backpressure and earlier callbacks.

The [indexed query test](../../adapters/linqr-sqlite/tests/indexed.rs) compares
identical results, sort counters and full scan steps against SQL tailored to each
index. With bound limits on SQLite 3.46.0 it measured 197 versus 194 VM instructions
on the composite key, 237 versus 193 on the bare partial key and 216 versus 213 on
the equality partial key. All six runs avoided sorting and full table scans.
The small extra predicate cost on the bare partial index buys one statement shape
across the three layouts. These counters measure work on this fixture, not latency.

The [standalone example](../../examples/tickets/src/main.rs) checks the dependency
boundary and the two reuse forms. The [compatibility policy](../COMPATIBILITY.md)
covers source distribution and the maintainer-approved MIT or Apache-2.0 terms.
