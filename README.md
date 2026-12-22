# LinqR

**An embeddable query engine for Rust.** Define a rule once. Run it on
your data, follow the answer as it changes and give your application a
query language.

Which tickets need review? The queue, the dashboard and the API all need the
same definition. When the rule changes, you also want to know who joins the
queue and who leaves.

LinqR turns a Rust expression into a typed value you can inspect, compose and
run. Start with a slice and a single derive. Add a database, a stream or a
query language to your application when you need one.

- **Ask** for rows, projections, joins, groups or totals. A saved question
  carries the operations in the order you wrote them.
- **Observe** a running total on a feed, refresh a database answer on a
  signal, or classify a row entering or leaving a filter.
- **Check** a batch against domain rules and compare two filters, even when
  you have no example data.
- **Expose** selected data through a scoped source. Optional adapters
  accept text or JSON queries and describe permitted operations to tools.

The default core depends directly on its own macro crate. Your row type
needs neither `Clone` nor `Serialize`. Your application chooses the drivers,
runtime and transport.

[Try the example](#quick-start) · [Embed a query language](#embed-a-query-language) ·
[Supported operations](docs/PROVIDERS.md#conformance-matrix) ·
[Design and roadmap](docs/ROADMAP.md)

## One rule for a review queue

Your team needs to know how many open tickets nobody has picked up.

<!-- example: readme_count -->
```rust
let waiting = tickets.query(|t| t.open && t.assignee.is_none()).count().run()?; // 2
```

Now the team wants the list of tickets, a count in PostgreSQL and a live
dashboard. All three can share the same condition.

### 1. Give the rule a name

<!-- example: readme_rule -->
```rust
let unassigned = Ticket::filter(|t| t.open && t.assignee.is_none());

let count = tickets.apply(&unassigned).count().run()?; // 2
let rows = tickets.apply(&unassigned).run()?; // tickets 41 and 43
```

Order the matches and ask for the highest-scoring ticket.

<!-- example: readme_first -->
```rust
let first = tickets
    .apply(&unassigned)
    .order_by(|t| t.points.desc())
    .take(1)
    .run()?; // ticket 43
```

### 2. Run the same rule on a table

<!-- example: readme_database -->
```rust
let count = table.apply(&unassigned).count().await?; // 2
```

SQLite or PostgreSQL executes this count and returns one number.
For PostgreSQL, `&unassigned` compiles to `(("open") AND (("assignee" IS NULL)))`.
Use an existing SQLx pool or transaction.

### 3. Check who enters and leaves the queue

A reviewer proposes taking every open ticket worth at least eight points.
Both rules select two tickets. Are they the same two?

<!-- example: readme_change -->
```rust
let proposed = Ticket::filter(|t| t.open && t.points >= 8);
let joining = proposed.except(&unassigned);
let leaving = unassigned.except(&proposed);

let joins = tickets.apply(&joining).select(|t| t.id).run()?; // [42]
let leaves = tickets.apply(&leaving).select(|t| t.id).run()?; // [41]
```

Ticket 42 joins and 41 leaves. To ask whether the rules *could* disagree
even with an empty queue, enable `verify`. For supported expressions it can
[construct a counterexample](docs/wiki/Test-a-rule.md) or prove a relationship.
An unsupported expression or an exhausted search budget yields `Unknown`.

### 4. Choose what to follow

Suppose the four tickets arrive once each. Count how many qualify as they
arrive with `linqr-stream`.

<!-- example: readme_feed -->
```rust
let reviews = proposed.clone().count();
let updates = feed.changes(&reviews); // emits 1, then 2
```

If ticket 42 closes, the number of qualifying arrivals stays at two. The
current queue shrinks to one. Use [`watch_on`](docs/SCENARIOS.md#19-render-a-total-and-follow-updates)
to refresh the current count when the source signals a change.

If you have the old and new ticket, ask the filter directly what changed.

<!-- example: readme_transition -->
```rust
let before = &tickets[1]; // ticket 42
let after = Ticket { id: 42, open: false, assignee: Some("Jo".into()), points: 8 };
assert_eq!(proposed.classify(Some(before), Some(&after))?, Transition::Exited);
```

### 5. Limit what a caller can ask

For a table whose rows also carry a tenant ID, seal the tenant restriction
before applying caller-supplied filters and windows.

<!-- example: readme_scope -->
```rust
let tenant_table = table.scoped(|t| t.tenant_id == current_tenant);
```

Use a `Permit` to control which columns a caller can read, filter or sort.
[`linqr-wire`](adapters/linqr-wire/README.md) can generate a JSON Schema and
an MCP tool descriptor from those permissions. Your application authenticates
the caller and serves the tool.

<details>
<summary><strong>The four tickets behind examples 1–4</strong></summary>

| Ticket | Open | Assignee | Points |
| ---: | :---: | --- | ---: |
| 41 | Yes |  -  | 3 |
| 42 | Yes | Jo | 8 |
| 43 | Yes |  -  | 13 |
| 44 | No |  -  | 21 |

</details>

---

## Embed a query language

A support console can accept a query like this one.

```text
tickets where open = true and points >= 8 orderby points desc select id, points
```

Register the ticket type with [`linqr-codec`](adapters/linqr-codec/README.md).
It resolves fields against the derived schema and produces a `WireQuery`.
A JSON client can send that same request directly. Bind either request to
the caller's restricted source and execute it through `linqr-wire`.

The application decides which entities to register, how to interpret custom
clauses and which grants apply. [See the execution paths](docs/ARCHITECTURE.md#embedding-linqr).
When using the codec from this branch, take all crates from the
[same checkout or revision](docs/COMPATIBILITY.md#choose-dependencies).

## How can a Rust closure do that?

`#[derive(Queryable)]` generates a typed stand-in for a row. LinqR runs a
pure closure against that proxy and records the comparisons and branches.
Rust checks the field names and types. Captured values become parameters.

A closure may run more than once to explore short-circuit branches. For
branch-heavy expressions, `q!` lowers syntax in one pass.
[Capture rules and limits](docs/QUERY.md#capture-a-predicate) explain both forms.

A source must preserve the meaning of each supported operation. A feed,
for example, refuses an unbounded sort before polling. Execution costs also
depend on the source. Some adapters evaluate part of a query locally.
Check the [provider guide](docs/PROVIDERS.md) for execution details and
the [conformance matrix](docs/PROVIDERS.md#conformance-matrix) for tested behavior.

## Pick your entry point

| Starting point | What LinqR gives you | Where to look |
| --- | --- | --- |
| **Rust (`SQLx` / `Itertools`)** | Dynamic filters (`.when`, `.when_some`), stateless keyset pagination (`.seek_after`), index DDL advice, and zero-Tokio core that works inside your existing `sqlx` pools & transactions. | [Operator quicksheet](docs/QUICKSHEET.md) · [Providers & SQLx](docs/PROVIDERS.md) |
| **.NET (`LINQ` / `EF Core`)** | Detached `Plan` & `Filter` values (`Specification` pattern), direct `left_join` & semi-joins (`has`/`lacks`), single-pass `summarize`, and `#[rules]` domain policies. | [.NET LINQ capability matrix](docs/LINQ-COMPARISON.md) |
| **Live applications** | A running answer over arrivals, refreshed answers on signals and routing for standing filters. | [Stream examples](adapters/linqr-stream/README.md) · [Choosing an observation](docs/ARCHITECTURE.md#what-is-changing) |
| **AI Agents & Multi-Tenant APIs** | Sealed `.scoped(..)` tenant handles, deny-by-default `Guard` column permissions, field veiling, Cedar policy lifting, and `linqr-wire` JSON / MCP descriptors. | [Worked scenarios](docs/SCENARIOS.md) · [Choosing a source](docs/PROVIDERS.md) |

---

## Quick start

> **[Prelude](VISION.md#prelude)** covers releases before 1.0. APIs can change between releases. This README describes the checked-out revision.

1. Add `linqr` to your project ([add adapters](docs/COMPATIBILITY.md#choose-dependencies) like `linqr-sqlite`, `linqr-sqlx`, `linqr-mongodb`, or `linqr-stream` as needed):

   ```sh
   cargo add linqr
   ```

2. Import the prelude and derive `Queryable` on your row struct:

   <!-- example: ticket -->
   ```rust
   use linqr::prelude::*;

   #[derive(Debug, Queryable)]
   struct Ticket {
       id: i64,
       open: bool,
       assignee: Option<String>,
       points: i64,
   }
   ```

3. Query a `Vec<Ticket>` right away with `.run()?`, or `.await?` in async code - no database server or async runtime required. ([Build the standalone 4-row example](docs/wiki/Run-the-example.md))

**Using a coding agent?** Point it at [`skills/linqr/SKILL.md`](skills/linqr/SKILL.md) or install the repository skill directly:
```sh
npx skills add sylin-org/LinqR
```

---

## Documentation map

| Goal | Start here |
| --- | --- |
| Learn step-by-step through one problem | [The Wiki Tour](https://github.com/sylin-org/LinqR/wiki) |
| Look up an operator or semantic rule | [Operator quicksheet](docs/QUICKSHEET.md) · [Query reference](docs/QUERY.md) |
| Choose a database, file, stream or wire adapter | [Choosing a source & conformance matrix](docs/PROVIDERS.md) |
| Validate batches, audit rows, or bridge Cedar / Garde | [Batch validation](docs/SCENARIOS.md#12-validate-a-batch-and-audit-stored-rows) · [Policy boundary](docs/SCENARIOS.md#15-reuse-a-filter-at-a-policy-boundary) |
| Troubleshoot a trait or macro error | [Reading compiler diagnostics](docs/DIAGNOSTICS.md) |
| Build and certify a new storage adapter | [Adapter author guide](docs/ADAPTERS.md) · [Verification & benchmarks](docs/VERIFICATION.md) |
| Understand the architecture, ADRs, and roadmap | [Vision](VISION.md) · [Architecture](docs/ARCHITECTURE.md) · [ADRs](docs/adr/README.md) · [Architecture proposal and delivery plan](docs/ROADMAP.md) |

Licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your choice · Development and architecture assisted by AI: [AI declaration and BoM](AI-DECLARATION.md) · [Security policy](SECURITY.md).
