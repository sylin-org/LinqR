use linqr::prelude::*;
use linqr_conformance::fixture::*;
use linqr_sqlite::*;
async fn how_many(db: &AsyncSqliteDb<Product>) -> usize {
    let n: usize = db.query(|p| p.available).await.unwrap();
    n
}
fn main() {
    let _ = how_many;
}
