//! The host owns the rows, grant and revision numbers. One checked selection
//! supplies both complete answers and the membership test for new arrivals.
use linqr::ir::Delta;
use linqr::prelude::*;
use linqr_codec::{CodecError, Console};
use linqr_stream::{KeyedError, KeyedView};
use linqr_wire::{AllOrError, Questions, WireError};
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
    let watch = permit.answers(AllOrError { max_rows: 2 });
    let tickets = Console::new("tickets", &watch)?;
    let tool = watch.describe_tool_with("watch", "Follow tickets awaiting review");
    let fields = &tool["inputSchema"]["properties"]["select"]["items"]["enum"];
    assert!(fields.as_array().unwrap().contains(&json!("points")));
    assert!(!fields.as_array().unwrap().contains(&json!("note")));

    assert!(matches!(
        tickets.parse("tickets select id, note"),
        Err(CodecError::UnknownField { .. })
    ));
    assert!(matches!(
        tickets.parse("tickets order_by points desc select id"),
        Err(CodecError::Refused(WireError::UnsupportedOperation {
            operation: "order_by",
            ..
        }))
    ));

    let selection = tickets.parse("tickets where open = true and points >= 8 select id, points")?;
    println!("{}", selection.plan().describe());
    let snapshot = |rows: &[Ticket], revision| -> Result<_, Box<dyn std::error::Error>> {
        let answer = rows.ask(&selection)?;
        Ok(answer.snapshot(1, 1, Some(revision)))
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
    state.reset(snapshot(&source, 1)?)?.apply(&mut visible);
    assert_eq!(
        visible.values().collect::<Vec<_>>(),
        [&json!({"id":1, "points":9})]
    );

    // Enter, modify, edit a hidden field, then leave the visible set.
    let mut next = ticket(3, 1, 8);
    let entered = selection.change(Some(&source[2]), Some(&next))?;
    assert!(matches!(entered, Some(Delta::Entered(..))));
    state
        .advance(&selection.identity(1, 1), 2, entered)?
        .unwrap()
        .apply(&mut visible);
    assert_eq!(visible.len(), 2);
    source[2] = next;

    next = ticket(3, 1, 13);
    let modified = selection.change(Some(&source[2]), Some(&next))?;
    assert!(matches!(modified, Some(Delta::Modified { .. })));
    state
        .advance(&selection.identity(1, 1), 3, modified)?
        .unwrap()
        .apply(&mut visible);
    assert_eq!(visible.values().last().unwrap()["points"], 13);
    source[2] = next;

    next = ticket(3, 1, 13);
    next.note.clear();
    let hidden = selection.change(Some(&source[2]), Some(&next))?;
    assert!(hidden.is_none());
    assert!(
        state
            .advance(&selection.identity(1, 1), 4, hidden)?
            .is_none()
    );
    source[2] = next;
    assert!(state.refresh(snapshot(&source, 5)?)?.is_none());

    next = ticket(1, 2, 9);
    let exited = selection.change(Some(&source[0]), Some(&next))?;
    assert!(matches!(exited, Some(Delta::Exited(_))));
    state
        .advance(&selection.identity(1, 1), 6, exited)?
        .unwrap()
        .apply(&mut visible);
    assert_eq!(visible.len(), 1);
    source[0] = next;

    // Missed revision 7. Replace the map from a complete answer at 8.
    source[2].open = false;
    source.push(ticket(5, 1, 8));
    assert!(matches!(
        state.unchanged(&selection.identity(1, 1), 8),
        Err(KeyedError::HistoryLost {
            expected: 7,
            observed: 8
        })
    ));
    let reset = state.refresh(snapshot(&source, 8)?)?.unwrap();
    assert!(reset.is_baseline());
    reset.apply(&mut visible);
    assert_eq!(
        visible.values().collect::<Vec<_>>(),
        [&json!({"id":5, "points":8})]
    );
    state.unchanged(&selection.identity(1, 1), 9)?;
    Ok(())
}
