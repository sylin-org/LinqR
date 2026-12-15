use linqr::prelude::*;

#[derive(Queryable)]
struct Item {
    id: u64,
    price: i64,
}

#[rules]
impl Item {
    fn repriced(&mut self) -> bool {
        self.price > 0
    }
}

#[rules]
impl Item {
    unsafe fn unchecked(&self) -> bool {
        self.price > 0
    }
}

fn main() {}
