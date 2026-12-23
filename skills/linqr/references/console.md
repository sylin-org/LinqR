# Give callers a bounded query language

Use when a CLI, API, or agent needs to query domain rows. Start from the vocabulary the host supports: `linqr-codec` parses the command, `linqr-wire` executes it under grants, and the host controls refresh loops.

## Let an operator watch running services

Add `linqr`, `linqr-codec` and `linqr-wire`. Here `svc` is an alias,
`running` is a field and `watch` tells the application to refresh.
The host chooses the authorized machine from the authenticated session.

```rust
use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, Permit, Veil};
use linqr::ir::ColumnDef;
use linqr::prelude::*;
use linqr_codec::Codec;
use linqr_wire::{entity_json_schema, WireError, WireExecError, WireLimits, WireResponse};

#[derive(Queryable)]
struct Service { id: u64, host: u64, running: bool, secret: String, owner_email: String }

struct OpsGuard;
impl GuardContributor<()> for OpsGuard {
    fn check_column(&self, col: &ColumnDef, _usage: ColumnUsage, _: &()) -> AccessDecision {
        if col.path == ["secret"] {
            AccessDecision::Deny("secret is private".into())
        } else {
            AccessDecision::Abstain
        }
    }
    fn veil(&self, col: &ColumnDef, _: &()) -> Option<Veil<()>> {
        if col.path != ["owner_email"] { return None; }
        Some(|v, _| match v {
            Scalar::Str(s) => format!("***@{}", s.split('@').nth(1).unwrap_or("***")),
            _ => "***".into(),
        })
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let codec = Codec::builder()
        .entity_with_aliases::<Service>("services", &["svc"])
        .flag("watch", &[])
        .build()?;
    let command = codec.decode("svc where running = true count watch")?;
    assert_eq!(command.entity, "services");
    assert!(command.clauses.reject_unhandled(&[]).is_err());
    command.clauses.reject_unhandled(&["watch"])?;

    let permit = Permit::new(
        Service::filter(|s| s.host == 7),
        Guard::allow_unclassified().with(OpsGuard),
        (),
    );
    assert!(entity_json_schema::<Service>(Some(&permit))["properties"].get("secret").is_none());

    let limits = WireLimits { default_take: 10, max_take: 50 };
    let mut rows = vec![
        Service { id: 1, host: 7, running: true, secret: "s1".into(), owner_email: "a@ex.com".into() },
        Service { id: 2, host: 7, running: false, secret: "s2".into(), owner_email: "b@ex.com".into() },
        Service { id: 3, host: 8, running: true, secret: "s3".into(), owner_email: "c@ex.com".into() },
    ];
    let answer = |rows: &Vec<Service>| command.query.answer_sync(rows, Some(&permit), limits);
    assert_eq!(answer(&rows)?, WireResponse::Count(1));
    if command.clauses.has_flag("watch") {
        rows[1].running = true;
        assert_eq!(answer(&rows)?, WireResponse::Count(2));
    }

    // Denied columns fail with AccessDenied; veiled columns return masked JSON.
    let denied = codec.decode("svc where secret = 's1' count")?;
    assert!(matches!(
        denied.query.answer_sync(&rows, Some(&permit), limits),
        Err(WireExecError::Wire(WireError::AccessDenied(_)))
    ));
    let masked = codec.decode("svc where id = 1 select id, owner_email")?;
    match masked.query.answer_sync(&rows, Some(&permit), limits)? {
        WireResponse::Rows(found) => assert_eq!(found[0]["owner_email"], "***@ex.com"),
        other => panic!("unexpected response: {other:?}"),
    }
    assert!(codec.decode("svc where runninng = true").is_err());
    Ok(())
}
```

## Connect the command to the host

1. Register only supported entities, aliases, and clauses. Reject unhandled clauses before execution (`reject_unhandled`), and validate intervals, timeouts, and cancellation in the host (a parsed flag starts no background task).
2. Derive the `Permit` from the authenticated session independently of the command. Use `Permit::new(row_filter, Guard::allow_unclassified().with(...), ctx)` for private or veiled columns (or `Guard::new()` for a strict allowlist), expose only permitted fields through `entity_json_schema`, and test forbidden fields in predicates, sorts, and projections. You can also apply the same `Permit` directly to a Rust or database source with `source.permit(&permit)`.
3. Decode once, then re-check authorization on each refresh and query fresh [platform rows](platform.md). Stop or reinitialize the watch if its scope changes. `WireLimits` caps row counts and filter complexity; enforce wall-clock deadlines and HTTP body size limits in the host (for example, `tokio::time::timeout` or PostgreSQL `statement_timeout`).
4. For changes only, seed the baseline silently. A count can stay equal when two services trade places; use [keyed snapshots](snapshots.md) for membership changes and keep a stable internal key even if the caller omits it (a limited page cannot stand in for a full inventory).

[Wire limits and column grants](https://github.com/sylin-org/LinqR/tree/main/adapters/linqr-wire)
