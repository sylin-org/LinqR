use linqr::prelude::*;
use linqr_fixture::*;
fn main() {
    let rows: Vec<Product> = Vec::new();
    let _: Vec<(u64, i64)> = rows
        .query(|p| p.available)
        .select(q!(|p| (p.id, match p.tier { Tier::Vip => p.price, Tier::Clearance => 0 })))
        .collect().run().unwrap();
}
