use crate::catalog::{Access, Binding};
use crate::udf::{engine, register_checked_functions};
use crate::{
    PlaceholderStyle, SqliteArtifact, SqliteRefusal, column_name, compile_cached_counted_sqlite,
    compile_cached_sqlite, quote_ident, table_name, validate_and_bind_params,
};
use linqr::{AsyncAdapter, AsyncCursor, BoxFuture, Queryable, RunFacts, SyncCursor};
use linqr_store::{
    AsyncDriver, ColType, DriverBase, ExecutionPlan, FieldId, PhysicalRequest, PhysicalTemplate,
    Scalar, Schema, StorageError, SyncDriver, Table, ValueKind, ValueType, canonical_finite_f64,
    enum_value, exact_int_to_f64,
};
use rusqlite::{Connection, types::Value as SqlValue};

mod session;
use session::{Batch, Session};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll};

mod codec;
mod worker;
pub(crate) use codec::map_relational_issue;
use codec::*;
use worker::*;

// ============================================================================
// SqliteDriver
// ============================================================================

struct SqliteInner {
    conn: Arc<Mutex<Session>>,
    worker: Mutex<Option<WorkerHandle>>,
}

impl Drop for SqliteInner {
    fn drop(&mut self) {
        let worker = match self.worker.get_mut() {
            Ok(slot) => slot.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        if let Some(mut handle) = worker {
            drop(handle.tx.take());
            if let Some(thread) = handle.thread.take() {
                let _ = thread.join();
            }
        }
    }
}

/// Managed SQLite uses [`AsyncDriver`] on the worker and [`SyncDriver`]
/// on a [`blocking`](SqliteDriver::blocking) handle.
///
/// Synchronous `db.blocking()` executions run directly on the guarded connection without a thread hop,
/// while `.await` executions dispatch work onto a dedicated background `std::thread` owned by
/// this driver instance and cleanly joined when the last handle drops.
pub struct SqliteDriver<F = AsyncAdapter> {
    family: std::marker::PhantomData<fn() -> F>,
    inner: Arc<SqliteInner>,
    seek_slots: Vec<usize>,
}

impl<F> Clone for SqliteDriver<F> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            seek_slots: self.seek_slots.clone(),
            family: std::marker::PhantomData,
        }
    }
}

impl<F> std::fmt::Debug for SqliteDriver<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteDriver").finish_non_exhaustive()
    }
}

impl SqliteDriver {
    /// Registers all checked LinqR UDFs on `conn` and wraps it in a [`SqliteDriver`].
    pub fn from_connection(conn: Connection) -> Result<Self, StorageError> {
        register_checked_functions(&conn)?;
        Ok(Self {
            family: std::marker::PhantomData,
            seek_slots: Vec::new(),
            inner: Arc::new(SqliteInner {
                conn: Arc::new(Mutex::new(Session::new(conn))),
                worker: Mutex::new(None),
            }),
        })
    }

    /// Use the calling thread for queries against this same connection.
    pub fn blocking(&self) -> linqr_store::Db<'static, SqliteDriver<linqr::SyncAdapter>> {
        linqr_store::Db::new(SqliteDriver {
            inner: self.inner.clone(),
            seek_slots: self.seek_slots.clone(),
            family: std::marker::PhantomData,
        })
    }
}

impl<F: 'static> SqliteDriver<F> {
    /// A caller that panicked while holding the connection, in its own
    /// [`with_connection`](Self::with_connection) closure for example, leaves the lock
    /// poisoned. SQLite keeps the connection consistent, so later callers proceed, as the
    /// worker thread does.
    fn lock_conn(&self) -> Result<MutexGuard<'_, Session>, StorageError> {
        let mut session = self
            .inner
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        session.reap();
        session.check_healthy()?;
        Ok(session)
    }

    fn submit<R: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Session) -> Result<R, StorageError> + Send + 'static,
    ) -> Result<WorkerFuture<R>, StorageError> {
        let reply = Arc::new(Reply {
            state: Mutex::new(SharedState {
                pending: Some(Box::new(job)),
                result: None,
                waker: None,
            }),
            cv: Condvar::new(),
        });
        let slot = CompletionSlot(Arc::downgrade(&reply));
        let mut worker = self
            .inner
            .worker
            .lock()
            .map_err(|_| StorageError::engine("SQLite worker lock poisoned"))?;
        if worker.is_none() {
            *worker = Some(WorkerHandle::spawn(Arc::clone(&self.inner.conn))?);
        }
        worker
            .as_ref()
            .expect("initialized worker")
            .send(Box::new(move |conn| slot.run(conn)))?;
        Ok(WorkerFuture(reply))
    }

    fn dispatch_async<R: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Session) -> Result<R, StorageError> + Send + 'static,
    ) -> BoxFuture<'static, Result<R, StorageError>> {
        let driver = self.clone();
        Box::pin(async move { driver.submit(job)?.await })
    }
}

impl<F: 'static> SqliteDriver<F>
where
    Self: DriverBase,
{
    // ------------------------------------------------------------------------
    // DDL, seeding, fixture reuse, and raw connection access
    // ------------------------------------------------------------------------

    pub(crate) fn history_transaction<R>(
        &self,
        f: impl FnOnce(&Connection) -> Result<R, StorageError>,
    ) -> Result<R, StorageError> {
        let mut session = self.lock_conn()?;
        with_savepoint(&mut session, "_linqr_history", |conn| f(conn))
    }

    pub(crate) fn append_history<T: Queryable>(
        &self,
        name: &str,
        rows: &[T],
        cap: Option<i64>,
    ) -> Result<(), StorageError> {
        let encoded = encode_rows(rows)?;
        self.history_transaction(|conn| {
            crate::catalog::check(conn, name, Access::History(T::schema()))?;
            if !encoded.is_empty() {
                write_encoded_rows::<T>(conn, name, encoded)?;
                crate::history::trim(conn, name, cap)?;
            }
            Ok(())
        })
    }

    /// Creates the default table (`table_name(T::schema())`) for entity `T` and returns a
    /// queryable [`Table`] handle.
    pub fn create_table<T: Queryable>(&self) -> Result<Table<'static, Self, T>, StorageError> {
        let name = table_name(T::schema());
        self.create_table_named(name)
    }

    /// Creates a table named `name` for entity `T` and returns a queryable [`Table`] handle.
    pub fn create_table_named<T: Queryable>(
        &self,
        name: impl Into<String>,
    ) -> Result<Table<'static, Self, T>, StorageError> {
        let name = name.into();
        crate::catalog::check_name(&name)?;
        {
            let mut session = self.lock_conn()?;
            with_savepoint(&mut session, "_linqr_create", |conn| {
                create_table_on_conn::<T>(conn, &name)?;
                crate::catalog::record(conn, &name, T::schema(), false)
            })?;
        }
        Ok(Table::named(self.clone(), name))
    }

    /// Inserts `rows` into the default table for entity `T`.
    pub fn insert<T: Queryable>(&self, rows: &[T]) -> Result<(), StorageError> {
        let name = table_name(T::schema());
        self.insert_named(&name, rows)
    }

    /// Inserts `rows` into table `name` for entity `T`.
    pub fn insert_named<T: Queryable>(&self, name: &str, rows: &[T]) -> Result<(), StorageError> {
        let encoded = encode_rows(rows)?;
        let mut session = self.lock_conn()?;
        with_savepoint(&mut session, "_linqr_insert", |conn| {
            crate::catalog::check(conn, name, Access::LiveWrite(T::schema()))?;
            if !encoded.is_empty() {
                write_encoded_rows::<T>(conn, name, encoded)?;
            }
            Ok(())
        })
    }

    /// Inserts a single `row` into the default table for entity `T`.
    pub fn insert_one<T: Queryable>(&self, row: &T) -> Result<(), StorageError> {
        self.insert(std::slice::from_ref(row))
    }

    /// Inserts a single `row` into table `name` for entity `T`.
    pub fn insert_one_named<T: Queryable>(&self, name: &str, row: &T) -> Result<(), StorageError> {
        self.insert_named(name, std::slice::from_ref(row))
    }

    /// Atomically deletes all existing rows from the default table for `T` and inserts `rows`.
    pub fn replace_rows<T: Queryable>(&self, rows: &[T]) -> Result<(), StorageError> {
        let name = table_name(T::schema());
        self.replace_rows_named(&name, rows)
    }

    /// Atomically deletes all existing rows from table `name` and inserts `rows`.
    pub fn replace_rows_named<T: Queryable>(
        &self,
        name: &str,
        rows: &[T],
    ) -> Result<(), StorageError> {
        let encoded = encode_rows(rows)?;
        let mut conn = self.lock_conn()?;
        replace_encoded_on_conn::<T>(&mut conn, name, encoded)
    }

    /// Deletes all rows from the default table for `T` without dropping the table.
    pub fn clear_table<T: Queryable>(&self) -> Result<(), StorageError> {
        self.replace_rows::<T>(&[])
    }

    /// Deletes all rows from table `name` without dropping the table.
    pub fn clear_table_named(&self, name: &str) -> Result<(), StorageError> {
        let mut session = self.lock_conn()?;
        with_savepoint(&mut session, "_linqr_clear", |conn| {
            crate::catalog::check(conn, name, Access::ClearLive)?;
            conn.execute(&format!("DELETE FROM {}", quote_ident(name)), [])
                .map_err(engine)?;
            Ok(())
        })
    }

    /// Executes a SQL batch directly on the underlying SQLite connection.
    pub fn execute_batch(&self, sql: &str) -> Result<(), StorageError> {
        let conn = self.lock_conn()?;
        conn.execute_batch(sql).map_err(engine)
    }

    /// Runs `f` with exclusive mutable access to the underlying `rusqlite::Connection`.
    /// Returns an error while a suspended reader owns a statement on this connection.
    /// The callback holds the connection mutex. Use the supplied connection directly.
    /// Reentering blocking methods on the same handle can deadlock.
    pub fn with_connection<R>(
        &self,
        f: impl FnOnce(&mut Connection) -> R,
    ) -> Result<R, StorageError> {
        let mut conn = self.lock_conn()?;
        Ok(f(conn.exclusive()?))
    }
}

// ============================================================================
// DriverBase, SyncDriver, AsyncDriver<'static>, and SqliteCursor
// ============================================================================

const CURSOR_BUFFER_CAP: usize = 32;

/// An open statement yields at each batch boundary. Only an actual async
/// read uses the worker. A pending refill belongs to the reader, so cancelling
/// just a single pull cannot lose the rows produced by that refill.
pub struct SqliteCursor {
    driver: SqliteDriver,
    token: Option<Arc<()>>,
    batch: Batch,
    refill: Option<WorkerFuture<Batch>>,
    total: Option<u64>,
}

impl SqliteCursor {
    fn new<F>(driver: SqliteDriver<F>) -> Self {
        let driver = SqliteDriver {
            inner: driver.inner,
            seek_slots: driver.seek_slots,
            family: std::marker::PhantomData,
        };
        Self {
            driver,
            token: Some(Arc::new(())),
            batch: Batch::default(),
            refill: None,
            total: None,
        }
    }

    fn key(&self) -> Weak<()> {
        Arc::downgrade(self.token.as_ref().unwrap())
    }

    fn started(mut self, (total, batch): (Option<u64>, Batch)) -> (RunFacts, Self) {
        self.total = total;
        self.batch = batch;
        (total.map_or_else(RunFacts::unknown, RunFacts::output), self)
    }
}

impl Drop for SqliteCursor {
    fn drop(&mut self) {
        self.token.take();
        if !self.batch.done {
            // Do not wait for an unrelated query. An occupied session also
            // reaps cancelled statements at the next handoff.
            if let Ok(mut session) = self.driver.inner.conn.try_lock() {
                session.reap();
            }
        }
    }
}

impl SyncCursor for SqliteCursor {
    type Item = Vec<Scalar>;
    type Error = StorageError;

    fn output_total(&self) -> Option<u64> {
        self.total
    }

    fn next_item(&mut self) -> Result<Option<Self::Item>, Self::Error> {
        if self.batch.needs_refill() {
            self.batch = match self.refill.take() {
                Some(pending) => pending.wait()?,
                None => self.driver.lock_conn()?.step(&self.key())?,
            };
        }
        self.batch.next()
    }
}

impl AsyncCursor for SqliteCursor {
    type Item = Vec<Scalar>;
    type Error = StorageError;

    fn output_total(&self) -> Option<u64> {
        self.total
    }
    fn poll_next_item(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Self::Item>, Self::Error>> {
        if self.batch.needs_refill() {
            if self.refill.is_none() {
                let key = self.key();
                self.refill = Some(self.driver.submit(move |session| session.step(&key))?);
            }
            let batch = std::task::ready!(Pin::new(self.refill.as_mut().unwrap()).poll(cx));
            self.refill = None;
            self.batch = batch?;
        }
        Poll::Ready(self.batch.next())
    }
}

fn prepare_reader(
    template: &PhysicalTemplate,
    params: &[Scalar],
    relations: &[String],
    counted: bool,
) -> Result<session::Reader, StorageError> {
    let (artifact, _) = if counted {
        compile_cached_counted_sqlite(template)
    } else {
        compile_cached_sqlite(template)
    }
    .map_err(StorageError::unsupported)?;
    let sql = artifact
        .chunks
        .render_with_tables(PlaceholderStyle::QuestionNumbered, relations)?;
    let values = validate_and_bind_params(&artifact.binds, params)?;
    Ok(session::Reader {
        artifact,
        sql,
        values,
        counted,
    })
}

fn explain_on_conn(
    seek_slots: &[usize],
    session: &mut Session,
    template: &PhysicalTemplate,
    params: &[Scalar],
    relations: &[String],
    description: String,
) -> Result<ExecutionPlan, StorageError> {
    checked_read(seek_slots, session, template, relations, |conn| {
        let (artifact, cache_hit) =
            compile_cached_sqlite(template).map_err(StorageError::unsupported)?;
        let sql = artifact
            .chunks
            .render_with_tables(PlaceholderStyle::QuestionNumbered, relations)?;
        let values = validate_and_bind_params(&artifact.binds, params)?;
        let mut query = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .map_err(engine)?;
        let rows = query
            .query_map(rusqlite::params_from_iter(&values), |row| {
                row.get::<_, String>(3)
            })
            .map_err(engine)?;
        let mut steps = Vec::new();
        for row in rows {
            let detail = row.map_err(engine)?;
            steps.push(linqr_store::sql::sqlite_plan_step(&detail));
        }
        Ok(ExecutionPlan {
            engine: "SQLite",
            logical: description,
            cache_hit,
            steps,
        })
    })
}

macro_rules! sqlite_identity {
    () => {
        // Only the read snapshot can distinguish live tables from history.
        const ASSUME_UNIQUE_KEYS: bool = false;

        fn require_unique_key(
            &mut self,
            slot: usize,
            _: &'static Schema,
        ) -> Result<(), StorageError> {
            self.seek_slots.push(slot);
            Ok(())
        }

        fn default_relation_name(&self, schema: &'static Schema) -> String {
            table_name(schema)
        }

        fn same_database(&self, other: &Self) -> bool {
            Arc::ptr_eq(&self.inner, &other.inner)
        }

        fn cross_database_error() -> StorageError {
            StorageError::unsupported(SqliteRefusal::CrossDatabaseJoin)
        }
    };
}

impl<F> linqr_store::SplitDriver for SqliteDriver<F>
where
    Self: DriverBase,
{
    fn check_native(&self, template: &PhysicalTemplate) -> Result<(), StorageError> {
        use linqr_store::PlanCompiler;
        crate::SqliteCompiler::compile(template)
            .map(drop)
            .map_err(StorageError::unsupported)
    }
    fn check_values(&self, params: &[Scalar]) -> Result<(), StorageError> {
        validate_and_bind_params(&[], params).map(drop)
    }
}

impl DriverBase for SqliteDriver<linqr::SyncAdapter> {
    type Family = linqr::SyncAdapter;
    type Explanation = Result<ExecutionPlan, StorageError>;
    sqlite_identity!();

    fn explain_request(&self, req: PhysicalRequest<'_>, description: String) -> Self::Explanation {
        let mut conn = self.lock_conn()?;
        explain_on_conn(
            &self.seek_slots,
            &mut conn,
            &req.template,
            &req.params,
            req.relations,
            description,
        )
    }

    fn explain_error(error: StorageError) -> Self::Explanation {
        Err(error)
    }
}

impl DriverBase for SqliteDriver {
    type Family = AsyncAdapter;
    type Explanation = linqr_store::ExplainFuture<'static>;
    sqlite_identity!();

    fn explain_request(&self, req: PhysicalRequest<'_>, description: String) -> Self::Explanation {
        let seek_slots = self.seek_slots.clone();
        let relations = req.relations.to_vec();
        self.dispatch_async(move |conn| {
            explain_on_conn(
                &seek_slots,
                conn,
                &req.template,
                &req.params,
                &relations,
                description,
            )
        })
    }

    fn explain_error(error: StorageError) -> Self::Explanation {
        Box::pin(std::future::ready(Err(error)))
    }
}

// Keep descriptor validation and the first statement step in the same
// SQLite snapshot. An open cursor then holds its own read snapshot.
fn checked_read<R>(
    seek_slots: &[usize],
    session: &mut Session,
    template: &PhysicalTemplate,
    relations: &[String],
    read: impl FnOnce(&mut Session) -> Result<R, StorageError>,
) -> Result<R, StorageError> {
    with_savepoint(session, "_linqr_read", |session| {
        let (conn, expected) = session.catalog();
        crate::catalog::check_inputs(conn, expected, template, relations, seek_slots)?;
        read(session)
    })
}

impl SyncDriver for SqliteDriver<linqr::SyncAdapter> {
    type Cursor<'a> = SqliteCursor;

    fn query_rows_sync(&self, req: PhysicalRequest<'_>) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let (artifact, _) =
            compile_cached_sqlite(&req.template).map_err(StorageError::unsupported)?;
        let mut conn = self.lock_conn()?;
        checked_read(
            &self.seek_slots,
            &mut conn,
            &req.template,
            req.relations,
            |conn| exec_scalar_rows_on_conn(conn, &artifact, req.relations, &req.params),
        )
    }

    fn query_decoded_sync<Out: linqr_store::FromRow>(
        &self,
        req: PhysicalRequest<'_>,
    ) -> Result<Vec<Out>, StorageError> {
        let (artifact, _) =
            compile_cached_sqlite(&req.template).map_err(StorageError::unsupported)?;
        let mut conn = self.lock_conn()?;
        checked_read(
            &self.seek_slots,
            &mut conn,
            &req.template,
            req.relations,
            |conn| exec_decoded_rows_on_conn(conn, &artifact, req.relations, &req.params),
        )
    }

    fn query_count_sync(&self, req: PhysicalRequest<'_>) -> Result<usize, StorageError> {
        let (artifact, _) =
            compile_cached_sqlite(&req.template).map_err(StorageError::unsupported)?;
        let mut conn = self.lock_conn()?;
        checked_read(
            &self.seek_slots,
            &mut conn,
            &req.template,
            req.relations,
            |conn| {
                let count = exec_scalar_u64_on_conn(conn, &artifact, req.relations, &req.params)?;
                usize::try_from(count)
                    .map_err(|_| StorageError::engine("row count exceeds usize::MAX"))
            },
        )
    }

    fn query_exists_sync(&self, req: PhysicalRequest<'_>) -> Result<bool, StorageError> {
        let (artifact, _) =
            compile_cached_sqlite(&req.template).map_err(StorageError::unsupported)?;
        let mut conn = self.lock_conn()?;
        checked_read(
            &self.seek_slots,
            &mut conn,
            &req.template,
            req.relations,
            |conn| {
                let exists = exec_scalar_u64_on_conn(conn, &artifact, req.relations, &req.params)?;
                Ok(exists != 0)
            },
        )
    }

    fn open_cursor_sync<'a>(
        self,
        req: PhysicalRequest<'_>,
    ) -> Result<(RunFacts, Self::Cursor<'a>), StorageError>
    where
        Self: 'a,
    {
        let reader = prepare_reader(
            &req.template,
            &req.params,
            req.relations,
            req.exact_output_total,
        )?;
        let cursor = SqliteCursor::new(self);
        let first = {
            let mut conn = cursor.driver.lock_conn()?;
            checked_read(
                &cursor.driver.seek_slots,
                &mut conn,
                &req.template,
                req.relations,
                |session| session.open(cursor.key(), reader),
            )?
        };
        Ok(cursor.started(first))
    }
}

impl AsyncDriver<'static> for SqliteDriver {
    type Cursor<'c> = SqliteCursor;

    fn query_rows_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        _exact_output_total: bool,
    ) -> BoxFuture<'static, Result<Vec<Vec<Scalar>>, StorageError>> {
        let seek_slots = self.seek_slots.clone();
        self.dispatch_async(move |conn| {
            checked_read(&seek_slots, conn, &template, &relations, |conn| {
                let (artifact, _) =
                    compile_cached_sqlite(&template).map_err(StorageError::unsupported)?;
                exec_scalar_rows_on_conn(conn, &artifact, &relations, &params)
            })
        })
    }

    fn query_decoded_async<Out: linqr_store::FromRow + Send>(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        _exact_output_total: bool,
    ) -> BoxFuture<'static, Result<Vec<Out>, StorageError>> {
        let seek_slots = self.seek_slots.clone();
        self.dispatch_async(move |conn| {
            checked_read(&seek_slots, conn, &template, &relations, |conn| {
                let (artifact, _) =
                    compile_cached_sqlite(&template).map_err(StorageError::unsupported)?;
                exec_decoded_rows_on_conn(conn, &artifact, &relations, &params)
            })
        })
    }

    fn query_count_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
    ) -> BoxFuture<'static, Result<usize, StorageError>> {
        let seek_slots = self.seek_slots.clone();
        self.dispatch_async(move |conn| {
            checked_read(&seek_slots, conn, &template, &relations, |conn| {
                let (artifact, _) =
                    compile_cached_sqlite(&template).map_err(StorageError::unsupported)?;
                let count = exec_scalar_u64_on_conn(conn, &artifact, &relations, &params)?;
                usize::try_from(count)
                    .map_err(|_| StorageError::engine("row count exceeds usize::MAX"))
            })
        })
    }

    fn query_exists_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
    ) -> BoxFuture<'static, Result<bool, StorageError>> {
        let seek_slots = self.seek_slots.clone();
        self.dispatch_async(move |conn| {
            checked_read(&seek_slots, conn, &template, &relations, |conn| {
                let (artifact, _) =
                    compile_cached_sqlite(&template).map_err(StorageError::unsupported)?;
                let exists = exec_scalar_u64_on_conn(conn, &artifact, &relations, &params)?;
                Ok(exists != 0)
            })
        })
    }

    fn open_cursor_async<'c>(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        exact_output_total: bool,
    ) -> BoxFuture<'c, Result<(RunFacts, Self::Cursor<'c>), StorageError>>
    where
        Self: 'c,
    {
        Box::pin(async move {
            let reader = prepare_reader(&template, &params, &relations, exact_output_total)?;
            let cursor = SqliteCursor::new(self);
            let key = cursor.key();
            let seek_slots = cursor.driver.seek_slots.clone();
            let first = cursor
                .driver
                .submit(move |session| {
                    checked_read(&seek_slots, session, &template, &relations, |session| {
                        session.open(key, reader)
                    })
                })?
                .await?;
            Ok(cursor.started(first))
        })
    }
}

impl linqr_store::VerifySchema for SqliteDriver<linqr::SyncAdapter> {
    type Verification = Result<(), StorageError>;

    fn verify_schema(self, schema: &'static Schema, relation: String) -> Self::Verification {
        let mut conn = self.lock_conn()?;
        verify_sqlite_on_conn(&mut conn, schema, &relation)
    }
}

impl linqr_store::VerifySchema for SqliteDriver {
    type Verification = BoxFuture<'static, Result<(), StorageError>>;

    fn verify_schema(self, schema: &'static Schema, relation: String) -> Self::Verification {
        self.dispatch_async(move |conn| verify_sqlite_on_conn(conn, schema, &relation))
    }
}

fn verify_sqlite_on_conn(
    conn: &mut Session,
    schema: &'static Schema,
    table: &str,
) -> Result<(), StorageError> {
    with_savepoint(conn, "_linqr_verify", |session| {
        let (conn, expected) = session.catalog();
        if matches!(
            crate::catalog::check(conn, table, Access::Read(schema, expected))?,
            Binding::History
        ) {
            return crate::history::verify_existing(conn, table, schema);
        }
        verify_physical(conn, schema, table)
    })
}

pub(crate) fn verify_physical(
    conn: &Connection,
    schema: &'static Schema,
    table: &str,
) -> Result<(), StorageError> {
    use linqr_store::sql::{SqliteColumnInfo, verify_sqlite_catalog};
    use rusqlite::OptionalExtension;
    let mut stmt = conn
        .prepare(linqr_store::sql::SQLITE_COLUMNS)
        .map_err(engine)?;
    let columns: Vec<SqliteColumnInfo> = stmt
        .query_map([table], |row| {
            Ok(SqliteColumnInfo {
                name: row.get(0)?,
                decl_type: row.get(1)?,
                notnull: row.get(2)?,
                pk: row.get(3)?,
            })
        })
        .map_err(engine)?
        .collect::<Result<_, _>>()
        .map_err(engine)?;

    let mut unique_indexes = Vec::new();
    if !columns.is_empty() && !schema.key.is_empty() {
        let mut idx_stmt = conn
            .prepare(linqr_store::sql::SQLITE_UNIQUE_INDEXES)
            .map_err(engine)?;
        let idx_names = idx_stmt
            .query_map([table], |row| row.get::<_, String>(0))
            .map_err(engine)?;

        for idx_name in idx_names {
            let iq = quote_ident(&idx_name.map_err(engine)?);
            let mut info_stmt = conn
                .prepare(&format!("PRAGMA index_info({iq})"))
                .map_err(engine)?;
            let cols: Vec<String> = info_stmt
                .query_map([], |row| row.get(2))
                .map_err(engine)?
                .collect::<Result<_, _>>()
                .map_err(engine)?;
            if !cols.is_empty() {
                unique_indexes.push(cols);
            }
        }
    }

    let create_sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type IN ('table', 'view') AND lower(name) = lower(?1)",
            [table],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(engine)?
        .flatten();

    verify_sqlite_catalog(
        table,
        schema,
        &columns,
        &unique_indexes,
        create_sql.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::Waker;
    use std::thread;

    #[derive(linqr::Queryable)]
    struct Sample {
        id: i64,
    }

    #[tokio::test]
    async fn explanation_uses_the_worker_only_when_polled() {
        use linqr::prelude::*;
        let db = crate::Sqlite::in_memory().unwrap();
        let table = db.create_table::<Sample>().unwrap();
        let question = Sample::plan().count();
        let future = table.explain(&question);
        assert!(db.inner.worker.lock().unwrap().is_none());
        let evidence = future.await.unwrap();
        assert!(db.inner.worker.lock().unwrap().is_some());
        let direct = db.blocking().table::<Sample>().explain(&question).unwrap();
        assert_eq!(evidence.steps, direct.steps);
    }

    #[tokio::test]
    async fn worker_decodes_from_native_cells() {
        use linqr::{DecodeError, FromRow, entity::RowAccess};
        struct Thread(thread::ThreadId);
        impl FromRow for Thread {
            const WIDTH: usize = 1;
            fn try_from_row(_: &mut dyn Iterator<Item = Scalar>) -> Result<Self, DecodeError> {
                Err(DecodeError("intermediate scalar row".into()))
            }
            fn try_from_access(access: &mut dyn RowAccess) -> Result<Self, DecodeError> {
                assert_eq!(i64::try_from_access(access)?, 17);
                Ok(Thread(thread::current().id()))
            }
        }
        let db = crate::Sqlite::in_memory().unwrap();
        db.create_table::<Sample>().unwrap();
        db.insert_one(&Sample { id: 17 }).unwrap();
        let (tpl, params) =
            linqr_store::lower_to_physical(None, &Sample::plan(), linqr::Fetch::All).unwrap();
        let rows = db
            .driver()
            .clone()
            .query_decoded_async::<Thread>(tpl, params, vec![table_name(Sample::schema())], false)
            .await
            .unwrap();
        assert_ne!(rows[0].0, thread::current().id());
    }

    #[test]
    fn unpolled_terminals_never_start_the_worker() {
        use linqr::prelude::*;
        let db = crate::Sqlite::in_memory().unwrap();
        let table = db.table::<Sample>();
        let verification = table.verify();
        let count = (&table).count();
        assert!(db.inner.worker.lock().unwrap().is_none());
        drop((verification, count));
        assert!(db.inner.worker.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn public_rows_resume_a_pending_open_and_refill() -> anyhow::Result<()> {
        use linqr::prelude::*;
        use std::future::IntoFuture;

        let driver = SqliteDriver::from_connection(Connection::open_in_memory()?)?;
        let table = driver.create_table::<Sample>()?;
        driver.insert(&(1..=64).map(|id| Sample { id }).collect::<Vec<_>>())?;
        let monitor = || Monitor::new().on_start(|_| panic!("unpolled execution started"));
        drop(table.observe(monitor()).count().into_future());
        drop(table.measure().count());
        drop(table.observe(monitor()).seek_after(None, 0).into_future());
        assert!(driver.inner.worker.lock().unwrap().is_none());

        let mut rows = table.order_by(|r| r.id).stream();
        for expected in [1, 34] {
            {
                let _busy = driver.lock_conn()?;
                let mut waiting = std::pin::pin!(rows.next());
                assert!(
                    waiting
                        .as_mut()
                        .poll(&mut Context::from_waker(Waker::noop()))
                        .is_pending()
                );
            }
            assert!(!rows.is_closed());
            assert_eq!(rows.position(), expected - 1);
            if expected == 1 {
                assert_eq!(rows.next().await?.unwrap().id, 1);
                for id in 2..=33 {
                    assert_eq!(rows.next().await?.unwrap().id, id);
                }
            } else {
                assert_eq!(rows.next().await?.unwrap().id, 34);
            }
        }
        assert_eq!(rows.pull(64).await?.unwrap().len(), 30);
        assert_eq!(rows.report().unwrap().progress.yielded, 64);

        let events = Mutex::new(Vec::new());
        {
            let _busy = driver.lock_conn()?;
            let mut opening = table
                .observe(
                    Monitor::new()
                        .on_start(|_| events.lock().unwrap().push("start"))
                        .on_cancel(|_| events.lock().unwrap().push("cancel")),
                )
                .stream();
            let mut wait = std::pin::pin!(opening.next());
            assert!(
                wait.as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
        }
        assert_eq!(*events.lock().unwrap(), ["start", "cancel"]);
        Ok(())
    }

    #[tokio::test]
    async fn interrupted_page_preserves_rows_and_the_next_refill_error() -> anyhow::Result<()> {
        use linqr::prelude::*;

        let driver = SqliteDriver::from_connection(Connection::open_in_memory()?)?;
        let table = driver.create_table::<Sample>()?;
        let bad = CURSOR_BUFFER_CAP as i64 + 2;
        driver.insert(&(1..=bad).map(|id| Sample { id }).collect::<Vec<_>>())?;
        let mut seen = Vec::new();
        let mut failures = 0;
        let mut rows = table
            .order_by(|r| r.id)
            .select(|r| r.id * (r.id - bad) / (r.id - bad))
            .observe(
                Monitor::new()
                    .on_item(|item: &i64, _| seen.push(*item))
                    .on_error(|_, _| failures += 1)
                    .on_cancel(|_| panic!("only the wait was dropped"))
                    .on_finish(|_| panic!("the query must fail")),
            )
            .stream();
        assert_eq!(rows.next().await?, Some(1));
        assert_eq!(rows.next().await?, Some(2));
        {
            // The remaining buffered rows can be read, but the next refill must wait.
            let _busy = driver.lock_conn()?;
            let mut page = std::pin::pin!(rows.pull(CURSOR_BUFFER_CAP));
            assert!(
                page.as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
        }
        assert_eq!(rows.position(), 2);
        assert_eq!(rows.next().await?, Some(3));
        assert_eq!(
            rows.pull(CURSOR_BUFFER_CAP - 2).await?,
            Some((4..bad).collect())
        );
        assert!(matches!(
            rows.next().await,
            Err(PageError::Source(StorageError::Eval(
                linqr::EvalError::DivisionByZero
            )))
        ));
        assert!(matches!(rows.next().await, Err(PageError::Closed)));
        assert!(rows.report().is_none());
        drop(rows);
        assert_eq!(seen, (1..bad).collect::<Vec<_>>());
        assert_eq!(failures, 1);
        driver.with_connection(|_| ())?;
        Ok(())
    }

    #[test]
    fn suspended_readers_can_resume_and_close_on_another_thread() -> anyhow::Result<()> {
        use linqr::prelude::*;

        let driver = SqliteDriver::from_connection(Connection::open_in_memory()?)?;
        let table = driver.blocking().create_table::<Sample>()?;
        driver.insert(&(1..=64).map(|id| Sample { id }).collect::<Vec<_>>())?;
        let reader = || table.order_by(|r| r.id).select(|r| r.id).stream();
        let mut first = reader();
        let mut second = reader();
        assert_eq!(first.next()?, Some(1));
        assert_eq!(second.next()?, Some(1));
        assert!(driver.with_connection(|_| ()).is_err());
        thread::scope(|scope| {
            scope
                .spawn(move || {
                    assert_eq!(first.next().unwrap(), Some(2));
                    drop(first);
                })
                .join()
                .unwrap();
        });
        assert_eq!(second.next()?, Some(2));
        drop(second);
        driver.with_connection(|_| ())?;
        assert!(driver.inner.worker.lock().unwrap().is_none());
        Ok(())
    }

    #[test]
    fn an_idle_reader_bounds_decoded_rows_and_keeps_one_worker() {
        use linqr_store::{Fetch, lower_to_physical};
        let driver = SqliteDriver::from_connection(Connection::open_in_memory().unwrap()).unwrap();
        driver.create_table_named::<Sample>("samples").unwrap();
        let (template, params) =
            lower_to_physical(None, &linqr::Plan::<Sample>::new(), Fetch::All).unwrap();
        let worker_id = || {
            driver
                .submit(|_| Ok(thread::current().id()))
                .unwrap()
                .wait()
                .unwrap()
        };
        for n in [128, 100_000] {
            driver
                .execute_batch(&format!(
                    "DELETE FROM samples;
                 INSERT INTO samples WITH RECURSIVE series(n) AS
                 (VALUES (1) UNION ALL SELECT n + 1 FROM series WHERE n < {n})
                 SELECT n FROM series"
                ))
                .unwrap();
            let reader = prepare_reader(&template, &params, &["samples".into()], false).unwrap();
            let cursor = SqliteCursor::new(driver.clone());
            let first = driver
                .lock_conn()
                .unwrap()
                .open(cursor.key(), reader)
                .unwrap();
            let (_, mut cursor) = cursor.started(first);
            assert_eq!(cursor.batch.rows.len(), 1);
            assert_eq!(
                SyncCursor::next_item(&mut cursor).unwrap(),
                Some(vec![Scalar::I64(1)])
            );
            assert_eq!(
                SyncCursor::next_item(&mut cursor).unwrap(),
                Some(vec![Scalar::I64(2)])
            );
            assert_eq!(cursor.batch.rows.len(), CURSOR_BUFFER_CAP - 1);
            assert!(!cursor.batch.done);
            if n == 128 {
                assert!(driver.inner.worker.lock().unwrap().is_none());
            }
            let worker = worker_id();
            for _ in 1..CURSOR_BUFFER_CAP {
                SyncCursor::next_item(&mut cursor).unwrap().unwrap();
            }
            // Cancel a pending async pull, then resume synchronously without losing a batch.
            {
                let _busy = driver.lock_conn().unwrap();
                let mut pending = std::pin::pin!(AsyncCursor::next_item(&mut cursor));
                assert!(
                    pending
                        .as_mut()
                        .poll(&mut Context::from_waker(Waker::noop()))
                        .is_pending()
                );
            }
            assert_eq!(
                SyncCursor::next_item(&mut cursor).unwrap(),
                Some(vec![Scalar::I64(34)])
            );
            drop(cursor);
            assert_eq!(worker_id(), worker);
            driver.with_connection(|_| ()).unwrap();
        }
    }

    #[test]
    fn worker_unlocks_before_waking_even_on_panic() {
        use std::task::{Context, Wake, Waker};
        struct Probe(Arc<Mutex<Session>>, std::sync::mpsc::Sender<bool>);
        impl Wake for Probe {
            fn wake(self: Arc<Self>) {
                self.1
                    .send(!matches!(
                        self.0.try_lock(),
                        Err(std::sync::TryLockError::WouldBlock)
                    ))
                    .unwrap();
            }
        }
        let driver = SqliteDriver::from_connection(Connection::open_in_memory().unwrap()).unwrap();
        for abort in [false, true] {
            let guard = driver.lock_conn().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            let waker = Waker::from(Arc::new(Probe(driver.inner.conn.clone(), tx)));
            let mut job = Box::pin(
                driver
                    .submit(move |_| {
                        assert!(!abort, "test worker panic");
                        Ok(())
                    })
                    .unwrap(),
            );
            assert!(
                std::future::Future::poll(job.as_mut(), &mut Context::from_waker(&waker))
                    .is_pending()
            );
            drop(guard);
            assert!(rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap());
        }
    }

    #[test]
    fn failed_cleanup_rejects_sync_and_worker_jobs() {
        let driver = SqliteDriver::from_connection(Connection::open_in_memory().unwrap()).unwrap();
        let mut session = driver.lock_conn().unwrap();
        let err = with_savepoint::<()>(&mut session, "test", |conn| {
            conn.execute_batch("RELEASE test").unwrap();
            Err(StorageError::engine("original failure"))
        })
        .unwrap_err();
        assert!(err.to_string().contains("original failure"));
        drop(session);
        assert!(driver.execute_batch("SELECT 1").is_err());
        let result = driver.submit(|_| Ok(())).unwrap().wait();
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("uncertain transaction")
        );
    }

    #[test]
    fn cancelled_job_releases_its_payload_before_admission_and_never_runs() {
        let driver = SqliteDriver::from_connection(Connection::open_in_memory().unwrap()).unwrap();
        let payload = Arc::new(());
        let weak = Arc::downgrade(&payload);
        let conn = driver.lock_conn().unwrap();
        let cancelled = driver
            .submit(move |_| -> Result<(), StorageError> {
                drop(payload);
                panic!("a cancelled job reached SQLite");
            })
            .unwrap();
        drop(cancelled);
        assert!(weak.upgrade().is_none());
        drop(conn);
        let barrier = driver.submit(|_| Ok(())).unwrap();
        barrier.wait().unwrap();
    }
}
