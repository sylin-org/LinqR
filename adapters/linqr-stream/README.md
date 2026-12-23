# linqr-stream

**How many tickets arrived needing review?** Save the filter you use for
the queue and follow its count as new tickets arrive.

## Replay four tickets

```rust
use linqr::prelude::*;
use linqr_stream::Feed;

#[derive(Queryable)]
struct Ticket { id: i64, open: bool, assignee: Option<String> }

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let waiting = Ticket::filter(|t| t.open && t.assignee.is_none());
    let reviews = waiting.count();
    let feed = Feed::replay(vec![
        Ticket { id: 41, open: true, assignee: None },
        Ticket { id: 42, open: true, assignee: Some("Jo".into()) },
        Ticket { id: 43, open: true, assignee: None },
        Ticket { id: 44, open: false, assignee: None },
    ]);

    let answers = feed.changes(&reviews).await?;
    assert_eq!(answers, [1, 2]);
    Ok(())
}
```

Only tickets 41 and 43 move the count. Awaiting the replay collects both
answers because the input ends. For a live stream, use `Feed::new(incoming)`
and [read one update at a time](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Follow-a-count.md#what-if-the-stream-never-ends).

## What if Jo picks up ticket 41?

Two tickets arrived needing review. Only one still needs an owner.

- To show how many are waiting **now**, refresh a saved question with
  `table.watch_on(&reviews, signals)` after each change.
- To find out **which tickets** joined or left, use `watch_keyed_on`
  with a stable key or pass complete snapshots to `watch_keyed_snapshots`.

[Follow the edit](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Watch-a-queue.md).

## Which queries work on a feed?

A feed evaluates filters, projections, windows and aggregates in arrival
order. It stops polling when the input closes, a `take` window fills or
the consumer drops the reader. It refuses sorting, grouping, distinct
rows and joins before the first poll.

## Documentation

[Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) ·
[Render a total and follow updates](https://github.com/sylin-org/LinqR/blob/main/docs/SCENARIOS.md#19-render-a-total-and-follow-updates)

## Versions

Every LinqR crate in a build has the same version. During
[LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude), which covers every release before
`1.0.0`, an API can change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
