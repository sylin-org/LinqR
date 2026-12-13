use linqr::prelude::*;

#[derive(Queryable)]
struct Profile {
    note: Option<String>,
}

#[derive(Queryable)]
struct User {
    id: u64,
    profile: Option<Profile>,
}

fn main() {
    let _ = User::schema();
}
