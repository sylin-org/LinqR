use linqr::prelude::*;
use linqr_conformance::fixture::*;
use linqr_sqlite::*;
fn grouped_members(db: &AsyncSqliteDb<Product>) {
    // Portable aggregate projections push down server-side, whereas retaining group member slices
    // (`Groups<K, _>` / `g.rows()`) requires an in-memory `MemSource` instead of pulling ungrouped rows.
    let _: Groups<u64, Product> = db.query(|p| p.available).group_by(|p| p.tenant_id).into();
}
fn main() {
    let _ = grouped_members;
}
