use linqr_foundation::prelude::*;
fn main() {
    let cheap = q!(|p| p.price < 300);
    let _ = Product::plan().query(cheap);
}
