use linqr::prelude::*;
use linqr_conformance::fixture::*;
fn main() {
    let cheap = q!(|p| p.price < 300);
    let _ = Product::plan().query(cheap);
}
