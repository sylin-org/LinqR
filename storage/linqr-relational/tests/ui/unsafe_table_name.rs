use linqr::prelude::*;
use linqr_relational::relational;

#[relational(table = "people; DROP TABLE people")]
#[derive(Queryable)]
struct Person {
    id: u64,
}

fn main() {}
