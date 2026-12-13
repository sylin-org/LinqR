use linqr::prelude::*;
use linqr_store::relational;

#[relational(table = "people; DROP TABLE people")]
#[derive(Queryable)]
struct Person {
    id: u64,
}

fn main() {}
