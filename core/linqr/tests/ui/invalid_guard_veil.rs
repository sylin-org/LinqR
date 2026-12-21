use linqr::prelude::*;

#[guard]
#[derive(Queryable)]
struct BadVeil {
    id: u64,
    #[guard(class = "pii.ssn", veil = "last_4")]
    ssn: String,
}

fn main() {}
