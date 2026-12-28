use linqr::Queryable;
use linqr_mongodb::{Collection, Db, MongoSync, MongoSyncDriver, StorageError};

pub const URI_ENV: &str = "LINQR_TEST_MONGODB_URI";

pub fn discover_uri() -> Option<String> {
    crate::endpoint(URI_ENV, &["LINQR_REQUIRE_LIVE_DATABASES"])
}

fn sync_call<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    std::thread::scope(|scope| scope.spawn(f).join())
        .unwrap_or_else(|e| std::panic::resume_unwind(e))
}

pub fn scratch_database(uri: &str) -> Result<mongodb::sync::Database, String> {
    sync_call(|| {
        let client = mongodb::sync::Client::with_uri_str(uri).map_err(|e| e.to_string())?;
        let db = client.database(&crate::unique_name("mongo"));
        db.run_command(mongodb::bson::doc! { "ping": 1 })
            .run()
            .map_err(|e| e.to_string())?;
        Ok(db)
    })
}

/// Reusable private collection fixture: deletes & replaces documents between sequential cases
/// without dropping/recreating the collection until `Drop`.
pub struct Fixture {
    db: Db<'static, MongoSyncDriver<'static>>,
    name: String,
}

impl Fixture {
    pub fn new(db: &Db<'static, MongoSyncDriver<'static>>) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        Self {
            db: db.clone(),
            name: format!(
                "c{}",
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn db(&self) -> &Db<'static, MongoSyncDriver<'static>> {
        &self.db
    }

    pub fn load<T: Queryable>(
        &self,
        rows: &[T],
    ) -> Result<Collection<'static, MongoSyncDriver<'static>, T>, StorageError> {
        self.db.replace_ordered_named(&self.name, rows)?;
        Ok(self.db.collection_named(&self.name))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let coll = self.db.raw_collection(&self.name);
        crate::check_cleanup(sync_call(move || coll.drop().run()));
    }
}

pub struct Scratch<T: Queryable>(
    pub Collection<'static, MongoSyncDriver<'static>, T>,
    pub Fixture,
);

impl<T: Queryable> Scratch<T> {
    pub fn seeded(raw_db: &mongodb::sync::Database, rows: &[T]) -> Result<Self, StorageError> {
        let db = MongoSync::from_db(raw_db.clone());
        let fixture = Fixture::new(&db);
        Ok(Self(fixture.load(rows)?, fixture))
    }
}

pub fn database() -> Option<&'static mongodb::sync::Database> {
    static DB: std::sync::OnceLock<Option<mongodb::sync::Database>> = std::sync::OnceLock::new();
    DB.get_or_init(|| {
        let uri = discover_uri()?;
        Some(scratch_database(&uri).unwrap_or_else(|why| panic!("MongoDB is unusable: {why}")))
    })
    .as_ref()
}
