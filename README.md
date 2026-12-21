# LinqR

**Write a data rule once in Rust. Run it across memory, SQL, document stores, live streams, and governed agent APIs with identical semantics.**

Most applications end up writing the same business logic four times: as a Rust predicate in domain code, a `WHERE` clause in SQL, a filter on an event stream, and a validation or authorization check at the API boundary.

**LinqR** turns ordinary Rust closures (and `q!` expressions) into portable, source-free query plans and verifiable rules:

- **One rule, every tier:** Bind the exact same `Filter`, `Plan`, or `Question` to `Vec` / slices, **SQLite**, **PostgreSQL** (`sqlx`), **MongoDB**, **JSON documents**, or **async streams**.
- **Preserve or refuse:** No silent in-process row fetching and no dialect drift. If a backend cannot preserve a query's exact meaning (checked arithmetic, missing-value logic, Unicode case folding), it returns a typed error upfront.
- **Zero-bloat core:** `linqr` has **no `tokio` and no `serde` dependency**, requires neither `Clone` nor `Serialize` on your structs, and executes synchronously (`.run()?`) or asynchronously (`.await?`).
- **Built-in governance & formal proofs:** Seal multi-tenant row scopes, mask sensitive columns, prove whether a policy change widens access before deploying, and expose bounded JSON / MCP query endpoints via `linqr-wire`.

---

## See it in 60 seconds

Your team needs to know how many open tickets nobody has picked up.

<!-- example: readme_count -->
```rust
let waiting = tickets.query(|t| t.open && t.assignee.is_none()).count().run()?; // 2
```

Simple - and for a one-off `Vec` pass, standard Rust iterators work fine too. But now you need the tickets themselves, and soon that logic will need to run in PostgreSQL, on a live dashboard feed, and behind a tenant boundary. How do you avoid rewriting the condition every time?

### 1. Give the rule a name

<!-- example: readme_rule -->
```rust
let unassigned = Ticket::filter(|t| t.open && t.assignee.is_none());

let count = tickets.apply(&unassigned).count().run()?; // 2
let rows = tickets.apply(&unassigned).run()?; // tickets 41 and 43
```

Compose ordering and windows onto the rule without mutating or consuming your data:

<!-- example: readme_first -->
```rust
let first = tickets
    .apply(&unassigned)
    .order_by(|t| t.points.desc())
    .take(1)
    .run()?; // ticket 43
```

### 2. Move to SQL or MongoDB, keep the rule untouched

<!-- example: readme_database -->
```rust
let count = table.apply(&unassigned).count().await?; // 2
```

SQLite or PostgreSQL executes the count server-side and returns one number. For PostgreSQL, `&unassigned` compiles to `(("open") AND (("assignee" IS NULL)))` - plugging directly into your existing `sqlx` pool or active transaction.

### 3. Diff and prove rule changes before they ship

Someone proposes a new triage rule: review every open ticket worth 8 points or more. The total count is `2` either way. Did the actual queue change?

<!-- example: readme_change -->
```rust
let proposed = Ticket::filter(|t| t.open && t.points >= 8);
let joining = proposed.except(&unassigned);
let leaving = unassigned.except(&proposed);

let joins = tickets.apply(&joining).select(|t| t.id).run()?; // [42]
let leaves = tickets.apply(&leaving).select(|t| t.id).run()?; // [41]
```

Because a rule is a value, you can take set differences across predicates or use the `verify` feature to formally prove subset relationships and [synthesize a concrete `Ticket` counterexample](docs/wiki/Test-a-rule.md) even when your database is empty.

### 4. Subscribe to live changes

The team adopts the new rule and wants a live feed to emit updates only when the answer changes:

<!-- example: readme_feed -->
```rust
let reviews = proposed.count();
let updates = feed.changes(&reviews); // emits 1, then 2
```

### 5. Seal tenant boundaries and expose safe API / MCP queries

When external clients or AI agents query your schema, seal mandatory row scopes ahead of caller stages and attach column `Guard` / `Permit` rules:

<!-- example: readme_scope -->
```rust
let tenant_table = table.scoped(|t| t.tenant_id == current_tenant);
```

Pair a guarded source with `linqr-wire` to expose bounded JSON queries and MCP tool descriptors - enforcing row limits, masking sensitive fields, and rejecting unpermitted columns before operands are even read.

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

## How can a Rust closure do that?

Rust closures compile to opaque machine code - there are no runtime expression trees like C#'s `IQueryable`.

`#[derive(Queryable)]` generates a typed proxy stand-in for `Ticket`. When you write `|t| t.open && t.assignee.is_none()`, LinqR runs your closure against that stand-in and records the comparisons and branches it takes into an arena-backed query plan:

- **Compile-time safety:** Misspelled fields and mismatched types fail at `cargo check`. Captured local variables become bound parameters.
- **Bounded & deterministic:** Keep closures pure, as LinqR may replay branches to trace short-circuiting `&&` / `||` decisions. For deeply branching logic, `q!` and `filter!` lower expressions into the exact same plan in a single compile-time pass. ([Capture rules and limits](docs/QUERY.md#capture-a-predicate))
- **Strict backend conformance:** Every database adapter is certified against a 42-capability suite (and mutation-tested against 27 altered drivers). A database adapter **never** silently pulls rows into memory to finish unsupported work in your process - it [returns a typed refusal](docs/PROVIDERS.md#errors).

---

## Pick your entry point

| Coming from... | What LinqR gives you | Where to look |
| --- | --- | --- |
| **Rust (`SQLx` / `Itertools`)** | Dynamic filters (`.when`, `.when_some`), stateless keyset pagination (`.seek_after`), index DDL advice, and zero-Tokio core that works inside your existing `sqlx` pools & transactions. | [Operator quicksheet](docs/QUICKSHEET.md) · [Providers & SQLx](docs/PROVIDERS.md) |
| **.NET (`LINQ` / `EF Core`)** | Detached `Plan` & `Filter` values (`Specification` pattern), direct `left_join` & semi-joins (`has`/`lacks`), single-pass `summarize`, and `#[rules]` domain policies. | [.NET LINQ capability matrix](docs/LINQ-COMPARISON.md) |
| **AI Agents & Multi-Tenant APIs** | Sealed `.scoped(..)` tenant handles, deny-by-default `Guard` column permissions, field veiling, Cedar policy lifting, and `linqr-wire` JSON / MCP descriptors. | [Worked scenarios](docs/SCENARIOS.md) · [Choosing a source](docs/PROVIDERS.md) |

---

## Quick start

> **Status:** LinqR is currently in **[Prelude](VISION.md#prelude)** (`0.x`). Core semantics are heavily conformance-tested, while public APIs may evolve between releases before `1.0`.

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
| Connect SQLite, Postgres, Mongo, JSON, Feeds, or Wire | [Choosing a source & conformance matrix](docs/PROVIDERS.md) |
| Validate batches, audit rows, or bridge Cedar / Garde | [Batch validation](docs/SCENARIOS.md#12-validate-a-batch-and-audit-stored-rows) · [Policy boundary](docs/SCENARIOS.md#15-reuse-a-filter-at-a-policy-boundary) |
| Troubleshoot a trait or macro error | [Reading compiler diagnostics](docs/DIAGNOSTICS.md) |
| Build and certify a new storage adapter | [Adapter author guide](docs/ADAPTERS.md) · [Verification & benchmarks](docs/VERIFICATION.md) |
| Understand the architecture, ADRs, and roadmap | [Vision](VISION.md) · [Architecture](docs/ARCHITECTURE.md) · [ADRs](docs/adr/README.md) · [Roadmap](docs/ROADMAP.md) |

Licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your choice · Development and architecture assisted by AI: [AI declaration and BoM](AI-DECLARATION.md) · [Security policy](SECURITY.md).
