use linqr::prelude::*;
use linqr_store::{Db, DriverBase, PhysicalRequest, ScopedTable, StorageError, Table};

#[derive(Queryable)]
struct Order {
    id: i64,
    tenant_id: i64,
}

#[derive(Clone)]
struct DummyDriver;

impl DriverBase for DummyDriver {
    type Family = linqr::SyncAdapter;
    type Explanation = Result<String, StorageError>;

    fn default_relation_name(&self, schema: &'static linqr::entity::Schema) -> String {
        schema.entity.to_owned()
    }

    fn same_database(&self, _other: &Self) -> bool {
        true
    }

    fn explain_request(&self, _req: PhysicalRequest<'_>, desc: String) -> Self::Explanation {
        Ok(desc)
    }

    fn explain_error(error: StorageError) -> Self::Explanation {
        Err(error)
    }
}

fn main() {
    let db = Db::new(DummyDriver);
    let raw: Table<'_, _, Order> = db.table();
    let _ok = raw.driver();

    let tenant: ScopedTable<'_, _, Order> = raw.scoped(|o| o.tenant_id == 7);
    let _escape_driver = tenant.driver();
    let _escape_rename = tenant.with_name("other_tenant_orders");
}
