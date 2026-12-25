# linqr-tracing

Structured [`tracing`](https://docs.rs/tracing) observability bridge for
[LinqR](https://github.com/sylin-org/LinqR) query execution monitors.

`linqr-tracing` attaches to any sync or async LinqR query through
`.observe(monitor)` without adding `tracing` to `linqr` core. It emits
structured events for start, optional progress, completion (`RunReport`
timings and row counts), failure, and cancellation while never logging row
payloads or bound query parameters.

## Example

```rust
use linqr::prelude::*;
use linqr_tracing::tracing_monitor;

#[derive(Queryable)]
struct Ticket {
    id: u64,
    open: bool,
}

fn main() -> Result<(), linqr::EvalError> {
    let tickets = vec![
        Ticket { id: 1, open: true },
        Ticket { id: 2, open: false },
    ];
    let monitor = tracing_monitor("open_tickets");
    let (open, _report) = tickets
        .query(|t| t.open)
        .observe(monitor)
        .all()?;
    assert_eq!(open.len(), 1);
    Ok(())
}
```
