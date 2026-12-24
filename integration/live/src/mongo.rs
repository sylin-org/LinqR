use linqr::Queryable;
use linqr_mongodb::{Collection, Db, MongoSync, MongoSyncDriver, StorageError};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

pub const URI_ENV: &str = "LINQR_TEST_MONGODB_URI";
pub const LOCAL_URI: &str = "mongodb://127.0.0.1:27017";

pub fn discover_uri() -> Option<String> {
    if let Ok(uri) = std::env::var(URI_ENV) {
        if !uri.trim().is_empty() {
            return Some(uri);
        }
    }
    let local = SocketAddr::from(([127, 0, 0, 1], 27017));
    TcpStream::connect_timeout(&local, Duration::from_millis(150))
        .ok()
        .map(|_| LOCAL_URI.to_owned())
}

fn sync_call<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    std::thread::scope(|scope| scope.spawn(f).join())
        .unwrap_or_else(|e| std::panic::resume_unwind(e))
}

pub fn scratch_database(uri: &str) -> Result<mongodb::sync::Database, String> {
    sync_call(|| {
        let client = mongodb::sync::Client::with_uri_str(uri).map_err(|e| e.to_string())?;
        let db = client.database(&format!("linqr_test_{}", std::process::id()));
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
        let _ = sync_call(move || coll.drop().run());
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
        let Some(uri) = discover_uri() else {
            eprintln!("SKIPPED: no MongoDB at {LOCAL_URI} and {URI_ENV} is not set");
            return None;
        };
        Some(scratch_database(&uri).unwrap_or_else(|why| panic!("MongoDB is unusable: {why}")))
    })
    .as_ref()
}
