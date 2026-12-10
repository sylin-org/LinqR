use linqr_foundation::prelude::*;
use linqr_foundation::q;
fn main() {
    let _ = Product::plan().filter(q!(|p| if p.available { p.price > 5 } else { false }));
}
