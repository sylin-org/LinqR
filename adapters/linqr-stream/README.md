# linqr-stream

Streaming and watch adapter for [`linqr`](https://crates.io/crates/linqr): fold arrival streams into running answers with `Feed`, refresh saved questions on invalidation signals with `watch_on`, reconcile keyed snapshots with `watch_keyed_on` / `watch_keyed_snapshots`, and evaluate explicit-time sliding windows.

```sh
cargo add linqr linqr-stream
```

Minimum supported Rust version: `1.89` (no async runtime dependency; works with any `futures_core::Stream`).

## Choosing a streaming primitive

| Input shape | Question | Primitive |
| --- | --- | --- |
| Append-only stream of arrivals | Filter/project items as they arrive | `Feed::new(stream).query(...).rows()` |
| Append-only stream of arrivals | Running count/sum/min/max/avg | `Feed::new(stream).changes(&question)` |
| Append-only stream with explicit UTC timestamps | Rolling count over `(t - window, t]` | `Feed::sliding_window_count` |
| Mutable table/source + invalidation signals | Current scalar answer, deduped | `source.watch_on(&question, signals)` |
| Mutable source or snapshots + signals | Entered / modified / exited row deltas | `watch_keyed_on` / `watch_keyed_snapshots` / `KeyedChanges` |
| Single before/after row pair (or many rules) | Per-edit membership transition | `filter.classify` / `Router::route_cdc` (in `linqr`) |

## Replaying an arrival stream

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

Tickets 41 and 43 each move the count, and awaiting a finite replay collects both answers. For an unbounded stream, wrap it in `Feed::new(incoming)` and [read updates as they arrive](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Follow-a-count.md#what-if-the-stream-never-ends).

## Tracking mutable state

An arrival count only grows. When rows can also be edited or deleted (for example, when Jo picks up ticket 41):

- Use `table.watch_on(&reviews, signals)` to refresh a saved scalar question after each invalidation signal (suppressing consecutive equal answers).
- Use `watch_keyed_on` (for a cloneable source) or `watch_keyed_snapshots` (when each refresh builds a fresh snapshot or transaction) to receive an initial `KeyedChange::Baseline` followed by atomic `KeyedChange::Batch` deltas (`Delta::Exited`, `Delta::Entered`, `Delta::Modified`):

```rust
use futures_util::stream;
use linqr::prelude::*;
use linqr_stream::{watch_keyed_on, KeyedChange};

#[derive(Queryable, Clone, Debug, PartialEq)]
struct Ticket {
    #[linqr(key)]
    id: u64,
    open: bool,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rows = vec![Ticket { id: 42, open: true }];
    let plan = Ticket::plan().query(|t| t.open);
    let changes = watch_keyed_on(&rows, &plan, |row: &&Ticket| row.id, stream::empty::<()>(), 16)
        .await?;
    assert_eq!(changes, vec![KeyedChange::Baseline(vec![(42, &rows[0])])]);
    Ok(())
}
```

See [Watch a queue](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Watch-a-queue.md) and the [review queue example](https://github.com/sylin-org/LinqR/blob/main/examples/review_queue/src/main.rs).

## Operational behavior

- Supported feed stages: `Feed` evaluates filters, projections, windows, and whole-stream aggregates in arrival order with constant accumulator memory, stopping when upstream closes, a `take` window fills, or the consumer drops the reader. It refuses sorting, grouping, `distinct`, and joins before polling upstream.
- Signal coalescing: `watch_on`, `watch_keyed_on`, and `watch_keyed_snapshots` serialize refreshes (at most one read in flight). Ready signals arriving while an active refresh yields `Poll::Pending` coalesce into a single pending-dirty flag so bursts do not queue unbounded queries, guaranteeing one follow-up refresh once the active read completes.
- Capacity and error semantics: `watch_keyed_on` refuses plans containing `order_by`, `skip`, `take`, or `group_by` upfront (`KeyedError::UnsupportedPlan`) and probes `max_rows + 1` rows so overflow fails with `KeyedError::CapacityExceeded` rather than silently truncating and emitting false exits. Source failures surface as `KeyedError::Source(_)` and terminate the reconciliation stream without emitting partial batches; a new subscription starts from a fresh baseline.

## Documentation

[API docs](https://docs.rs/linqr-stream) · [Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) · [Render a total and follow updates](https://github.com/sylin-org/LinqR/blob/main/docs/SCENARIOS.md#19-render-a-total-and-follow-updates)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
