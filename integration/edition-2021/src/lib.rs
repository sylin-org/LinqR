//! Models consumed by the integration test as a separate crate.
use linqr::prelude::*;

#[derive(Queryable)]
pub struct Ticket {
    pub assigned: bool,
    pub owner: Option<u64>,
}

#[rules]
impl Ticket {
    #[must("assigned_has_owner")]
    pub fn valid_assignment(&self) -> bool {
        !self.assigned || self.owner.is_some()
    }
}

#[derive(Queryable)]
#[linqr(no_policy)]
pub struct Todo {
    pub id: u64,
}

#[derive(Queryable)]
pub struct Repeated {
    pub points: i64,
}

#[rules]
impl Repeated {
    #[must("positive")]
    pub fn positive(&self) -> bool {
        self.points > 0
    }

    #[should("also_positive")]
    pub fn also_positive(&self) -> bool {
        self.points > 0
    }
}
