use linqr::prelude::*;

#[derive(Queryable)]
struct Reading { low: i64, high: i64 }

fn main() {
    let data = vec![Reading { low: 10, high: 20 }];
    let reversed = Reading::plan().select(|r| (r.high, r.low));
    let _: Vec<Reading> = data.apply(&reversed).all().run().unwrap();
}
