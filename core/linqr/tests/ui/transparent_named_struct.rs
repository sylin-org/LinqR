use linqr::Queryable;

#[derive(Queryable)]
#[linqr(transparent)]
struct Named {
    id: u64,
}

fn main() {}
