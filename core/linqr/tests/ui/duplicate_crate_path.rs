use linqr::prelude::*;

#[derive(Queryable)]
#[linqr(crate = linqr)]
#[linqr(crate = "linqr")]
struct Ticket {
    id: u64,
}

fn main() {}
