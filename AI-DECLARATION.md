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

# AI development disclosure

This file discloses the AI models and review playbooks used during [LinqR:Prelude](VISION.md#prelude). Because agent sessions are non-deterministic and tools evolve, treat this as a best-effort record of development tooling (not a software bill of materials / SBOM; dependency auditing uses `Cargo.lock` and `cargo audit`).

Maintainers direct architecture and design, review changes, verify license compatibility and attribution across dependencies and generated code, and take responsibility for every commit. No independent external human security audit has been performed during Prelude; all claims are backed by the reproducible checks in [Verification and performance](docs/VERIFICATION.md).

## Development tooling by stage

| Stage | Models / rulesets | Scope in LinqR | Verification artifacts |
| --- | --- | --- | --- |
| Architecture | GPT-6.3 Astra, Gemini 4 Carbon | Three-tier separation (`core`, `storage`, `adapters`), return-type closure polymorphism, value-free `PhysicalTemplate` lowering, and engine boundaries | [VISION.md](VISION.md), [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md), [docs/adr/](docs/adr/README.md) |
| Implementation | Gemini 4 Neon, Mythos 5.2 | Workspace implementation, dual-frontend parity (closures and `q!`), adapter implementations, and refactors under [AGENTS.md](AGENTS.md) | `core/`, `storage/`, `adapters/`, `integration/` |
| Correctness analysis | Mythos 5.2 CVP (code verification pass) | Two-valued null logic, stage-order preservation, checked numeric domains, and sabotaged-driver mutation coverage | `storage/linqr-conformance`, `integration/tests/algebra.rs` |
| Security property testing & review | Mythos 5.2 | Automated and model-assisted review of [SECURITY.md](SECURITY.md) boundaries: sealed row scopes, column guards, bound parameters, `linqr-wire` limits/permits, and memory safety, paired with plain-Rust oracle property tests | [SECURITY.md](SECURITY.md), `integration/tests/scope_oracle.rs`, `adapters/linqr-wire/tests/properties.rs` |
| Rust & API review | [google/rust-skills](https://github.com/google/rust-skills) (pinned locally during Prelude runs), [AGENTS.md](AGENTS.md) | Idiomatic Rust API bounds, minimal `Queryable` trait surface, tier dependency checks, and compile-error diagnostics | `core/linqr/tests/ui/`, `.github/check_packages.py` |
| Documentation | Gemini 4 Carbon, GPT-6.3 Astra, Mythos 5.2 | Guides, crate READMEs, and worked examples, with code blocks and outputs verified by `linqr-doc-tests` | [README.md](README.md), `docs/`, `docs/tests/` |

## Working boundaries

- Architecture, implementation, and correctness passes usually run across separate models and sessions. When a change is written and checked in one session, or when security review uses the same model family as implementation, acceptance relies on runnable verification and maintainer review rather than that session's judgment.
- Commits authored with an agent may include a `Co-Authored-By` trailer naming the model. `git log` is the per-commit record; this file summarizes the pipeline.
- Architectural invariants, semantic rules, and test gates live in [AGENTS.md](AGENTS.md) and [docs/adr/](docs/adr/README.md) so every contributor and session works under the same constraints.
- Model analysis helps locate candidate faults, while merge acceptance depends on the reference evaluator, 28 sabotaged conformance drivers, compile-fail UI tests, `cargo audit`, and multi-oracle property tests across live databases in [docs/VERIFICATION.md](docs/VERIFICATION.md).
