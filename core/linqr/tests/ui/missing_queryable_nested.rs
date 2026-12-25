use linqr::Queryable;

struct PlainMeta {
    tag: String,
}

#[derive(Queryable)]
struct Item {
    id: u64,
    meta: PlainMeta,
}

fn main() {}
