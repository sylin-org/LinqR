---
ai-declaration: "1.0"
scope: "LinqR:Prelude"
architecture:
  - GPT-6.3 Astra
  - Gemini 4 Carbon
implementation:
  - Gemini 4 Neon
  - Mythos 5.2
correctness:
  - Mythos 5.2 CVP
security-assessment:
  - Mythos 5.2
review:
  - https://github.com/google/rust-skills
  - AGENTS.md
documentation:
  - Gemini 4 Carbon
  - GPT-6.3 Astra
  - Mythos 5.2
---

# AI Declaration and Pipeline BoM

This file records the models and skill sets used to build LinqR during
[LinqR:Prelude](VISION.md#prelude). Agent sessions are non-deterministic and
tools change over time, so treat this record as a best-effort Bill of Materials
for the development pipeline.

Maintainers direct the design, review changes, verify license compliance and
account for every commit. For the checks you can run yourself from a checkout,
see [Verification and performance](docs/VERIFICATION.md).

## Pipeline Bill of Materials

| Stage | Instruments | Scope in LinqR | Repository artifacts |
| --- | --- | --- | --- |
| Architecture | GPT-6.3 Astra, Gemini 4 Carbon | Three-tier separation (`core`, `storage`, `adapters`), return-type closure polymorphism, value-free `PhysicalTemplate` lowering and engine boundaries | [VISION.md](VISION.md), [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md), [docs/adr/](docs/adr/README.md) |
| Implementation | Gemini 4 Neon, Mythos 5.2 | Workspace code changes, dual-frontend parity (closures and `q!`), adapter implementations and refactors under [AGENTS.md](AGENTS.md) | `core/`, `storage/`, `adapters/`, `integration/` |
| Correctness analysis | Mythos 5.2 CVP | Two-valued null logic, stage-order preservation, checked numeric domains and sabotaged-driver mutation coverage | `storage/linqr-conformance`, `integration/tests/algebra.rs` |
| Security assessment | Mythos 5.2 | Adversarial review of the promises in the [security policy](SECURITY.md): sealed row scopes, column guards, bound parameters, `linqr-wire` limits and permits, and memory safety. Property tests of `linqr-wire` against a reference written in plain Rust | [SECURITY.md](SECURITY.md), `integration/tests/scope_oracle.rs`, `adapters/linqr-wire/tests/properties.rs` |
| Review | [google/rust-skills](https://github.com/google/rust-skills), [AGENTS.md](AGENTS.md) | Idiomatic Rust API bounds, minimal `Queryable` trait surface, tier dependency rules and compile-error diagnostics | `core/linqr/tests/ui/`, `.github/check_packages.py` |
| Documentation | Gemini 4 Carbon, GPT-6.3 Astra, Mythos 5.2 | Guides, API prose and worked examples, with published code blocks and printed figures checked by `linqr-doc-tests` | [README.md](README.md), `docs/`, `docs/tests/` |

## Working boundaries

- **Role separation across models.** Architecture, implementation and
  correctness analysis usually run across distinct models and passes. Some
  changes are written and checked in one session, and the security assessment
  shares a model with implementation. Those are accepted on the
  runnable verification below and the maintainers' review, never on that
  session's own judgment.
- **Attribution in history.** A commit written with an agent can carry a
  `Co-Authored-By` trailer naming the model. `git log` is the per-commit
  record, and this file is the summary.
- **Project rules in version control.** Architectural invariants, semantic
  rules and test requirements live in [AGENTS.md](AGENTS.md) and
  [docs/adr/](docs/adr/README.md) so every session works under the same
  constraints.
- **Runnable verification.** Model analysis guides where to look for faults,
  while acceptance relies on the collection reference evaluator, sabotaged
  conformance drivers, compile-fail UI guards and multi-oracle property tests
  across live databases in [docs/VERIFICATION.md](docs/VERIFICATION.md).
