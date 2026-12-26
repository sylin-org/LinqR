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

## Observing a prepared wire answer

Choose a constant operation name. By default the error event formats the
error, which may include source details. Enable `with_error_kinds_only(true)`
to record a static error kind and progress without formatting the error.
The prepared answer forwards lifecycle events without forwarding row items.

```rust
use linqr::prelude::*;
use linqr::guard::{Guard, Permit};
use linqr_tracing::TracingMonitor;
use linqr_wire::{Questions, WireLimits, WireQuery};

#[derive(Queryable, Clone)]
struct Ticket { id: i64 }

let rows = vec![Ticket { id: 7 }];
let permit = Permit::new(Ticket::rule(|t| t.id > 0), Guard::allow_unclassified(), ());
let question = permit.answers(WireLimits::default()).compile(&WireQuery::default())?;
let monitor = TracingMonitor::new("tickets").with_error_kinds_only(true).monitor();
let (_, report) = rows.observe(monitor).ask(&question)?;
assert_eq!(report.progress.yielded, 1);
# Ok::<(), Box<dyn std::error::Error>>(())
```
