use linqr::prelude::*;

#[derive(Queryable)]
struct Doc {
    id: u64,
    embedding: Vector<3>,
}

fn main() {
    let wrong = Vector::new([1.0, 2.0, 3.0, 4.0]);
    let _ = Doc::plan().order_by(|d| d.embedding.l2_distance(&wrong));
}
