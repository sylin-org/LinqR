use linqr::prelude::*;
use linqr_relational::relational;

#[derive(Queryable)]
struct Contact { email: String, phone: Option<String> }

#[relational]
#[derive(Queryable)]
struct Person {
    id: u64,
    #[relational(column = "c")]
    contact: Contact,
}

fn main() {
    let _ = Person::schema();
}
