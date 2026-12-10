use linqr_foundation::prelude::*;
fn main() {
    let _ = Product::plan().query(q!(|p| (p.price as u64) > 5));
}
