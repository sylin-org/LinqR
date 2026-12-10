//! Where an entity is stored is not part of its declaration.
use linqr::prelude::*;

#[derive(Queryable)]
#[linqr(table = "people")]
struct Person {
    id: u64,
}

fn main() {}
