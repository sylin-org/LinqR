# LinqR

Language-integrated set queries for Rust.

LinqR is a stateless, provider-neutral semantic layer for set queries. You describe a filter, an
ordering, a window and a projection over a plain Rust struct; LinqR turns that into a typed,
inspectable plan and runs it over standard Rust collections. Adapters run the same plan, with
the same meaning, on SQLite and MongoDB.

It is not an ORM. LinqR owns no entity lifecycle, tracks no changes, loads nothing lazily and
issues no DDL. It reads sets and returns values.

Status: `0.1.0`, the executable semantic foundation. The API is unstable and the crates are not
published; depend on them by path or git.

## Core, storage and adapters

The repository has three tiers, each depending only on the ones before it.

**Core** (`core/`) is LinqR, and it is only about intent: declaring entities, both query
frontends, the plan, what a plan means, and running it over standard Rust collections. It knows
nothing about storage. A crate that never touches a database uses all of it.

| Crate | Use it in | Depends on |
| --- | --- | --- |
| `linqr` | every crate that declares or queries entities | `linqr-macros` only |
| `linqr-macros` | nowhere directly; `linqr` re-exports it | `syn`, `quote`, `proc-macro2` |
| `linqr-fixture` | the workspace's own tests | `linqr` |

**Storage** (`storage/`) translates intent for engines. Everything that exists because a plan is
to be run somewhere else is here, and nothing here names a particular engine.

| Crate | What it is | Depends on |
| --- | --- | --- |
| `linqr-storage` | lowering a plan to a physical template, the adapter contract, the one error type | `linqr` |
| `linqr-conformance` | the kit that decides whether an adapter is correct; an adapter's `[dev-dependencies]` | `linqr`, `linqr-storage` |
| `linqr-relational` | what relational adapters share: table and column naming, `#[relational(..)]` | `linqr` |

**Adapters** (`adapters/`) connect one engine each. An adapter decides everything about its
engine: how values are stored and read back, what it refuses, and why.

| Crate | Engine | Depends on | Standing |
| --- | --- | --- | --- |
| `linqr-sqlite` | SQLite | `linqr-storage`, `linqr-relational`, `rusqlite` (bundled) | certified; in-memory databases in the tests |
| `linqr-mongodb` | MongoDB | `linqr-storage`, `mongodb` (BSON through `mongodb::bson`) | certified against one standalone `mongod` 9.0.2 |
| `linqr-jsondoc` | an in-process JSON document interpreter | `linqr-storage`, `serde_json` | certified; a second reference engine for tests, not a store to deploy |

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
| `String`, `char` | text | `==` | sorts in code point order; `String` has `starts_with`, `len`, `chars().count()`, `trim` |
| `Vec<u8>` | byte string | `==` | sorts byte-wise, a prefix first |
| `Timestamp` | an instant, to the microsecond, UTC | `==` `<` | `linqr::Timestamp` |
| `Date` | a calendar day | `==` `<` | `linqr::Date` |
| `Uuid` | 16 bytes | `==` `<` | `linqr::Uuid`; sorts as its bytes |
| a `#[derive(Queryable)]` enum | one of its variants | `==` `<` | declaration order |

Every type sorts, groups and projects, and each is a column on its own or inside `Option`.
`Timestamp`, `Date` and `Uuid` are small value types defined by `linqr`, because the standard
library has no portable form for them; `linqr` still depends on no date or UUID crate. `usize`,
`isize`, `i128` and `u128` are not column types.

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

// A named projection. The derive also generates `SummaryProj`, the literal queries build.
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
    let by_closure: Vec<&Ticket> = tickets.query(|t| t.open && t.points >= min).into();
    let by_macro: Vec<&Ticket> = tickets.query(q!(|t| t.open && t.points >= min)).into();
    assert_eq!(ids(by_closure), [1, 2, 5]);
    assert_eq!(ids(by_macro), [1, 2, 5]);

    // A detached, reusable specification names its entity; no proxy type appears.
    let urgent = q!(Ticket => |t| t.meta.priority >= Priority::High);
    let urgent_open: Vec<&Ticket> = tickets.query(&urgent).query(|t| t.open).into();
    assert_eq!(ids(urgent_open), [2, 4, 5]);

    // --- Ordering ------------------------------------------------------------------------------
    // `.order_by` is a stable sort of the stream it receives: the latest call is the primary key
    // and earlier calls break its ties. A tuple lists keys primary first.
    let stacked: Vec<&Ticket> = tickets.order_by(|t| t.id).order_by(|t| (t.meta.priority, SortDir::Desc)).into();
    let composite: Vec<&Ticket> = tickets.order_by(|t| ((t.meta.priority, SortDir::Desc), t.id)).into();
    assert_eq!(ids(stacked), [2, 5, 4, 1, 3]);
    assert_eq!(ids(composite), [2, 5, 4, 1, 3]);

    // Stages run in the order written: the two cheapest tickets, then the open ones among them.
    let cheap_then_open: Vec<&Ticket> = tickets.order_by(|t| t.points).take(2).query(|t| t.open).into();
    assert_eq!(ids(cheap_then_open), [4]);

    // --- Destinations --------------------------------------------------------------------------
    // The container is chosen by the destination type. A borrowed collection can hand back
    // references into itself (no row is copied) or owned rows. Row counts and existence checks
    // are different queries, so they are spelled out.
    let top: Option<&Ticket> = tickets.order_by(|t| (t.points, SortDir::Desc)).into();
    let owned: Vec<Ticket> = tickets.query(|t| !t.open).into();
    let titles: HashMap<u64, String> = tickets.query(|t| !t.open).select(|t| (t.id, t.title)).into();
    let points: BTreeMap<u64, i64> = tickets.query(|t| !t.open).select(|t| (t.id, t.points)).into();
    let weights: Vec<i64> = tickets.order_by(|t| t.id).select(q!(|t| if t.open { t.points * 2 } else { 0 })).into();
    assert_eq!(top.map(|t| t.id), Some(5));
    assert_eq!(ids(&owned), [3]);
    assert_eq!(titles, HashMap::from([(3, "update docs".to_string())]));
    assert_eq!(points, BTreeMap::from([(3, 1)]));
    assert_eq!(weights, [10, 16, 0, 6, 26]);
    assert_eq!(tickets.query(|t| t.open).count(), 4);
    assert!(!tickets.query(|t| t.points > 100).exists());

    // A query is an iterator; projections are built one item at a time.
    let total: i64 = tickets.query(|t| t.open).select(|t| t.points).into_iter().sum();
    assert_eq!(total, 29);
    let mut seen = Vec::new();
    for s in tickets
        .query(|t| t.tenant_id == 42 && t.open)
        .order_by(|t| t.id)
        .select(|t| SummaryProj { id: t.id, priority: t.meta.priority, weight: t.points * 2 })
    {
        seen.push(s);
    }
    assert!(seen[1].id == 2 && seen[1].weight == 16 && matches!(seen[1].priority, Priority::Critical));

    // --- Standard collections ------------------------------------------------------------------
    // Arrays, `VecDeque`, sets and maps are sources too; a map is queried through its values.
    let by_id: HashMap<u64, Ticket> = seed().into_iter().map(|t| (t.id, t)).collect();
    let critical: Vec<&Ticket> =
        by_id.query(|t| matches!(t.meta.priority, Priority::Critical)).order_by(|t| t.id).into();
    assert_eq!(ids(critical), [2, 5]);

    // A detached plan is a value: `.apply(&plan)` runs it on any source.
    let backlog: Plan<Ticket> =
        Ticket::plan().query(|t| t.open).order_by(|t| ((t.meta.priority, SortDir::Desc), t.id)).take(3);
    let from_vec: Vec<&Ticket> = tickets.apply(&backlog).into();
    let from_map: Vec<&Ticket> = by_id.apply(&backlog).into();
    let queue: VecDeque<u64> = tickets.apply(&backlog).select(|t| t.id).into();
    assert_eq!(ids(from_vec), [2, 5, 4]);
    assert_eq!(ids(from_map), [2, 5, 4]);
    assert_eq!(queue, [2, 5, 4]);

    // In-place filtering returns how many rows it removed. An owned source moves the surviving
    // rows into the result.
    let mut working = seed();
    assert_eq!(working.retain_query(|t| t.open), 1);
    let large: Vec<Ticket> = working.into_source().query(|t| t.points >= 8).into();
    assert_eq!(ids(&large), [2, 5]);

    // --- The same query on three engines -------------------------------------------------------
    let sqlite = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&tickets)?));
    let docs = AsyncJsonDocDb::new(Arc::new(JsonDocStore::new(&tickets)?));

    let in_memory: Vec<&Ticket> = tickets
        .query(|t| t.open && t.meta.reviewer.is_none())
        .order_by(|t| ((t.meta.priority, SortDir::Desc), t.id))
        .skip(1)
        .into();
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

`group_by` partitions the rows of an in-memory query. A group is a key and its members; the
destination, or a projection, decides what is built from it.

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
let by_tenant: Groups<u64, &Ticket> = tickets.group_by(|t| t.tenant_id).into();
assert_eq!(by_tenant.keys().copied().collect::<Vec<_>>(), [42, 99]);
for (tenant, members) in &by_tenant {
    assert!(members.iter().all(|t| t.tenant_id == *tenant));
}

// A group is a slice, and a key with no group is an empty one.
assert_eq!(by_tenant.get(&42).len(), 3);
assert!(by_tenant.get(&7).is_empty());

// A group is also a source: query it like any collection.
let open: Vec<&Ticket> = by_tenant.get(&42).query(|t| t.open).order_by(|t| (t.points, SortDir::Desc)).into();
assert_eq!(open.iter().map(|t| t.id).collect::<Vec<_>>(), [2, 1]);

// The key needs no `Eq`, `Hash` or `Ord`: here it is a bare enum.
let by_priority: Groups<Priority, &Ticket> = tickets.group_by(q!(|t| t.priority)).into();
assert_eq!(by_priority.get(&Priority::High).len(), 2);

// A projection folds each group into one row. No member list is built unless `g.rows()` asks.
let totals: BTreeMap<u64, (u64, i64)> = tickets
    .query(|t| t.points > 1)
    .group_by(|t| t.tenant_id)
    .select(|g| (g.key, (g.count(), g.sum(|t| t.points))))
    .into();
assert_eq!(totals, BTreeMap::from([(42, (3, 16))]));
```

Aggregates are `count`, `sum`, `min` and `max`; each takes an expression in either frontend.
`sum` skips nulls and is 0 when there is nothing to add; `min` and `max` are `None`. Standard
containers work as destinations too: `HashMap<K, Vec<&T>>`, `BTreeMap<K, Vec<&T>>`,
`Vec<(K, Vec<&T>)>`, or a `for` loop over the grouped query.

### MongoDB

The same calls on a MongoDB collection. This block is compiled by the test run but not executed;
`adapters/linqr-mongodb/tests/live.rs` runs the provider against a server.

```rust,no_run
use linqr::prelude::*;
use linqr_mongodb::MongoCollection;

#[derive(Queryable)]
struct Ticket { id: u64, tenant_id: u64, title: String, open: bool, points: i64, assignee: Option<String> }

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let tickets = MongoCollection::<Ticket>::connect("mongodb://127.0.0.1:27017", "app", "tickets")?;

    // The scope becomes the pipeline's first `$match`; the caller's stages follow in order.
    let tenant = tickets.scoped(|t| t.tenant_id == 42);
    let urgent: Vec<Ticket> = tenant
        .query(|t| t.open && t.assignee != Some("bot") && t.title.starts_with("fix"))
        .order_by(|t| ((t.points, SortDir::Desc), t.id))
        .take(10)
        .await?;
    let open = tenant.query(|t| t.open).count().await?;
    println!("{} of {open} open tickets are urgent", urgent.len());
    Ok(())
}
```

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
  Sort tuples hold up to three keys; a key is a column or `(column, SortDir)`.
- **Stages are ordered.** `take(2).query(f)` and `query(f).take(2)` are different queries, and
  every engine honors the difference.
- **Sources.** `&[T]`, `&Vec<T>`, `&[T; N]`, `&VecDeque<T>`, `&HashSet<T>`, `&BTreeSet<T>`, the
  values of `&HashMap<K, T>` and `&BTreeMap<K, T>`, owned `Vec<T>` / `VecDeque<T>` through
  `.into_source()`, and provider handles. Hash-based collections have no order of their own, so
  a window over one needs an `order_by` that ends in the unique key to select the same rows
  every time; `Plan::has_nondeterministic_window` reports the case.
- **Destinations.** `Vec`, `VecDeque`, `Option`, `HashSet`, `BTreeSet`, `HashMap`, `BTreeMap`
  and `for` loops are chosen by type; `.count()` and `.exists()` are explicit. In-memory sources
  answer immediately (`.into()`), provider handles are awaited, and `JsonDocStore` can also be
  queried synchronously (`.to_vec()?`, `.first()?`).
- **Borrowing.** A query over a borrowed collection that has no projection can be collected as
  `Vec<&T>`, `VecDeque<&T>`, `Option<&T>`, `HashSet<&T>` or `BTreeSet<&T>` without cloning a row.
  Asking for owned rows copies each surviving row once, column by column (no `Clone` impl is
  used); an owned source moves them.
- **Plans are values.** `Entity::plan()` builds a detached `Plan<T>`; `.apply(&plan)` runs it on a
  collection or a provider handle, or appends it to a query that already has stages.
- **In-place filtering.** `retain_query` on `Vec`, `VecDeque` and `HashSet` keeps the rows a
  predicate accepts and returns the number removed.
- **Projections.** One value, a tuple of up to six, or a `#[derive(Projection)]` struct.
- **Scoping.** `db.scoped(|p| ..)` returns a handle whose filter runs ahead of stage 0.

### Differences between the frontends

| | Unadorned closure | `q!` |
| --- | --- | --- |
| How it is captured | run once per branch combination of the entity's `bool`/enum fields, plus replays for data-dependent branches; sort keys and projections that turn out not to branch skip the decision diagram | rewritten at compile time, run once |
| Control flow | any pure Rust | `&&` `||` `!`, comparisons, arithmetic, `if`/`else`, `match` on unit enums and literals, `let`, calls to helper functions |
| Literal in one branch of a computed value | needs `.into()` (both branches must have one Rust type) | as written |
| Closure body side effects | observed many times; a value that changes between runs panics | observed once; captured expressions are evaluated eagerly |
| Enum values | `match` and `matches!` as written; `==` needs `PartialEq` on the enum; using one by value (sort key, projection) needs `Copy` | as written, no trait needed |
| Entity size limit | at most 64 combinations of native `bool`/enum fields; mark cold flags `#[linqr(val)]` | none |

## Verification

```sh
cargo test --workspace                                            # everything, including this README
PROPTEST_CASES=20000 cargo test -p linqr-integration --test algebra proptest
cargo bench -p linqr-integration                                  # capture and end-to-end timings
cargo test -p linqr-mongodb --test live -- --include-ignored      # fails without a MongoDB server
```

The MongoDB tests that need a server look for one at `LINQR_TEST_MONGODB_URI`, then at
`127.0.0.1:27017`. Without one they print `SKIPPED` and pass; the last command above fails
instead. The results below were produced with a local `mongod` 9.0.2.

| What | Where | Result |
| --- | --- | --- |
| Capture, canonical form, replay drift trap, amplification ceilings | `core/linqr/tests/capture.rs` | 5 pass |
| Compile-fail probes with recorded diagnostics | `core/linqr/tests/ui`, `adapters/linqr-sqlite/tests/ui` | 11 + 1 probes |
| Conformance kit self-check | `storage/linqr-conformance/tests/kit.rs` | 2 pass |
| SQLite: scoping, cache isolation, domain guards, certification | `adapters/linqr-sqlite/tests/provider.rs` | 5 pass |
| Collections: sources, destinations, clone counts, plan reuse, node types, bare entities | `core/linqr/tests/collections.rs` | 10 pass |
| Grouping: order, navigation, destinations, keys, aggregates, both frontends | `core/linqr/tests/grouping.rs` | 10 pass |
| Column types: widths, char, bytes, floats, instants, days, UUIDs, in both frontends and in groups | `core/linqr/tests/types.rs` | 8 pass |
| Documents: certification | `adapters/linqr-jsondoc/tests/conformance.rs` | 1 pass |
| MongoDB: emitted pipelines, value-free cache, bind-time guards | `adapters/linqr-mongodb/tests/compiler.rs` | 12 pass, no server needed |
| MongoDB: certification, scoping, raw server behaviours, arithmetic limits | `adapters/linqr-mongodb/tests/live.rs` | 5 pass against `mongod` 9.0.2 |
| Cross-provider behavior, including entities with no derive but `Queryable` | `integration/tests` | 28 pass |
| Property equivalence across engines, two entities | `integration/tests/algebra.rs` | 20,000 cases each pass |

The property tests build every generated pipeline with both frontends and require one answer from
six executions: the stage-by-stage reference evaluator (closure plan and `q!` plan), the fused
template evaluator, SQLite (both plans) and the document provider (both plans), plus count and
existence on both providers. When a MongoDB server is reachable it is a further oracle: both
plans, count and existence. For the nested entity every sort ends in the unique key, so results
are compared as exact sequences.

### Conformance matrix

`certify` runs the suite against an adapter, then against five deliberately broken ones wrapped
around it, and requires each to be caught. A refusal is an honest outcome whatever its reason;
the kit looks only at whether an adapter refused, failed or answered, never at why.

| Capability | Mandatory | `linqr-sqlite` | `linqr-jsondoc` | `linqr-mongodb` (live) |
| --- | --- | --- | --- | --- |
| `BasicFilter` | yes | verified | verified | verified |
| `NullableTwoValuedEq` | yes | verified | verified | verified |
| `TotalOrderSort` | yes | verified | verified | verified |
| `WindowTakeOffset` | yes | verified | verified | verified |
| `WindowedCount` | yes | verified | verified | verified |
| `WindowedExists` | yes | verified | verified | verified |
| `MultiBlockStageBarrier` |  | verified | verified | verified |
| `Utf8ByteLen` |  | verified | verified | verified |
| `UnicodeCharCount` |  | verified | verified | verified |
| `NulInText` |  | verified by rejecting the value | verified by executing it | verified by executing it |
| `EnumDeclarationOrderSort` |  | verified | verified | verified |
| `EnumOrderedComparison` |  | verified | verified | verified |
| `NestedValuePath` |  | verified | verified | verified |
| `IntegerWidths` |  | verified | verified | verified |
| `CharColumn` |  | verified | verified | verified |
| `BytesEquality` |  | verified | verified | verified |
| `BytesOrder` |  | verified | verified | refused: the server orders binary data by length first |
| `FloatOrder` |  | verified | verified | verified |
| `NonFiniteFloatGuard` |  | verified by rejecting the value | verified by rejecting the value | verified by rejecting the value |
| `TimestampOrder` |  | verified | verified | verified |
| `SubMillisecondTimestamps` |  | verified | verified | refused: a BSON date holds milliseconds |
| `DateOrder` |  | verified | verified | verified |
| `UuidColumn` |  | verified | verified | verified |

How each adapter stores them: SQLite uses `INTEGER`, `REAL`, `TEXT` and `BLOB` (a timestamp is
microseconds, a date is days, a UUID is 16 bytes). The document engine uses numbers and strings,
with a byte string as `{"$bytes": "<hex>"}` and a UUID as its canonical text. MongoDB uses its
native double, date and binary types; a `Date` is stored as that day's midnight.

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

MongoDB is not in the benchmark: a round trip to a server dominates everything above.

Capture is microseconds either way. Compiled artifacts are cached by plan shape, so a repeated
query pays for capture, lowering and execution only.

## Errors

A query over a collection can fail only as the query itself fails: `EvalError` (integer
overflow, division by zero, a non-finite float).

Every adapter returns the same type, `linqr_storage::StorageError`. It says what kind of failure
happened, and carries the adapter's own reason inside as its source, the way an inner exception
does:

- `Unsupported(reason)`: the adapter cannot express this query, and says so.
- `Value(reason)`: it cannot hold, bind or return this value exactly.
- `Eval(..)`: the query itself fails, as it would in memory.
- `Engine(reason)`: the engine reported a failure.

```rust,ignore
match db.query(|p| p.name.starts_with(prefix)).await {
    Ok(rows) => use_rows(rows),
    Err(e) if e.is_refusal() => {
        // Any adapter: it declined. This engine in particular:
        if let Some(SqliteRefusal::EmbeddedNul { .. }) = e.reason::<SqliteRefusal>() { .. }
    }
    Err(e) => return Err(e),
}
```

The reasons are each adapter's own type (`SqliteRefusal`, `MongoRefusal`, `JsonDocRefusal`). A
layer in between may wrap a reason in an error of its own; `reason::<T>()` looks through the
chain.

## Limits

- Column types not yet supported: `std::time::Duration`, decimals, list fields (`Vec<T>` other
  than `Vec<u8>`), and the types of the `chrono`, `time` and `uuid` crates. A value read from an
  engine that is out of range for its Rust type (300 in an `i8` column) is a panic, not an error.
- The property tests do not generate the newer column types; they are covered by the conformance
  kit and by `core/linqr/tests/types.rs`.
- No arithmetic on floats or on integers other than `i64`; no `<` on `String`, `char` or bytes.
- Grouping runs on in-memory sources only. Adapter handles have no `group_by`, a grouped
  query is not part of `Plan`, and no stage can follow a group projection. There is no join.
- Providers: standard collections, SQLite (in-memory databases in the tests), an in-process JSON
  document engine, and MongoDB (one standalone `mongod` 9.0.2 in the tests).
- The MongoDB handles block the calling thread for each round trip, and the server does not
  report 64-bit integer overflow; see the [roadmap](docs/ROADMAP.md).
- One table or collection per entity. No joins, grouping or aggregates other than count and
  existence.
- One level of nested value struct; no `Option<Nested>`, nested collections or nested keys.
- Enums are stored as their variant name; ordering them in SQL uses a `CASE` rank expression.
- Document field names are the Rust field names; there is no rename option. The document and
  MongoDB providers read and write rows through the schema and do not use `serde`.

## Documentation

- [VISION.md](VISION.md): why this exists and what it will not become.
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): the crates and the pipeline from closure to artifact.
- [docs/ROADMAP.md](docs/ROADMAP.md): the next engineering items, core and adapters separately.
- [docs/adr/](docs/adr/): the decisions behind the design, each with its evidence.
- [AGENTS.md](AGENTS.md): rules for contributors and coding agents.
