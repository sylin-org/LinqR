use linqr::prelude::*;
use linqr_conformance::fixture::*;
use linqr_sqlite::*;
fn grouped_members(db: &AsyncSqliteDb<Product>) {
    db.query(|p| p.available).group_by(|p| p.tenant_id).to_vec().unwrap();
}
fn main() {
    let _ = grouped_members;
}
