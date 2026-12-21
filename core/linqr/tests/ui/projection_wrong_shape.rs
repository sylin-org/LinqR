// A projection is one value, a tuple of up to eight, or a `#[derive(Projection)]` struct whose
// fields have the declared types. Both mistakes below are ordinary trait errors.
use linqr::prelude::*;
use linqr_fixture::*;

#[derive(Projection)]
struct Brief {
    id: u64,
    price: i64,
}

fn main() {
    let rows: Vec<Product> = Vec::new();

    // Nine values (above the uniform 8-tuple limit).
    let _: Vec<(u64, u64, i64, i64, bool, bool, Tier, bool, i64)> = rows
        .select(|p| (p.id, p.tenant_id, p.price, p.price, p.available, p.featured, p.tier, p.adult_only, p.price))
        .collect().run().unwrap();

    // `price` is declared `i64`; a `String` column does not fit, in either frontend.
    let _: Vec<Brief> = rows.select(|p| BriefProj { id: p.id, price: p.name }).collect().run().unwrap();
    let _: Vec<Brief> = rows.select(q!(|p| BriefProj { id: p.id, price: p.name })).collect().run().unwrap();
}
