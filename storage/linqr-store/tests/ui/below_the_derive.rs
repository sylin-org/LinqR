use linqr::prelude::*;
use linqr_store::relational;

#[derive(Queryable)]
#[relational(table = "people")]
struct Person {
    id: u64,
}

fn main() {}
