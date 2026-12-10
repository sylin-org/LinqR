# ADR 0006: Non-vacuous conformance kit and multi-oracle verification

## Status

Accepted.

## Context

A conformance suite can pass for the wrong reasons. A driver that reports every case as
unsupported fails nothing. A comparison that sorts both sides hides a broken `ORDER BY`. A case
whose expected value does not depend on the feature under test passes whether or not the feature
works. And an example-based suite covers only the pipelines someone thought of.

## Decision

1. **Three outcomes.** Each case is `Verified`, `Unsupported` or `Failed`. Refusal is honest and
   allowed, but only for optional capabilities.

2. **A mandatory baseline.** `MANDATORY_BASELINE_CAPABILITIES` (`BasicFilter`,
   `NullableTwoValuedEq`, `TotalOrderSort`, `WindowTakeOffset`, `WindowedCount`,
   `WindowedExists`) must be verified. A driver is compliant when nothing failed and nothing
   mandatory is missing.

3. **Comparison follows the plan's order state.** `Plan::order_state` yields `UnorderedBag`,
   `PartialOrder` or `TotalOrder`. A total order is compared as an exact sequence; the others as
   multisets. Cases that test ordering end their sort in the unique key.

4. **Mutant drivers prove the suite can fail.** Each wraps a real driver and hands it a sabotaged
   template: `FilterDroppingDriver`, `SortReversingDriver`, `OffsetIgnoringDriver`,
   `LexicalEnumSortDriver`; `RejectAllDriver` refuses everything. `certify(&driver)` requires the
   driver to be compliant and every mutant around it to fail on the capabilities it sabotages.

5. **Property tests against independent oracles.** Random pipelines are built with both frontends
   and executed six ways: `eval_unfused_rows` on the closure plan and on the `q!` plan,
   `eval_fused_rows` on the template, SQLite on both plans, the document provider on both plans.
   Count and existence are checked on both providers.

6. **The kit uses public API only**, and lives in its own crate for driver authors.

## Consequences and evidence

- `RejectAllDriver` is not compliant and is missing the whole baseline
  (`core/linqr-conformance/tests/kit.rs`).
- Both providers are certified in their own test suites
  (`adapters/linqr-sqlite/tests/provider.rs`, `adapters/linqr-jsondoc/tests/conformance.rs`) and
  verify all 13 capabilities.
- Every mutant is caught on both providers. The lexical-enum mutant fails exactly
  `EnumDeclarationOrderSort` and `EnumOrderedComparison`.
- A case was strengthened because a mutant passed it: the windowed-count case uses `skip(3)`
  with `take(2)` so that ignoring the offset changes the count.
- `integration/tests/algebra.rs` runs both property tests; 20,000 cases each pass. The
  `Product` test covers filters, sorts, windows and projections over a flat entity. The
  `WorkItem` test covers nested paths, enum comparison and sorting, and a computed sort key, with
  every sort ending in the unique key so that results are compared as sequences.
- The nested property test detects a deliberately broken provider: with SQLite's enum rank
  disabled it fails within its default 150 cases.
- Failing seeds are kept in `integration/tests/algebra.proptest-regressions` and replayed first.
- Limit: both providers and both evaluators were written against the same reference by the same
  authors. Agreement shows consistency, not correctness against an external engine. A provider for
  a real second engine is the next check (roadmap, item 4).
- Limit: generated values stay inside every engine's domain; arithmetic limits are not covered.
