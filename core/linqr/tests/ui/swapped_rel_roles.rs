use linqr::prelude::*;
use linqr::Rel;

#[derive(Queryable)]
struct Order {
    id: u64,
    customer_id: u64,
}

#[derive(Queryable)]
struct Customer {
    id: u64,
    name: String,
}

fn main() {
    let orders: Vec<Order> = Vec::new();
    let customers: Vec<Customer> = Vec::new();
    let rel = Rel::<Order, Customer>::new(|o, c| o.customer_id == c.id);
    // Swapped: applying Rel<Order, Customer> to customers as left side.
    let _ = customers.join(rel.on(&orders));
}
