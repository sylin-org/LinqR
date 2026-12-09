# AGENTS.md — LinqR

## Current mandate: initial feasibility

Read [README.md](README.md), [the feasibility charter](docs/initial-feasibility.md), and [the semantic-density design specification](docs/design/semantic-density.md) before starting. This is a research project, not a request to ship a predetermined implementation.

**The desired outcomes are requirements for investigation; the proposed mechanics are hypotheses.**

Your job is to determine whether a standalone Rust-native LINQ can offer low cognitive load, familiar LINQ semantics, typed inspectable queries, deferred execution and interchangeable providers. A negative or conditional result is valuable. Do not treat the example APIs as approved or already implemented.

## Leading baseline and immediate priorities

Read [baseline architecture and verification mandate](docs/architecture/baseline-ideation.md). The December 9 v2 ideation kit is the leading candidate to investigate, not an exemption from adversarial feasibility testing. Read [VISION.md](VISION.md), the active [semantic contract](docs/architecture/semantic-contract.md), and the [v2 master index](research/baselines/2026-12-09-ideation-kit-v2/docs/INDEX.md). V1 is preserved for comparison; v2's original files are immutable research provenance. Active root instructions take precedence. Preserve its original snapshot when importing it; do not overwrite the canonical project documents with its unverified claims.

1. Reproduce the supplied standalone Rust spike with stable rustc; record compiler, commands and actual results.
2. Prioritize correctness of multi-probe closure capture and destination-directed demand. Prove or reject the purity, active-field discovery, and cache-key assumptions. A shared Fn bound is not a purity guarantee.
3. Verify real-provider equivalence, bound parameters, pagination/count/existence preservation, deterministic canonicalization and failure/refusal behavior before advancing.
4. Compare the concolic candidate against explicit capture and native local closure pipelines. Preserve alternatives if the candidate fails or requires restrictions. Performance targets are hypotheses until measured.

## V2 verification priorities

- Compile and run both baselines unchanged; record the actual output and any failing assertion. Put fixes and counterexamples in separate research spikes.
- Treat the Determinism Canary as a best-effort rejection heuristic, never a proof of purity or a security boundary. Test the baseline-false masking case, arbitrary side effects, cached captured values, active field discovery and hard probe caps. Require an independently defensible capture subset or explicit expression construction for sound portable queries.
- Implement the semantic contract independently of the capture frontend. Cross-check two-valued nullable predicates in nested boolean/scalar contexts, ordered vs unordered bags, limit preservation, overflow, float policy, collation and missing document fields. Resolve canonicalization-key discrepancies before signing or caching plans.
- Strict pushdown is the remote default. Opt-in residual execution must enforce row, transfer-byte and time limits, cancellation, authorization, and logical operator order. The supplied spike models only the row budget. No security predicate may become a residual filter.
- Evaluate existing portable IRs and query planners (including Substrait and DataFusion) before inventing a wire standard. Compare semantics, extensibility, licensing and no_std constraints. A narrower Rust query frontend remains worthwhile if a universal IR is better reused than built.
- Preserve the three layers as independently testable propositions. If concolic capture fails, do not abandon the IR or destination-directed execution; use a sound explicit frontend. Do not freeze a public format, cryptographic permit scheme, provider ABI or crate topology during this phase.

## Working agreement

- Research prior art and upstream semantics first. Pin source revisions and toolchain/dependency versions. Verify licenses before copying or adapting anything.
- Challenge every proposed design, including macro-based capture, attribute rewriting, provider interfaces, implicit context and crate boundaries. Try alternatives, including ones not listed in the charter. Prefer a simpler sound Rust solution over syntactic imitation.
- Work autonomously on reversible local experiments, tests and documentation. Do not ask the owner to choose between hypotheses before you have evidence. Parallelize independent investigations if your harness supports it.
- Keep spikes isolated; do not prematurely establish a permanent public API, production workspace, mandatory async runtime, ORM dependency or driver strategy.
- Make claims only at the level demonstrated. A compile pass is not runtime evidence; a mock is not a database; a passing SQLite test is not universal provider support. Record failures and unsupported cases.
- Keep ordinary local closures distinct from inspectable provider predicates. Never claim arbitrary Rust closure introspection. Preserve typing, parameter safety, null/ordering/cardinality semantics, scope isolation and honest execution costs.
- Do not silently materialize unbounded remote results, push pagination past an unresolved filter, or move security predicates into residual evaluation. Prefer explicit rejection and actionable diagnostics.
- LinqR is independent of Koan. Koan is a valuable downstream ergonomic target, not a dependency or authority over the generic library.
- Avoid publishing crates, incurring paid resources, changing licenses, making destructive changes or touching production services without explicit authorization. No release or compatibility claims during initial feasibility.

## Evidence and handoff

Start from the research questions and suggested experiments in the charter. Revise them if doing so improves the investigation. Each completed experiment should record the question, candidate design, source references, reproduction command, environment, expected and observed outcome, known limitations and next decision.

Suggested paths: research/landscape.md, research/compatibility-matrix.md, research/feasibility.md, research/decisions/, and spikes/. These are suggestions, not a compulsory directory structure. Keep the findings navigable and avoid duplicating authority.

Finish with a short decision report: go / conditional go / redesign / reuse / no-go, the evidence for it, the best competing option, remaining uncertainty, the most serious risk, and a bounded proposal for the next phase. Do not transition to production implementation merely because a spike succeeds.

## First task

Read the charter. Survey actual existing Rust implementations and the pinned .NET LINQ contract, then devise the smallest competing compile-tested experiments capable of falsifying the proposed ergonomic and provider abstractions. Capture the results before selecting the architecture.
