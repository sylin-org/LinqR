use linqr::prelude::*;
use linqr_conformance::fixture::*;
fn discounted(price: i64) -> i64 { price / 2 }
fn main() {
    let _ = Product::plan().query(q!(|p| discounted(p.price) >= 100));
}
