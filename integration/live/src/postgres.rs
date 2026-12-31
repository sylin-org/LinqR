use linqr_sqlx::{Postgres, PostgresDriver};
use linqr_store::sql::quote_ident;
use linqr_store::{Db, Queryable, StorageError, Table};
use std::any::TypeId;
use std::cell::RefCell;
use std::collections::HashMap;

/// One uniquely named table per schema and independent input. Pool connections
/// can be replaced, so the tables belong to the suite rather than one session.
/// Load and drop the fixture outside its runtime.
pub struct Fixture<'a> {
    rt: &'a tokio::runtime::Runtime,
    db: Db<'static, PostgresDriver<'static>>,
    names: RefCell<HashMap<(TypeId, usize), String>>,
}

impl<'a> Fixture<'a> {
    pub fn connect(rt: &'a tokio::runtime::Runtime, uri: &str) -> Result<Self, StorageError> {
        let pool = rt
            .block_on(async {
                sqlx::postgres::PgPoolOptions::new()
                    // A cursor can still be returning its connection when the
                    // next read starts. Leave room for that read to proceed.
                    .max_connections(2)
                    .connect(uri)
                    .await
            })
            .map_err(StorageError::engine)?;
        Ok(Self {
            rt,
            db: Postgres::from_pool(pool),
            names: RefCell::new(HashMap::new()),
        })
    }

    pub fn pool(&self) -> &sqlx::PgPool {
        self.db.pool().expect("fixture owns a pool")
    }

    pub fn with_pgvector(mut self) -> Self {
        self.db = self.db.with_pgvector();
        self
    }

    pub fn load<T: Queryable>(
        &self,
        slot: usize,
        rows: &[T],
    ) -> Result<Table<'static, PostgresDriver<'static>, T>, StorageError> {
        let mut names = self.names.borrow_mut();
        let key = (TypeId::of::<T>(), slot);
        let name = if let Some(name) = names.get(&key) {
            // The fixture chose this name, and it is quoted.
            let sql = sqlx::AssertSqlSafe(format!("DELETE FROM {}", quote_ident(name)));
            self.rt
                .block_on(sqlx::query(sql).execute(self.pool()))
                .map_err(StorageError::engine)?;
            name.clone()
        } else {
            let name = crate::unique_name("fixture");
            let table = self.rt.block_on(self.db.create_table_named(&name, rows))?;
            names.insert(key, name);
            return Ok(table);
        };
        self.rt.block_on(self.db.insert_named(&name, rows))?;
        Ok(self.db.table_named(name))
    }
}

impl Drop for Fixture<'_> {
    fn drop(&mut self) {
        for name in self.names.get_mut().values() {
            crate::check_cleanup(self.rt.block_on(self.db.drop_table(name)));
        }
    }
}

pub const URI_ENV: &str = "LINQR_TEST_POSTGRES_URI";

pub fn discover_uri() -> Option<String> {
    crate::endpoint(URI_ENV, &["LINQR_REQUIRE_LIVE_DATABASES"])
}
