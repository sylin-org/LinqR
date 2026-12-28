# Follow current state across polls

Use when the application tracks current state rather than cumulative arrivals; replaying a full inventory into an arrival `Feed` would count each item again on every poll.

| You receive | You need | Use |
| --- | --- | --- |
| A signal to read a source again | A current total, suppressing consecutive equal answers | `source.follow(signals).ask(&question)` with `linqr_stream::Follow` |
| A signal and a cloneable source | Membership and projected changes | `source.follow(signals).query(rule.test()).changes(capacity)?` with `linqr_stream::{Follow, Track}` |
| A complete inventory on each poll | A baseline and subsequent changes | `KeyedView::snapshots` over complete snapshots |
| A signal and an application-owned async collector | A fresh complete snapshot on demand | `KeyedView::follow` |
| A complete baseline and ordered, consecutive change batches | Incremental visible membership and values | `KeyedView` with one `advance` per revision |
| One row before and after an edit | Changes to the whole matching row | `Delta::matching(&filter, before, after)?` |
| The same edit and a permitted keyed selection | Changes visible to this listener | `selection.change(before, after)?` |
| Only newly appended records | Process each matching arrival | [Consume a feed](arrivals.md) |

Return the stream from `follow` unpolled if the caller will drive it. The first
poll reads the source. Collecting the stream waits for the signals to end.

## Detect a device swap that leaves the count unchanged

Use `linqr`, `linqr-stream`, `futures-util` and Tokio (`rt`, `macros`).
Here each successful inventory contains every device in scope. The key
is (host, device). The value is the visible free-space reading in MiB.
A change to anything else should stay quiet.

```rust
use futures_util::{stream, TryStreamExt};
use linqr::prelude::*;
use linqr_stream::{SnapshotIdentity, KeyedChange, KeyedView, KeyedError};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a = (1_u64, 7_u64);
    let b = (2, 7);
    let identity = SnapshotIdentity::new(1, 1);
    let polls = stream::iter([
        Ok(identity.assert_complete(vec![(a, 900)], None)),
        Ok(identity.assert_complete(vec![(a, 900)], None)),
        Ok(identity.assert_complete(vec![(b, 800)], None)),
        Ok(identity.assert_complete(vec![(b, 700)], None)),
        Err(std::io::Error::other("incomplete inventory")),
    ]);
    let mut changes = KeyedView::new(64).snapshots(polls);

    assert_eq!(changes.try_next().await?, Some(KeyedChange::Baseline(vec![(a, 900)])));
    assert_eq!(changes.try_next().await?, Some(KeyedChange::Batch(vec![
        Delta::Exited((a, 900)), Delta::Entered((b, 800)),
    ])));
    assert_eq!(changes.try_next().await?, Some(KeyedChange::Batch(vec![
        Delta::Modified { before: (b, 800), after: (b, 700) },
    ])));
    assert!(matches!(changes.try_next().await, Err(KeyedError::Source(_))));
    Ok(())
}
```

## Recover from a missing revision

Start from a complete authorized baseline. Use `state.unchanged(&identity, revision)?` for a known revision with no relevant changes. If a revision is missing, fetch another complete baseline at a known revision and replace the consumer's view. The missing transitions cannot be reconstructed from current state.

```rust
use linqr_stream::{SnapshotIdentity, KeyedEdit, KeyedError, KeyedView};
use std::collections::BTreeMap;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut state = KeyedView::new(64);
    let mut view = BTreeMap::new();
    let identity = SnapshotIdentity::new(1, 1);
    state.reset(identity.assert_complete(vec![(7, 900)], Some(10)))?
        .apply(&mut view);
    state.unchanged(&identity, 11)?;
    assert_eq!(
        state.advance(&identity, 13, [KeyedEdit::Exited(7)]),
        Err(KeyedError::HistoryLost { expected: 12, observed: 13 })
    );
    assert!(!state.has_baseline());

    // A successful full inventory at revision 14 replaces the stale view.
    state.reset(identity.assert_complete(vec![(8, 700)], Some(14)))?
        .apply(&mut view);
    assert_eq!(view, BTreeMap::from([(8, 700)]));
    Ok(())
}
```

## Adapting the collector

When you need both low-space alerts and unmount detection, keep every authorized mount in the snapshot (including healthy ones) along with the fields needed by the [low-space rule](platform.md). On `Delta::Modified`, classify the before and after rows and alert on `Some(Delta::Entered(_))`; a recovery is another modification, while `Delta::Exited` represents disappearance from the inventory. Filtering out healthy mounts beforehand would conflate recovery with unmounting.

- Filter each complete sample to the authorized set. For wire requests,
  `permit.answers(AllOrError { max_rows })` requires every key column in an explicit `select`.
  Import `linqr_wire::AllOrError`. Exceeding this budget makes `ask` fail with `SnapshotCapacityExceeded`.
  Missing or masked keys cause `WireError::MissingKeyColumn`. The compiler
  never adds an omitted key. Avoid timestamps in the compared value unless
  each tick is meant to count as a change.
- Emit the baseline once. For a changes-only consumer, initialize from it
  without forwarding it. Apply each nonempty batch together. An exit
  means a row left the selected set, which can happen without deletion.
- Supply unique keys and an explicit row budget (`64` above). Duplicate keys fail with `KeyedError::DuplicateKey`, and exceeding the budget fails with `KeyedError::CapacityExceeded` (`changes(capacity)?` probes `max_rows + 1` rows so a truncated page is never misread as a complete snapshot). Discard stale state when changing tenant, permissions, or query identity.
- A failed poll cannot establish absence. `Changes` surfaces `KeyedError::Source(_)` and terminates without emitting partial exits; start a fresh baseline when resubscribing. Two snapshots cannot reconstruct changes between polls; use an event log when every transition matters.

For a full example with permission changes, see the
[review queue](https://github.com/sylin-org/LinqR/blob/main/examples/review_queue/src/main.rs).
