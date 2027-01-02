# Architecture decisions

Each record states one decision, the problem behind it and what it cost. A
record is written when the decision is made and keeps the names of that moment:
crates, traits and test files in an older record may since have been renamed,
merged or removed. A later record can refine or supersede an earlier one. The
table lists the relations that the records state themselves.

For current calls, use the [quicksheet](../QUICKSHEET.md) or the
[query reference](../QUERY.md). See the [migration table](../ROADMAP.md#m124--one-predicate-vocabulary)
for named conditions, frozen rules and file patterns.

For the design as it stands, read [the architecture](../ARCHITECTURE.md). Where
a record and the code disagree, the code and the architecture document are right.

| Record | Decision | Relation |
| --- | --- | --- |
| [0001](0001-stateless-set-intent-and-workspace-firewall.md) | Stateless set intent and the workspace firewall |  |
| [0002](0002-return-type-polymorphic-dual-frontend.md) | Two frontends selected by the closure's return type |  |
| [0003](0003-ordered-stage-algebra-and-stable-sort-precedence.md) | Ordered stage algebra and stable sort precedence |  |
| [0004](0004-container-inference-and-explicit-scalar-terminals.md) | Container inference and explicit scalar terminals |  |
| [0005](0005-value-free-physical-template-and-domain-semantics.md) | Value-free physical template and domain semantics |  |
| [0006](0006-non-vacuous-tck-and-multi-oracle-verification.md) | Non-vacuous conformance kit and multi-oracle verification |  |
| [0007](0007-typed-ir-native-collections-and-mongodb-lowering.md) | Typed expression nodes, standard collections as sources, and MongoDB lowering |  |
| [0008](0008-one-derive-entity-declaration.md) | An entity is declared with one derive |  |
| [0009](0009-core-and-adapters.md) | Core and adapters are separate tiers |  |
| [0010](0010-groups-as-values.md) | A group is a value |  |
| [0011](0011-column-types.md) | Column types and their meaning |  |
| [0012](0012-storage-names-belong-to-adapters.md) | Storage concerns are declared by whoever handles them |  |
| [0013](0013-an-agnostic-core.md) | An agnostic core, a storage tier, and adapters that own their engine |  |
| [0014](0014-prepared-collection-queries.md) | Prepare collection queries and reuse saved plans |  |
| [0015](0015-deferred-inner-joins.md) | Attach relationships to deferred inner-join inputs |  |
| [0016](0016-checked-sum-execution.md) | Preserve checked sums at the source |  |
| [0017](0017-observing-query-execution.md) | Observe query execution with source-reported cardinalities |  |
| [0018](0018-pull-pages-from-one-execution.md) | Pull pages from one execution | Its interrupted-pull decision is superseded by 0046. |
| [0019](0019-composable-business-rules-and-domain-vocabulary.md) | Composable business-rule validation and domain vocabulary (`linqr-rules`) |  |
| [0020](0020-headless-artifact-emission-and-selective-inbound-lifting.md) | Headless artifact emission and selective inbound lifting |  |
| [0021](0021-satellite-substrates-over-the-public-plan-ir.md) | Satellite substrates over the public plan IR | Partly implemented. The columnar adapters remain open. |
| [0022](0022-contributor-driven-data-guard.md) | Contributor-driven restricted-data governance (`linqr-guard`) |  |
| [0023](0023-unified-column-protocol-and-single-pass-rule-lowering.md) | Unified column protocol and single-pass rule lowering | Its static capture budget is superseded by 0040. |
| [0024](0024-typed-predicates-demand-pruning-and-flow-execution.md) | Typed predicates, demand pruning, and unified item-flow execution |  |
| [0025](0025-structured-relational-chunks-and-checked-sql-execution.md) | Structured relational chunks, dual-dialect SQLx, and checked SQLite arithmetic |  |
| [0026](0026-unified-aggregates-and-group-pushdown.md) | Unified aggregates and server-side group pushdown |  |
| [0027](0027-ring-topology-joins-and-domain-primitives.md) | Ring-shaped storage topologies, core stream joins, and business-rule primitives |  |
| [0028](0028-semantic-reliability.md) | Semantic reliability and ownership by capability |  |
| [0029](0029-canonical-predicates-and-filesystem-changes.md) | One intent, one plan | Its initial delivery option is superseded by 0034. |
| [0030](0030-execution-confidence.md) | Execution confidence |  |
| [0031](0031-observable-query-semantics.md) | Observable query semantics |  |
| [0032](0032-semantic-authority.md) | Semantic authority and provider adherence |  |
| [0033](0033-thin-adapters.md) | Thin capture adapters and checked output placement |  |
| [0034](0034-execution-relative-observation.md) | Complete questions and execution-relative observation | Supersedes part of 0029. |
| [0035](0035-reusable-predicates.md) | Reuse the expression model for parameters, relationships and proofs |  |
| [0036](0036-single-source-query-semantics.md) | Single-source query semantics |  |
| [0037](0037-semantic-ownership.md) | Preserve intent through binding and share evaluation requirements | Its requirement to finish one filter before the next is superseded by 0038. |
| [0038](0038-demand-and-completion.md) | Row demand and completion | Supersedes part of 0037. |
| [0039](0039-composition-and-observation.md) | Composition and observation | Its ambiguous flag binding rule is superseded by 0040. |
| [0040](0040-ordered-flag-reads.md) | Observe native Boolean reads at the proxy | Supersedes parts of 0023 and 0039. |
| [0041](0041-single-expression-capture.md) | Keep a single expression inline until a consumer needs its tree |  |
| [0042](0042-ownership-and-required-work.md) | Preserve ownership and required work across composition |  |
| [0043](0043-minimalist-ddd-topology-and-unified-execution.md) | Minimalist DDD Topology, Unified Execution, and Verifiable Query Plane |  |
| [0044](0044-query-execution-ownership.md) | What a saved question owns |  |
| [0045](0045-suspended-sqlite-readers.md) | SQLite readers yield between batches |  |
| [0046](0046-question-binding-run.md) | Questions, bindings and runs | Refines 0044. Supersedes part of 0018. |
| [0047](0047-flat-bindings.md) | One checked binding per source | Refines 0046. |
| [0048](0048-binding-demands-and-presentation.md) | Boundary governance, demand retention and presentation | Refines 0047. |
| [0049](0049-expression-ownership.md) | Expression ownership across query stages and execution | Refines 0046 and 0048. |
| [0050](0050-terminal-demand.md) | Terminal demand and expression ownership | Refines 0046 and 0049. |
| [0051](0051-composing-questions.md) | Composing questions before preparation | Refines 0050. |
| [0052](0052-capture-inputs-and-measures.md) | Capture inputs and aggregate slots | Refines 0051. |
| [0053](0053-expression-and-result-boundaries.md) | Expression types, cursor keys and provider capabilities | Refines 0048 and 0050. |
| [0054](0054-movable-future-handles.md) | Sources own pinning | Refines 0045. |
| [0055](0055-prelude-consolidation-composite-keys-and-explicit-seams.md) | Prelude consolidation: composite keys, zero-copy storage boundaries, schema verification, analytical wire, and explicit seams | Refines 0008, 0013, 0043, and 0046. |
| [0056](0056-reusable-handles-federated-streaming-columnar-parquet-and-vector-search.md) | Reusable boundary handles, streaming federated seams, pure-Rust Parquet, and exact vector search | Refines 0008, 0013, 0035, 0043, 0048, and 0055. |
| [0057](0057-complete-wire-validation-and-keyed-snapshot-reconciliation.md) | Complete wire request validation, reusable answers, and keyed snapshot reconciliation | Refines 0046, 0048, 0054, and 0056. |
| [0058](0058-incremental-keyed-cdc-and-sealed-router-subscriptions.md) | Incremental keyed CDC reconciliation and sealed router subscriptions | Refines 0048 and 0057. |
| [0059](0059-explicit-time-sliding-windows-and-replay.md) | Explicit-time sliding windows and replay equivalence | Refines 0046 and 0057. |
| [0060](0060-sustained-streams-and-managed-history.md) | Sustained conditions and managed history | |
| [0061](0061-reusing-bound-selections.md) | Reusing a bound selection across reads | Refines 0048 and 0051. |
| [0062](0062-awaiting-and-refining-bound-queries.md) | Awaiting and refining bound queries | Refines 0046 and 0061. |
| [0063](0063-key-requests-and-ordered-lookups.md) | Key requests and ordered lookups | Refines 0055 and 0061. |
