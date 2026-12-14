# Vision

## Thesis

LinqR is a native query engine for Rust. Its job is to make a question about data
as easy to read, test and reuse as a function in your application.

Consider [the unassigned tickets](README.md). The rule fits on one line.
The team can check it on a vector, ask a database for the outstanding points
and follow that total as tickets arrive. When the team changes what “unassigned”
means, there should be one predicate to review.

A query is a typed, inspectable value. The engine gives each operation a precise
meaning and can execute the query directly on Rust collections. A database
adapter can translate the same question into SQL or a document pipeline.
A feed can update the answer as each row arrives.

The hard part is keeping the question intact. Taking the ten newest tickets
and then looking for unassigned work can return fewer than ten rows. Filtering
first asks for the ten newest *unassigned* tickets. A faster implementation
that switches those stages answers a different question.

## The role model is `serde`

`serde` separates a Rust type from the format that encodes it. LinqR separates
the meaning of a query from the source that answers it.

- A domain crate derives `Queryable` and writes queries, policies, guards,
  static filter proofs and standing-query routers using the fields of its own
  types. `linqr` depends only on its own procedural macros: no database driver,
  no async runtime and no serialization framework.
- An adapter uses `linqr-store` (or `linqr` directly for streams) to connect a
  source through the universal `Db<D>` and `Dataset<D, T>` handles. It can
  specialize execution wherever it can preserve the required behavior.
- The [conformance kit](docs/PROVIDERS.md#conformance-matrix) checks database
  adapters against the reference behavior. Deliberately faulty implementations
  establish that the checks can detect a wrong answer.

## One rule, every place it runs

LinqR started as a query language. A captured rule turned out to be useful
well beyond a query. It is a value that each part of a program can execute in
its own way. One filter can select rows from a vector, become a `WHERE` clause,
test a single row, confine a handle to one tenant's rows and be compared with
the rule that will replace it.

LinqR links those places. Established libraries keep the work they already do
well, and a bridge crate translates in each direction it can preserve.

- SQLx keeps the pool and the transaction. `linqr-sqlx` runs a question on
  either, or appends a compiled predicate to your own `QueryBuilder`.
- Cedar keeps the policy. `linqr-cedar` writes a filter as a `when` clause and
  lifts a partial authorization response into a filter the database can run.
- Garde keeps validation. `linqr-garde` calls a LinqR policy as a custom rule.
- A JSON request from a client or an agent becomes a typed plan in
  `linqr-wire`, limited to the columns a `Permit` allows.

A bridge refuses a condition it cannot translate with the same meaning.

The same question drives event-driven code. A `Feed` folds each arrival into a
running answer, `watch_on` asks again when a signal arrives and `Router<T>`
finds the standing queries an event affects. The program states its intent
once and reacts to it without plumbing written by hand.

## Core, store and adapters

The core (`linqr`) owns query composition, expression semantics, domain policies,
column/row guards (`Permit<T>`), formal filter verification, standing-query event
routing (`Router<T>`), unified lazy execution (`Exec`), pull cursors (`Rows`),
execution observation (`Monitor`) and in-memory execution.

The store tier (`linqr-store`) translates a logical plan or multi-relation join
DAG into a value-free `PhysicalTemplate` and separates the bound values for this
run. Relational adapters share `linqr_store::sql` (including index DDL advice).
Document adapters share `linqr_store::doc`. Neither adds a runtime dependency
outside the workspace. Each database adapter binds the request, executes it and
decodes the result. The database chooses indexes, access paths and join
algorithms. Stream sources use the core directly.

That division gives third-party adapters the same tools as the providers in
this repository with the fewest moving parts. See the [architecture](docs/ARCHITECTURE.md)
and [adapter guide](docs/ADAPTERS.md).

## Attention is the scarce resource

A reviewer should be able to spot a change in a business rule by reading the
query. This matters whether a person or a coding agent wrote it. Every extra
mapping, callback or temporary collection is another place to look for a mistake.

A plan also gives tools something concrete to inspect. They can formally compare
[filters](docs/QUERY.md#bind-and-compare-filters), [govern row and column access](docs/SCENARIOS.md#13-check-a-plan-before-sending-it-to-a-provider),
expose a Guard-filtered safe query plane (`linqr-wire`) and [inspect a database plan](docs/PROVIDERS.md#inspect-a-run).
A scoped or permitted handle applies its mandatory filter before caller stages.

## Prelude

**LinqR:Prelude** spans every release before `1.0.0`. Each verified release
gives us a baseline for evaluating the next change.

Compare the same question across versions. Is it easier to express? Does it
still compose with other operations and give the same results and errors
across sources? Measure the cost of compiling and running it. Removing a
second implementation of the same rule is progress even when the query
itself stays exactly the same.

Our goal for the move to `1.0.0` is a one-line change in `Cargo.toml` for
an application that uses only `linqr`. Applications that depend on adapters
update those versions alongside it. In both cases, the same Rust source
should compile and the same queries should produce the same results and errors.

## Principles

1. **Separate the query from the run.** A detached plan holds the query.
   Each `Exec` or `Rows` traversal supplies its data, scope and `Monitor`.
   A cursor owns its position. A live subscription remembers its last answer.
   The engine keeps no identity map or history of returned entities.
2. **One meaning.** Plain closures and `q!` supply operands and control flow.
   Core defines values, ordering and observable errors once. A source must
   preserve those semantics or report that it cannot execute the request.
   [ADR 0032](docs/adr/0032-semantic-authority.md) and [ADR 0033](docs/adr/0033-thin-adapters.md)
3. **Bind values separately.** Captured inputs become parameters. A cached
   database artifact describes the query shape. Each execution binds its own values.
4. **Make execution costs honest.** Preserve stage order and the work required
   by the requested result. A database adapter must never silently fetch rows
   to finish an unsupported operation on the client.
5. **Require evidence.** Check each database capability against the reference
   evaluator and prove that the test catches a deliberately broken adapter.
6. **Reuse mechanisms.** Give each responsibility one owner. When two features
   need the same behavior, share the implementation. `Rows` paging reads the
   same progress counters that `Monitor` reports.
7. **Break and rebuild throughout Prelude.** Backward compatibility carries no
   weight in design decisions. Replace a misaligned design across the workspace
   in one change. Update the callers, tests and documentation together. Remove
   obsolete paths and shims.
8. **One intent, one plan.** A shorthand earns its place when it names a common
   intent and expands to an ordinary query. Field, row and source spellings
   preserve the stage position, expression and bound values. They share evaluation,
   traversal, caching and subscriptions. Optimizing the underlying expression
   benefits every spelling. [ADR 0029](docs/adr/0029-canonical-predicates-and-filesystem-changes.md)
9. **Intent without scaffolding.** Every word a caller types should say
   something about the question. A query with no terminal returns its rows.
   A table answers without a borrow. A generated witness needs no type argument.
   A word the engine could have inferred is a defect to remove.

## Non-goals

- **Database internals.** LinqR optimizes its own execution and the requests it
  compiles. Each database owns its query optimizer, storage, indexes and transactions.
- **Entity lifecycle.** Applications own writes, migrations, change tracking,
  object relationships and lazy loading.
- **Replacing established libraries.** SQLx, Cedar, Garde, `notify` and your
  own stream types keep their roles. LinqR hands each one a question it can run.
- **Arbitrary code translation.** LinqR captures pure expressions over typed
  proxies. The [query reference](docs/QUERY.md#differences-between-the-frontends)
  describes the supported syntax. Raw SQL stays outside a LinqR plan.
- **Implicit wire trust.** `linqr` plans are in-process Rust values; boundary
  wire deserialization lives in `linqr-wire` behind explicit `Guard` and window caps.
