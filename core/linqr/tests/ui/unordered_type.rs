use linqr::prelude::*;
use linqr_fixture::*;
fn main() {
    let _ = Product::plan().query(q!(|p| p.adult_only >= true));
}
