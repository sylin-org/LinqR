# Query platform data in a common unit

Use when platform adapters report the same metric in different units (for example, free bytes on one OS, free blocks on another, or unavailable on a third). The application owns collection and unit conversion, and `linqr` queries the normalized rows.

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

    let low = Volume::rule(|v| v.writable && v.free_bytes < Some(GIB));
    let ids = volumes.query(low.test()).select(|v| (v.host, v.id)).all()?;
    assert_eq!(ids, [(2, 7)]);

    let before = &volumes[0];
    let after = Volume { free_bytes: Some(GIB - 1), ..*before };
    assert!(matches!(Delta::matching(&low, Some(before), Some(&after))?, Some(Delta::Entered(_))));
    let lower = Volume { free_bytes: Some(0), ..after };
    assert!(matches!(Delta::matching(&low, Some(&after), Some(&lower))?, Some(Delta::Modified { .. })));
    Ok(())
}
```

The threshold is strict. Exactly 1 GiB stays out. LinqR ordered comparisons
with `None` return false. If missing telemetry itself deserves an alert,
give `free_bytes.is_none()` a separate rule. A failed inventory read should
remain an error, since an empty inventory could remove every volume.

## Handling subsequent observations

- Report every low reading: pass normalized rows into a [feed](arrivals.md).
- Alert once on threshold crossing: retain the prior observation per identity and act on `Some(Delta::Entered(_))`. Because a missing reading followed by a low reading also enters the filter, require `before.free_bytes.is_some_and(|n| n >= GIB)` as well when you only want measured drops.
- Track added and removed devices: compare [complete snapshots](snapshots.md), including host in the key for fleets (and an incarnation identifier such as process start time when tracking PIDs).
- Expose a platform CLI: let a [codec](console.md) describe available fields, distinguishing a supported field whose current reading is `None` from a capability the platform lacks.

Keep blocking platform reads off the async executor's worker threads.
Collect once per refresh when several rules use the same observation.
Test equal local IDs on different machines, unavailable values, a boundary
crossing and a repeated low reading.
