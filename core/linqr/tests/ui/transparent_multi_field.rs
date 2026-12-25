use linqr::Queryable;

#[derive(Queryable)]
#[linqr(transparent)]
struct Pair(u64, String);

fn main() {}
