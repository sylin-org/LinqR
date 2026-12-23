# Build a queue

[The LinqR tour](Home.md) · 2 of 6

To pick the largest unassigned ticket first, add these lines before `Ok(())` in the [ticket project](Run-the-example.md) (each lesson starts from the original four tickets):

<!-- example: wiki_first -->
```rust
let waiting = Ticket::filter(|t| t.open && t.assignee.is_none());
let first = tickets.apply(&waiting).order_by(|t| t.points.desc()).take(1).run()?;
println!("Next ticket: {}", first[0].id);
```

This prints ticket 43 (13 points) ahead of ticket 41 (3 points).

## Saving an ordering

If you need the same ranking for assigned tickets too, save it as a detached plan:

<!-- example: wiki_rank -->
```rust
let ranked = Ticket::plan().order_by(|t| (t.points.desc(), t.id));
```

`ranked` sorts by `points` descending and breaks ties by `id`. It holds no data and can be applied to any `Ticket` source.

## Why stage order matters

Suppose you have room to review two tickets. Taking the top two first and then filtering for open ones produces a different result than filtering for open tickets first and then taking two:

<!-- example: wiki_windows -->
```rust
let biggest = tickets.apply(&ranked).take(2);
let open_in_top_two = biggest.query(|t| t.open).select(|t| t.id).run()?;

let open = tickets.apply(&ranked).query(|t| t.open);
let top_two_open = open.take(2).select(|t| t.id).run()?;
println!("{open_in_top_two:?} versus {top_two_open:?}");
```

| Operation | Take two, then filter | Filter, then take two |
| --- | --- | --- |
| Ranked IDs | 44, 43, 42, 41 | 44, 43, 42, 41 |
| First operation | 44, 43 | 43, 42, 41 |
| Second operation | 43 | 43, 42 |

Ticket 44 has the highest point value (21) and is closed, so it consumes one of the two slots in the first query. LinqR preserves the stage order you write, even when a database could answer a reordered query faster.

## Summarizing a slice of the queue

<!-- example: wiki_workload -->
```rust
let next_two = tickets.apply(&ranked).query(|t| t.open).take(2);
let (jobs, points) = next_two.summarize(|g| (g.count(), g.sum(|t| t.points))).run()?;
println!("{jobs} tickets, {points} points");
```

`summarize` computes both the count and the 21-point sum in one pass. For larger queues, you can [pull pages on demand](../SCENARIOS.md#8-pull-the-next-page-when-the-caller-asks) or [group tickets by owner](../SCENARIOS.md#5-how-is-open-work-split-between-owners).

Next: [Follow the count](Follow-a-count.md)
