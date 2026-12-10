# LinqR

Language-integrated set queries for Rust.

LinqR is a stateless, provider-neutral semantic layer for set queries. You describe a filter, an
ordering, a window and a projection over a plain Rust struct; LinqR turns that into a typed,
inspectable plan and runs it with the same meaning over an in-memory slice, a SQLite table or a
collection of JSON documents.

It is not an ORM. LinqR owns no entity lifecycle, tracks no changes, loads nothing lazily and
issues no DDL. It reads sets and returns values.

Status: `0.1.0`, the executable semantic foundation. The API is unstable and the crates are not
published; depend on them by path or git.

## Crates

| Crate | Use it in | Depends on |
| --- | --- | --- |
| `linqr` | every crate that declares or queries entities | `linqr-macros` only: pure Rust, no storage engine, no `serde` |
| `linqr-sqlite` | persistence crates that talk to SQLite | `linqr`, `rusqlite` (bundled) |
| `linqr-jsondoc` | persistence crates that hold JSON documents | `linqr`, `serde`, `serde_json` |
| `linqr-conformance` | a driver's `[dev-dependencies]` | `linqr`, `serde` |
| `linqr-macros` | nowhere directly; `linqr` re-exports it | `syn`, `quote`, `proc-macro2` |

```toml
# A domain crate: entities, query specifications, in-memory execution. Pure Rust.
[dependencies]
linqr = "0.1"

# A persistence crate adds the providers it needs.
[dependencies]
linqr = "0.1"
linqr-sqlite = "0.1"
linqr-jsondoc = "0.1"

# A driver crate certifies itself in its tests.
[dev-dependencies]
linqr-conformance = "0.1"
```

## Tour

The program below is compiled and run by `cargo test --workspace` (it is the doctest of the
`integration` crate), so every call in it matches the current API.

```rust
use linqr::prelude::*;
use linqr_jsondoc::{AsyncJsonDocDb, JsonDocStore};
use linqr_sqlite::{AsyncSqliteDb, SqliteStore};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

// Enums compare in declaration order (Rust `Ord`) on every engine, not by stored name.
#[derive(QueryableEnum, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Priority { Low, Medium, High, Critical }

#[derive(Queryable, Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Audit { updated_at: i64, priority: Priority, reviewer: Option<String> }

// `#[linq(nested)]`: flattened columns in SQLite (`meta_priority`), a nested object in documents.
// The `serde` derives are needed by `linqr-jsondoc` only.
#[derive(Queryable, Serialize, Deserialize, Clone, Debug, PartialEq)]
#[linq(table = "tickets")]
struct Ticket {
    id: u64,
    tenant_id: u64,
    title: String,
    open: bool,
    points: i64,
    #[linq(nested)]
    meta: Audit,
}

// A named projection. The derive also generates `SummaryProj`, the literal queries build.
#[derive(Projection, Debug, PartialEq)]
struct Summary { id: u64, priority: Priority, weight: i64 }

fn ticket(id: u64, tenant_id: u64, title: &str, open: bool, points: i64, priority: Priority) -> Ticket {
    let meta = Audit { updated_at: 100 * id as i64, priority, reviewer: None };
    Ticket { id, tenant_id, title: title.into(), open, points, meta }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), DriverError> {
    let tickets = vec![
        ticket(1, 42, "rotate keys", true, 5, Priority::Medium),
        ticket(2, 42, "fix login", true, 8, Priority::Critical),
        ticket(3, 42, "update docs", false, 1, Priority::Low),
        ticket(4, 42, "patch cache", true, 3, Priority::High),
        ticket(5, 99, "other tenant", true, 13, Priority::Critical),
    ];
    let ids = |rows: &[Ticket]| rows.iter().map(|t| t.id).collect::<Vec<_>>();
    let min = 4;

    // --- Two frontends, the same methods -------------------------------------------------------
    // An unadorned closure: plain Rust, full completion and rustfmt. `q!`: the same body, captured
    // in a single run. Captured values (`min`) become bound parameters in both.
    let by_closure: Vec<Ticket> = tickets.query(|t| t.open && t.points >= min).into();
    let by_macro: Vec<Ticket> = tickets.query(q!(|t| t.open && t.points >= min)).into();
    assert_eq!(ids(&by_closure), [1, 2, 5]);
    assert_eq!(by_closure, by_macro);

    // A detached, reusable specification names its entity; no proxy type appears.
    let urgent = q!(Ticket => |t| t.meta.priority >= Priority::High);
    let urgent_open: Vec<Ticket> = tickets.query(&urgent).query(|t| t.open).into();
    assert_eq!(ids(&urgent_open), [2, 4, 5]);

    // --- Ordering ------------------------------------------------------------------------------
    // `.order_by` is a stable sort of the stream it receives: the latest call is the primary key
    // and earlier calls break its ties. A tuple lists keys primary first.
    let stacked: Vec<Ticket> = tickets.order_by(|t| t.id).order_by(|t| (t.meta.priority, SortDir::Desc)).into();
    let composite: Vec<Ticket> = tickets.order_by(|t| ((t.meta.priority, SortDir::Desc), t.id)).into();
    assert_eq!(ids(&stacked), [2, 5, 4, 1, 3]);
    assert_eq!(stacked, composite);

    // Stages run in the order written: the two cheapest tickets, then the open ones among them.
    let cheap_then_open: Vec<Ticket> = tickets.order_by(|t| t.points).take(2).query(|t| t.open).into();
    assert_eq!(ids(&cheap_then_open), [4]);

    // --- Destinations --------------------------------------------------------------------------
    // The container is chosen by the destination type. Row counts and existence checks are
    // different queries, so they are spelled out.
    let top: Option<Ticket> = tickets.order_by(|t| (t.points, SortDir::Desc)).into();
    let titles: HashMap<u64, String> = tickets.query(|t| !t.open).select(|t| (t.id, t.title)).into();
    let weights: Vec<i64> = tickets.order_by(|t| t.id).select(q!(|t| if t.open { t.points * 2 } else { 0 })).into();
    assert_eq!(top.map(|t| t.id), Some(5));
    assert_eq!(titles, HashMap::from([(3, "update docs".to_string())]));
    assert_eq!(weights, [10, 16, 0, 6, 26]);
    assert_eq!(tickets.query(|t| t.open).count(), 4);
    assert!(!tickets.query(|t| t.points > 100).exists());

    let mut seen = Vec::new();
    for s in tickets
        .query(|t| t.tenant_id == 42 && t.open)
        .order_by(|t| t.id)
        .select(|t| SummaryProj { id: t.id, priority: t.meta.priority, weight: t.points * 2 })
    {
        seen.push(s);
    }
    assert_eq!(seen[1], Summary { id: 2, priority: Priority::Critical, weight: 16 });

    // --- The same query on three engines -------------------------------------------------------
    let sqlite = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&tickets)?));
    let docs = AsyncJsonDocDb::new(Arc::new(JsonDocStore::new(&tickets)?));

    let in_memory: Vec<Ticket> = tickets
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
    assert_eq!(ids(&in_memory), [5, 4, 1]);
    assert_eq!(in_memory, from_sqlite);
    assert_eq!(in_memory, from_docs);
    assert_eq!(sqlite.query(|t| t.open).count().await?, 4);
    assert!(docs.query(q!(|t| t.meta.priority == Priority::Low)).exists().await?);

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

### What the tour shows

- **Entities are plain structs.** `#[derive(Queryable)]` supports `bool`, `u64`, `i64`, `String`,
  `Option<_>` of those, unit enums with `#[derive(QueryableEnum)]`, and one level of
  `#[linq(nested)]` value structs. A field named `id` (or marked `#[linq(key)]`) is the unique key.
- **Two frontends, one API.** `.query`, `.order_by` and `.select` each take a closure. An
  unadorned closure returns `bool`, sort keys or a projection made of proxy fields and is captured
  by running it once per branch combination. `q!(|p| ..)` is rewritten at compile time and runs
  once. Both produce the same plan. `q!(Entity => |p| ..)` builds a specification that can be
  stored and reused; `ProxyOf<Entity>` names the closure argument in a helper function's signature.
- **Stable ordering.** `.order_by(a).order_by(b)` sorts by `b`, then `a`. There is no `.then_by()`.
  Sort tuples hold up to three keys; a key is a column or `(column, SortDir)`.
- **Stages are ordered.** `take(2).query(f)` and `query(f).take(2)` are different queries, and
  every engine honors the difference.
- **Destinations.** `Vec<T>`, `Option<T>`, `HashMap<K, V>` and `for` loops are chosen by type;
  `.count()` and `.exists()` are explicit. Slices answer immediately (`.into()`), provider handles
  are awaited, and `JsonDocStore` can also be queried synchronously (`.to_vec()?`, `.first()?`).
- **Projections.** One value, a tuple of up to six, or a `#[derive(Projection)]` struct.
- **Scoping.** `db.scoped(|p| ..)` returns a handle whose filter runs ahead of stage 0.

### Differences between the frontends

| | Unadorned closure | `q!` |
| --- | --- | --- |
| How it is captured | run once per branch combination of the entity's `bool`/enum fields, plus replays for data-dependent branches | rewritten at compile time, run once |
| Control flow | any pure Rust | `&&` `||` `!`, comparisons, arithmetic, `if`/`else`, `match` on unit enums and literals, `let`, calls to helper functions |
| Literal in one branch of a computed value | needs `.into()` (both branches must have one Rust type) | as written |
| Closure body side effects | observed many times; a value that changes between runs panics | observed once; captured expressions are evaluated eagerly |
| Entity size limit | at most 64 combinations of native `bool`/enum fields; mark cold flags `#[linq(val)]` | none |

## Verification

```sh
cargo test --workspace                                            # everything, including this README
PROPTEST_CASES=20000 cargo test -p linqr-integration --test algebra proptest
cargo bench -p linqr-integration                                  # capture and end-to-end timings
```

| What | Where | Result |
| --- | --- | --- |
| Capture, canonical form, replay drift trap, amplification ceilings | `crates/linqr/tests/capture.rs` | 5 pass |
| Compile-fail probes with recorded diagnostics | `crates/linqr/tests/ui`, `crates/linqr-sqlite/tests/ui` | 11 + 1 probes |
| Conformance kit self-check | `crates/linqr-conformance/tests/kit.rs` | 2 pass |
| SQLite: scoping, cache isolation, domain guards, certification | `crates/linqr-sqlite/tests/provider.rs` | 5 pass |
| Documents: certification | `crates/linqr-jsondoc/tests/conformance.rs` | 1 pass |
| Cross-provider behavior | `integration/tests` | 27 pass |
| Six-way property equivalence, two entities | `integration/tests/algebra.rs` | 20,000 cases each pass |

The property tests build every generated pipeline with both frontends and require one answer from
six executions: the stage-by-stage reference evaluator (closure plan and `q!` plan), the fused
template evaluator, SQLite (both plans) and the document provider (both plans), plus count and
existence on both providers. For the nested entity every sort ends in the unique key, so results
are compared as exact sequences.

### Conformance matrix

`certify` runs the suite against a driver, then against five deliberately broken drivers wrapped
around it, and requires each to be caught.

| Capability | Mandatory | `linqr-sqlite` | `linqr-jsondoc` |
| --- | --- | --- | --- |
| `BasicFilter` | yes | verified | verified |
| `NullableTwoValuedEq` | yes | verified | verified |
| `TotalOrderSort` | yes | verified | verified |
| `WindowTakeOffset` | yes | verified | verified |
| `WindowedCount` | yes | verified | verified |
| `WindowedExists` | yes | verified | verified |
| `MultiBlockStageBarrier` | | verified | verified |
| `Utf8ByteLen` | | verified | verified |
| `UnicodeCharCount` | | verified | verified |
| `EmbeddedNulDomainGuard` | | verified by rejecting the value | verified by executing it |
| `EnumDeclarationOrderSort` | | verified | verified |
| `EnumOrderedComparison` | | verified | verified |
| `NestedValuePath` | | verified | verified |

### Measured cost of capture

Release build, one Windows machine, single thread; `cargo bench -p linqr-integration` prints the
full table. Times are per call and are the spread of three runs; expect about 20% variation.

| Building a plan | Unadorned closure | `q!` |
| --- | --- | --- |
| filter, 1 comparison | 9 µs | 0.27 µs |
| filter, 2 bools + 3 comparisons | 12 µs | 2.5 µs |
| filter, or-heavy, 4 comparisons | 41–52 µs | 2.7 µs |
| `order_by`, 3 keys | 8–10 µs | 0.3 µs |
| `select`, `match` with guard | 12–17 µs | 2 µs |

| End to end: build, lower, cached artifact, execute `count` over 200 rows | Unadorned closure | `q!` |
| --- | --- | --- |
| SQLite, in memory | 26 µs | 17–20 µs |
| Document provider | 46 µs | 35 µs |

Capture is microseconds either way. Compiled artifacts are cached by plan shape, so a repeated
query pays for capture, lowering and execution only.

## Limits

- Providers: in-memory slices, SQLite (in-memory databases in the tests) and an in-process JSON
  document engine. The document pipeline is MongoDB-style but has not been run against MongoDB.
- One table or collection per entity. No joins, grouping or aggregates other than count and
  existence.
- One level of nested value struct; no `Option<Nested>`, nested collections or nested keys.
- Enums are stored as their variant name; ordering them in SQL uses a `CASE` rank expression.
- The document provider takes its document shape from `serde` and its paths from Rust field
  names; a `serde(rename)` on an entity makes the two disagree and nothing detects it.

## Documentation

- [VISION.md](VISION.md): why this exists and what it will not become.
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): the crates and the pipeline from closure to artifact.
- [docs/ROADMAP.md](docs/ROADMAP.md): the next engineering items.
- [docs/adr/](docs/adr/): the decisions behind the design, each with its evidence.
- [AGENTS.md](AGENTS.md): rules for contributors and coding agents.
