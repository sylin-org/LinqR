use linqr::prelude::*;
use linqr_conformance::fixture::*;
use linqr_sqlite::*;
fn grouped(db: &AsyncSqliteDb<Product>) {
    let _ = db.query(|p| p.available).group_by(|p| p.tenant_id);
}
fn main() {
    let _ = grouped;
}
