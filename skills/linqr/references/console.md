# Give callers a bounded query language

**Use when** a CLI, API or agent needs to query domain rows. Start with
the vocabulary the host can support. Let `linqr-codec` parse the question,
`linqr-wire` answer it and the host decide when to ask it again.

## Let an operator watch running services

Add `linqr`, `linqr-codec` and `linqr-wire`. Here `svc` is an alias,
`running` is a field and `watch` tells the application to refresh.
The host chooses the authorized machine from the authenticated session.

```rust
use linqr::prelude::*;
use linqr::guard::Permit;
use linqr_codec::Codec;
use linqr_wire::{WireLimits, WireResponse};

#[derive(Queryable)]
struct Service { id: u64, host: u64, running: bool }

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let codec = Codec::builder()
        .entity_with_aliases::<Service>("services", &["svc"])
        .flag("watch", &[])
        .build()?;
    let command = codec.decode("svc where running = true count watch")?;
    assert_eq!(command.entity, "services");
    assert!(command.clauses.reject_unhandled(&[]).is_err());
    command.clauses.reject_unhandled(&["watch"])?;

    let permit = Permit::from_filter(Service::filter(|s| s.host == 7));
    let limits = WireLimits { default_take: 10, max_take: 50 };
    let mut rows = vec![
        Service { id: 1, host: 7, running: true },
        Service { id: 2, host: 7, running: false },
        Service { id: 3, host: 8, running: true },
    ];
    let answer = |rows: &Vec<Service>| command.query.answer_sync(rows, Some(&permit), limits);
    assert_eq!(answer(&rows)?, WireResponse::Count(1));
    if command.clauses.has_flag("watch") {
        rows[1].running = true;
        assert_eq!(answer(&rows)?, WireResponse::Count(2));
    }
    assert!(codec.decode("svc where runninng = true").is_err());
    Ok(())
}
```

## Connect the command to the host

1. Register only supported entities, aliases and clauses. Reject
   unhandled clauses before execution. Validate intervals, timeouts and
   cancellation in the host. A parsed flag starts no background task.
2. Build a permit independently of the command. A row filter leaves
   columns available. Apply column grants for private fields and expose
   only permitted schema through `entity_json_schema`. Test forbidden
   fields in predicates and sorts as well as projections.
3. Decode once. On each refresh, check authorization again and query
   fresh [platform rows](platform.md). Stop or reinitialize the watch
   if its scope changes. Set a work budget separately from result limits.
4. For changes only, seed the baseline silently. A count can stay equal
   when two services trade places. Use [keyed snapshots](snapshots.md)
   for membership changes and keep a stable internal key even if the
   caller omits it. A limited page cannot stand in for a full inventory.

[Wire limits and column grants](https://github.com/sylin-org/LinqR/tree/main/adapters/linqr-wire)
