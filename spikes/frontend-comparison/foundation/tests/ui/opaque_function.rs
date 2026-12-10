use linqr_foundation::prelude::*;
use linqr_foundation::q;
fn discounted(price: i64) -> i64 { price / 2 }
fn main() {
    let _ = Product::plan().filter(q!(|p| discounted(p.price) >= 100));
}
