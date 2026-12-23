# React to new items while the stream stays open

**Use when** an API cursor, event subscription or sensor supplies a
sequence of new observations. A polling API that returns the entire
current inventory needs [snapshot reconciliation](snapshots.md) instead.

## Choose how many consumers need the item

- **One action.** Build the filter before polling. Use
  `Feed::new(incoming).apply(&filter).rows().try_for_each(handler).await?`.
  The async handler receives an owned row and returns a `Result` whose
  error can accept `FeedError`. Each call finishes before the next read.
- **Several independent actions.** Apply the common condition once.
  Register each additional condition with `Router`. Route each row once
  and handle every matching ID. One item may need two actions.
- **A running total.** Save `let total = filter.clone().count();` and
  consume `feed.changes(&total)` with `try_next().await?`. An edit to an
  earlier item cannot subtract it from a count of arrivals.

## Route one observation to two teams

Use `linqr` with `router`, plus `linqr-stream`, `futures-util` and Tokio
(`rt`, `macros`). Only online devices qualify. A low battery and a high
temperature can both require a response.

```rust
use futures_util::{stream, FutureExt, StreamExt};
use linqr::prelude::*;
use linqr_stream::Feed;

#[derive(Queryable)]
struct Reading { id: u64, online: bool, battery_pct: u64, temp_c: i64 }

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut router = Router::new();
    let power = router.subscribe(Reading::filter(|r| r.battery_pct < 10))?;
    let thermal = router.subscribe(Reading::filter(|r| r.temp_c >= 80))?;

    let incoming = stream::iter([
        Reading { id: 1, online: false, battery_pct: 4, temp_c: 90 },
        Reading { id: 2, online: true, battery_pct: 9, temp_c: 80 },
    ]).chain(stream::pending());
    let mut rows = Feed::new(incoming).query(|r| r.online).rows();
    let reading = rows.next().await?.expect("first online reading");
    let matches = router.route(&reading)?;
    let mut actions = Vec::new();
    if matches.contains(&power) { actions.push(("charge", reading.id)); }
    if matches.contains(&thermal) { actions.push(("cool", reading.id)); }

    assert_eq!(actions, [("charge", 2), ("cool", 2)]);
    assert!(rows.next().now_or_never().is_none());
    Ok(())
}
```

The final pending read proves the input is still open. In the application,
replace the single read with `while let Some(reading) = rows.next().await?`
and call the handlers inside the loop. The router returns IDs. Your code
owns handler execution, cancellation and failure policy.

## Connect a real producer

For an incremental HTTP API, decode each page into typed rows and yield
one at a time. Track the cursor according to the API contract. Decide
how to retry failed pages and handle replayed IDs. If delivery must
survive a restart, design durable checkpoints and idempotent effects.

A bare `.await?` on a row query collects the result and waits for completion.
Use `.take(n)` before `.rows()` to stop after n matches. Avoid unbounded
sorts, joins, grouping and distinct on a feed. When the same device sends
another low reading, this example alerts again. To alert only on entry,
[compare old and new state](platform.md).

[Run the HTTP example](https://github.com/sylin-org/LinqR/tree/main/examples/artifact_watch)
for a poller, two handlers and a local test server.
