use linqr::prelude::*;
use linqr_relational::relational;

#[derive(Queryable)]
#[relational(table = "people")]
struct Person {
    id: u64,
}

fn main() {}
