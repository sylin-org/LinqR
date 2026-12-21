---
name: linqr
description: >-
  Use when writing, reviewing, or refactoring Rust code that queries collections,
  databases, or live streams with LinqR, or defines domain entities, filters,
  policies, row/column guards, static filter proofs, and standing-query routers.
---

# Using LinqR

LinqR separates the meaning of a query from the source that executes it. Import
`linqr::prelude::*`, derive `Queryable` on domain structs and unit enums, and
run the same `Filter<T>`, `Plan`, or `Question` against Rust collections,
relational or document databases, and live streams.

## Manifest and crate layout

Add `linqr` and the adapter crates you use. Each adapter requires the core
release it was built with, so Cargo keeps every LinqR crate on one version.

```sh
cargo add linqr linqr-sqlite
```

An API can change between releases before `1.0.0`. To build from the
repository instead, give every LinqR crate the same `git` URL and `rev`.

- Keep domain crates on `linqr` alone. It pulls in no database driver, no async
  runtime, and no `serde`.
- Default features enable `policy` (`#[rules]`, `Policy<T>`) and `guard`
  (`Guard`, `Permit<T>`). Optional features add `verify` (static filter proofs
  and counterexample witnesses), `router` (`Router<T>` standing-query matching),
  `full`, and external column types (`uuid`, `chrono`, `time`, `rust_decimal`).

## Core pattern

```rust
use linqr::prelude::*;

#[derive(Queryable, Clone, Copy, Debug, PartialEq)]
enum Priority { Low, High, Critical }

#[derive(Queryable, Debug, PartialEq)]
struct Ticket {
    id: u64,
    tenant_id: u64,
    open: bool,
    assignee: Option<String>,
    points: i64,
    priority: Priority,
}

#[derive(Projection, Debug, PartialEq)]
struct Summary {
    id: u64,
    points: i64,
}

#[rules]
impl Ticket {
    #[must("POINTS")]
    fn non_negative(&self) -> bool { self.points >= 0 }
}

fn main() -> Result<(), linqr::EvalError> {
    let tickets = vec![
        Ticket { id: 1, tenant_id: 42, open: true, assignee: None, points: 3, priority: Priority::Low },
        Ticket { id: 2, tenant_id: 42, open: true, assignee: Some("Jo".into()), points: 8, priority: Priority::High },
        Ticket { id: 3, tenant_id: 42, open: true, assignee: None, points: 13, priority: Priority::Critical },
        Ticket { id: 4, tenant_id: 99, open: true, assignee: None, points: 21, priority: Priority::Critical },
    ];

    // Name reusable predicates and combine them with &, |, !, or .except(..).
    let unassigned = Ticket::filter(|t| t.open && t.assignee.is_none());
    let urgent = Ticket::filter(|t| t.open && t.priority >= Priority::High);
    let newly_included = urgent.except(&unassigned);

    // Save a detached question once; ask collections, databases, or feeds.
    let workload = Ticket::plan()
        .query(|t| t.open)
        .summarize(|g| (g.count(), g.sum(|t| t.points)));

    // Seal a mandatory tenant scope before caller stages; borrow to reuse it.
    let tenant = (&tickets).scoped(|t| t.tenant_id == 42);
    assert_eq!((&tenant).ask(&workload).run()?, (3, 24));

    let summaries = (&tenant)
        .apply(&unassigned)
        .order_by(|t| t.points.desc())
        .select(|t| Summary(t.id, t.points))
        .run()?;
    assert_eq!(summaries, vec![Summary { id: 3, points: 13 }, Summary { id: 1, points: 3 }]);

    // q! captures multi-branch expressions in one AST pass.
    let joined = (&tenant).apply(&newly_included).select(q!(|t| t.id)).run()?;
    assert_eq!(joined, vec![2]);

    assert!(tickets.audit(&Ticket::policy()).run()?.is_empty());
    Ok(())
}
```

## Semantic rules and common traps

- **Pure closures vs. `q!`.** Query closures run against a typed proxy and may
  run more than once to trace branches. Keep closures pure and terminating (no
  I/O or state mutation). Use `q!(|t| ..)` for single-pass AST capture on
  branch-heavy expressions or multi-row joins (`q!(|a, b| ..)`).
- **Minimal entity derives.** `#[derive(Queryable)]` works on structs (including
  nested structs and `Option<Nested>`) and unit enums without `Clone` or
  `serde`. A non-nullable field named `id` provides `HasKey` for `.find(key)`
  (override with `#[linqr(key)]` on one to eight fields for custom or composite
  keys). Custom output structs use `#[derive(Projection)]`, which generates
  `Summary(..)` for closures and accepts `Summary { .. }` inside `q!`. Optional
  SQL table/column renames use `#[relational(..)]` from `linqr-store`. Call
  `table.verify().await?` (or `db.verify::<T>().run()?`) on SQLite or PostgreSQL
  to check live table columns, nullability, unique keys, and `COLLATE "C"`.
- **Stage order stays as written.** `tickets.take(10).query(|t| t.open)` filters
  the first 10 rows; `tickets.query(|t| t.open).take(10)` takes the first 10
  open rows. Never assume a later filter moves ahead of `take` or `skip`.
- **Two-valued missing values and enum ordering.** Predicates return `bool`.
  `None == None` and `None != Some(x)` are `true`; ordered comparisons (`<`,
  `<=`, `>`, `>=`) with a missing operand return `false`. Test presence with
  `.is_none()` or `.is_some()`. Enums compare in variant declaration order;
  customize their canonical symbol names (used across `linqr-wire`, `explain`,
  and storage adapters) with `#[linqr(rename_all = "snake_case")]` and/or
  per-variant `#[linqr(rename = "...")]` on `#[derive(Queryable)]` unit enums.
- **Policies: gates vs. audits.** `validate` and `triage` enforce `#[must]`
  (`RuleSeverity::Must`) rules only. `audit(&policy)` and `audit_slice` push
  down and explain every rule in the policy (`Must` and `Warn`, preserving
  `RuleSeverity`); narrow with `policy.only(RuleSeverity::Must)` or
  `policy.only(RuleSeverity::Warn)` when auditing one severity.
- **Lazy `Exec`, borrows, and row ownership.** Every terminal returns a lazy
  `Exec`. Call `.run()?` on synchronous sources (`Vec`, slices, `Sqlite`,
  `JsonDoc`, `MongoSync`) or `.await?` on any source. A query with no terminal
  runs the same way and returns all its rows, so `.all()` is optional.
  Unprojected queries on a borrowed slice or `Vec` return `Vec<&T>` (use
  `.into_source()` to move owned `T`s); database `Dataset`s and `Feed` return
  `Vec<T>`. Tables and collections borrow implicitly, while `scoped`, `permit`,
  and `guarded` return owned handles that you borrow (`(&tenant).query(..)`) to
  query repeatedly.
- **Honest engine errors and explicit seams.** Database adapters never silently
  fetch rows into application memory to finish unsupported work or cross-database
  joins. Out-of-range values, NaN, integer/decimal overflow, or inexact `Decimal`
  division return `EvalError` or `StorageError`. To join across different
  backends (for example SQLite + `Vec` + MongoDB), opt in explicitly with
  `.seam()` or `.seam_async()`.

## Choosing an adapter

| Source | Crate | Entry point |
| --- | --- | --- |
| Bundled SQLite (sync & async, zero Tokio) | `linqr-sqlite` | `Sqlite::in_memory()?`, `Sqlite::open(path)?` |
| PostgreSQL or SQLx SQLite | `linqr-sqlx` | `Postgres::pool(pool)`, `Postgres::tx(&mut tx)`, `SqlxSqlite::pool(pool)` |
| MongoDB (async & sync) | `linqr-mongodb` | `Mongo::db(&db)`, `MongoSync::db(&db)` |
| In-memory JSON documents | `linqr-jsondoc` | `JsonDoc::new()` |
| Live row streams & invalidation | `linqr-stream` | `Feed::new(stream)`, `feed.changes(&question)`, `table.watch_on(&question, signals)` |
| Filesystem entries & live changes | `linqr-fs` | `Entries` |
| Cedar policies, Garde validation, JSON/MCP wire | `linqr-cedar`, `linqr-garde`, `linqr-wire` | Policy lifting, struct validation, `Guard`-filtered JSON/MCP query execution |

## Further reference

- Operator cheat sheet (`Exec`, `Rows`, `Pages`, `Monitor`, joins, `verify`, `Router`): https://github.com/sylin-org/LinqR/blob/main/docs/QUICKSHEET.md
- Query semantics, column types, capture limits, and grouping: https://github.com/sylin-org/LinqR/blob/main/docs/QUERY.md
- Database providers, existing connections, and conformance matrix: https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md
- End-to-end worked scenarios: https://github.com/sylin-org/LinqR/blob/main/docs/SCENARIOS.md
