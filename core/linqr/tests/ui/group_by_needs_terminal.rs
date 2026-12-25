use linqr::prelude::*;

#[derive(Queryable)]
struct Sale {
    region: String,
    amount: i64,
}

fn main() {
    let sales: Vec<Sale> = Vec::new();
    let _: Vec<Sale> = sales.group_by(|s| s.region);
}
