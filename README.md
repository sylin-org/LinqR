# LinqR

Language-integrated set queries for Rust.

Write a query over plain Rust structs. Run it on a collection, send it to SQLite,
PostgreSQL or MongoDB, or [follow its answer as rows arrive](#follow-a-changing-answer).
The same typed plan describes the work. Each source chooses how to execute it.

```rust
# use linqr::prelude::*;
# #[derive(Queryable)] struct Ticket { id: i64, open: bool, points: i64 }
# #[tokio::main(flavor = "current_thread")]
# async fn main() -> anyhow::Result<()> {
# let tickets = vec![Ticket { id: 1, open: true, points: 8 }, Ticket { id: 2, open: false, points: 5 }];
# let db = linqr_sqlite::SqliteDatabase::open_in_memory()?;
# let table = db.create_table(&tickets)?;
let points = Ticket::plan().query(|t| t.open).sum(|t| t.points);

let local = tickets.run(&points)?;
let stored = table.run(&points).await?;
# assert_eq!((local, stored), (8, 8));
# Ok(())
# }
```

For a one-off total, write `tickets.query(|t| t.open).sum(|t| t.points)?`.
[Save a question](#ask-the-same-question-anywhere) when several sources or
subscribers need the same answer.

LinqR reads sets and returns values. Your application owns the schema, transactions and
entity lifecycle. Use `table_named` for an existing SQL table. Reserve `create_table` and
`create_table_named` for disposable fixtures. The PostgreSQL helpers **drop and recreate**
the named table.

LinqR is pre-1.0. Use a local path or pin a Git revision. See the
[compatibility policy](docs/COMPATIBILITY.md) and the [standalone example](examples/tickets/src/main.rs).
The [rebate example](examples/eligibility/) runs one policy at intake, on a live feed and
inside a caller-owned SQLx transaction.
Choose either the [MIT License](LICENSE-MIT) or the [Apache License 2.0](LICENSE-APACHE).

```sh
cargo run --locked --manifest-path examples/tickets/Cargo.toml
cargo run --locked --manifest-path examples/tickets/Cargo.toml --features sqlite
```

Look up a query in the [operator cheat sheet](docs/QUICKSHEET.md), follow the
[worked scenarios](docs/SCENARIOS.md), or use the [database adapter manual](docs/ADAPTERS.md) to integrate an engine.

A query that uses two collections can be saved without keeping either collection alive.

```rust
# use linqr::prelude::*;
# #[derive(Queryable)] struct Ticket { id: i64, open: bool }
# #[derive(Queryable)] struct Assignment { ticket_id: i64 }
# let tickets = vec![Ticket { id: 1, open: true }, Ticket { id: 2, open: true }];
# let assignments = vec![Assignment { ticket_id: 1 }];
let unassigned = tickets.query(|t| t.open)
    .without(assignments.on(|t, a| t.id == a.ticket_id))
    .plan();

let any = unassigned.bind((&tickets, &assignments)).exists()?;
# assert!(any);
# Ok::<(), linqr::EvalError>(())
```

`unassigned.describe()` includes both inputs with values redacted. Bind the same plan to
a compatible pair of async database handles and finish with `.exists().await?`. Each handle
retains its own scope. See [semantic reliability](docs/adr/0028-semantic-reliability.md).

## Core, storage and adapters

The repository has three tiers, each depending only on the ones before it.

**Core** (`core/`) is LinqR, and it is only about intent: declaring entities, both query
frontends, the plan, what a plan means, and running it over standard Rust collections. It knows
nothing about storage. A crate that never touches a database uses all of it.

| Crate | Use it in | Depends on |
| --- | --- | --- |
| `linqr` | every crate that declares or queries entities (optional `uuid`, `chrono`, `time`, `rust_decimal` features) | `linqr-macros` only (default) |
| `linqr-macros` | nowhere directly; `linqr` re-exports it | `syn`, `quote`, `proc-macro2` |
| `linqr-fixture` | the workspace's own tests | `linqr` |

**Storage** (`storage/`) translates intent for engines. Everything that exists because a plan is
to be run somewhere else is here, and nothing here names a particular engine.

| Crate | What it is | Depends on |
| --- | --- | --- |
| `linqr-storage` | lowering single- and multi-relation plans to a value-free physical template, the adapter contract, `ArtifactCache`, and `StorageError` | `linqr` |
| `linqr-conformance` | the 36-capability + 14-mutant kit that certifies whether an adapter is correct; an adapter's `[dev-dependencies]` | `linqr`, `linqr-storage` |
| `linqr-relational` | relational topology ring: table and column naming, `#[relational(..)]`, dialect-aware `SqlChunk` compilation (including `INNER JOIN`, `EXISTS`, `DISTINCT`, `GROUP BY`, `Decimal`), and `BindRecipe` parameter encoding | `linqr`, `linqr-storage` |
| `linqr-document` | document topology ring: dotted paths, two-valued null guards, enum ranking, `$lookup` joins and semi-joins, `$group`, distinct `$group`, checked `Decimal` / integer folds, and shared `ArtifactCache<DocPipeline>` | `linqr`, `linqr-storage` |

**Rules and governance** (`rules/`, `guard/`) sit beside storage as peer crates over `linqr` alone:
domain vocabulary, row and batch validation with structured explanations, and contributor-driven
checks and value veiling for restricted columns.

| Crate | What it is | Depends on |
| --- | --- | --- |
| `linqr-rules` | `#[rules]` domain methods, shared-arena `Policy<T>` (`merge`), `Validate<T>`, `triage`, `audit_slice` / `audit_async`, `explain`, `compliant_filter` / `violating_filter` | `linqr`, `linqr-rules-macros` |
| `linqr-guard` | `#[guard(..)]` column classifications, `Guard<Ctx, T>` (including multi-relation `Guard::join`), `GuardDemand`, `Guarded<S, Ctx, T>` (including in-flow `AggregateSource`), `GuardContributor<Ctx>`, value veiling presenter | `linqr`, `linqr-guard-macros` |

**Adapters** (`adapters/`) connect LinqR to a database, a live source, or an external validation or
authorization stack. Each database adapter owns its storage mapping and command execution. The
stream adapter polls a caller-supplied feed.

| Crate | Engine / Target | Depends on | Standing |
| --- | --- | --- | --- |
| `linqr-sqlite` | SQLite | `linqr-storage`, `linqr-relational`, `rusqlite` (bundled) | certified (35/36 capabilities + 14 mutants); `SqliteDatabase` multi-table joins and semi-joins, checked `i64` and `Decimal` UDFs, watched cursors, summaries, headless SQL and `WHERE` fragments |
| `linqr-sqlx` | live PostgreSQL (`PgDatabase`) plus headless `sqlx::QueryBuilder<Sqlite>` and `QueryBuilder<Postgres>` | `linqr`, `linqr-storage`, `linqr-relational`, `sqlx` | certified against live PostgreSQL 17 (34/36 capabilities + 14 mutants); native `NUMERIC` `Decimal`, multi-table joins, semi-joins, watched streams, pagers, and zero-`rusqlite` `QueryBuilder` chunk binding |
| `linqr-mongodb` | MongoDB | `linqr-storage`, `linqr-document`, `mongodb` (BSON through `mongodb::bson`) | certified against standalone `mongod` 9.0.2 (32/36 capabilities + 14 mutants); native BSON `Decimal128`, 100% sync `MongoCollection`/`MongoDatabase` and native async `AsyncMongoCollection`/`AsyncMongoDatabase`, `$lookup` joins, `$expr` validators |
| `linqr-jsondoc` | an in-process JSON document interpreter | `linqr-storage`, `linqr-document`, `serde_json` | certified (35/36 capabilities + 14 mutants); `JsonDocDatabase` multi-collection reference engine sharing `linqr-document`'s `ArtifactCache<DocPipeline>`, not a store to deploy |
| `linqr-verify` | proofs and counterexamples for filters | `linqr` | [satisfiability, containment and changes](docs/QUICKSHEET.md#verify-a-filter) |
| `linqr-stream` | any `Stream<Item = T>` of queryable rows | `linqr`, `futures-core`, `futures-util`, optional `tokio` | container, count, existence, cardinality, single-pass $O(1)$ checked `i64`/`u64`/`f64`/`Decimal` `sum` and `summarize`, watched, and micro-batch `paging` execution in arrival order (zero-poll refusal of sorts, `group_by`, `distinct`, and joins) |
| `linqr-fs` | filesystem metadata and live changes | `linqr`, `linqr-stream`, `linqr-storage`, `notify`, `tokio` | [query descendants and follow changes](docs/SCENARIOS.md#16-which-rust-files-change) through the same predicate, watchers and pagers |
| `linqr-garde` | `garde` struct validation (Rust 1.87+) | `linqr`, `linqr-rules`, `garde` | maps `Policy<T>` structural `&ColumnDef` clause metadata (including `Decimal` and `.contains(..)`) onto `garde::Report` field paths |
| `linqr-cedar` | `cedar-policy` (Rust 1.89+) | `linqr`, `cedar-policy` | emits Cedar `when` clauses and lifts partial-evaluation residuals into `Filter<T>` (booleans, signed/unsigned ints, strings including `.contains(..)`, unit enums, `is_in`, and `has`-guarded `Option<T>`) |

```toml
# A domain crate: entities, query specifications, in-memory execution. Core only.
[dependencies]
linqr = "0.1"

# A persistence crate adds the adapters it needs.
[dependencies]
linqr = "0.1"
linqr-sqlite = "0.1"
linqr-mongodb = "0.1"

# An adapter crate builds on the storage layer and certifies itself in its tests.
[dependencies]
linqr-storage = "0.1"
[dev-dependencies]
linqr-conformance = "0.1"
```

## Declaring entities

One derive, on structs and on unit enums alike. Nothing else is required: no `Clone`, no
`serde`, no attribute for a nested struct, and nothing about storage.

```rust
use linqr::prelude::*;

#[derive(Queryable)]
enum Priority { Low, Medium, High, Critical }

#[derive(Queryable)]
struct Audit { updated_at: i64, priority: Priority, reviewer: Option<String> }

#[derive(Queryable)]
struct Ticket { id: u64, tenant_id: u64, title: String, open: bool, points: i64, meta: Audit }

assert_eq!(Ticket::schema().entity, "Ticket");
assert_eq!(Ticket::schema().columns.len(), 8); // `meta` contributes its three columns
```

- A field is a column when its type is one of the column types below, or `Option` of one.
- A field named `id` is the unique key.
- A field whose type derives `Queryable` is one column if it is an enum, and a nested value whose
  columns are inlined if it is a struct: `meta_priority` in SQLite, `{"meta": {"priority": ..}}`
  in documents.
- Enums compare in declaration order on every engine.

An entity says nothing about where it is stored. Table, collection and column names are chosen
by the adapter. Relational adapters use the type name in snake case, plural (`WorkItem` is
`work_items`) and a nested field's path joined with `_`; the MongoDB adapter is given its
collection when it connects.

Where a name has to be written beside the type, the attribute belongs to whoever reads it. For
relational adapters that is `linqr-relational`:

```rust
use linqr::prelude::*;
use linqr_relational::relational;

#[relational(table = "people")]
#[derive(Queryable)]
struct Person {
    id: u64,
    #[relational(column = "full_name")]
    name: String,
}

assert_eq!(linqr_relational::table_name(Person::schema()), "people");
```

The attribute goes above the derive. It changes nothing about the type or its queries; an
adapter that is not relational ignores it.

Two overrides exist for the cases the defaults do not cover:
`#[linqr(key)]` on a key that is not called `id`, and `#[linqr(val)]` on a rarely queried `bool`
or enum field (see the frontend table below).

Ordinary derives are added when your own code needs them, as for any Rust type. The tour below
puts `Clone, Copy` on its enum because its closures use a priority by value
(`.order_by(|t| t.meta.priority)`); `==` on an enum inside an unadorned closure needs `PartialEq`.
`q!` needs neither.

### Column types

| Rust type | Meaning | Compare | Notes |
| --- | --- | --- | --- |
| `bool` | | `==` | |
| `i8` `i16` `i32` `i64`, `u8` `u16` `u32` `u64` | integer | `==` `<` | `i64` also has `+ - * /`; a `u64` above `i64::MAX` is refused by SQLite and MongoDB |
| `f64`, `f32` | float | `==` `<` | NaN and the infinities are refused; `-0.0` equals `0.0`; no arithmetic yet |
| `Decimal` | exact base-10 fixed-point (96-bit, scale 0..=28) | `==` `<` | `linqr::Decimal`; checked `+ - * /`, `sum`, `min`, `max`, `avg`, and `group_by` keys |
| `String`, `char` | text | `==` | sorts in code point order; `String` has `starts_with`, `contains`, `len`, `chars().count()` and Unicode whitespace `trim` |
| `Vec<u8>` | byte string | `==` | sorts byte-wise, a prefix first |
| `Timestamp` | an instant, to the microsecond, UTC | `==` `<` | `linqr::Timestamp` |
| `Date` | a calendar day | `==` `<` | `linqr::Date` |
| `Uuid` | 16 bytes | `==` `<` | `linqr::Uuid`; sorts as its bytes |
| a `#[derive(Queryable)]` enum | one of its variants | `==` `<` | declaration order |

Every type sorts, groups, deduplicates via `.distinct()`, and projects, and each is a column on its
own or inside `Option`. `Decimal`, `Timestamp`, `Date` and `Uuid` are small value types defined by
`linqr`, because the standard library has no portable form for them; by default `linqr` depends on
no decimal, date or UUID crate. Enabling the optional `rust_decimal`, `uuid`, `chrono`, or `time`
Cargo features on `linqr` implements the column protocol directly for `rust_decimal::Decimal`,
`uuid::Uuid`, `chrono::DateTime<Utc>`, `chrono::NaiveDate`, `time::OffsetDateTime`, and `time::Date`
(refusing sub-microsecond instants through fallible encoding rather than truncating). User-defined
newtypes that implement `ColumnType` and `Field` work in `#[derive(Queryable)]` without macro
changes. `usize`, `isize`, `i128` and `u128` are not column types.

## Starting with a vector

Call `.to_vec()?` to collect matching rows. A query on a borrowed collection yields references
to whole rows. A projection such as `.select(|t| t.points)` yields computed values.

```rust
use linqr::prelude::*;

#[derive(Queryable)]
struct Ticket { open: bool, points: i64 }

fn open_points(tickets: &[Ticket]) -> Result<i64, EvalError> {
    let open_tickets = tickets.query(|t| t.open).to_vec()?;
    open_tickets.sum(|t| t.points)
}

let tickets = vec![Ticket { open: true, points: 5 }, Ticket { open: false, points: 9 }];
assert_eq!(open_points(&tickets)?, 5);
# Ok::<(), EvalError>(())
```

Use `.collect_into()?` to choose a destination, such as `Vec<Ticket>` to copy matching rows.
With `tickets.into_source()`, the result moves the matching tickets. Inside a function marked
`#[linqr::queries]`, `let open: Result<Vec<_>, _> = tickets.query(|t| t.open);` also runs the query
and returns its result.

Collection terminals return `Result`, including `.count()`, `.exists()` and `.first()`. When the
only result you need is the total, `tickets.query(|t| t.open).sum(|t| t.points)?` filters and
sums in one pass.

## Ask the same question anywhere

A **plan** describes which rows to use. A **question** adds the answer you want.
Save a count, existence check, cardinality test, measure or summary without
retaining the source. Each execution supplies its own scope and callbacks.

```rust
use linqr::prelude::*;

#[derive(Queryable)]
struct Ticket { open: bool, points: i64 }

let tickets = vec![Ticket { open: true, points: 8 }];
let open = Ticket::plan().query(|t| t.open);
let summary = open.summarize(|g| (g.count(), g.sum(|t| t.points)));

assert_eq!(tickets.run(&summary)?, (1, 8));
tickets.observe(&summary).on_each(|(n, total)| println!("{n} open, {total} points")).run()?;
# Ok::<_, linqr::EvalError>(())
```

`table.observe(&summary).on_each(show).await?` delivers the same single answer
on an async table. On a source with inspection, `table.explain(&summary).await?`
asks the engine how it would compute the summary. A bounded question such as
`is_unique()` carries its final count limit into inspection.

### Follow a changing answer

A subscription remembers its own last answer. The first successful answer
counts, even when it is `0`, `false` or `None`. Equal consecutive answers are
silent. An error ends the subscription. Dropping it releases the reader.

```rust
# use linqr::prelude::*;
use futures_util::{stream, TryStreamExt};
use linqr_stream::Feed;
# #[derive(Queryable)] struct Ticket { open: bool, points: i64 }
# #[tokio::main(flavor = "current_thread")]
# async fn main() -> anyhow::Result<()> {
let points = Ticket::plan().query(|t| t.open).sum(|t| t.points);
let rows = stream::iter([0, 8, 0, 3].map(|points| Ticket { open: true, points }));
let mut answers = Feed::new(rows).changes(&points);

assert_eq!(answers.try_next().await?, Some(0));
assert_eq!(answers.try_collect::<Vec<_>>().await?, [8, 11]);
# Ok(())
# }
```

| Source | How it delivers changes |
| --- | --- |
| `Feed::new(rows).changes(&points)` | Fold each selected arrival once. An idle feed waits. An empty finite feed supplies the aggregate on exhaustion. |
| `table.changes_on(&points, signals)` | Read once and refresh after each signal. Register the signal source before the initial read. |
| `table.changes(&points)` | With the `linqr-stream` feature `polling`, an async handle refreshes on a one-second Tokio timer. A synchronous handle answers once. |

Import `linqr_stream::Observe` for the two table methods. Snapshot reads can
miss changes between reads. The application owns rendering, transport and
reconnection. The [SQLite example](integration/examples/live_total.rs) renders
the first answer as HTML and formats later answers as server-sent events from
[the same subscription](docs/SCENARIOS.md#19-render-a-total-and-follow-updates).

```sh
cargo run --locked -p linqr-integration --example live_total
```

## Files and live changes

Use `linqr_fs::prelude::*`. The query `fs.files("src").matching("**/*.rs")` selects Rust
files anywhere under `src`. Call `.sum(|f| f.size).await?` for their total bytes or
`.changes().take(10).all().await?` for ten changes to that selection.
Existing matches enter this subscription as `Added` and count toward the limit.
An ordinary `.watch()`
observes a run and completes when its input does. See the [filesystem quicksheet](docs/QUICKSHEET.md#query-files-and-follow-changes).

## Inspecting a run

`plan.describe()` explains intent locally. On SQLite, PostgreSQL and asynchronous
MongoDB handles, `let evidence = ranked.explain().await?;` asks the engine to plan
the row query. The same `ranked` query remains available. Look for index access,
scans and sorts. `evidence.cache_hit` refers to the compiled LinqR artifact.
Scopes and parameters go through the ordinary row path. The report omits predicate
values, command text and rejected alternatives. Logical window sizes remain visible.

Use `ranked.on_finish(|run| println!("{:?}", run.elapsed)).all().await?` to measure
delivery. This optional callback receives the final progress, time to open and time
to first row on success. It adds no query. See the [ranked search](docs/SCENARIOS.md#17-will-this-ranked-search-use-an-index).

## Watching results

`.on_each()` receives each result in query order, after filtering, windows and projection.
`.on_start()` receives the facts for this execution. `.on_percent()` receives integer
percentages only when the source has an exact total for the quantity being measured. Multiple
tap callbacks compose in registration order, and a tapped query can either finish for its
progress report (`.run()?` or `.await?`) or collect the rows (`.to_vec()?` for synchronous
queries, `.all().await?` or `.one().await?` for async queries). The watcher pre-allocates when
`RunFacts::output_total` is known.

```rust
use linqr::prelude::*;

#[derive(Queryable)]
struct Sample { active: bool, score: i64 }

let samples = vec![
    Sample { active: false, score: 10 },
    Sample { active: true, score: 80 },
    Sample { active: true, score: 95 },
];
let mut scores = Vec::new();
let progress = samples.query(|s| s.active)
    .select(|s| s.score)
    .on_start(|facts| assert_eq!(facts.input_total, Some(3)))
    .on_each(|score| scores.push(score))
    .on_percent(|p| println!("{p}%"))
    .run()?;
assert_eq!(scores, [80, 95]);
assert_eq!((progress.seen, progress.yielded), (Some(3), 2));
# Ok::<(), EvalError>(())
```

| Source | Start the watch | Facts at startup |
| --- | --- | --- |
| Vec | `.run()?` | Exact input length. A projection, sort or window can also preserve a known output count. |
| `linqr_mongodb::AsyncMongoCollection<T>` | `.await?` | An ordinary cursor exposes results with an unknown total. `.with_exact_output_total()` requests the exact post-query count in the same aggregation. `.with_batch_size(size)` records the requested fetch size. |
| `linqr_sqlite::AsyncSqliteDb<T>` / `SqliteTable<T>` | `.await?` | An ordinary watch reports an unknown total. `.with_exact_output_total()` obtains the total from the same SQL statement. SQLite steps through the cursor on a Tokio blocking worker. |
| `linqr_sqlx::AsyncPgTable<T>` | `.await?` | Streams rows from a live `sqlx::PgPool` cursor. `.with_exact_output_total()` attaches `COUNT(*) OVER ()` in the same SQL statement. |
| `linqr_stream::Feed::new(stream)` | `.await?` | An open stream counts arrivals and yielded rows. Its total stays unknown, including after a `take`. |

An exact **output** total measures rows delivered. Otherwise an exact **input** total measures
rows examined. Known runs announce 0 at startup, then each new observed integer percentage.
A successful empty run with a known zero total announces 100 at completion. A short-circuiting
query can finish having examined only part of its input. Completion and percentage are separate.

Callbacks run inline and can borrow local state for the duration of the watch. MongoDB's
exact-total option requires MongoDB 5.0 or later and makes the server finish counting before
the first result reaches the caller. [Examples with a shared plan](docs/SCENARIOS.md#7-how-do-i-watch-open-tickets-as-they-arrive)

The MongoDB exact-count option processes the result set on the server before delivering its
first row. The default watch requests no count. A feed releases its upstream stream when the
window closes or the future is dropped. Callbacks execute inline and can borrow local state.
[Adapter contract](docs/ADAPTERS.md#watching-rows-from-a-cursor) · [Watcher semantics](docs/adr/0017-observing-query-execution.md)

## Tour

The program below is compiled and run by `cargo test --workspace` (it is the doctest of the
`integration` crate), so every call in it matches the current API.

```rust
use linqr::prelude::*;
use linqr_jsondoc::{AsyncJsonDocDb, JsonDocStore};
use linqr_sqlite::{AsyncSqliteDb, SqliteStore};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;

#[derive(Queryable, Clone, Copy)]
enum Priority { Low, Medium, High, Critical }

#[derive(Queryable)]
struct Audit { updated_at: i64, priority: Priority, reviewer: Option<String> }

#[derive(Queryable)]
struct Ticket { id: u64, tenant_id: u64, title: String, open: bool, points: i64, meta: Audit }

// A named projection. Its fields can be used in a subsequent query.
#[derive(Projection)]
struct Summary { id: u64, priority: Priority, weight: i64 }

fn ticket(id: u64, tenant_id: u64, title: &str, open: bool, points: i64, priority: Priority) -> Ticket {
    let meta = Audit { updated_at: 100 * id as i64, priority, reviewer: None };
    Ticket { id, tenant_id, title: title.into(), open, points, meta }
}

fn seed() -> Vec<Ticket> {
    vec![
        ticket(1, 42, "rotate keys", true, 5, Priority::Medium),
        ticket(2, 42, "fix login", true, 8, Priority::Critical),
        ticket(3, 42, "update docs", false, 1, Priority::Low),
        ticket(4, 42, "patch cache", true, 3, Priority::High),
        ticket(5, 99, "other tenant", true, 13, Priority::Critical),
    ]
}

fn ids<'a>(rows: impl IntoIterator<Item = &'a Ticket>) -> Vec<u64> {
    rows.into_iter().map(|t| t.id).collect()
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let tickets = seed();
    let min = 4;

    // --- Two frontends, the same methods -------------------------------------------------------
    // An unadorned closure: plain Rust, full completion and rustfmt. `q!`: the same body, captured
    // in a single run. Captured values (`min`) become bound parameters in both.
    let by_closure: Vec<&Ticket> = tickets.query(|t| t.open && t.points >= min).to_vec()?;
    let by_macro: Vec<&Ticket> = tickets.query(q!(|t| t.open && t.points >= min)).to_vec()?;
    assert_eq!(ids(by_closure), [1, 2, 5]);
    assert_eq!(ids(by_macro), [1, 2, 5]);

    // A detached, reusable specification names its entity; no proxy type appears.
    let urgent = q!(Ticket => |t| t.meta.priority >= Priority::High);
    let urgent_open: Vec<&Ticket> = tickets.query(&urgent).query(|t| t.open).to_vec()?;
    assert_eq!(ids(urgent_open), [2, 4, 5]);

    // --- Ordering ------------------------------------------------------------------------------
    // `.order_by` is a stable sort of the stream it receives: the latest call is the primary key
    // and earlier calls break its ties. A tuple lists keys primary first.
    let stacked: Vec<&Ticket> = tickets.order_by(|t| t.id).order_by(|t| (t.meta.priority, SortDir::Desc)).to_vec()?;
    let composite: Vec<&Ticket> = tickets.order_by(|t| ((t.meta.priority, SortDir::Desc), t.id)).to_vec()?;
    assert_eq!(ids(stacked), [2, 5, 4, 1, 3]);
    assert_eq!(ids(composite), [2, 5, 4, 1, 3]);

    // Stages run in the order written: the two cheapest tickets, then the open ones among them.
    let cheap_then_open: Vec<&Ticket> = tickets.order_by(|t| t.points).take(2).query(|t| t.open).to_vec()?;
    assert_eq!(ids(cheap_then_open), [4]);

    // --- Destinations --------------------------------------------------------------------------
    // The container is chosen by the destination type. A borrowed collection can hand back
    // references into itself (no row is copied) or owned rows. Row counts and existence checks
    // are different queries, so they are spelled out.
    let top: Option<&Ticket> = tickets.order_by(|t| (t.points, SortDir::Desc)).first()?;
    let owned: Vec<Ticket> = tickets.query(|t| !t.open).collect_into()?;
    let titles: HashMap<u64, String> = tickets.query(|t| !t.open).select(|t| (t.id, t.title)).collect_into()?;
    let points: BTreeMap<u64, i64> = tickets.query(|t| !t.open).select(|t| (t.id, t.points)).collect_into()?;
    let weights: Vec<i64> = tickets.order_by(|t| t.id).select(q!(|t| if t.open { t.points * 2 } else { 0 })).to_vec()?;
    assert_eq!(top.map(|t| t.id), Some(5));
    assert_eq!(ids(&owned), [3]);
    assert_eq!(titles, HashMap::from([(3, "update docs".to_string())]));
    assert_eq!(points, BTreeMap::from([(3, 1)]));
    assert_eq!(weights, [10, 16, 0, 6, 26]);
    assert_eq!(tickets.query(|t| t.open).count()?, 4);
    assert!(!tickets.query(|t| t.points > 100).exists()?);

    // Ask for the total directly, or iterate matching rows in order.
    let total = tickets.query(|t| t.open).sum(|t| t.points)?;
    assert_eq!(total, 29);
    let mut seen = Vec::new();
    for s in tickets
        .query(|t| t.tenant_id == 42 && t.open)
        .order_by(|t| t.id)
        .select(q!(|t| Summary { id: t.id, priority: t.meta.priority, weight: t.points * 2 }))
        .to_vec()?
    {
        seen.push(s);
    }
    assert!(seen[1].id == 2 && seen[1].weight == 16 && matches!(seen[1].priority, Priority::Critical));

    // --- Standard collections ------------------------------------------------------------------
    // Arrays, `VecDeque`, sets and maps are sources too; a map is queried through its values.
    let by_id: HashMap<u64, Ticket> = seed().into_iter().map(|t| (t.id, t)).collect();
    let critical: Vec<&Ticket> =
        by_id.query(|t| matches!(t.meta.priority, Priority::Critical)).order_by(|t| t.id).to_vec()?;
    assert_eq!(ids(critical), [2, 5]);

    // Bind the same detached plan to each source. The destination requests the rows.
    let backlog: Plan<Ticket> =
        Ticket::plan().query(|t| t.open).order_by(|t| ((t.meta.priority, SortDir::Desc), t.id)).take(3);
    let from_vec: Vec<&Ticket> = tickets.apply(&backlog).to_vec()?;
    let from_map: Vec<&Ticket> = by_id.apply(&backlog).to_vec()?;
    let queue: VecDeque<u64> = tickets.apply(&backlog).select(|t| t.id).collect_into()?;
    assert_eq!(ids(from_vec), [2, 5, 4]);
    assert_eq!(ids(from_map), [2, 5, 4]);
    assert_eq!(queue, [2, 5, 4]);

    // In-place filtering returns how many rows it removed. An owned source moves the surviving
    // rows into the result.
    let mut working = seed();
    assert_eq!(working.retain_query(|t| t.open)?, 1);
    let large: Vec<Ticket> = working.into_source().query(|t| t.points >= 8).to_vec()?;
    assert_eq!(ids(&large), [2, 5]);

    // --- The same query on three engines -------------------------------------------------------
    let sqlite = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&tickets)?));
    let docs = AsyncJsonDocDb::new(Arc::new(JsonDocStore::new(&tickets)?));

    let in_memory: Vec<&Ticket> = tickets
        .query(|t| t.open && t.meta.reviewer.is_none())
        .order_by(|t| ((t.meta.priority, SortDir::Desc), t.id))
        .skip(1)
        .to_vec()?;
    let from_sqlite: Vec<Ticket> = sqlite
        .query(|t| t.open && t.meta.reviewer.is_none())
        .order_by(|t| ((t.meta.priority, SortDir::Desc), t.id))
        .skip(1)
        .await?;
    let from_docs: Vec<Ticket> = docs
        .query(|t| t.open && t.meta.reviewer.is_none())
        .order_by(|t| ((t.meta.priority, SortDir::Desc), t.id))
        .skip(1)
        .await?;
    assert_eq!(ids(in_memory), [5, 4, 1]);
    assert_eq!(ids(&from_sqlite), [5, 4, 1]);
    assert_eq!(ids(&from_docs), [5, 4, 1]);
    assert_eq!(sqlite.query(|t| t.open).count().await?, 4);
    assert!(docs.query(q!(|t| t.meta.priority == Priority::Low)).exists().await?);
    let backlog_in_sqlite: Vec<Ticket> = sqlite.apply(&backlog).await?;
    assert_eq!(ids(&backlog_in_sqlite), [2, 5, 4]);

    // --- Row-level scoping ---------------------------------------------------------------------
    // A scoped handle holds a mandatory filter that is applied before the caller's first stage.
    // Nothing built on the handle can read it, drop it or widen it.
    let tenant = sqlite.scoped(|t| t.tenant_id == 42);
    let widened: Vec<Ticket> = tenant.query(|t| t.points > 100).or(|_| true).order_by(|t| t.id).await?;
    let first_two: Vec<Ticket> = tenant.order_by(|t| (t.points, SortDir::Desc)).take(2).await?;
    assert_eq!(ids(&widened), [1, 2, 3, 4]);
    assert_eq!(ids(&first_two), [2, 1]);
    assert_eq!(docs.scoped(|t| t.tenant_id == 99).query(|_| true).count().await?, 1);
    Ok(())
}
```

### Grouping

`group_by` partitions rows by one or more key expressions. On in-memory collections a group can
retain its member rows (`Groups<K, _>` or `g.rows()`). When `.select(|g| ..)` folds each group into
keys and scalar measures (`g.key`, `g.count()`, `g.sum(..)`, `g.min(..)`, `g.max(..)`, `g.avg(..)`)
in a tuple or `#[derive(Projection)]` struct, the grouping lowers into the plan itself (`LogicalStage::Group`)
and executes server-side on SQLite, `linqr-sqlx` (SQLite and PostgreSQL), MongoDB, and the JSON
document engine, supporting post-group `.query`, `.order_by`, `.skip`, `.take`, `.watch`, and
`.paging`. Unbounded `Feed` streams refuse `group_by` upfront with `FeedError::UnsupportedGroup`
before polling upstream.

```rust
use linqr::prelude::*;
use std::collections::BTreeMap;

#[derive(Queryable)]
enum Priority { Low, High }

#[derive(Queryable)]
struct Ticket { id: u64, tenant_id: u64, open: bool, points: i64, priority: Priority }

fn ticket(id: u64, tenant_id: u64, open: bool, points: i64, priority: Priority) -> Ticket {
    Ticket { id, tenant_id, open, points, priority }
}

let tickets = vec![
    ticket(1, 42, true, 5, Priority::Low),
    ticket(2, 42, true, 8, Priority::High),
    ticket(3, 99, false, 1, Priority::Low),
    ticket(4, 42, false, 3, Priority::High),
];

// Groups with their members. Groups come in order of first appearance, members in the
// stream's order, and nothing is copied: the members are references into `tickets`.
let by_tenant: Groups<u64, &Ticket> = tickets.group_by(|t| t.tenant_id).collect_into()?;
assert_eq!(by_tenant.keys().copied().collect::<Vec<_>>(), [42, 99]);
for (tenant, members) in &by_tenant {
    assert!(members.iter().all(|t| t.tenant_id == *tenant));
}

// A group is a slice, and a key with no group is an empty one.
assert_eq!(by_tenant.get(&42).len(), 3);
assert!(by_tenant.get(&7).is_empty());

// A group is also a source: query it like any collection.
let open: Vec<&Ticket> = by_tenant.get(&42).query(|t| t.open).order_by(|t| (t.points, SortDir::Desc)).to_vec()?;
assert_eq!(open.iter().map(|t| t.id).collect::<Vec<_>>(), [2, 1]);

// The key needs no `Eq`, `Hash` or `Ord`: here it is a bare enum.
let by_priority: Groups<Priority, &Ticket> = tickets.group_by(q!(|t| t.priority)).collect_into()?;
assert_eq!(by_priority.get(&Priority::High).len(), 2);

// A projection folds each group into one row. No member list is built unless `g.rows()` asks.
let totals: BTreeMap<u64, (u64, i64)> = tickets
    .query(|t| t.points > 1)
    .group_by(|t| t.tenant_id)
    .select(|g| (g.key, (g.count(), g.sum(|t| t.points))))
    .collect_into()?;
assert_eq!(totals, BTreeMap::from([(42, (3, 16))]));

let busiest = tickets.group_by(|t| t.tenant_id)
    .select(|g| (g.key, g.count()))
    .order_by(|r| (r.1.desc(), r.0))
    .first()?;
assert_eq!(busiest, Some((42, 3)));
# Ok::<(), EvalError>(())
```

Group and whole-query measures (`sum`, `min`, `max`, `avg`, and multi-measure `summarize`) accept
either frontend and execute across collections, `Feed`, SQLite, MongoDB, and `JsonDocStore` through
`AggregateSource`. `sum` skips nulls and yields zero for empty or all-null inputs. `avg`, `min` and
`max` yield `None` in those cases, and enum extremes follow Rust declaration order on every engine.
Integer averages use a widened total before floating conversion. Floating and decimal averages
return approximate `f64` values. Checked group keys and measures consume the group input even
when a later filter, window or count discards the result. To exclude invalid input from an
aggregate, filter **before** grouping. The same rule applies to checked `distinct` keys.
For a source that also implements Rust's `Ord`, `Aggregates::min(&numbers, |n| *n)` and
`Aggregates::max(&numbers, |n| *n)` disambiguate the source methods. On a query, use
`.min(..)` or `.max(..)` directly. Standard in-memory
containers work as destinations too: `HashMap<K, Vec<&T>>`, `BTreeMap<K, Vec<&T>>`,
`Vec<(K, Vec<&T>)>`, or a `for` loop over the groups returned by `.to_vec()?`.

### MongoDB

The same calls on a MongoDB collection. `MongoCollection` and `MongoDatabase` execute 100%
synchronously (`?`), while `AsyncMongoCollection` and `AsyncMongoDatabase` execute every terminal
asynchronously (`.await?`). This block is compiled by the test run; `adapters/linqr-mongodb/tests/live.rs`
runs the provider against a server.

```rust,no_run
use linqr::prelude::*;
use linqr_mongodb::MongoCollection;

#[derive(Queryable)]
struct Ticket { id: u64, tenant_id: u64, title: String, open: bool, points: i64, assignee: Option<String> }

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let tickets = MongoCollection::<Ticket>::connect("mongodb://127.0.0.1:27017", "app", "tickets")?;

    // The scope becomes the pipeline's first `$match`; the caller's stages follow in order.
    let tenant = tickets.scoped(|t| t.tenant_id == 42);
    let urgent: Vec<Ticket> = tenant
        .query(|t| t.open && t.assignee != Some("bot") && t.title.contains("fix"))
        .order_by(|t| ((t.points, SortDir::Desc), t.id))
        .take(10)
        .to_vec()?;
    let points = tenant.query(|t| t.open).sum(|t| t.points)?;
    let open = tenant.query(|t| t.open).count()?;
    println!("{} of {open} open tickets are urgent, with {points} points across all open tickets", urgent.len());
    Ok(())
}
```

Each terminal sends one aggregation command compiled through `linqr-document`. The server applies
the tenant scope, filters and windows and returns the rows or scalar. Empty input and all-null
inputs total zero. Signed integer sums check each running total in query order. Unsigned inputs can
only increase the total, so one decimal accumulator and a final range check suffice. `Decimal`
values bind as native BSON `Decimal128` with 96-bit scale-28 range checks. Floating-point sums and
selectors with checked arithmetic use an ordered server-side fold to preserve rounding and the first
arithmetic error.

### Projected joins, relationship filters, and `distinct` across topologies

Inner equijoins (`.join(rhs.on(..))`), semi-joins (`.with(..)` / `.without(..)`), and `.distinct()`
share one query language across Rust collections, `SqliteDatabase`, `PgDatabase` (PostgreSQL),
`JsonDocDatabase`, and `MongoDatabase` / `AsyncMongoDatabase`. After `.join(..)`, calling
`.select(|a, b| ..)` projects a stream of rows that composes directly into `.query`, `.order_by`,
`.distinct`, `.group_by`, `.summarize`, `.watch`, and `.paging`. On borrowed slices, `.pairs()?` yields
zero-copy `Vec<(&A, &B)>` references.

```rust
# use linqr::prelude::*;
# use linqr::Decimal;
# use std::str::FromStr;
# #[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq)]
# enum Status { Paid, Pending }
# #[derive(Queryable)]
# struct Order { id: i64, region: String, status: Status }
# #[derive(Queryable)]
# struct OrderItem { order_id: i64, qty: Decimal, unit_price: Decimal }
# let dec = |s: &str| Decimal::from_str(s).unwrap();
# let orders = vec![
#     Order { id: 1, region: "NA".into(), status: Status::Paid },
#     Order { id: 2, region: "NA".into(), status: Status::Pending },
#     Order { id: 3, region: "EU".into(), status: Status::Paid },
# ];
# let items = vec![
#     OrderItem { order_id: 1, qty: dec("2"), unit_price: dec("10.50") },
#     OrderItem { order_id: 1, qty: dec("3"), unit_price: dec("5.00") },
#     OrderItem { order_id: 2, qty: dec("1"), unit_price: dec("100.00") },
# ];
let large = orders
    .with(items.having(|g| g.at_least(2)).on(|o, i| o.id == i.order_id))
    .select(|o| o.id)
    .to_vec()?;
assert_eq!(large, [1]);

let regions: Vec<String> = orders
    .with((&items).on(|o, i| o.id == i.order_id))
    .select(|o| o.region)
    .distinct()
    .order_by(|r| *r)
    .to_vec()?;
assert_eq!(regions, ["NA"]);

let by_region: Vec<(String, u64, Decimal)> = orders
    .query(|o| o.status == Status::Paid)
    .join((&items).on(|o, i| o.id == i.order_id))
    .select(|o, i| (o.region, i.qty * i.unit_price))
    .group_by(|r| r.0)
    .select(|g| (g.key, g.count(), g.sum(|r| r.1)))
    .order_by(|r| r.0)
    .to_vec()?;
assert_eq!(by_region, [("NA".into(), 2, dec("36.00"))]);
# Ok::<(), linqr::EvalError>(())
```

`having` tests each nonempty group of related rows. A qualifying order appears
once per original occurrence, even if several items match. Use `g.every(|i| ...)`
to require all matching items to pass, or `g.sum(|i| i.qty).above(limit)` for
a checked threshold. An order with no items has no group and passes `without`.
[More relationship examples](docs/SCENARIOS.md#20-which-orders-have-enough-qualifying-items)

To run the same multi-relation query on SQLite, PostgreSQL, or MongoDB, obtain the input handles
from one database binding (`SqliteDatabase`, `PgDatabase`, `MongoDatabase`, or
`AsyncMongoDatabase`). Each side's mandatory `.scoped(..)` filter and pre-join stages apply before
matching, and cross-database handle combinations are refused before touching the engine. A direct
joined `.sum(..)` uses `.await?` on SQLite, PostgreSQL, and async MongoDB. Collections,
`JsonDocDatabase`, and sync MongoDB return the result directly with `?`.

### What the tour shows

- **Entities are plain structs.** `#[derive(Queryable)]` supports the column types listed above,
  `Option<_>` of them, unit enums and one level of nested value struct, both of which derive
  `Queryable` themselves.
- **Two frontends, one API.** `.query`, `.order_by` and `.select` each take a closure. An
  unadorned closure returns `bool`, sort keys or a projection made of proxy fields and is captured
  by running it once per branch combination. `q!(|p| ..)` is rewritten at compile time and runs
  once. Both produce the same plan. `q!(Entity => |p| ..)` builds a specification that can be
  stored and reused; `ProxyOf<Entity>` names the closure argument in a helper function's signature.
- **Stable ordering.** `.order_by(a).order_by(b)` sorts by `b`, then `a`. There is no `.then_by()`.
  Sort tuples hold up to three keys. `t.priority.desc()` orders an enum in descending declaration order.
- **Optional filters.** `tickets.when_some(minimum, |t, min| t.points >= min)` adds the filter
  when `minimum` holds a value. `None` leaves all rows eligible.
- **Stages are ordered.** `take(2).query(f)` and `query(f).take(2)` are different queries, and
  every engine honors the difference.
- **Sources.** `&[T]`, `&Vec<T>`, `&[T; N]`, `&VecDeque<T>`, `&HashSet<T>`, `&BTreeSet<T>`, the
  values of `&HashMap<K, T>` and `&BTreeMap<K, T>`, owned `Vec<T>` / `VecDeque<T>` through
  `.into_source()`, and provider handles. Hash-based collections have no order of their own, so
  a window over one needs an `order_by` that ends in the unique key to select the same rows
  every time; `Plan::has_nondeterministic_window` reports the case.
- **Destinations.** `.collect_into()?` collects into a typed `Vec`, `VecDeque`, `Option`, `HashSet`,
  `BTreeSet`, `HashMap` or `BTreeMap`. In-memory and synchronous provider terminals return a
  `Result`. Async providers use `.await?`. For a `for` loop, collect rows with `.to_vec()?`.
- **Borrowing.** A query over a borrowed collection that has no projection can be collected as
  `Vec<&T>`, `VecDeque<&T>`, `Option<&T>`, `HashSet<&T>` or `BTreeSet<&T>` without cloning a row.
  Asking for owned rows copies each surviving row once, column by column (no `Clone` impl is
  used); an owned source moves them. `.first()?` returns one element of the same type as
  `.to_vec()?`. A `Vec<&T>` remains a query source over `T`.
- **Plans and typed filters are values.** `Entity::plan()` builds a detached `Plan<T>`;
  `Entity::filter(|p| ..)` builds a compile-time filter-only `Filter<T>` (`Plan<T, T, Predicate>`)
  whose `.not()` and `.or_plan(&other)` operations are infallible and which widens seamlessly into
  `WholeRow` or `Projected` when `.order_by`, `.skip`, `.take`, or `.select` is appended. Use
  `.apply(&plan)` to bind either to a collection, stream feed, or provider handle.
- **In-place filtering.** `retain_query` on `Vec`, `VecDeque` and `HashSet` keeps the rows a
  predicate accepts and returns the number removed.
- **Projections.** A scalar, a tuple of up to six columns, or a `#[derive(Projection)]` struct
  can feed another filter, sort or projection. Use `|n| *n >= 30` on numbers, `|r| r.1.desc()`
  on pairs and `|r| r.points` on named rows. Write `q!(|t| Summary { .. })` for a named literal,
  or use `SummaryProj { .. }` in an unadorned closure. Named projection fields are column
  handles. Up to six directly declared boolean fields can also use native conditionals, as on entities.
- **Scoping.** `.scoped(|p| ..)` and `.scoped_filter(&filter)` seal a mandatory filter ahead of
  stage 0 on any source — standard collections (`Scoped<S>`), `Feed`, `AsyncSqliteDb`,
  `AsyncJsonDocDb`, `MongoCollection`, and `AsyncMongoCollection`.

### Differences between the frontends

| | Unadorned closure | `q!` |
| --- | --- | --- |
| How it is captured | run once per branch combination of the entity's `bool`/enum fields, plus replays for data-dependent branches; sort keys and projections that turn out not to branch skip the decision diagram | rewritten at compile time, run once |
| Control flow | any pure Rust | `&&` `||` `!`, comparisons, arithmetic, `if`/`else`, `match` on unit enums and literals, `let`, calls to helper functions |
| Multiplying two `i64` or `Decimal` columns | `\|r\| r.unit_price * r.quantity` | `q!(\|r\| r.unit_price * r.quantity)` |
| Literal in one branch of a computed value | needs `.into()` in direct closures (both branches must have one Rust type); works as written inside `#[rules]` methods | as written |
| Closure body side effects | may run repeatedly. Detected drift returns `CaptureError::ReplayDrift` | observed once; captured expressions are evaluated eagerly |
| Enum values | `match` and `matches!` as written; `==` needs `PartialEq` on the enum; `.asc()` and `.desc()` borrow the enum, using it by value needs `Copy` | as written, no trait needed |
| Joined bindings | Flat closures for `.join`, `.query`, `.select`, and `.sum` | Single-source closures, including pre-join input stages and post-join stages after `.select(\|a, b\| ..)` |
| Entity size limit | plain capture supports at most 64 combinations of native `bool` and enum fields. `#[linqr::queries]` lowers supported predicates and direct measure selectors in one pass | no concolic state budget |
| Rebinding values | capture a closure with the current values | `q!(Ticket => \|t, min: i64\| t.points >= min)` captures once and returns a callable filter factory |
| Membership | `p.price.is_in(&values)` on a symbolic column | same, including native Boolean and enum columns |
| String lengths | `p.name.len()` in UTF-8 bytes, `p.name.chars().count()` in Unicode scalar values | same |

Use `tickets.query(&is_urgent)` for a named callable such as
`let is_urgent = q!(Ticket => |t| t.points >= 8);`. For a saved predicate,
`let urgent = Ticket::filter(|t| t.points >= 8);` captures the plan once and
`tickets.apply(&urgent)` reuses it. The compiler infers `t` from the callable signature.

A query whose capture exceeds its budget returns `EvalError::Capture` when executed.
`Ticket::try_filter` and `try_query` also allow an immediate check. Keep closures pure
and terminating. For dynamic keyword searches use
`tickets.query(|t| t.title.contains_at_least(terms, 2))` with a borrowed list of terms.
It counts each input substring once if present. Empty strings match, and repeated inputs
contribute separately. The [capture budgets](docs/ARCHITECTURE.md#2-capture) still apply.

Inside a `#[linqr::queries]` function, a source with an explicit type such as
`tickets: &Vec<Ticket>` can use a direct field reader for `tickets.query(|t| t.open)`,
`tickets.query(|t| t.points < limit)` and `.sum(|t| t.points)`. Each invocation binds
the current `limit`. An opaque source or expression keeps the ordinary closure behavior.
`q!` also recognizes these shapes when the source type is inferred.

A predicate can compare fields on the same row. For example, two `i64` or `Decimal` fields support
`lines.query(|l| l.shipped >= l.ordered)`. A selector such as
`.sum(|l| l.unit_price * l.quantity)` checks both the product and the
running total. A joined selector can also combine fields from separate bindings.
[Projected joins](#projected-joins-relationship-filters-and-distinct-across-topologies)

## Bind and compare filters

Use typed arguments when the values vary and the expression stays the same.
Each call returns an independent filter. With `linqr_verify::Verify` you can
also ask how the accepted rows differ without opening a source.

```rust
use linqr::prelude::*;
use linqr_verify::{Proof, Verify};

#[derive(Queryable)]
struct Ticket { open: bool, points: i64 }

let backlog = q!(Ticket => |t, min: i64| t.open && t.points >= min);
let urgent = backlog(8);
let critical = backlog(13);

assert_eq!(critical.is_subset_of(&urgent), Proof::Proven);
assert!(matches!(urgent.is_subset_of(&critical), Proof::Counterexample(_)));
```

`urgent.compare(&critical)` reports a witness for each nonempty difference.
An open ticket worth eight points, for example, leaves the selection.
The verifier handles boolean combinations, null tests and direct comparisons
of boolean or integer columns with constants. Unsupported expressions and
searches above 65,536 combinations yield `Unknown`. Witnesses contain actual
field values, so treat them as potentially sensitive.

## Domain rules and guarded plans

Domain code can put plain Rust methods on an entity in a `#[linqr_rules::rules]` impl.
Single-pass AST lowering lets the same body (including multi-branch `if` / `match` literals)
run on real `&T` rows, in an unadorned query closure, and in `q!`. A `Policy<T>` interns
named required and advisory rules into one shared expression arena, supports `Policy::merge`,
validates owned batches, explains all failed clauses with human-formatted values and
structural `&ColumnDef` paths, and audits in-memory or async database/stream sources via
`audit_slice` / `audit_async` or `policy.violating_filter()`.

`linqr-guard` is a separate dependency. `Guard<Ctx>` checks a plan's filter, sort, and
projection column usages against the terminal's `GuardDemand` (`Rows` vs `ScalarAggregate`),
wraps any source in a flow-enforced `Guarded<S, Ctx>` (`source.guarded(&guard, &ctx)`), and
supplies a contributor-driven `ScalarPresenter` for logs and rule explanations.

For caller-owned connections, `linqr-relational` compiles plans into dialect-aware SQL chunks,
`linqr-sqlx` binds them directly into `sqlx::QueryBuilder<Sqlite>` or
`sqlx::QueryBuilder<Postgres>` without `rusqlite`, and `MongoArtifact` binds a BSON pipeline
or emits a filter-only collection validator. The Garde bridge maps `Policy<T>` structural
clause columns onto `garde::Report` field paths. The Cedar bridge emits a `when` clause or
lifts a partial authorization response for an unknown resource into a typed `Filter<T>`.
[Worked examples](docs/SCENARIOS.md)

## Verification

```sh
cargo test --workspace                                            # everything, including this README
PROPTEST_CASES=20000 cargo test -p linqr-integration --test algebra proptest
cargo bench -p linqr-integration                                  # capture and end-to-end timings
cargo test -p linqr-mongodb --test live -- --include-ignored      # fails without a MongoDB server
cargo test -p linqr-sqlx --test live_pg -- --include-ignored      # fails without a PostgreSQL server
```

The live MongoDB tests look for a server at `LINQR_TEST_MONGODB_URI`, then at `127.0.0.1:27017`
(certified against standalone `mongod` 9.0.2). The live PostgreSQL tests look for a server at
`LINQR_TEST_POSTGRES_URI`, then at `127.0.0.1:5432` (certified against `postgres:17-alpine`).
Without a server they print `SKIPPED` and pass; the last two commands above fail instead.

| Coverage | Tests |
| --- | --- |
| Capture, canonical form, replay drift and compile diagnostics | `core/linqr/tests/capture.rs`, `core/linqr/tests/ui` |
| Collection sources, destinations, plan reuse, projections and checked arithmetic | `core/linqr/tests/collections.rs`, `core/linqr/tests/vec_api.rs` |
| Flat join bindings, stable fan-out, self-joins and checked sum | `core/linqr/tests/join_api.rs` |
| Save once and rebind relationships and joins across collections and databases | `integration/tests/semantic_plans.rs` |
| Grouping and column types in both frontends | `core/linqr/tests/grouping.rs`, `core/linqr/tests/types.rs` |
| Conformance and refusal behavior | `storage/linqr-conformance/tests/kit.rs`, adapter test suites |
| MongoDB pipelines and live execution, including tenant filters and joined sums | `adapters/linqr-mongodb/tests/compiler.rs`, `adapters/linqr-mongodb/tests/live.rs` |
| Cross-provider parity and generated query algebra | `integration/tests` |
| File selection, live membership and startup | `adapters/linqr-fs/tests/files.rs` |

The algebra tests compare the stage-by-stage evaluator, fused template evaluator, SQLite
and the document provider over generated single-source queries. A reachable MongoDB
server provides an additional oracle. A separate property compares Vec joins to a
native Rust nested loop with the same filtering, windows, multiplicity and checked arithmetic.
The [observable semantics property](integration/tests/algebra/observable.rs) also computes
expected values and errors directly with Rust sets, short-circuiting and checked operations.
It checks both frontends on Vec, JsonDoc, SQLite and the two live servers. Set
`LINQR_REQUIRE_LIVE_DATABASES=1` to require both databases.

### Conformance matrix

`certify` runs the suite against an adapter, then wraps it in deliberately broken drivers
and checks that the suite catches their changes to verified capabilities. A refusal is an honest outcome whatever its reason;
the kit looks only at whether an adapter refused, failed or answered, never at why.

| Capability | Mandatory | `linqr-sqlite` | `linqr-sqlx` (live PostgreSQL) | `linqr-jsondoc` | `linqr-mongodb` (live) |
| --- | --- | --- | --- | --- | --- |
| `BasicFilter` | yes | verified | verified | verified | verified |
| `NullableTwoValuedEq` | yes | verified | verified | verified | verified |
| `InSet` |  | verified | verified | verified | verified |
| `TotalOrderSort` | yes | verified | verified | verified | verified |
| `WindowTakeOffset` | yes | verified | verified | verified | verified |
| `WindowedCount` | yes | verified | verified | verified | verified |
| `WindowedExists` | yes | verified | verified | verified | verified |
| `BoundedCount` |  | verified | verified | verified | verified |
| `CheckedSum` |  | verified | verified | verified | verified |
| `CountAndCheckedSum` |  | verified | verified | verified | verified |
| `WholeQueryExtremesAndAvg` |  | verified | verified | verified | verified |
| `GroupByAggregate` |  | verified | verified | verified | verified |
| `MultiBlockStageBarrier` |  | verified | verified | verified | verified |
| `StringContains` |  | verified | verified | verified | verified |
| `TextPattern` |  | refused | refused | refused | refused |
| `DistinctStage` |  | verified | verified | verified | verified |
| `DecimalColumnAndArith` |  | verified | verified | verified | verified |
| `ExactDecimalDivision` |  | verified | refused | verified | refused |
| `SemiJoinWithWithout` |  | verified | verified | verified | verified |
| `InnerJoinProjectAndGroup` |  | verified | verified | verified | verified |
| `Utf8ByteLen` |  | verified | verified | verified | verified |
| `UnicodeCharCount` |  | verified | verified | verified | verified |
| `NulInText` |  | verified by rejecting the value | verified by rejecting the value | verified by executing it | verified by executing it |
| `EnumDeclarationOrderSort` |  | verified | verified | verified | verified |
| `EnumOrderedComparison` |  | verified | verified | verified | verified |
| `NestedValuePath` |  | verified | verified | verified | verified |
| `IntegerWidths` |  | verified | verified | verified | verified |
| `CharColumn` |  | verified | verified | verified | verified |
| `BytesEquality` |  | verified | verified | verified | verified |
| `BytesOrder` |  | verified | verified | verified | refused: the server orders binary data by length first |
| `FloatOrder` |  | verified | verified | verified | verified |
| `NonFiniteFloatGuard` |  | verified by rejecting the value | verified by rejecting the value | verified by rejecting the value | verified by rejecting the value |
| `TimestampOrder` |  | verified | verified | verified | verified |
| `SubMillisecondTimestamps` |  | verified | verified | verified | refused: a BSON date holds milliseconds |
| `DateOrder` |  | verified | verified | verified | verified |
| `UuidColumn` |  | verified | verified | verified | verified |

How each adapter stores them: SQLite uses `INTEGER`, `REAL`, `TEXT` (including canonical normalized
text for `Decimal` paired with checked decimal UDFs), and `BLOB` (a timestamp is microseconds, a
date is days, a UUID is 16 bytes). PostgreSQL (`linqr-sqlx`) uses `BOOLEAN`, `BIGINT`,
`DOUBLE PRECISION`, `NUMERIC` (for `Decimal`), `TEXT COLLATE "C"` and `BYTEA` (for byte strings).
Map `Uuid` to `UUID`, `Date` to `DATE` and `Timestamp` to `TIMESTAMPTZ`. These types apply to
fixture tables and SQLx binds. PostgreSQL reads also accept `SMALLINT` and `INTEGER`
for integer columns and computed results. Logical `i64` arithmetic runs at `BIGINT` width,
including multiplication of two `INTEGER` fields. Timestamps represent UTC instants
at microsecond precision. Infinite dates and times and values outside the shared finite range
return `StorageError::Value`. For other physical types, expose a view with these native types.

Managed SQLite quotes fixture column names such as `group`. It refuses a nullable key
when creating a fixture because SQLite can replace a null integer key with a generated ID.
Choose a non-null key with `#[linqr(key)]`. Float membership uses the managed connection's
exact decoder, including in saved scopes. Headless SQLite (including SQLx) refuses this
operation. A direct float comparison still works.

The JSON document engine uses numbers and strings, with a byte string as `{"$bytes": "<hex>"}`, a decimal as
`{"$decimal": "<normalized>"}`, and a UUID as its canonical text. MongoDB uses its native double,
`Decimal128`, date and binary types; a `Date` is stored as that day's midnight, and `min`/`max` on
`Vec<u8>` byte strings is refused for the same length-first binary ordering reason as `BytesOrder`.

### Measured cost of capture

Release build, one Windows machine, single thread; `cargo bench -p linqr-integration` prints the
full table. Times are per call and are the spread of three runs; expect about 20% variation.

| Building a plan | Unadorned closure | `q!` |
| --- | --- | --- |
| filter, 1 comparison | 6–7 µs | 0.3 µs |
| filter, 2 bools + 3 comparisons | 8–10 µs | 1.8–2.4 µs |
| filter, or-heavy, 4 comparisons | 31–40 µs | 1.8–2.6 µs |
| `order_by`, 3 column keys | 1.05–1.4 µs | 0.2–0.3 µs |
| `order_by`, enum + bool + id | 5.5–7 µs | 0.2–0.3 µs |
| `select`, `match` with guard | 8–11 µs | 1.4–1.9 µs |

| End to end: build, lower, cached artifact, execute `count` over 200 rows | Unadorned closure | `q!` |
| --- | --- | --- |
| SQLite, in memory | 18–27 µs | 13–19 µs |
| Document provider | 34–54 µs | 32–47 µs |

The `frontends` benchmark runs locally. Each fresh query captures its expression, lowers its
plan and binds its parameters. Storage adapters reuse compiled artifacts by plan shape.

### The open-tickets benchmark

The in-memory executor reads up to 64 tickets at a time. Boolean and integer predicates mark
matching rows in a bit mask. Count uses the number of set bits. Sum visits those rows in order
and checks each addition before advancing to the next block. The same selection handles `or`,
`not`, additional filters, skip and take. A sort buffers its input and starts a new stream.
For first-match requests on a vector or slice, a leading boolean field or integer comparison
can seek directly to its first candidate. The remaining stages decide whether that row
qualifies. Aggregates consume masks from the same executor. Both closure syntaxes share it.

#### Saved plans and typed expressions on Vec

These searches use `tickets.query(|t| t.points < limit).exists()?`. The sum uses
`tickets.query(|t| t.open).sum(|t| t.points)?`. Each input has 100,000 tickets.
The saved case constructs a detached filter once and applies it to the current vector on
every call. The `#[queries]` case keeps the ordinary closure syntax in a function whose
argument is `tickets: &Vec<Ticket>`.

| Query path | First ticket matches (ns) | No match (µs) | Checked open-ticket sum (µs) |
| --- | ---: | ---: | ---: |
| LinqR ordinary closure | 938.2 | 18.70 | 80.30 |
| LinqR `q!` | 76.7 | 18.41 | 86.26 |
| LinqR `#[queries]` | 83.1 | 16.78 | 79.17 |
| LinqR saved filter | 33.3 | 16.11 | 79.48 |
| Native Rust iterator | 0.8 | 26.13 | 37.84 |
| .NET `Where().Any()` / `Where().Sum()` | 60.5 | 37.25 | 427.85 |
| .NET direct `Any(predicate)` | 29.8 | 38.21 | — |
| .NET saved `Where` | 41.8 | 38.15 | 626.96 |
| C# checked `foreach` | — | — | 86.11 |

Each sum returns 412,899. Each timing is the median of three release processes on
logical CPU 2 of a Windows i7-12700KF, using rustc 1.98.1 and .NET 10.0.12.
Each operation warms up for one second and reports the median of seven timed batches.

```sh
cargo bench --locked -p linqr-integration --bench open_tickets -- --plan-reuse
dotnet run --file integration/benches/OpenTickets.cs -c Release -- --plan-reuse
```

Use `-- --hit-positions` for the search by match position, or `-- --query-setup` with
Cargo to measure capture on its own.

On local MongoDB 9.0.2 the checked LinqR sum took 226–287 ms for 100,000 tickets. The identical
prebound pipeline through the Rust driver took 233–263 ms. A simple native `$match` and `$group` with
`$sum` took 43–47 ms on these in-range values. That accumulator promotes an overflowing signed
integer to double. LinqR detects the first overflowing addition in query order. The checked
pipeline examined 100,000 documents and zero index keys, with one total returned to the caller.

To reproduce, run `cargo bench --locked -p linqr-integration --bench open_tickets` and
`dotnet run --file integration/benches/OpenTickets.cs -c Release`. Append `-- --mongo` to
the Cargo command to measure the server pipelines against a running local MongoDB.

## Errors

A collection query reports evaluation errors through `EvalError`, including integer
overflow, division by zero, a non-finite float, or an unsupported join predicate.

Every adapter returns the same type, `linqr_storage::StorageError`. It says what kind of failure
happened, and carries the adapter's own reason inside as its source, the way an inner exception
does:

- `Unsupported(reason)`: the adapter cannot express this query, and says so.
- `Value(reason)`: it cannot hold, bind or return this value exactly.
- `Eval(..)`: the query itself fails, as it would in memory.
- `Engine(reason)`: the engine reported a failure, or returned a stored value outside the target
  Rust column's domain (carrying `linqr::DecodeError`).

A standalone SQLite statement has no registered wide integer mean. The caller can
inspect that refusal before sending a command.

```rust
use linqr::prelude::*;
use linqr_sqlite::{compile_sqlite, SqliteRefusal};

#[derive(Queryable)]
struct Ticket { owner: i64, points: i64 }

let by_owner = Ticket::plan()
    .group_by(|t| t.owner)
    .select(|g| (g.key, g.avg(|t| t.points)));

let error = compile_sqlite(&by_owner).unwrap_err();
assert!(error.is_refusal());
assert_eq!(error.reason::<SqliteRefusal>(), Some(&SqliteRefusal::IntegerArithmetic));
```

The reasons are each adapter's own type (`SqliteRefusal`, `MongoRefusal`, `JsonDocRefusal`). A
layer in between may wrap a reason in an error of its own; `reason::<T>()` looks through the
chain.

## Limits

- Unsupported column types include `std::time::Duration` and list fields (`Vec<T>` other than
  `Vec<u8>`). External `rust_decimal`, `uuid`, `chrono`, and `time` types are available behind
  off-by-default Cargo features on `linqr`.
- The conformance kit and `core/linqr/tests/types.rs` cover decimals, floats, instants, dates and UUIDs.
- No arithmetic on floats or on integers other than `i64` (`i64` and `Decimal` both have checked
  `+`, `-`, `*`, `/`); no `<` on `String`, `char` or bytes.
- Whole-query `sum`, `min`, `max`, `avg`, and multi-measure `summarize` execute across collections,
  `linqr-stream` feeds, SQLite, PostgreSQL (`linqr-sqlx`), the JSON document engine, and MongoDB
  through `AggregateSource`. Portable `group_by(..).select(..)` shapes, `.distinct()`,
  `.with(..)` / `.without(..)` semi-joins, and projected `.join(..).select(..)` pipelines push down
  server-side across SQLite (`SqliteDatabase`), PostgreSQL (`PgDatabase`), the JSON document engine
  (`JsonDocDatabase`), and MongoDB (`MongoDatabase` / `AsyncMongoDatabase`), supporting post-join
  and post-group filters, sorts, windows, watching, and paging. Member-retaining shapes (`g.rows()`,
  `Groups<K, _>`) and borrowed `.pairs()` remain compile-time restricted to in-memory collections,
  and `Feed` refuses `group_by`, `distinct`, and joins upfront (`FeedError::UnsupportedGroup`,
  `UnsupportedDistinct`, `UnsupportedJoin`) without polling upstream.
- Providers: standard collections, live `Stream` feeds, SQLite (`linqr-sqlite`), PostgreSQL
  (`linqr-sqlx`, certified against `postgres:17-alpine`), an in-process JSON document engine
  (`linqr-jsondoc`), and MongoDB (`linqr-mongodb`, certified against standalone `mongod` 9.0.2).
- `AsyncMongoCollection`, `AsyncMongoDatabase` and `PgDatabase` execute asynchronous commands
  natively. `AsyncSqliteDb` and `SqliteDatabase` offload SQLite work to Tokio's `spawn_blocking`
  or a worker thread outside Tokio. `MongoCollection` and `MongoDatabase` are synchronous.
- `i64` arithmetic is checked, including MongoDB predicates and projections. Decimal division
  accepts only an exact result that fits the coefficient and scale. A zero divisor, inexact
  quotient and overflow have distinct evaluation errors. Managed SQLite and JsonDoc support
  exact Decimal division. PostgreSQL and MongoDB refuse it at compilation. Headless SQLite
  refuses arithmetic that requires managed checked functions.
- Each database and document provider supports single-source and multi-relation rows, count,
  existence, bounded cardinality, `.distinct()`, `.with` / `.without` semi-joins, projected
  `.join(..).select(..)`, unified aggregates (`sum`, `min`, `max`, `avg`, `summarize`), portable
  `group_by`, watching, and paging.
- One level of nested value struct; no `Option<Nested>`, nested collections or nested keys.
- Enums are stored as their variant name; ordering them in SQL uses a `CASE` rank expression.
- Document field names are the Rust field names; there is no rename option. The document and
  MongoDB providers read and write rows through the schema and do not use `serde`.

## Documentation

- [Operator quicksheet](docs/QUICKSHEET.md) and [worked queries](docs/SCENARIOS.md)
- [Pulling pages and summarizing a query](docs/SCENARIOS.md#8-pull-the-next-page-when-the-caller-asks)
- [Execution and observation](docs/adr/0034-execution-relative-observation.md)
- [Reusable predicates, qualified relationships and proofs](docs/adr/0035-reusable-predicates.md)
- [LINQ and LinqR capability matrix](docs/LINQ-COMPARISON.md)
- [Saved questions and field comparison measurements](docs/ROADMAP.md#epic-14--complete-questions-and-live-answers)
- [VISION.md](VISION.md): why this exists and what it will not become.
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): the crates and the pipeline from closure to artifact.
- [docs/ROADMAP.md](docs/ROADMAP.md): the next engineering items, core and adapters separately.
- [docs/adr/](docs/adr/): the decisions behind the design, each with its evidence.
- [AGENTS.md](AGENTS.md): rules for contributors and coding agents.
