# ADR 0022: Contributor-driven restricted-data governance (`linqr-guard`)

## Status

Accepted and implemented.

## Context

Restricted fields (PII, PHI, secrets, regulated financial columns) cross four surfaces in a query and rule stack:

1. **Query execution gates:** Even when a query omits a restricted column from `.select(..)`, a `.query(..)` predicate or `.order_by(..)` key on that column leaks values through boolean or ordering side channels.
2. **Rule violation explanations:** `linqr-rules` reports actual field values when explaining why a record failed a `Policy<T>` ([ADR 0019](0019-composable-business-rules-and-domain-vocabulary.md)). What may be shown depends on the caller's role and channel.
3. **Plan diagnostics and logs:** Human-readable plan descriptions and telemetry logs need classified parameter and field awareness.
4. **Row egress:** Values leaving a service boundary often require partial masking (`***-6789`), tokenization, or full veiling rather than binary allow/deny.

Hardcoding a static `redact` flag inside `linqr-rules` would tie data governance to rule validation, leave direct database queries and side-channel probes unprotected, and prevent callers from varying behavior by principal, tenant, or compliance regime.

## Decision

1. **A dedicated peer crate, `linqr-guard`, depending only on `linqr`.** Neither `core/linqr` nor `linqr-rules` defines classification taxonomies, roles, or masking formats.

2. **Schema classification through `Note`.** `#[guard("pii.ssn")]` (and optional tags such as `#[guard(class = "pii.phone", veil = "last4")]` in `linqr-guard-macros`) rewrites into `Note { owner: "guard", .. }` on the field's `ColumnDef` ([ADR 0012](0012-storage-names-belong-to-adapters.md)). `linqr` carries those notes without reading them.

3. **Composable `GuardContributor<Ctx>` pipeline.** A `Guard<Ctx>` orders registered contributors that inspect schema notes and caller context across three hooks:
   - **Column and usage check (`check_column`):** Receives the `ColumnDef`, how the plan touches it (`Filter`, `Sort`, `Project`), and `&Ctx`. A contributor may permit, deny with a typed reason, or abstain. Any denial refuses the plan before an adapter executes it, blocking both unauthorized projections and filter/sort oracle probes.
   - **Value veiling (`veil_scalar`):** Transforms a `Scalar` for presentation or egress (full redaction, partial format-preserving mask, pseudonym token, or cleartext for authorized principals).
   - **Access telemetry (`on_access`):** Observes classified columns referenced by an approved plan or explanation so compliance regimes (HIPAA, SOC 2, GDPR) can emit structured audit events.

4. **Minimal formatting seam in `linqr-rules` and plan descriptions.** `linqr-rules::explain` and `LogicalPlan` human-readable descriptions accept an optional scalar/field presenter trait (defaulting to standard parameter redaction and plain field display). `linqr-guard` implements that presenter for `(&Guard<Ctx>, &Ctx)` so rule explanations and query logs inherit contributor-driven veiling with zero dependency from `linqr-rules` on `linqr-guard`.

5. **Bitset safety for wide entities in `core/linqr`.** `LogicalPlan::mentions(FieldId)` currently packs referenced fields into a single `u64` mask, which limits O(1) tracking to 64 leaf columns. Widen or back field-reference tracking for entities with more than 64 leaves so `linqr-guard` never misses a high-index classified column.

## Consequences

- `linqr-rules` stays focused on rule composition, validation, and explanation structure; projects without regulated data pay nothing for governance.
- One `#[guard(..)]` declaration on an entity protects single-item explanations, collection queries, database pushdown gates, and future `linqr-wire` remote plans uniformly.
- Switching between external API redaction, support-desk partial masking, and auditor cleartext + audit logging is a contributor configuration choice on `Guard<Ctx>`, requiring no changes to entities, policies, or queries.
