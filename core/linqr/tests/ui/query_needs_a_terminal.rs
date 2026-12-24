use linqr::prelude::*;

async fn tickets(rows: &[i64]) {
    let _ = rows.query(|r| *r > 0).await;
}

fn main() {}
