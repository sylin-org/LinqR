# ADR 0060 — Sustained conditions and managed history

## Context

[Sliding windows](0059-explicit-time-sliding-windows-and-replay.md) count arrivals.
Two readings above a threshold do not imply a continuous episode if an intervening
reading recovered. Keeping readings for later analysis also requires an identity
independent of the measured entity.

## Decision

`linqr-stream` tracks one episode per active key. Matching arrivals update the
latest row without restarting the episode. A recovery or explicit absence clears
it. At each tick the tracker compares elapsed microseconds in `i128` and emits
each newly eligible key once, in key order. Fired keys keep their capacity slot
until reset. The caller supplies timestamps, absence information and a final tick.
Live and replay feeds use the same tracker and reject late data or overflow.

`linqr-sqlite` stores each observation under an independent integer sequence.
Opening verifies names, types, nullability, sequence identity and uniqueness
constraints. Bounded writes trim older sequences in the insertion savepoint.
Read-only opens require a matching table and never trim it.

```rust
use linqr::{prelude::*, value::Timestamp};
use linqr_stream::SustainedTracker;
use linqr_sqlite::{Sqlite, HistoryRetention};
use std::time::Duration;

#[derive(Queryable, Clone)]
struct Reading { id: i64, value: i64 }

let mut tracker = SustainedTracker::new(
    Duration::from_micros(10), 4, Reading::rule(|r| r.value > 80)
)?;
let time = Timestamp::from_micros;
tracker.push_arrival(time(1), 3, Reading { id: 3, value: 91 })?;
assert!(tracker.advance_tick(time(10))?.is_empty());
let alerts = tracker.advance_tick(time(11))?;
let db = Sqlite::in_memory()?.blocking();
let history = db.open_history::<Reading>("alerts", HistoryRetention::MaxRows(16))?;
history.append(std::slice::from_ref(&alerts[0].row))?;
assert_eq!(history.count()?, 1);
tracker.mark_absent(time(12), &3)?;
assert!(tracker.advance_tick(time(12))?.is_empty());
tracker.finish()?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Consequences

Applications choose whether to persist readings or alerts and supply any
event-time column. The sequence describes insertion order. It cannot establish
event time or restore missing observations. Query the typed table with the
usual permits. No scheduler or background recorder starts automatically.
