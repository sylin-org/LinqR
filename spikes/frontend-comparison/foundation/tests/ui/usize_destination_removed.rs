use linqr_foundation::prelude::*;
async fn how_many(db: &AsyncSqliteDb) -> usize {
    let n: usize = db.query(|p| p.available).await.unwrap();
    n
}
fn main() {
    let _ = how_many;
}
