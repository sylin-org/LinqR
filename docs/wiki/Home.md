# The LinqR tour

LinqR runs typed Rust queries over collections, databases, streams, and consoles.

The tour follows a small set of four support tickets, starting with a dashboard count of open tickets that have no owner:

<!-- example: wiki_count -->
```rust
let count = tickets.query(|t| t.open && t.assignee.is_none()).count().run()?;
// result: 2
```

| Ticket | Open | Assignee | Points |
| ---: | :---: | --- | ---: |
| 41 | Yes | — | 3 |
| 42 | Yes | Jo | 8 |
| 43 | Yes | — | 13 |
| 44 | No | — | 21 |

Tickets 41 and 43 need owners. Across the six lessons below, you will run the same query against a database, track changes when Jo picks up ticket 41, compare rule changes, and expose a text console for the support team.

1. [Run your first query](Run-the-example.md): use one filter for the dashboard, the queue, and a handoff audit.
2. [Build a queue](Build-a-queue.md): rank tickets and see how stage order changes results.
3. [Follow the count](Follow-a-count.md): query SQLite, stream rows incrementally, and follow an arrival stream.
4. [Watch the queue](Watch-a-queue.md): classify row edits, route changes to multiple subscribers, and refresh on signals.
5. [Test a new rule](Test-a-rule.md): diff two filters against existing tickets and generate witness rows when you have no data.
6. [Build a query language](Build-a-query-language.md): parse console commands and add a custom `watch` flag.

For execution plans and error behavior, see [Inspect a query](Inspect-a-query.md). If you use a coding assistant, see [Teach your agent LinqR](../AGENT-SKILL.md). For direct lookups, browse the [recipes](../SCENARIOS.md) or the [operator quicksheet](../QUICKSHEET.md).
