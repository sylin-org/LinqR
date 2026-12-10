use linqr::prelude::*;
use linqr_conformance::fixture::*;
fn main() {
    let _ = Product::plan().query(q!(|p| p.price >= "cheap"));
}
