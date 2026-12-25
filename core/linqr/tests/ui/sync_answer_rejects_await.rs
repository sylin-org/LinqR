use linqr::prelude::*;
use linqr_fixture::Product;

async fn bad(products: &[Product]) {
    let _ = products.query(|p| p.available).all().await;
}

fn main() {
    let _ = bad;
}
