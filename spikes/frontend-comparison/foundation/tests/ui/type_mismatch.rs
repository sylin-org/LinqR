use linqr_foundation::prelude::*;
use linqr_foundation::q;
fn main() {
    let _ = Product::plan().filter(q!(|p| p.price >= "cheap"));
}
