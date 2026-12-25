use linqr::Queryable;

#[derive(Queryable)]
#[linqr(transparent)]
enum Status {
    Open,
    Closed,
}

fn main() {}
