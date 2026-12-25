use linqr::prelude::*;
use linqr_fixture::Product;

fn main() {
    let rows: Vec<Product> = Vec::new();
    let cheap = Product::rule(|p| p.price < 100);
    let _ = rows.ask(&cheap);
    let _ = rows.query(|p| p.available).ask(&cheap);
}
