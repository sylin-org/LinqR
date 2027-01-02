# linqr-stream

Ask the same question over time with [`linqr`](https://crates.io/crates/linqr).
A feed accumulates arrivals. A table answers again when signaled. A keyed
view shows which visible rows changed, even when the total stays equal.

```sh
cargo add linqr linqr-stream
```

Minimum supported Rust version: `1.89` (no async runtime dependency; works with any `futures_core::Stream`).

## Choosing what to follow

| Input shape | Question | Primitive |
| --- | --- | --- |
| Primary items and state updates | Attach the latest observed value | [`with_signal`](#attach-the-latest-state) |
| Timestamped arrivals | Keep rows around an incident | [`PreRoll`](#keep-history-around-a-trigger) |
| Append-only stream of arrivals | Filter/project items as they arrive | `Feed::new(stream).query(...).stream()` |
| Append-only stream of arrivals | Running count/sum/min/max/avg | `Feed::new(stream).running().ask(&question)` |
| Append-only stream with explicit UTC timestamps | Rolling count over `(t - window, t]` | `feed.window(duration, capacity).ask(&count)` |
| Mutable table/source + invalidation signals | Current answer, suppressing equal results | `source.follow(signals).ask(&question)` |
| Mutable source or snapshots + signals | Entered / modified / exited row deltas | `changes(capacity)?` / `KeyedView::follow` / `KeyedView::snapshots` |
| Single before/after row pair (or many rules) | Per-edit membership transition | `Delta::matching(&rule, before, after)?` or `Router::route_cdc` for whole rows. Use `Router::route_pair` before comparing a projection. |
| Complete reads interleaved with ordered changes | Continue one view across input changes | [`KeyedView::refresh`](#continuing-a-change-log-with-a-complete-answer) |
| Ordered change log with consecutive revisions | Maintain a keyed view from a baseline and atomic updates | [`KeyedView`](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Watch-a-queue.md#following-a-versioned-change-log) |

`follow(signals).ask(&question)` borrows the saved question until the stream
is dropped. It can repeat a reviewed question or a compiled wire request
when the source supports the async read and the results can be cloned and
compared. Each refresh enforces the same grant and any source restrictions.
A changed page yields the complete page. For a list, order affects equality.
Use `KeyedView` when listeners need entries, edits and exits by key.

## Replaying an arrival stream

The examples use Tokio to run async `main` and `futures-util` to create a signal stream. Add these to the example project.

```sh
cargo add tokio --features rt,macros
cargo add futures-util
```

```rust
use linqr::prelude::*;
use linqr_stream::Feed;

#[derive(Queryable)]
struct Ticket { id: i64, open: bool, assignee: Option<String> }

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let waiting = Ticket::rule(|t| t.open && t.assignee.is_none());
    let reviews = waiting.count();
    let feed = Feed::replay(vec![
        Ticket { id: 41, open: true, assignee: None },
        Ticket { id: 42, open: true, assignee: Some("Jo".into()) },
        Ticket { id: 43, open: true, assignee: None },
        Ticket { id: 44, open: false, assignee: None },
    ]);

    let answers = feed.running().ask(&reviews).await?;
    assert_eq!(answers, [1, 2]);
    Ok(())
}
```

Tickets 41 and 43 each move the count, and awaiting a finite replay collects both answers. For an unbounded stream, wrap it in `Feed::new(incoming)` and [read updates as they arrive](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Follow-a-count.md#what-if-the-stream-never-ends).

## Tracking mutable state

An arrival count only grows. When rows can also be edited or deleted (for example, when Jo picks up ticket 41):

Use `table.follow(signals).ask(&reviews)` for the current count. A replacement
can leave that count unchanged. To see the exit and entry, follow the rows
with `changes(capacity)?`. The entity supplies its declared key. For a tuple
such as `(id, points)`, use `changes_by(capacity, |row| row.0)?`.

```rust
use futures_util::stream;
use linqr::prelude::*;
use linqr_stream::{Follow, Track, KeyedChange};

#[derive(Queryable, Clone, Debug, PartialEq)]
struct Ticket {
    #[linqr(key)]
    id: u64,
    open: bool,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rows = vec![Ticket { id: 42, open: true }];
    let signals = stream::empty::<()>();
    let changes = (&rows).follow(signals).query(|t| t.open).changes(16)?.await?;
    assert_eq!(changes, vec![KeyedChange::Baseline(vec![(42, &rows[0])])]);
    Ok(())
}
```

See [Watch a queue](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Watch-a-queue.md) and the [review queue example](https://github.com/sylin-org/LinqR/blob/main/examples/review_queue/src/main.rs).

## Continuing a change log with a complete answer

If a source can supply both a complete answer and ordered changes, keep one
`KeyedView` per subscription. The host chooses which input to supply.
Both must describe the same authorized projection on the same revision timeline.

A wire read returns a `KeyedAnswer`. Use `answer.snapshot(source, epoch, Some(revision))`
and `let identity = selection.identity(source, epoch);` for its log. The host
assigns a stable logical source ID and rotates the epoch when any grant changes.
Recompiling a selection gives it a new identity, even for identical text.
A mismatched snapshot or log batch clears the baseline and returns `IdentityMismatch`.
Discard the consumer map and start a new view. A history gap retains the binding.

For a manual read, keep the same `SnapshotIdentity`. Call `assert_complete` only
after a successful consistent read of the entire permitted result. Do not pass a page.

Pass a single selection’s answer directly to
`state.advance(&identity, revision, selection.change(before, after)?)?`. For several
edits, collect the visible deltas and advance once for the entire revision.
Use `KeyedEdit` when the log supplies only the previous key. The view
delivers the previous value that the listener saw. A known empty revision
can use `state.unchanged(&identity, revision)?`.

```rust
use linqr_stream::{SnapshotIdentity, KeyedEdit, KeyedView};
use std::collections::BTreeMap;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut state = KeyedView::new(16);
    let mut visible = BTreeMap::new();
    let identity = SnapshotIdentity::new(1, 1);
    let start = identity.assert_complete(vec![(41, 3), (43, 13)], Some(10));
    state.reset(start)?.apply(&mut visible);

    // A complete read at 15 covers the intervening revisions.
    let current = identity.assert_complete(vec![(43, 21)], Some(15));
    if let Some(change) = state.refresh(current)? {
        assert!(change.is_batch());
        change.apply(&mut visible);
    }
    let Some(batch) = state.advance(&identity, 16, [KeyedEdit::Entered(45, 8)])? else {
        panic!("expected ticket 45 to enter");
    };
    batch.apply(&mut visible);
    assert_eq!(visible, BTreeMap::from([(43, 21), (45, 8)]));
    Ok(())
}
```

`refresh` returns a baseline when no view is installed, then a batch or
`None` for an unchanged answer. An unchanged tagged read still advances the
revision. Supply every matching row, since missing keys count as exits.
This gives the latest state and skips intermediate transitions.

An untagged read keeps the previous revision as a lower bound for snapshots
but cannot serve as a starting point for CDC. On `HistoryLost`, read a fresh
complete answer and use `reset` to replace the listener's view.
If permissions, query or projection change, discard both state and visible
rows and start a fresh authorized subscription.

Log revisions must advance by exactly one. Repeated or older revisions fail
with `StaleRevision`. A complete snapshot can repeat or skip revisions.
Both `refresh` and `advance` return `Ok(None)` for an unchanged visible answer.

For a fresh transaction or grant check on every read, use
`KeyedView::new(capacity).follow(signals, read_snapshot)`. The async factory
must return every permitted pair in a `CompleteSnapshot`. For a stream
of already acquired snapshots use `KeyedView::new(capacity).snapshots(input)`.

## Awaiting a finite stream

`Changes` and `SlidingWindowCount` can each be read one item at a
time or awaited. Awaiting uses `CollectStream` to return the delivered items
in order, stopping at the first error. Use `.take(n)` to bound deliveries on
an open watch. An unchanged refresh does not count toward that limit.

## Operational behavior

- Supported feed stages: `Feed` evaluates filters, projections, windows, and whole-stream aggregates in arrival order with constant accumulator memory, stopping when upstream closes, a `take` window fills, or the consumer drops the reader. It refuses sorting, grouping, `distinct`, and joins before polling upstream.
- Each subscription has at most one active read. A scalar question with `follow` performs an initial read and one read per signal, even when a read yields `Poll::Pending`. It suppresses consecutive equal answers after reading.
- While a read is pending, `changes(capacity)?` and `KeyedView::follow` combine the signals they drain into one follow-up refresh. With three queued signals, an immediately ready source can still perform four reads including the baseline.
- `changes(capacity)?` rejects `order_by`, `skip`, `take` and `group_by` at construction. It probes one row past capacity. Overflow fails with `KeyedError::CapacityExceeded`. A failed read ends the stream with `KeyedError::Source(_)` and emits no partial changes.
- `window(duration, capacity)` consumes `TimedInput` arrivals and ticks. The count covers matching arrivals in `(tick − duration, tick]`. A tick can expire rows without a new arrival. Replays use the supplied times. A backward clock, a missing final tick or too many active matches ends the stream with an error.

## Sustained conditions and baseline order

A sustained condition fires on the first qualifying tick for each key.
A nonmatch resets that key. Silence leaves it active. For complete snapshots,
use `SustainedTracker::mark_absent` before the tick to reset missing keys.
Capacity counts active keys, including those that already fired.

```rust
use linqr::prelude::*;
use linqr::value::Timestamp;
use linqr_stream::{Feed, TimedInput, KeyedView, SnapshotIdentity, KeyedChange};
use std::time::Duration;

#[derive(Queryable, Clone)]
struct Sensor { #[linqr(key)] code: i64, hot: bool }

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let t = Timestamp::from_micros;
    let alerts = Feed::replay([
        TimedInput::arrival(t(0), Sensor { code: 2, hot: true }),
        TimedInput::tick(t(5)), TimedInput::tick(t(6)),
    ]).sustained_by_key(Duration::from_micros(5), 8)
      .stream(Sensor::rule(|s| s.hot)).await?;
    assert_eq!(alerts.len(), 1);

    let mut view = KeyedView::preserving_baseline_order(2);
    let rows = vec![(2, 90), (1, 70)];
    let identity = SnapshotIdentity::new(1, 1);
    assert_eq!(view.reset(identity.assert_complete(rows.clone(), None))?, KeyedChange::Baseline(rows));
    Ok(())
}
```

For a custom identity, use `feed.sustained(duration, capacity, |s| s.code)`.
`KeyedView::new` sorts baselines by key. Preserving input order changes only
the baseline. Both modes reject duplicates and reconcile edits in key order.

## Attach the latest state

`with_signal` keeps one value. Each poll gives the primary first use of the
shared budget, then drains ready updates before emitting the item. An open
signal never delays a primary item. A closed signal leaves its last value in
place. Use `with_latest` to start with `None`, or `SignalLatch::update` and
`attach` to replay timestamped inputs in caller order.

```rust
use futures_util::{stream, StreamExt};
use linqr_stream::with_signal;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut items = with_signal(stream::iter([41, 42]), stream::iter([1, 2]), 0);
    assert_eq!(items.next().await.unwrap().signal, 2);
    assert_eq!(items.next().await.unwrap().signal, 2);
}
```

## Keep history around a trigger

`PreRollTracker` keeps at most `max_buffered` arrivals from `(t - pre_roll, t]`.
A matching row releases that history in arrival order, then the row itself.
The episode includes the post-roll deadline. Another trigger through that
deadline extends the episode. Once it passes, the next arrival starts new
history. Untriggered rows are discarded when input ends.

```rust
use linqr::{prelude::*, value::Timestamp};
use linqr_stream::{PreRollTracker, TimedInput};
use std::time::Duration;

#[derive(Queryable)]
struct Reading { id: i64, fault: bool }

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let span = Duration::from_secs(1);
    let mut history = PreRollTracker::new(span, span, 8, Reading::rule(|r| r.fault))?;
    let t = Timestamp::from_micros;
    let inputs = [
        TimedInput::arrival(t(0), Reading { id: 1, fault: false }),
        TimedInput::arrival(t(2), Reading { id: 2, fault: true }),
        TimedInput::arrival(t(3), Reading { id: 3, fault: false }),
    ];
    let mut ids = Vec::new();
    for input in inputs {
        ids.extend(history.push(input)?.map(|e| e.row.id));
    }
    assert_eq!(ids, [1, 2, 3]);
    Ok(())
}
```

For async input, use `PreRoll::new(source, tracker)`. It drains each batch
before polling again. Use `PreRollTracker::external(pre, post, max_buffered)`
with `trigger_at(t)` for a separate trigger, or feed `with_signal` pairs of
`(Timestamp, row)` with a boolean signal. Each true flag triggers its row.
Timestamps must be nondecreasing. Equal times preserve input order. Ticks
are optional. Rows move through the ring without a `Clone` bound.

## Documentation

[API docs](https://docs.rs/linqr-stream) · [Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) · [Render a total and follow updates](https://github.com/sylin-org/LinqR/blob/main/docs/SCENARIOS.md#19-render-a-total-and-follow-updates)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
