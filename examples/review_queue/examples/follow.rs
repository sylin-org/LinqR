//! The host owns the rows, grant and revision numbers. One checked selection
//! supplies both complete answers and the membership test for new arrivals.
use linqr::prelude::*;
use linqr::router::Router;
use linqr::guard::ColumnUsage;
use linqr_codec::{Codec, CodecError};
use linqr_stream::{CompleteSnapshot, KeyedEdit, KeyedError, KeyedView};
use linqr_wire::{WireError, WirePermit};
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
    let permit = Permit::new(
        Ticket::rule(|t| t.tenant == 1),
        Guard::allow_unclassified(),
        (),
    );
    let codec = Codec::builder()
        .entity::<Ticket>("tickets")
        .build_allowed(|_, col| {
            [ColumnUsage::Filter, ColumnUsage::Project]
                .into_iter()
                .any(|usage| permit.columns().allows(col, usage))
        })?;
    let budget = 2;
    let watch = permit.keyed(budget);
    let tool = watch.describe_tool_with("watch", "Follow tickets awaiting review");
    let fields = &tool["inputSchema"]["properties"]["select"]["items"]["enum"];
    assert!(fields.as_array().unwrap().contains(&json!("points")));
    assert!(!fields.as_array().unwrap().contains(&json!("note")));

    let prepare = |text: &str| -> Result<_, Box<dyn std::error::Error>> {
        let request = codec.parse(text)?;
        if request.entity != "tickets" {
            return Err("expected tickets".into());
        }
        Ok(watch.compile(&request.query)?)
    };
    let denied = prepare("tickets select id, note").err().unwrap();
    assert!(matches!(
        denied.downcast_ref(),
        Some(CodecError::UnknownField { .. })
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
        let answer = rows.ask(&selection)?;
        Ok(CompleteSnapshot::with_revision(answer, revision))
    };
    let ticket = |id, tenant, points| Ticket {
        id,
        tenant,
        open: true,
        points,
        note: "private".into(),
    };
    let mut source = vec![ticket(1, 1, 9), ticket(2, 2, 20), ticket(3, 1, 5)];
    let mut state = KeyedView::new(selection.max_rows());
    let mut visible = BTreeMap::new();
    state
        .reset(snapshot(&source, 1)?)?
        .apply(&mut visible);
    assert_eq!(
        visible.values().collect::<Vec<_>>(),
        [&json!({"id":1, "points":9})]
    );

    // One subscriber can check a pair directly. No separate routing pass.
    let mut router = Router::new();
    let subscription = selection.subscribe(&mut router)?;
    let edit = |before: &Ticket, after: &Ticket| subscription.present_change(Some(before), Some(after))
        .map(|change| change.map(KeyedEdit::from));

    // Enter, modify, edit a hidden field, then leave the visible set.
    let mut next = ticket(3, 1, 8);
    let entered = edit(&source[2], &next)?;
    assert!(matches!(entered, Some(KeyedEdit::Entered(..))));
    state.advance(2, entered)?.unwrap().apply(&mut visible);
    assert_eq!(visible.len(), 2);
    source[2] = next;

    next = ticket(3, 1, 13);
    let modified = edit(&source[2], &next)?;
    assert!(matches!(modified, Some(KeyedEdit::Modified { .. })));
    state.advance(3, modified)?.unwrap().apply(&mut visible);
    assert_eq!(visible.values().last().unwrap()["points"], 13);
    source[2] = next;

    next = ticket(3, 1, 13);
    next.note.clear();
    let hidden = edit(&source[2], &next)?;
    assert!(hidden.is_none());
    assert!(state.advance(4, hidden)?.is_none());
    source[2] = next;
    assert!(state.refresh(snapshot(&source, 5)?)?.is_none());

    next = ticket(1, 2, 9);
    let exited = edit(&source[0], &next)?;
    assert!(matches!(exited, Some(KeyedEdit::Exited(_))));
    state.advance(6, exited)?.unwrap().apply(&mut visible);
    assert_eq!(visible.len(), 1);
    source[0] = next;

    // Missed revision 7. Replace the map from a complete answer at 8.
    source[2].open = false;
    source.push(ticket(5, 1, 8));
    assert!(matches!(
        state.advance(8, []),
        Err(KeyedError::HistoryLost { expected: 7, observed: 8 })
    ));
    let reset = state.reset(snapshot(&source, 8)?)?;
    assert!(reset.is_baseline());
    reset.apply(&mut visible);
    assert_eq!(
        visible.values().collect::<Vec<_>>(),
        [&json!({"id":5, "points":8})]
    );
    assert!(state.advance(9, [])?.is_none());
    Ok(())
}
