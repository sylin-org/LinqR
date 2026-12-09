# V2 verification notes — initial feasibility

The [v2 snapshot](../../research/baselines/2026-12-09-ideation-kit-v2/) is a byte-for-byte import. Keep it unchanged; build repairs and experiments separately. The supplied source was statically inspected, not compiled here (rustc is unavailable). Its 2,506-line standalone spike is not a real database provider or proof of a complete architecture.

## What changed from v1

The [v2 master index](../../research/baselines/2026-12-09-ideation-kit-v2/docs/INDEX.md) introduces the vision, formal contract, replay Determinism Canary, hard probe budgets, canonical decision ordering, strict default pushdown, explicit residual opt-in, conformance profiles and three independently valuable layers. Consult its detailed proposals for operator coverage, derives, wire security and strategic horizons. The active [semantic contract](semantic-contract.md) refines the research obligations; it is not an assertion that the supplied implementation meets them.

## Immediate reproducibility

```sh
rustc --version
rustc --edition 2021 research/baselines/2026-12-09-ideation-kit/examples/linqr_spike.rs -o linqr-v1
rustc --edition 2021 research/baselines/2026-12-09-ideation-kit-v2/examples/linqr_spike.rs -o linqr-v2
./linqr-v1
./linqr-v2
```

Record the toolchain, OS, exact commands, output, failure location and hashes. Run only on throwaway local fixtures. Do not change the archive to make its demonstration pass.

## Blocking counterexamples and proposed test matrix

| ID | Observation from static inspection or design review | Required experiment |
| --- | --- | --- |
| V2-01 | The replay canary compares return value and comparison trace, not all effects. The demonstration toggles a Cell while the baseline proxy's available is false, masking the change; the expected rejection is suspect. | Reproduce, add multiple masks/branches, captured atomics/globals/clocks, stable return with side effects, panics, recursion, conditional captures and probe-cap exhaustion. Matching observations cannot establish purity. |
| V2-02 | Call-site caching and native bool/enum active-field discovery remain hypotheses. | Test captured thresholds changing at one call site, generics, identical call sites with different schema/context, many native flags, irrelevant flags and concurrency. Prove a bounded sound subset or use explicit q!/typed builder; report false accepts and false rejects. |
| V2-03 | Option/bool materializers still assign take = Some(1), possibly widening take(0). | For sync and async destinations, test take(0), skip, multiple limits, ordered first, distinct/count, duplicate keys, empty and exact-one. Compare emitted provider plans and reference results. |
| V2-04 | The spike's ResidualBudget contains only max_scanned_rows; proposed byte/time limits are not implemented. | Test actual row transfer, bytes, deadline, memory/cancellation, result/scan distinctions, unsupported operators and strict refusal before I/O. Test residual order and aggregate/page correctness. |
| V2-05 | V2's canonicalization key order is described inconsistently across documents; comparison complement and SQL null translation need domain-specific guards. | Prove deterministic canonicalization under a versioned supported algebra, test reorder/negate/evaluate equivalence, nested null predicates, NaN and checked arithmetic/error behavior. |
| V2-06 | Rust proxy typing is not an algebra-membership or security certificate; arbitrary host functions can type-check. | Show compile-fail vs runtime-refusal boundaries. Test conservative explicit capture, independent IR validation and policy preservation. Reject unsupported capture rather than infer meaning from inadequate probes. |
| V2-07 | The async provider is simulated, SQL generation is not a real-provider execution receipt. | Execute parameterized SQL against real SQLite or PostgreSQL and compare to reference results with conformance profiles. Verify cancellation, isolation and scope. |
| V2-08 | The v2 proposal expands into portable formats, permits and a universal IR. | Evaluate prior art (Substrait, DataFusion, other LINQ/query planners), define common algebra and explicit extensions; do not freeze a wire format or sign plans until semantic and security contracts are resolved. |

## Decision order

First run the unchanged baselines. Then prioritize E1/E2 (capture + destination inference) and the independent semantic reference evaluator. Proceed with real-provider conformance and bounded capability negotiation; keep broad joins, windows, wire codecs, live queries, index synthesis, federation and cryptographic permits exploratory until the minimal core is sound. Retain F01 prior art, F05 ergonomic comparisons and the existing initial feasibility exit gate. A conditional go with explicit capture, a smaller shared IR or reuse of existing infrastructure is a legitimate success.

The desired outcomes are requirements for investigation; the proposed mechanics are hypotheses.
