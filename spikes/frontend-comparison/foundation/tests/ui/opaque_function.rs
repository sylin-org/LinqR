use linqr_foundation::prelude::*;
fn discounted(price: i64) -> i64 { price / 2 }
fn main() {
    let _ = Product::plan().query(q!(|p| discounted(p.price) >= 100));
}
