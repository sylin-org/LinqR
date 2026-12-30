# Build a queue

[The LinqR tour](Home.md) · Back to [Run your first query](Run-the-example.md)

Which unassigned ticket has the highest estimate? Start with the original four tickets in [the first program](Run-the-example.md). Add this block before `Ok(())`.

<!-- example: wiki_first -->
```rust
let waiting = Ticket::rule(|t| t.open && t.assignee.is_none());
let first = waiting.on(&tickets).order_by(|t| t.points.desc()).first()?;
if let Some(ticket) = first {
    println!("Next ticket: {}", ticket.id);
}
```

Ticket 43 wins with 13 points. If nobody is waiting, `first` is `None`.

## Saving an ordering

Save the ranking separately to use it for assigned tickets too.

<!-- example: wiki_rank -->
```rust
let ranked = Ticket::plan().order_by(|t| (t.points.desc(), t.id));
```

`ranked` sorts by `points` descending and breaks ties by `id`. It holds no data and can be applied to any `Ticket` source.

## Why stage order matters

You have two review slots. Should a closed ticket use one?

<!-- example: wiki_windows -->
```rust
let biggest = ranked.on(&tickets).take(2);
let open_in_top_two = biggest.query(|t| t.open).select(|t| t.id).all()?;

let open = ranked.on(&tickets).query(|t| t.open);
let top_two_open = open.take(2).select(|t| t.id).all()?;
println!("{open_in_top_two:?} versus {top_two_open:?}");
```

| Operation | Take two, then filter | Filter, then take two |
| --- | --- | --- |
| Ranked IDs | 44, 43, 42, 41 | 44, 43, 42, 41 |
| First operation | 44, 43 | 43, 42, 41 |
| Second operation | 43 | 43, 42 |

Ticket 44 has the highest estimate at 21 points. It's closed, so filtering first frees up a slot for 42. LinqR preserves this order on a database too.

## Summarizing a slice of the queue

<!-- example: wiki_workload -->
```rust
let next_two = ranked.on(&tickets).query(|t| t.open).take(2);
let (jobs, points) = next_two.aggregate(|t| (t.count(), t.points.sum()))?;
println!("{jobs} tickets, {points} points");
```

`aggregate` computes both the count and the 21-point sum in one pass. For larger queues, you can [pull pages on demand](../SCENARIOS.md#8-pull-the-next-page-when-the-caller-asks) or [group tickets by owner](../SCENARIOS.md#5-how-is-open-work-split-between-owners).

Continue to [Follow the count](Follow-a-count.md).
