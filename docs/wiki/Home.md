# The LinqR tour

Start with [a Rust program you can run](Run-the-example.md). It counts open tickets without owners and lists their IDs.

## Which tickets still need an owner?

A support team has four tickets.

| Ticket | Open | Assignee | Points |
| ---: | :---: | --- | ---: |
| 41 | Yes | None | 3 |
| 42 | Yes | Jo | 8 |
| 43 | Yes | None | 13 |
| 44 | No | None | 21 |

<!-- example: wiki_count -->
```rust
let waiting = Ticket::rule(|t| t.open && t.assignee.is_none());
let queue = waiting.on(&tickets).select(|t| t.id).all()?;
```

The answer is `[41, 43]`. Jo already owns 42 and ticket 44 is closed.

| What do you need to know? | Try it |
| --- | --- |
| Can we hand off the queue? | [Audit open tickets](Run-the-example.md#is-the-queue-ready-for-handoff) |
| Which two should we tackle first? | [Rank the queue](Build-a-queue.md) |
| How many have arrived? | [Ask a vector, SQLite and a feed](Follow-a-count.md) |
| Jo takes 41. Who needs an update? | [Watch the queue](Watch-a-queue.md) |
| Would a different rule pick different tickets? | [Compare rules, even on an empty database](Test-a-rule.md) |
| What may an operator or an agent see? | [Offer a console and JSON tool](Build-a-query-language.md) |
| Does SQLite compute the count? | [Inspect the query](Inspect-a-query.md) |
| Can Rust finish a filter that SQLite can’t run? | [Limit the rows sent to Rust](Inspect-a-query.md#when-sqlite-cant-run-a-filter) |

## Which disk just filled up?

One disk fills up just as another recovers. The count stays the same. [From five numbers to a live monitor](From-five-numbers-to-a-live-monitor.md) shows how to spot the swap. You can [run the monitor](../../examples/disk_monitor/README.md) with sample readings.

[Recipes](../SCENARIOS.md) · [Operator quicksheet](../QUICKSHEET.md) · [Coding agent playbooks](../AGENT-SKILL.md)
