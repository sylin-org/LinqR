# ADR 0009: Core and adapters are separate tiers

## Status

Accepted. Extended to three tiers by [ADR 0013](0013-an-agnostic-core.md).

## Context

The workspace held six crates side by side under `crates/`. Three of them are LinqR itself: the
library, its macros and the conformance kit. Three connect it to engines. Nothing in the layout
or the documents said so, and two things followed. Progress was judged by counting engines,
which is the least important measure. And nothing marked a dependency or a convenience flowing
from an engine back into the library as wrong.

The adapters had in fact been built the right way: each uses the public driver contract only.
MongoDB showed their real value. It forced node types to carry enum and nullability
information, exposed assumptions about sort stability and null ordering, and showed that the
driver contract needs an asynchronous form. Those are findings about the core that only a real
engine could produce.

## Decision

1. **Two tiers, two directories.** `core/` holds `linqr`, `linqr-macros` and
   `linqr-conformance`. `adapters/` holds `linqr-sqlite`, `linqr-mongodb` and `linqr-jsondoc`.
   `integration/` stays at the top level because it is the one crate that spans both.

2. **The core is the project.** It is complete without any adapter: entities, frontends, plans,
   in-memory execution over standard collections, the driver contract and the kit that defines
   a correct driver. The project's progress is the core's progress.

3. **Adapters are a plus and a proving ground.** They are reference implementations written
   against the public contract, the same one a third party would use. They are kept because they
   make the core useful and because they test it against reality.

4. **Dependencies and changes flow one way.** Nothing in `core/` depends on `adapters/`. An
   adapter that needs something the contract lacks gets it through a deliberate extension of the
   contract, available to every adapter. A semantic finding from an adapter becomes a
   conformance capability or a recorded gap.

5. **The conformance kit is core.** It is the executable statement of the meaning, and adapters
   depend on it.

6. **`linqr-jsondoc` is an adapter kept as a reference engine.** Its interpreter shares no
   evaluation code with the core, which is what makes its agreement evidence. It is not a store
   to deploy.

7. **The roadmap has two tracks.** Core items and adapter items are listed and tracked
   separately.

## Consequences

- Evidence: `cargo tree -p linqr -e normal` lists `linqr-macros` and the proc-macro crates only;
  `linqr-conformance` depends on `linqr` only; every adapter compiles against `linqr::driver`
  without a crate-private item.
- The property tests and the conformance matrix continue to run every adapter. That is where
  the adapters do their work for the core.
- Paths changed from `crates/<name>` to `core/<name>` or `adapters/<name>`; crate names, the
  public API and the recorded diagnostics' content did not.
- Cost: `linqr` still uses the conformance fixtures in its own tests, a dev-dependency cycle
  inside the core tier.
- Cost: the tier rule is enforced by review and by `cargo tree`, not by tooling.
