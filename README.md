# LinqR

**Ask your data a question in one line of Rust.**

Your team needs to know how many open tickets nobody has picked up.

<!-- example: readme_count -->
```rust
let waiting = tickets.query(|t| t.open && t.assignee.is_none()).count().run()?; // 2
```

Simple, and Rust gives you other ways to write it. But now you need the tickets
too. How do you get them without writing the condition twice?

Give the rule a name.

<!-- example: readme_rule -->
```rust
let unassigned = Ticket::filter(|t| t.open && t.assignee.is_none());

let count = tickets.apply(&unassigned).count().run()?; // 2
let rows = tickets.apply(&unassigned).run()?; // tickets 41 and 43
```

Which one should a reviewer open first? Keep the rule and say what you want from it.

<!-- example: readme_first -->
```rust
let first = tickets
    .apply(&unassigned)
    .order_by(|t| t.points.desc())
    .take(1)
    .run()?; // ticket 43
```

Then the tickets move into a database. The rule stays as it is.

<!-- example: readme_database -->
```rust
let count = table.apply(&unassigned).count().await?; // 2
```

SQLite does the counting and returns one number. For PostgreSQL the same rule
becomes `(("open") AND (("assignee" IS NULL)))`.

Now someone proposes a different rule: review every open ticket worth eight
points or more. The count is two either way. Did anything change?

<!-- example: readme_change -->
```rust
let proposed = Ticket::filter(|t| t.open && t.points >= 8);
let joining = proposed.except(&unassigned);
let leaving = unassigned.except(&proposed);

let joins = tickets.apply(&joining).select(|t| t.id).run()?; // [42]
let leaves = tickets.apply(&leaving).select(|t| t.id).run()?; // [41]
```

A rule is a value, so you can take one away from another.
Ticket 42 joins the queue and ticket 41 leaves it.
With no tickets at all, LinqR can still [build one that only the new rule accepts](docs/wiki/Test-a-rule.md).

The team adopts the new rule and wants the dashboard to keep up as tickets arrive.

<!-- example: readme_feed -->
```rust
let reviews = proposed.count();
let updates = feed.changes(&reviews); // 1, then 2
```

[Run it in a new project](docs/wiki/Run-the-example.md) · [Follow the tour](https://github.com/sylin-org/LinqR/wiki) · [Connect your own database](docs/PROVIDERS.md) · [Look up an operator](docs/QUICKSHEET.md)

<details>
<summary>The four tickets behind these answers</summary>

| Ticket | Open | Assignee | Points |
| ---: | :---: | --- | ---: |
| 41 | Yes | — | 3 |
| 42 | Yes | Jo | 8 |
| 43 | Yes | — | 13 |
| 44 | No | — | 21 |

</details>

## How can a closure do that?

`#[derive(Queryable)]` gives `Ticket` a typed stand-in for a row. LinqR runs
your closure against it and records the comparisons it makes and the branches
it takes. A misspelled field or a mismatched type is a compile error. Values
the closure captures become bound parameters.

Keep the closure pure, because LinqR may run it more than once. `q!` builds
the same plan in a single pass when an expression has many branches.
[Capture rules and limits](docs/QUERY.md#capture-a-predicate)

A source that can't preserve a query's meaning [returns an error](docs/PROVIDERS.md#errors).
A database adapter never fetches rows to finish the work in your process.

## Quick start

LinqR is in [Prelude](VISION.md#prelude), and APIs can change between releases.

1. Add `linqr` under `[dependencies]` in `Cargo.toml`. Add `rev = "…"` to pin a
   revision, and use the same one for [every LinqR crate](docs/COMPATIBILITY.md#choose-dependencies).

   ```toml
   linqr = { git = "https://github.com/sylin-org/LinqR" }
   ```

2. Import the prelude and derive `Queryable` on your type.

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

3. Ask a `Vec<Ticket>` the first question above. Use `.run()?`, or `.await?` in async code.

[Run the ticket example](docs/wiki/Run-the-example.md) builds the whole program
with one crate and four rows. It needs no server and no async runtime.

Using a coding agent? Point it at [skills/linqr/SKILL.md](skills/linqr/SKILL.md) or
install the skill with `npx skills add sylin-org/LinqR`.

## Where to go next

| To | Start here |
| --- | --- |
| Learn it by following one problem | [The tour](https://github.com/sylin-org/LinqR/wiki) picks up where this page stops |
| Set up a coding agent to use LinqR | [Agent skill](skills/linqr/SKILL.md) (`npx skills add sylin-org/LinqR`) · [Quicksheet](docs/QUICKSHEET.md) |
| Connect a database, a feed or a directory | [Choosing a source](docs/PROVIDERS.md) |
| Look up an operator | [Quicksheet](docs/QUICKSHEET.md) · [Query reference](docs/QUERY.md) |
| Make sense of a compiler error | [Read a compiler error](docs/DIAGNOSTICS.md) |
| See a problem like yours solved | [Worked examples](docs/SCENARIOS.md) |
| Reuse a rule for validation or authorization | [Validate a batch](docs/SCENARIOS.md#12-validate-a-batch-and-audit-stored-rows) · [Share a filter with a policy engine](docs/SCENARIOS.md#15-reuse-a-filter-at-a-policy-boundary) |
| Compare it with .NET LINQ | [Capability matrix](docs/LINQ-COMPARISON.md) |
| Check the evidence | [What each source is tested for](docs/PROVIDERS.md#conformance-matrix) · [Tests and benchmarks](docs/VERIFICATION.md) |
| Know what can change | [Compatibility](docs/COMPATIBILITY.md) · [Roadmap](docs/ROADMAP.md) |
| Add a source of your own | [Adapter guide](docs/ADAPTERS.md) |
| Understand the design | [Vision](VISION.md) · [Architecture](docs/ARCHITECTURE.md) · [Decisions](docs/adr/README.md) |

Licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your choice · Development and architecture assisted by AI: [AI declaration and BoM](AI-DECLARATION.md).
