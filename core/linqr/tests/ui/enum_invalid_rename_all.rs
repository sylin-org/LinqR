use linqr::prelude::*;

#[derive(Queryable)]
#[linqr(rename_all = "train_case")]
enum BadRule {
    Up,
}

fn main() {}
