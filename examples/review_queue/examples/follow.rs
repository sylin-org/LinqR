//! The host owns the rows, grant and revision numbers. One checked selection
//! supplies both complete answers and the membership test for new arrivals.
use linqr::prelude::*;
use linqr::router::Router;
use linqr_codec::Codec;
use linqr_stream::{CompleteSnapshot, KeyedCdcOp, KeyedCdcOutcome, KeyedCdcState};
use linqr_wire::{WireError, mcp_keyed_subscription_descriptor};
use serde_json::json;
use std::collections::BTreeMap;

#[guard]
#[derive(Queryable)]
struct Ticket {
    #[linqr(key)]
    id: u64,
    #[guard(class = "internal")]
    tenant: u64,
    open: bool,
    points: u64,
    #[guard(class = "internal")]
    note: String,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let codec = Codec::builder().entity::<Ticket>("tickets").build()?;
    let permit = Permit::new(
        Ticket::filter(|t| t.tenant == 1),
        Guard::allow_unclassified(),
        (),
    );
    let budget = 16;
    let tool = mcp_keyed_subscription_descriptor("watch", "Follow tickets", Some(&permit), budget);
    let fields = &tool["inputSchema"]["properties"]["select"]["items"]["enum"];
    assert!(fields.as_array().unwrap().contains(&json!("points")));
    assert!(!fields.as_array().unwrap().contains(&json!("note")));

    let prepare = |text: &str| -> Result<_, Box<dyn std::error::Error>> {
        let request = codec.decode(text)?;
        request.clauses.reject_unhandled(&[])?;
        Ok(request
            .query
            .compile_keyed_selection(Some(&permit), budget)?)
    };
    let denied = prepare("tickets select id, note").err().unwrap();
    assert!(matches!(
        denied.downcast_ref(),
        Some(WireError::AccessDenied(_))
    ));
    let refused = prepare("tickets order_by points desc select id")
        .err()
        .unwrap();
    assert!(matches!(
        refused.downcast_ref(),
        Some(WireError::UnsupportedOperation {
            operation: "order_by",
            ..
        })
    ));

    let selection = prepare("tickets where open = true and points >= 8 select id, points")?;
    println!("{}", selection.plan().describe());
    let snapshot = |rows: &[Ticket], revision| -> Result<_, Box<dyn std::error::Error>> {
        let answer = selection.bind(rows)?.run()?;
        let pairs = answer.into_iter().map(|r| (r.key, r.value)).collect();
        Ok(CompleteSnapshot::with_revision(pairs, revision))
    };
    let ticket = |id, tenant, points| Ticket {
        id,
        tenant,
        open: true,
        points,
        note: "private".into(),
    };
    let mut source = vec![ticket(1, 1, 9), ticket(2, 2, 20), ticket(3, 1, 5)];
    let mut state = KeyedCdcState::new(selection.max_rows());
    let mut visible = BTreeMap::new();
    state
        .reset_baseline(snapshot(&source, 1)?)?
        .apply(&mut visible);
    assert_eq!(
        visible.values().collect::<Vec<_>>(),
        [&json!({"id":1, "points":9})]
    );

    // This source emits inserts and complete refreshes. Project only routed rows.
    let mut router = Router::new();
    let (id, presenter) = selection.subscribe_router(&mut router, None)?;
    let mut inserts = Vec::new();
    for row in [ticket(4, 2, 9), ticket(5, 1, 8)] {
        if router.route(&row)?.contains(&id) {
            let r = presenter.present_row(&row)?;
            inserts.push(KeyedCdcOp::Entered(r.key, r.value));
        }
        source.push(row);
    }
    let KeyedCdcOutcome::Batch(change) = state.apply_cdc_batch(2, inserts)? else {
        panic!()
    };
    change.apply(&mut visible);
    assert_eq!(visible.len(), 2);

    source[0].note.clear();
    assert!(state.apply_snapshot(snapshot(&source, 3)?)?.is_none());
    // We missed a close at revision 4. Replace the visible map from the
    // authoritative source before accepting further incremental events.
    source[0].open = false;
    assert!(matches!(
        state.apply_cdc_batch(5, [])?,
        KeyedCdcOutcome::HistoryLost {
            expected: 4,
            observed: 5
        }
    ));
    let reset = state.reset_baseline(snapshot(&source, 5)?)?;
    assert!(reset.is_baseline());
    reset.apply(&mut visible);
    assert_eq!(
        visible.values().collect::<Vec<_>>(),
        [&json!({"id":5, "points":8})]
    );
    Ok(())
}
