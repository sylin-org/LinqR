# ADR 0020: Headless artifact emission and selective inbound lifting

## Status

Accepted and implemented.

## Context

Production Rust services typically own their database pools, active transactions (`sqlx::Transaction`, `rusqlite::Transaction`, `mongodb::ClientSession`), HTTP request validators (`garde`, `validator`), and authorization engines (`cedar-policy`). Requiring a caller to hand connection lifecycle to a LinqR store handle blocks incremental adoption in brownfield codebases.

At the same time, database adapters in LinqR already separate value-free compilation (`PlanCompiler::compile(&PhysicalTemplate) -> Artifact`) from driver execution ([ADR 0005](0005-value-free-physical-template-and-domain-semantics.md), [ADR 0013](0013-an-agnostic-core.md)). That compiled artifact is nearly everything an external driver or validator needs.

A symmetric temptation is full bidirectional translation between LinqR and external SQL, ORM expression types (`diesel`), Datalog policies (`Rego`), or arbitrary validator closures. Those external languages have wider or incompatible semantics, including SQL's three-valued `NULL` logic, dialect collations, and unchecked arithmetic, which conflict with LinqR's two-valued, refusal-over-coercion guarantees.

## Decision

Treat `linqr::Plan<T>` as a high-semantic narrow waist: **emit outward broadly, and lift inward only from constrained declarative residuals.**

1. **Headless outbound emission for brownfield stacks.**
   - **Relational artifacts (`sqlx`, `rusqlite`, `tokio-postgres`):** Expose compiled SQL templates and scoped `WHERE` / `ORDER BY` / `LIMIT` fragments paired with ordered, typed parameter bind recipes. Bridge crates (such as `linqr-sqlx`) push fragments and bound values directly into `sqlx::QueryBuilder` (`push_bind`) for execution inside caller-owned transactions. Parameter values are never interpolated as SQL text.
   - **MongoDB artifacts:** Expose bound `Vec<bson::Document>` aggregation pipelines from `MongoArtifact` so callers can execute them on their own `mongodb::Collection` and `ClientSession`. Expose a pure filter's `$expr` / match document for optional use as a server-side MongoDB collection `validator`.
   - **DTO validator bridges (`garde`, `validator`):** Expose `Policy<T>` check adapters usable inside `#[garde(custom(...))]` and `validator` hooks so HTTP extractors run multi-field LinqR policies alongside syntactic format checks.
   - **Outbound policy conditions (`Cedar`):** Render supported single-entity predicates as Cedar `when` conditions for edge enforcement.

2. **Selective inbound lifting (`cedar-policy` residuals and declarative field bounds).**
   - **`linqr-cedar`:** Accept AWS `cedar-policy` Partial Evaluation residuals (where `principal` and `action` are resolved and `resource` is unknown) and lower supported attribute predicates into `Result<Plan<T>, CedarLiftRefusal>`. Unsupported residual operators return an explicit refusal rather than an approximation.
   - **Declarative bounds:** Lift pure declarative field constraints (numeric ranges, byte/character length bounds, string prefixes) into `Plan<T>`.

3. **Explicit inbound non-goals.**
   - Do not parse arbitrary SQL strings or `diesel` expression types into `Plan<T>`.
   - Do not lift general recursive `Rego` / Datalog programs or opaque Rust validation closures into `Plan<T>`.

## Consequences

- Existing `sqlx` and `mongodb` services can adopt `Plan<T>` and `Policy<T>` one query or endpoint at a time inside existing transactions, without replacing pools or migrations.
- `cedar-policy` users gain a conformance-tested database and collection pushdown path for partially evaluated resource residuals across SQLite, PostgreSQL, MongoDB, and `Vec`.
- Headless emitters share the exact `PhysicalTemplate` lowering and `PlanCompiler` tested by `linqr-conformance`; a caller that decodes rows outside LinqR's adapter decoders assumes responsibility for that final mapping unless using the bridge's row decoder.
- LinqR avoids maintaining SQL/Datalog parsers and preserves one exact meaning for every `Plan<T>`.
