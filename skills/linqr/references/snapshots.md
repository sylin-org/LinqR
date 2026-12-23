# Follow current state across polls

Use when the application tracks current state rather than cumulative arrivals; replaying a full inventory into an arrival `Feed` would count each item again on every poll.

| You receive | You need | Use |
| --- | --- | --- |
| A signal to read a source again | A current total, suppressing consecutive equal answers | `source.watch_on(&question, signals)` with `linqr_stream::WatchOnExt` |
| A signal and a cloneable source | Membership and projected changes | `watch_keyed_on` with a filter/projection plan and key |
| A complete inventory on each poll | A baseline and subsequent changes | `KeyedChanges::new` over complete snapshots |
| A signal and an application-owned async collector | A fresh complete snapshot on demand | `watch_keyed_snapshots` |
| A complete baseline and ordered, consecutive change batches | Incremental visible membership and values | `KeyedCdcState` with one `apply_cdc_batch` per revision |
| One row before and after an edit | A single membership transition | `filter.classify` or `filter.transition` |
| Only newly appended records | Process each matching arrival | [Consume a feed](arrivals.md) |

## Detect a device swap that leaves the count unchanged

Use `linqr`, `linqr-stream`, `futures-util` and Tokio (`rt`, `macros`).
Here each successful inventory contains every device in scope. The key
is (host, device). The value is the visible free-space reading in MiB.
A change to anything else should stay quiet.

```rust
use futures_util::{stream, TryStreamExt};
use linqr::prelude::*;
use linqr_stream::{CompleteSnapshot, KeyedChange, KeyedChanges, KeyedError};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a = (1_u64, 7_u64);
    let b = (2, 7);
    let polls = stream::iter([
        Ok(CompleteSnapshot::new(vec![(a, 900)])),
        Ok(CompleteSnapshot::new(vec![(a, 900)])),
        Ok(CompleteSnapshot::new(vec![(b, 800)])),
        Ok(CompleteSnapshot::new(vec![(b, 700)])),
        Err(std::io::Error::other("incomplete inventory")),
    ]);
    let mut changes = KeyedChanges::new(polls, 64);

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

Start from a complete authorized baseline. Pass an empty batch for a known revision with no relevant changes. If a revision is missing, fetch another complete baseline at a known revision and replace the consumer's view. The missing transitions cannot be reconstructed from current state.

```rust
use linqr_stream::{CompleteSnapshot, KeyedCdcOp, KeyedCdcOutcome, KeyedCdcState};
use std::collections::BTreeMap;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut state = KeyedCdcState::new(64);
    let mut view = BTreeMap::new();
    state.reset_baseline(CompleteSnapshot::with_revision(vec![(7, 900)], 10))?
        .apply(&mut view);
    assert_eq!(state.apply_cdc_batch(11, [])?, KeyedCdcOutcome::Unchanged);
    let gap = state.apply_cdc_batch(13, [KeyedCdcOp::Exited(7)])?;
    assert_eq!(gap, KeyedCdcOutcome::HistoryLost { expected: 12, observed: 13 });
    assert!(!state.has_baseline());

    // A successful full inventory at revision 14 replaces the stale view.
    state.reset_baseline(CompleteSnapshot::with_revision(vec![(8, 700)], 14))?
        .apply(&mut view);
    assert_eq!(view, BTreeMap::from([(8, 700)]));
    Ok(())
}
```

## Adapting the collector

When you need both low-space alerts and unmount detection, keep every authorized mount in the snapshot (including healthy ones) along with the fields needed by the [low-space rule](platform.md). On `Delta::Modified`, classify the before and after rows and alert on `Transition::Entered`; a recovery is another modification, while `Delta::Exited` represents disappearance from the inventory. Filtering out healthy mounts beforehand would conflate recovery with unmounting.

- Filter each complete sample to the authorized set. Keep a stable key
  alongside the visible projection even if the caller omits it. Return
  only permitted data. Avoid timestamps in the compared value unless
  each tick is meant to count as a change.
- Emit the baseline once. For a changes-only consumer, initialize from it
  without forwarding it. Apply each nonempty batch together. An exit
  means a row left the selected set, which can happen without deletion.
- Supply unique keys and an explicit row budget (`64` above). Duplicate keys fail with `KeyedError::DuplicateKey`, and exceeding the budget fails with `KeyedError::CapacityExceeded` (`watch_keyed_on` probes `max_rows + 1` rows so a truncated page is never misread as a complete snapshot). Discard stale state when changing tenant, permissions, or query identity.
- A failed poll cannot establish absence. `KeyedChanges` surfaces `KeyedError::Source(_)` and terminates without emitting partial exits; start a fresh baseline when resubscribing. Two snapshots cannot reconstruct changes between polls; use an event log when every transition matters.

For a full example with permission changes, see the
[review queue](https://github.com/sylin-org/LinqR/blob/main/examples/review_queue/src/main.rs).
