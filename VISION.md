# Vision

## Thesis

LinqR turns application rules into typed queries that people and programs can inspect and run. The application controls what each caller can see.

How many tickets are still open? `tickets.query(|t| t.open).count()?`
is the whole answer. Name the condition when someone needs it again.
Save the count when you need to ask more than one source. Follow it
when someone needs to know that the answer changed.

[**Rules, Questions and Answers**](docs/SCENARIOS.md#rules-questions-and-answers)
describe the same [ticket queue](README.md) from three angles.

- **Rule** · An open ticket with at least eight points qualifies.
- **Question** · How many tickets qualify?
- **Answer** · A collection gives you a number now. A watched table gives you the first count and each new total.

A ticket can enter the queue as another leaves. The count stays the same.
A reviewer who needs to see that swap can ask which tickets changed using
the same rule. A developer can also compare two rules and look for a ticket
on which they disagree, even if that ticket has never appeared in the queue.

Queries should be as straightforward to read, test, and reuse as ordinary functions, and they must keep operations in the order written. Taking the ten newest tickets and then filtering for unassigned ones can return fewer than ten rows; filtering first returns the ten newest unassigned tickets.

The same distinction holds over time. Counting matching arrivals and counting the current queue diverge as soon as a ticket closes, so the source and how a caller follows it are part of what an answer means.

[How it works today](docs/ARCHITECTURE.md) ·
[Architecture proposal and implementation roadmap](docs/ROADMAP.md)

## What should a new source inherit?

**Make LinqR the smallest reusable implementation of what a query means,
what work an answer requires, and how that answer can be observed.**

Consider the rule “an open ticket whose trimmed title starts with `urgent`”.
An existence check can stop at the first match. A count needs every match
but no titles in its output. A list may need to own the titles it returns.
A subscription must distinguish a change to the visible answer from an edit
to a hidden field. The application should only have to state the rule once.

The [native reader](storage/linqr-store/tests/native_input.rs) exercises the
first three answers. [Following a permitted queue](examples/review_queue/examples/follow.rs)
shows how one selection handles a baseline, incoming tickets and a gap in
the change log.

| Decision | Who has the facts? |
| --- | --- |
| What qualifies, in what order, with which observable errors? | The typed logical model and core evaluator |
| Which fields, rows and operations does this answer require? | The terminal and the shared plan for its execution path |
| Which operations can run at the source, and what remains? | The compiler family and adapter, using the source's capabilities and current bindings |
| How is a value represented and how long can it be borrowed? | The reader that owns the native buffer, snapshot or connection |
| What constitutes a change? | The observation chosen by the caller, with state local to the subscription |
| Who can ask, which reads are available and what do they cost? | The host, which supplies authority, limits and acquisition policy |

These are responsibilities. Several can belong to the same function.
A source that supplies a snapshot and a field reader should inherit the
portable work of selection, ordering, projection and aggregation. A database
that can execute the whole query should be free to do so.

## Following `serde`'s split

`serde` separates a Rust type from the format that encodes it. LinqR separates the meaning of a query from the source that executes it:

- A domain crate derives `Queryable` and writes queries, policies, guards, static filter proofs, and standing-query routers against its own struct fields. With default features, the core depends only on its procedural macro crate.
- Database adapters build on `linqr-store`, connecting through `Db<D>` and `Dataset<D, T>`. Stream adapters can implement the core execution traits directly. Each adapter pushes down whatever work its engine can execute without changing the semantics.
- The [conformance kit](docs/PROVIDERS.md#conformance-matrix) checks database adapters against the reference evaluator, using deliberately broken implementations to verify that the test suite catches wrong answers.

## One rule across boundaries

A filter can select rows from a `Vec`, compile to a database predicate, test a single row, scope a handle to a tenant, or be diffed against a replacement. The filter stays in the domain crate while each integration handles only its own boundary:

- SQLx keeps the pool and transaction; `linqr-sqlx` runs a query on either or binds a rule with `query.push_filter(&rule)?`. The SQLx builder determines the dialect and parameter positions.
- Cedar keeps the policy; `linqr-cedar` writes a filter as a `when` clause and lifts a supported partial authorization response into a filter the database can run.
- Garde keeps validation; `linqr-garde` invokes a LinqR policy as a custom rule.
- `Feed` folds arrivals into a running answer, `follow` re-queries on a signal, and `Router<T>` finds standing filters affected by an event.

## Exposing a query syntax

Whether a query comes from a console user typing text, a tool sending JSON, or Rust code building a plan directly, it runs against the entity's schema. That lets an application expose read access without writing a separate evaluator for each client.

The [codec](adapters/linqr-codec/README.md) parses a command into a request. Custom verbs require explicit handling by the application. The [wire adapter](adapters/linqr-wire/README.md) uses one permit and budget to describe the tool and compile the question. The source answers through `ask`, applying any further restrictions before reading. A transport receives the presented answer and can encode it again without querying the source.

Adoption stays incremental: a crate that only wants a filter on a slice stops at `linqr`, and wire formats, stream feeds, or database adapters add dependencies only where they are used.

## Core, store, and adapters

`linqr` owns query composition, expression semantics, domain policies, column and row guards (`Permit<'_, T>`), formal filter verification, standing-query routing (`Router<T>`), terminal execution, pull cursors (`Rows`), execution observation (`Monitor`), and in-memory evaluation.

`linqr-store` lowers a logical plan or multi-relation join DAG into a value-free `PhysicalTemplate` and separates the bound values for each run. Relational adapters share `linqr_store::sql` (including index DDL advice) and document adapters share `linqr_store::doc`, with no runtime dependencies outside the workspace. A driver can execute a whole query in its database or supply native candidates through `InputDriver`. A candidate can lend its fields to the shared evaluator while its own read guard, batch or JSON point stays alive. Stream sources talk to `linqr` directly.

A local join changes where the work runs. Name every participating source
and the transfer limit once with `locally((&orders, &tiers), 500)`. The same
relationship still describes a match. Each input enforces its own scope and
the sources determine whether the caller awaits the answer.

Third-party adapters get the same lowering and conformance tools as the in-repo providers. See the [architecture](docs/ARCHITECTURE.md) and [adapter guide](docs/ADAPTERS.md).

## Readability and inspection

A reviewer, human or automated, should be able to spot a business-rule change by reading the query. Extra wrapper mappings, callbacks, and temporary collections create places for bugs to hide.

Because queries are data structures, tools can inspect them before execution: compare [rules](docs/QUERY.md#bind-and-compare-rules), [govern row and column access](docs/SCENARIOS.md#13-check-a-plan-before-sending-it-to-a-provider), describe permitted queries with `linqr-wire`, and [inspect a database plan](docs/PROVIDERS.md#inspect-a-run). A scoped or permitted handle always prepends its mandatory filter ahead of caller stages.

## Prelude

LinqR:Prelude covers every release before `1.0.0`. The [public query API](docs/QUICKSHEET.md)
is the working baseline. Keep everyday calls stable while we use them in
applications. Revisit a name or signature when a real task exposes a
problem with meaning, correctness or cost. [Pin the revision](docs/COMPATIBILITY.md#upgrading)
when adopting a pre-1.0 build.

We evaluate changes by running the same queries across versions: whether they are simpler to express, keep composing cleanly, return identical results and errors across sources, and stay fast to compile and run. Removing a duplicate implementation of a rule counts as progress even if the query syntax itself stays the same.

For `1.0.0`, an application that depends only on `linqr` should be able to upgrade with a one-line change in `Cargo.toml` (and applications using adapters by bumping those versions alongside it), with existing Rust code compiling and producing the same results and errors.

## Principles

1. **Separate the query from the run.** A detached plan holds only the query, while each execution or `Rows` traversal supplies its data, scope, and `Monitor`. Cursors own their position and live subscriptions track their last answer, leaving the engine with no identity map or history of returned entities.
2. **One meaning.** Plain closures and `q!` both produce the same core expressions. Core defines values, ordering, and observable errors once, and every source must either preserve those semantics or refuse the request. See [ADR 0032](docs/adr/0032-semantic-authority.md) and [ADR 0033](docs/adr/0033-thin-adapters.md).
3. **Bind values separately.** Captured inputs travel as parameters. Cached database artifacts describe query shape, and each execution binds its own values.
4. **Keep execution costs honest.** Stage order and the work needed for the requested terminal stay explicit. A database adapter never silently pulls rows to finish an unsupported operation on the client.
5. **Require evidence.** Every database capability is checked against the reference evaluator, and each test proves it catches a deliberately broken adapter.
6. **Reuse mechanisms.** Give each responsibility one owner and share the implementation when two features need the same behavior. For example, `Rows` paging reads the same progress counters that `Monitor` reports.
7. **Break and rebuild throughout Prelude.** Backward compatibility carries no weight before `1.0.0`. Replace misaligned designs across the workspace in one change, updating callers, tests, and docs together and deleting old shims.
8. **One intent, one plan.** A shorthand belongs in the API when it names a common intent and expands to an ordinary query. Field, row, and source spellings preserve stage position, expression, and bound values, so they share evaluation, traversal, caching, subscriptions, and optimizations. See [ADR 0029](docs/adr/0029-canonical-predicates-and-filesystem-changes.md).
9. **Start with the business requirement.** The simplest expression of a business requirement should be the most natural way to write it in LinqR. Each additional concept must earn its place through an additional requirement. A new reader should be able to reconstruct the request from the code alone. Keep choices that change authority, completeness, ownership, timing or cost visible.

## When to stop generalizing

- **Preserve the native representation until the answer requires a change.**
  A join can retain row positions, a count can consume multiplicities, and a
  comparison can read a slice. Own a value when it must outlive its source.
  A portable expression model does not require a universal runtime row.
- **Delete a duplicate decision before adding an interface.** Identify the
  existing consumers, the facts they share and a case that would distinguish
  their semantics. Keep separate decisions where the answers differ.
- **Make execution inspectable.** An explanation should follow the same
  choices as execution. Distinguish work proposed before a read from work
  observed during it. Preserve mandatory scopes, redaction and explicit
  refusals through every optimization.
- **Leave authority and operational policy with the host.** A subscription
  can reconcile either snapshots or changes. Only the host knows which
  acquisition is authorized, available and affordable.

Judge the result by implementing another source. Count the portable rules
it has to repeat, the work a caller must do to use it, and the work the
source actually performs. A smaller adapter that merely moves its special
cases into core fails this test.

## Non-goals

- Database internals: LinqR optimizes its own execution and compiled requests, while each database owns its query planner, storage, indexes, and transactions.
- Entity lifecycle: applications own writes, migrations, change tracking, object relationships, and lazy loading.
- Replacing existing libraries: SQLx, Cedar, Garde, `notify`, and custom stream types keep their roles; LinqR gives each one a query it can run.
- Arbitrary code translation: LinqR captures pure expressions over typed proxies (see the [query reference](docs/QUERY.md#differences-between-the-frontends) for supported syntax). Raw SQL stays outside a LinqR plan.
- Implicit wire trust: `linqr` plans are in-process Rust values; untrusted wire deserialization belongs in `linqr-wire` behind explicit `Guard` rules and window caps.
