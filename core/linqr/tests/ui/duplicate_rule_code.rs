use linqr::prelude::*;

#[derive(Queryable)]
struct Ticket {
    points: i64,
}

#[rules]
impl Ticket {
    #[must("DUP")]
    fn positive(&self) -> bool {
        self.points > 0
    }

    #[should("DUP")]
    fn small(&self) -> bool {
        self.points < 8
    }
}

fn main() {}
