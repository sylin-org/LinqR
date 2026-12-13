use linqr::{LinqSource, Queryable};

#[derive(Queryable)]
struct Ticket { id: i64 }

fn main() {
    let rows = vec![Ticket { id: 1 }];
    let _ = rows.select(|t| t.id).on_each(drop).to_vec();
    let _ = rows.select(|t| t.id).on_each(drop).on_each(drop);
    let _ = rows.select(|t| t.id).on_each(drop).all();
    let _ = rows.select(|t| t.id).on_each(drop).one();
}
