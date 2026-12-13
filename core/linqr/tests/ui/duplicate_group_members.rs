use linqr::prelude::*;

fn main() {
    let rows = vec![1i64];
    let _ = rows.group_by(|n| *n).select(|g| (g.rows(), g.rows()));
}
