# linqr-stream

Query a stream of Rust rows with [`linqr`](https://crates.io/crates/linqr) and
follow changes to a saved answer.

`Feed` evaluates filters, projections, windows and aggregates in arrival
order. It stops polling when its input closes, a `take` window fills or the
consumer drops the reader. It refuses sorting, grouping, distinct rows and
joins before the first poll. `feed.changes(&question)` folds arrivals into a
running answer, and `watch_on` re-runs a saved question on a signal.

`Feed::new(stream)` reads any stream of rows. `Feed::replay(rows)` delivers rows
you already hold and then ends. Read `changes` as a stream, or await it on a
feed that ends to collect every answer in order.

## Example

```rust
use linqr::prelude::*;
use linqr_stream::Feed;

#[derive(Queryable)]
struct Ticket {
    id: i64,
    open: bool,
    points: i64,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let reviews = Ticket::plan().query(|t| t.open && t.points >= 8).count();

    // `Feed::new` reads any `Stream`. `Feed::replay` delivers these rows and ends.
    let feed = Feed::replay(vec![
        Ticket { id: 41, open: true, points: 3 },
        Ticket { id: 42, open: true, points: 8 },
        Ticket { id: 43, open: true, points: 13 },
    ]);

    // One answer each time the count changes.
    let answers = feed.changes(&reviews).await?;
    assert_eq!(answers, [1, 2]);
    Ok(())
}
```

## Documentation

[Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) ·
[Render a total and follow updates](https://github.com/sylin-org/LinqR/blob/main/docs/SCENARIOS.md#19-render-a-total-and-follow-updates)

## Versions

Every LinqR crate in a build has the same version. During
[LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude), which covers every release before
`1.0.0`, an API can change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
