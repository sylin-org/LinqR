use linqr::prelude::*;
use linqr_fixture::*;
fn main() {
    let _ = Product::plan().query(q!(|p| match p.tier {
        Tier::Vip => true,
        _ if p.available => false,
    }));
    let _ = Product::plan().query(q!(|p| match p.tier {
        _ => true,
        Tier::Vip => false,
    }));
}
