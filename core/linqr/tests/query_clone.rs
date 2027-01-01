use linqr::ir::{CaptureError, EvalError};
use linqr::join::{BindInput, InputPlan, QueryInput};
use linqr::prelude::*;
use std::cell::Cell;

#[derive(Queryable)]
struct Ticket {
    id: i64,
}

#[derive(Projection, Debug, PartialEq)]
struct Label {
    id: i64,
}

// Only the stored input and delivery policy have to support cloning.
fn branch<S: LinqSource, O, M, I: Clone, D: Clone>(
    query: &Query<S, O, M, I, D>,
) -> Query<S, O, M, I, D> {
    query.clone()
}

#[test]
fn branches_keep_both_scopes_and_edit_their_own_stages() {
    let rows = [1, 2, 3, 4].map(|id| Ticket { id });
    let left = rows.as_slice().under(&Ticket::rule(|t| t.id > 1));
    let right = rows.as_slice().under(&Ticket::rule(|t| t.id < 4));
    let matching = (&left)
        .with((&right).on(|a, b| a.id == b.id))
        .order_by(|t| t.id);
    assert_eq!(matching.clone().skip(1).select(|t| t.id).all(), Ok(vec![3]));
    let labels = matching.select(|t| Label(t.id));
    assert_eq!(branch(&labels).take(1).all(), Ok(vec![Label { id: 2 }]));
    assert_eq!(labels.all(), Ok(vec![Label { id: 2 }, Label { id: 3 }]));
}

#[test]
fn capture_failure_survives_branching() {
    let rows: &[Ticket] = &[];
    let query = rows.query(|t| (0..65).filter(|_| t.id >= 0).count() >= 2);
    let error = EvalError::Capture(CaptureError::DecisionsPerProbe);
    assert_eq!(query.clone().take(0).count(), Err(error.clone()));
    assert_eq!(query.exists(), Err(error));
}

struct Resolved;
impl LinqSource for Resolved {
    type Entity = Ticket;
    type Family = ();
}

#[derive(Clone)]
struct Pending<'a>(&'a Cell<usize>);

impl InputPlan for Pending<'_> {
    fn describe_input(&self, entity: &str) -> String {
        entity.to_owned()
    }
}

impl BindInput<()> for Pending<'_> {
    type Source = Resolved;
    fn attach(self, _: ()) -> Resolved {
        self.0.set(self.0.get() + 1);
        Resolved
    }
}

impl QueryInput<Resolved> for Pending<'_> {
    type Spec = Self;
    type Handles = ();
    fn split(self) -> (Self, ()) {
        (self, ())
    }
}

#[test]
fn cloning_does_not_resolve_or_require_a_cloneable_resolved_source() {
    let resolutions = Cell::new(0);
    let query = Query::<Resolved, Ticket, _, _>::from_input(Pending(&resolutions), Ticket::plan());
    let other = query.clone();
    assert_eq!(resolutions.get(), 0);
    let _ = other.into_parts();
    assert_eq!(resolutions.get(), 1);
    let _ = query.into_parts();
    assert_eq!(resolutions.get(), 2);
}
