use linqr::prelude::*;
use linqr_fixture::*;
fn main() {
    let _ = Product::plan().query(|p| p.price);
}
