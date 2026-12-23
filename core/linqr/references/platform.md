# Query platform data in a common unit

**Use when** several platform adapters report the same thing differently.
A storage API may return free bytes, a second may report free blocks,
and a third may lack the measurement. The application owns collection
and conversion. `linqr` needs only the normalized rows.

## Find writable volumes with less than 1 GiB free

1. Capture one observation per volume. Pair the machine identity with
   the volume identity. A mount path or display label can change.
2. Convert once at the adapter boundary. Preserve unknown values. In
   this example an invalid conversion fails the sample.
3. Reuse one filter for inventory queries and threshold crossings.

```rust
use linqr::prelude::*;

#[derive(Queryable)]
struct Volume {
    host: u64,
    id: u64,
    writable: bool,
    free_bytes: Option<u64>,
}

const GIB: u64 = 1 << 30;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let free_blocks = 131_072_u64;
    let bytes = free_blocks.checked_mul(4096).ok_or("invalid block count")?;
    let volumes = vec![
        Volume { host: 1, id: 7, writable: true,  free_bytes: Some(GIB) },
        Volume { host: 2, id: 7, writable: true,  free_bytes: Some(bytes) },
        Volume { host: 2, id: 8, writable: true,  free_bytes: None },
        Volume { host: 2, id: 9, writable: false, free_bytes: Some(0) },
    ];

    let low = Volume::filter(|v| v.writable && v.free_bytes < Some(GIB));
    let ids = volumes.apply(&low).select(|v| (v.host, v.id)).run()?;
    assert_eq!(ids, [(2, 7)]);

    let before = &volumes[0];
    let after = Volume { free_bytes: Some(GIB - 1), ..*before };
    assert_eq!(low.classify(Some(before), Some(&after))?, Transition::Entered);
    let lower = Volume { free_bytes: Some(0), ..after };
    assert_eq!(low.classify(Some(&after), Some(&lower))?, Transition::Modified);
    Ok(())
}
```

The threshold is strict. Exactly 1 GiB stays out. LinqR ordered comparisons
with `None` return false. If missing telemetry itself deserves an alert,
give `free_bytes.is_none()` a separate rule. A failed inventory read should
remain an error, since an empty inventory could remove every volume.

## Choose what happens on the next observation

- **Report every low reading.** Pass normalized values to a [feed](arrivals.md).
- **Alert once on crossing.** Keep the prior observation for the same
  identity and handle `Transition::Entered`. A missing reading followed
  by a low one also enters the set. For a measured drop, require
  `before.free_bytes.is_some_and(|n| n >= GIB)` as well.
- **Discover which devices appeared or disappeared.** Compare [complete
  snapshots](snapshots.md). Include the host in the key for fleet data.
  For process observations, account for PID reuse with an incarnation
  identifier such as process start time.
- **Expose a platform command.** Let a [codec](console.md) describe the
  available fields. A supported field with an unknown value differs from
  a capability the platform cannot supply.

Keep blocking platform reads off the async executor's worker threads.
Collect once per refresh when several rules use the same observation.
Test equal local IDs on different machines, unavailable values, a boundary
crossing and a repeated low reading.
