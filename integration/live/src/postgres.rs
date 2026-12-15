use linqr_sqlx::{Postgres, PostgresDriver};
use linqr_store::sql::quote_ident;
use linqr_store::{Db, Queryable, StorageError, Table};
use std::any::TypeId;
use std::cell::RefCell;
use std::collections::HashMap;

/// One private session per sequential test suite. PostgreSQL removes its temporary
/// tables on disconnect, even when a failing case unwinds. Separate input positions
/// keep self-joins independent. Load outside the runtime, before reading each case.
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
                    .max_connections(1)
                    .max_lifetime(None)
                    .idle_timeout(None)
                    .after_connect(|conn, _| {
                        Box::pin(async move {
                            sqlx::query("SET search_path TO pg_temp, pg_catalog")
                                .execute(conn)
                                .await?;
                            Ok(())
                        })
                    })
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

    pub fn load<T: Queryable>(
        &self,
        slot: usize,
        rows: &[T],
    ) -> Result<Table<'static, PostgresDriver<'static>, T>, StorageError> {
        let mut names = self.names.borrow_mut();
        let key = (TypeId::of::<T>(), slot);
        let name = if let Some(name) = names.get(&key) {
            // The fixture chose this name, and it is quoted.
            let sql = sqlx::AssertSqlSafe(format!("DELETE FROM pg_temp.{}", quote_ident(name)));
            self.rt
                .block_on(sqlx::query(sql).execute(self.db.pool().expect("pool fixture")))
                .map_err(StorageError::engine)?;
            name.clone()
        } else {
            let name = format!("linqr_fixture_{}", names.len());
            self.rt
                .block_on(self.db.create_temp_table_named::<T>(&name))?;
            names.insert(key, name.clone());
            name
        };
        self.rt.block_on(self.db.insert_named(&name, rows))?;
        Ok(self.db.table_named(name))
    }
}

pub const URI_ENV: &str = "LINQR_TEST_POSTGRES_URI";

pub fn discover_uri() -> Option<String> {
    let uri = std::env::var(URI_ENV).ok().filter(|s| !s.trim().is_empty());
    if uri.is_none() {
        assert_ne!(
            std::env::var("LINQR_REQUIRE_LIVE_DATABASES").as_deref(),
            Ok("1"),
            "{URI_ENV} is required"
        );
        eprintln!("SKIPPED PostgreSQL tests because {URI_ENV} is unset");
    }
    uri
}
