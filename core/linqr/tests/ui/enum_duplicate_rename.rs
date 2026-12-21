use linqr::prelude::*;

#[derive(Queryable)]
#[linqr(rename_all = "lowercase")]
enum Colliding {
    Up,
    UP,
}

fn main() {}
