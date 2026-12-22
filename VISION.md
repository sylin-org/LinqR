# Vision

## Thesis

LinqR makes the rules of a Rust application available as questions that
people and programs can ask. The developer defines what qualifies. A
caller chooses which answer it needs. The application decides what the
caller may see.

Consider [a ticket queue](README.md). A reviewer wants the tickets, a
dashboard wants the count, and a notification worker needs to know when
a ticket enters the queue. A proposed change can replace half the queue
without moving the count. With the rule available as a typed value, the
team can ask both which rows change today and whether the two definitions
could disagree on an unseen ticket.

A useful engine makes a question as easy to read, test and reuse as a
function. It must preserve the order of operations. Taking the ten newest
tickets and then looking for unassigned work can return fewer than ten
rows. Filtering first asks for the ten newest *unassigned* tickets.

The same care applies over time. Counting qualifying arrivals and counting
the current queue give different answers as soon as a ticket closes.
The source and the way a caller follows it are part of what the answer means.

[How it works today](docs/ARCHITECTURE.md) ·
[Architecture proposal and implementation roadmap](docs/ROADMAP.md)

## The role model is `serde`

`serde` separates a Rust type from the format that encodes it. LinqR separates
the meaning of a query from the source that answers it.

- A domain crate derives `Queryable` and writes queries, policies, guards,
  static filter proofs and standing-query routers using the fields of its own
  types. The default core depends directly on its own procedural macros.
- A database adapter uses `linqr-store` to connect a source through
  `Db<D>` and `Dataset<D, T>`. Stream adapters can implement the core
  execution contracts directly. Each specializes execution wherever it
  can preserve the required behavior.
- The [conformance kit](docs/PROVIDERS.md#conformance-matrix) checks database
  adapters against the reference behavior. Deliberately faulty implementations
  establish that the checks can detect a wrong answer.

## One rule, every place it runs

A filter can select rows from a vector, become a database predicate, test
one row, restrict a handle to a tenant or be compared with a replacement.
The filter stays in the domain crate. Each integration adds only the work
specific to that boundary.

- SQLx keeps the pool and the transaction. `linqr-sqlx` runs a question on
  either, or appends a compiled predicate to your own `QueryBuilder`.
- Cedar keeps the policy. `linqr-cedar` writes a filter as a `when` clause and
  lifts a supported partial authorization response into a filter the database can run.
- Garde keeps validation. `linqr-garde` calls a LinqR policy as a custom rule.
- A `Feed` folds arrivals into a running answer. `watch_on` asks again on a
  signal. `Router<T>` finds standing filters affected by an event.

## Give an application a query language

A console user can type a question. A tool can submit it as JSON. A Rust
caller can construct it directly. Each path uses the entity's own schema,
so a developer can expose selected data without writing a separate evaluator
for each client.

The [codec](adapters/linqr-codec/README.md) translates text to a wire
request and separates application clauses. The [wire adapter](adapters/linqr-wire/README.md)
binds the request to typed operations and enforces the supplied restrictions.
The application supplies identity, sources, grants and transport. It also
owns the meaning of any additional verbs.

A minimal adoption path matters. A developer who wants a predicate on a
slice should be able to stop there. Using a wire format, subscribing to a
feed or querying a database should add dependencies only where that work
takes place.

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

A plan also gives tools something concrete to inspect. They can compare
[filters](docs/QUERY.md#bind-and-compare-filters), [govern row and column access](docs/SCENARIOS.md#13-check-a-plan-before-sending-it-to-a-provider),
describe permitted queries with `linqr-wire` and [inspect a database plan](docs/PROVIDERS.md#inspect-a-run).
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
