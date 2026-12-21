# Roadmap

[LinqR:Prelude](../VISION.md#prelude) is the period before 1.0. The priority is
to keep a query's meaning intact when a developer changes the source, reuses a
plan or chooses a different terminal. These are open design questions. For
supported operations, see the [query reference](QUERY.md) and the
[provider matrix](PROVIDERS.md#conformance-matrix).

## Core

| Question | Evidence needed |
| --- | --- |
| Can a scoped, permitted or guarded handle be asked more than once without a borrow? | A table already is. A derived handle is a source by value, so reuse is written `(&tenant).query(..)`. Show that a borrowed form keeps the mandatory scope sealed ahead of stage 0 in every terminal, join input and relationship filter. |
| Can a detached plan bind through `query(&plan)`? | Ordinary closure parameters still infer. Binding after a projection preserves the output type, stage order, row ownership and early refusals. |
| How can capture stay cheap on small inputs? | Measure fresh and saved predicates over nullable fields and text alongside the [native loop](VERIFICATION.md#the-open-tickets-benchmark). A reused closure site must observe current values. |
| Which combinations of fields establish a unique order after projection and grouping? | Composite `#[linqr(key)]` establishes entity sort and `seek_after` uniqueness; extend proof coverage to projected and grouped shapes across consecutive pages with ties and missing values. |
| How should queries over group members and related rows compose? | Define per-group windows, residual join predicates and universal conditions. Cover missing matches, duplicate keys, empty groups and independent scopes on both inputs. |
| Which field types merit a portable representation? | For `Duration`, `SystemTime` and collection-valued fields, specify the representable range, precision, missing values and membership semantics. Include empty-list and nested quantifier cases. |
| Which collection queries can yield earlier? | Compare time to first row and retained memory for incremental traversal, owned sets and maps. Preserve the first observable error on short reads. |

## Adapters

- **Exact arithmetic.** Extend provider support for decimal division only when
  exact quotients, division by zero, inexact results and overflow remain distinct.
  Measure ordered reductions on large groups before choosing a different execution strategy.
- **Relational plans.** Compare index advice with actual query plans under
  repeated sorts, windows and declaration-ordered enums. Check when a mapped
  column should vary between two bindings of the same Rust entity.
- **Documents.** Measure index use for expressions and enum ordering. Exercise
  MongoDB replica sets, sharded clusters and non-default collations. Require a
  stable unique order before comparing paged results.
- **Validation.** Evaluate a bridge for the Rust `validator` crate. Keep the
  rule definition, severity and field paths in a single policy.

<a id="8-horizon"></a>
### Further directions

A vector database adapter could share dimensions, distance metrics and top-k
selection across Weaviate and PostgreSQL with `pgvector`. Specify whether filtering
happens before or after ranking and how an approximate result is identified.
A top-k result size cannot establish the size of the candidate set.

For analytical queries, evaluate Arrow, Parquet and DuckDB against the same
[adapter contract](ADAPTERS.md). Keep physical encoding and engine limits in the
adapter. An engine name alone establishes no query capability.

## Known verification gaps

| Area | Next check |
| --- | --- |
| Live databases | Extend the standalone server runs to additional server versions, deployment topologies and collations. |
| Resource limits | Vary group size, document width and connection budgets. Cancel reads while waiting for a connection or a refill. Confirm that a subsequent read succeeds. |
| Optimizations | Test proposed caches against updates and changed parameter bindings. Cross-run totals need an immutable snapshot or an explicit version contract. |
| Portability | Reuse the same datasets across modes. Compare values, ordering and the first observable error. A documented refusal is appropriate when an engine lacks a required operation. |

A new capability needs an independent expected result and a test that fails
when the provider deliberately changes that operation. See
[verification](VERIFICATION.md) for the release checks and
[architecture decisions](adr/README.md) for design rationale.
