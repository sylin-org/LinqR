use crate::udf::{engine, register_checked_functions, wide_unsigned};
use crate::{
    column_name, compile_cached_counted_sqlite, compile_cached_sqlite, quote_ident, table_name,
    validate_and_bind_params, PlaceholderStyle, SqliteArtifact, SqliteRefusal,
};
use linqr::{AsyncAdapter, AsyncCursor, BoxFuture, Queryable, RunFacts, SyncCursor};
use linqr_store::sql::{check_relational_scalar, RelationalValueIssue};
use linqr_store::{
    enum_value, AsyncDriver, ColType, DriverBase, ExecutionPlan, FieldId, PhysicalRequest,
    PhysicalTemplate, PlanStep, Real, Scalar, Schema, StepKind, StorageError, SyncDriver, Table,
    ValueKind, ValueType,
};
use rusqlite::{types::Value as SqlValue, Connection};

mod session;
use session::{Batch, Session};
use std::future::Future;
use std::pin::Pin;
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll, Waker};
use std::thread::{self, JoinHandle};

// ============================================================================
// Worker thread & zero-dependency Future for AsyncDriver<'static>
// ============================================================================

type WorkerJob = Box<dyn FnOnce(&mut Session) + Send + 'static>;

struct WorkerHandle {
    tx: Option<mpsc::Sender<WorkerJob>>,
    thread: Option<JoinHandle<()>>,
}

impl WorkerHandle {
    fn spawn(conn: Arc<Mutex<Session>>) -> Result<Self, StorageError> {
        let (tx, rx) = mpsc::channel::<WorkerJob>();
        let thread = thread::Builder::new()
            .name("linqr-sqlite-worker".to_owned())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    let mut guard = match conn.lock() {
                        Ok(g) => g,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    // A job that panics drops its completion slot, which reports the failure
                    // to its caller. The worker stays up for the jobs that follow.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&mut guard)));
                    guard.reap();
                }
            })
            .map_err(StorageError::engine)?;
        Ok(Self {
            tx: Some(tx),
            thread: Some(thread),
        })
    }

    fn send(&self, job: WorkerJob) -> Result<(), StorageError> {
        self.tx
            .as_ref()
            .ok_or_else(|| StorageError::engine("SQLite worker channel closed"))?
            .send(job)
            .map_err(|_| StorageError::engine("SQLite worker thread terminated"))
    }
}

// The caller owns the queued payload. The worker holds only a weak ticket
// until it has the connection, so cancelling also discards parameters and wakers.
type Pending<R> = Box<dyn FnOnce(&mut Session, CompletionSlot<R>) + Send>;

struct SharedState<R> {
    pending: Option<Pending<R>>,
    result: Option<Result<R, StorageError>>,
    waker: Option<Waker>,
}

struct Reply<R> {
    state: Mutex<SharedState<R>>,
    cv: Condvar,
}

struct WorkerFuture<R>(Arc<Reply<R>>);

impl<R> WorkerFuture<R> {
    fn wait(self) -> Result<R, StorageError> {
        let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(result) = state.result.take() {
                return result;
            }
            state = self.0.cv.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl<R> Future for WorkerFuture<R> {
    type Output = Result<R, StorageError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(result) = state.result.take() {
            return Poll::Ready(result);
        }
        if let Some(waker) = &mut state.waker {
            waker.clone_from(cx.waker());
        } else {
            state.waker = Some(cx.waker().clone());
        }
        Poll::Pending
    }
}

struct CompletionSlot<R>(Weak<Reply<R>>);

impl<R> CompletionSlot<R> {
    fn run(self, conn: &mut Session) {
        let Some(reply) = self.0.upgrade() else {
            return;
        };
        let job = reply
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .take()
            .expect("worker job admitted once");
        drop(reply);
        job(conn, self);
    }

    fn complete(mut self, value: Result<R, StorageError>) {
        self.send(value);
    }

    fn send(&mut self, value: Result<R, StorageError>) {
        let Some(reply) = std::mem::take(&mut self.0).upgrade() else {
            return;
        };
        let waker = {
            let mut state = reply.state.lock().unwrap_or_else(|e| e.into_inner());
            state.result = Some(value);
            state.waker.take()
        };
        reply.cv.notify_one();
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl<R> Drop for CompletionSlot<R> {
    fn drop(&mut self) {
        if self.0.strong_count() != 0 {
            self.send(Err(StorageError::engine(
                "SQLite worker job aborted before completion",
            )));
        }
    }
}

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

/// Managed SQLite driver implementing [`DriverBase`], [`SyncDriver`], and
/// [`AsyncDriver<'static>`] (`AsyncAdapter`).
///
/// Synchronous `.run()` executions run directly on the guarded connection without a thread hop,
/// while `.await` executions dispatch work onto a dedicated background `std::thread` owned by
/// this driver instance and cleanly joined when the last handle drops.
#[derive(Clone)]
pub struct SqliteDriver {
    inner: Arc<SqliteInner>,
}

impl std::fmt::Debug for SqliteDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteDriver").finish_non_exhaustive()
    }
}

impl SqliteDriver {
    /// Registers all checked LinqR UDFs on `conn` and wraps it in a [`SqliteDriver`].
    pub fn from_connection(conn: Connection) -> Result<Self, StorageError> {
        register_checked_functions(&conn)?;
        Ok(Self {
            inner: Arc::new(SqliteInner {
                conn: Arc::new(Mutex::new(Session::new(conn))),
                worker: Mutex::new(None),
            }),
        })
    }

    /// A caller that panicked while holding the connection, in its own
    /// [`with_connection`](Self::with_connection) closure for example, leaves the lock
    /// poisoned. SQLite keeps the connection consistent, so later callers proceed, as the
    /// worker thread does.
    fn lock_conn(&self) -> Result<MutexGuard<'_, Session>, StorageError> {
        let mut session = self.inner.conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        session.reap();
        Ok(session)
    }

    fn submit<R: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Session, CompletionSlot<R>) + Send + 'static,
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
        job: impl FnOnce(&Connection) -> Result<R, StorageError> + Send + 'static,
    ) -> BoxFuture<'static, Result<R, StorageError>> {
        match self.submit(move |conn, slot| slot.complete(job(conn))) {
            Ok(reply) => Box::pin(reply),
            Err(err) => Box::pin(std::future::ready(Err(err))),
        }
    }

    // ------------------------------------------------------------------------
    // DDL, seeding, fixture reuse, and raw connection access
    // ------------------------------------------------------------------------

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
        {
            let conn = self.lock_conn()?;
            create_table_on_conn::<T>(&conn, &name)?;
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
        if rows.is_empty() {
            return Ok(());
        }
        let encoded = encode_rows(rows)?;
        let conn = self.lock_conn()?;
        insert_encoded_on_conn::<T>(&conn, name, encoded)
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
        let conn = self.lock_conn()?;
        replace_encoded_on_conn::<T>(&conn, name, encoded)
    }

    /// Deletes all rows from the default table for `T` without dropping the table.
    pub fn clear_table<T: Queryable>(&self) -> Result<(), StorageError> {
        let name = table_name(T::schema());
        self.clear_table_named(&name)
    }

    /// Deletes all rows from table `name` without dropping the table.
    pub fn clear_table_named(&self, name: &str) -> Result<(), StorageError> {
        let conn = self.lock_conn()?;
        let quoted = quote_ident(name);
        conn.execute_batch(&format!("DELETE FROM {quoted};"))
            .map_err(engine)
    }

    /// Executes a SQL batch directly on the underlying SQLite connection.
    pub fn execute_batch(&self, sql: &str) -> Result<(), StorageError> {
        let conn = self.lock_conn()?;
        conn.execute_batch(sql).map_err(engine)
    }

    /// Runs `f` with exclusive mutable access to the underlying `rusqlite::Connection`.
    /// Returns an error while a suspended reader owns a statement on this connection.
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
    fn new(driver: SqliteDriver) -> Self {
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

pub struct SqliteNextFuture<'c>(&'c mut SqliteCursor);

impl Future for SqliteNextFuture<'_> {
    type Output = Result<Option<Vec<Scalar>>, StorageError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let cursor = &mut *self.get_mut().0;
        if cursor.batch.needs_refill() {
            if cursor.refill.is_none() {
                let key = cursor.key();
                cursor.refill = Some(cursor.driver.submit(move |session, reply| {
                    reply.complete(session.step(&key));
                })?);
            }
            let batch = std::task::ready!(Pin::new(cursor.refill.as_mut().unwrap()).poll(cx));
            cursor.refill = None;
            cursor.batch = batch?;
        }
        Poll::Ready(cursor.batch.next())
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
    type NextFuture<'c>
        = SqliteNextFuture<'c>
    where
        Self: 'c;

    fn output_total(&self) -> Option<u64> {
        self.total
    }
    fn next_item(&mut self) -> Self::NextFuture<'_> {
        SqliteNextFuture(self)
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

impl DriverBase for SqliteDriver {
    type Family = AsyncAdapter;
    type Explanation = Result<ExecutionPlan, StorageError>;

    fn default_relation_name(&self, schema: &'static Schema) -> String {
        table_name(schema)
    }

    fn same_database(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    fn cross_database_error() -> StorageError {
        StorageError::unsupported(SqliteRefusal::CrossDatabaseJoin)
    }

    fn explain_request(&self, req: PhysicalRequest<'_>, description: String) -> Self::Explanation {
        let (artifact, cache_hit) =
            compile_cached_sqlite(&req.template).map_err(StorageError::unsupported)?;
        let sql = artifact
            .chunks
            .render_with_tables(PlaceholderStyle::QuestionNumbered, req.relations)?;
        let values = validate_and_bind_params(&artifact.binds, &req.params)?;
        let guard = self.lock_conn()?;
        let mut query = guard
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
            let (name, kind) = if detail.starts_with("USE TEMP B-TREE FOR ORDER BY")
                || detail.starts_with("USE TEMP B-TREE FOR LAST ")
            {
                ("USE TEMP B-TREE FOR ORDER BY", StepKind::Sort)
            } else if detail.starts_with("SEARCH ") || detail.starts_with("SCAN ") {
                let search = detail.starts_with("SEARCH ");
                if detail.contains(" USING ")
                    && (detail.contains("INDEX ") || detail.contains("PRIMARY KEY"))
                {
                    (
                        if search {
                            "SEARCH USING INDEX"
                        } else {
                            "SCAN USING INDEX"
                        },
                        StepKind::Index,
                    )
                } else if search {
                    ("SEARCH", StepKind::Other)
                } else {
                    ("SCAN", StepKind::Scan)
                }
            } else {
                (
                    detail.split_whitespace().next().unwrap_or("OTHER"),
                    StepKind::Other,
                )
            };
            steps.push(PlanStep::new(name, kind));
        }
        Ok(ExecutionPlan {
            engine: "SQLite",
            logical: description,
            cache_hit,
            steps,
        })
    }

    fn explain_error(error: StorageError) -> Self::Explanation {
        Err(error)
    }
}

impl SyncDriver for SqliteDriver {
    type Cursor<'a> = SqliteCursor;

    fn query_rows_sync(&self, req: PhysicalRequest<'_>) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let (artifact, _) =
            compile_cached_sqlite(&req.template).map_err(StorageError::unsupported)?;
        let conn = self.lock_conn()?;
        exec_scalar_rows_on_conn(&conn, &artifact, req.relations, &req.params)
    }

    fn query_count_sync(&self, req: PhysicalRequest<'_>) -> Result<usize, StorageError> {
        let (artifact, _) =
            compile_cached_sqlite(&req.template).map_err(StorageError::unsupported)?;
        let conn = self.lock_conn()?;
        let count = exec_scalar_u64_on_conn(&conn, &artifact, req.relations, &req.params)?;
        usize::try_from(count).map_err(|_| StorageError::engine("row count exceeds usize::MAX"))
    }

    fn query_exists_sync(&self, req: PhysicalRequest<'_>) -> Result<bool, StorageError> {
        let (artifact, _) =
            compile_cached_sqlite(&req.template).map_err(StorageError::unsupported)?;
        let conn = self.lock_conn()?;
        let exists = exec_scalar_u64_on_conn(&conn, &artifact, req.relations, &req.params)?;
        Ok(exists != 0)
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
        let first = cursor.driver.lock_conn()?.open(cursor.key(), reader)?;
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
        self.dispatch_async(move |conn| {
            let (artifact, _) =
                compile_cached_sqlite(&template).map_err(StorageError::unsupported)?;
            exec_scalar_rows_on_conn(conn, &artifact, &relations, &params)
        })
    }

    fn query_count_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
    ) -> BoxFuture<'static, Result<usize, StorageError>> {
        self.dispatch_async(move |conn| {
            let (artifact, _) =
                compile_cached_sqlite(&template).map_err(StorageError::unsupported)?;
            let count = exec_scalar_u64_on_conn(conn, &artifact, &relations, &params)?;
            usize::try_from(count)
                .map_err(|_| StorageError::engine("row count exceeds usize::MAX"))
        })
    }

    fn query_exists_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
    ) -> BoxFuture<'static, Result<bool, StorageError>> {
        self.dispatch_async(move |conn| {
            let (artifact, _) =
                compile_cached_sqlite(&template).map_err(StorageError::unsupported)?;
            let exists = exec_scalar_u64_on_conn(conn, &artifact, &relations, &params)?;
            Ok(exists != 0)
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
            let first = cursor
                .driver
                .submit(move |session, reply| {
                    reply.complete(session.open(key, reader));
                })?
                .await?;
            Ok(cursor.started(first))
        })
    }
}

// ============================================================================
// Physical execution, row encoding & decoding helpers
// ============================================================================

fn exec_scalar_rows_on_conn(
    conn: &Connection,
    artifact: &SqliteArtifact,
    relations: &[String],
    params: &[Scalar],
) -> Result<Vec<Vec<Scalar>>, StorageError> {
    let sql = artifact
        .chunks
        .render_with_tables(PlaceholderStyle::QuestionNumbered, relations)?;
    let sql_params = validate_and_bind_params(&artifact.binds, params)?;
    let width = artifact.outputs.len();
    let mut stmt = conn.prepare(&sql).map_err(engine)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(sql_params), |row| {
            read_scalars(row, width)
        })
        .map_err(engine)?;
    rows.map(|r| decode_row(r.map_err(engine)?, &artifact.outputs))
        .collect()
}

fn exec_scalar_u64_on_conn(
    conn: &Connection,
    artifact: &SqliteArtifact,
    relations: &[String],
    params: &[Scalar],
) -> Result<u64, StorageError> {
    let sql = artifact
        .chunks
        .render_with_tables(PlaceholderStyle::QuestionNumbered, relations)?;
    let sql_params = validate_and_bind_params(&artifact.binds, params)?;
    let mut stmt = conn.prepare(&sql).map_err(engine)?;
    let count: i64 = stmt
        .query_row(rusqlite::params_from_iter(sql_params), |row| row.get(0))
        .map_err(engine)?;
    u64::try_from(count).map_err(|_| StorageError::engine("negative SQLite scalar count"))
}

pub(crate) fn map_relational_issue(issue: RelationalValueIssue) -> StorageError {
    match issue {
        RelationalValueIssue::InvalidScalar(err) => StorageError::value(err),
        RelationalValueIssue::EmbeddedNul { param_index } => {
            StorageError::value(SqliteRefusal::EmbeddedNul { param_index })
        }
        RelationalValueIssue::NonFiniteFloat => {
            StorageError::value(SqliteRefusal::NonFiniteFloat)
        }
        RelationalValueIssue::UnsignedOverflow { value } => {
            StorageError::value(SqliteRefusal::UnsignedOverflow { value })
        }
    }
}

fn encode_rows<T: Queryable>(rows: &[T]) -> Result<Vec<Vec<SqlValue>>, StorageError> {
    rows.iter()
        .enumerate()
        .map(|(idx, row)| encode_row(row, idx))
        .collect()
}

fn encode_row<T: Queryable>(row: &T, index: usize) -> Result<Vec<SqlValue>, StorageError> {
    (0..T::schema().columns.len())
        .map(|field| {
            let value = row.field_scalar(FieldId(field as u16));
            check_relational_scalar(&value, index).map_err(map_relational_issue)?;
            scalar_to_sql(value)
        })
        .collect()
}

fn scalar_to_sql(s: Scalar) -> Result<SqlValue, StorageError> {
    Ok(match s {
        Scalar::Null => SqlValue::Null,
        Scalar::Bool(b) => SqlValue::Integer(i64::from(b)),
        Scalar::I64(n) => SqlValue::Integer(n),
        Scalar::U64(u) => SqlValue::Integer(u as i64),
        Scalar::Str(t) => SqlValue::Text(t),
        Scalar::Sym(t) => SqlValue::Text(t.name().to_owned()),
        Scalar::Bytes(b) => SqlValue::Blob(b),
        Scalar::F64(v) => SqlValue::Real(if v.0 == 0.0 { 0.0 } else { v.0 }),
        // Microseconds and days as integers; a UUID as its 16 bytes, which `memcmp` orders as
        // the query does.
        Scalar::Timestamp(micros) => SqlValue::Integer(micros),
        Scalar::Date(days) => SqlValue::Integer(i64::from(days)),
        Scalar::Uuid(v) => SqlValue::Blob(v.to_be_bytes().to_vec()),
        Scalar::Decimal(d) => SqlValue::Blob(d.to_ordered_bytes().to_vec()),
        Scalar::List(_) => unreachable!("a column value is never a list"),
        Scalar::Invalid(_) => unreachable!("invalid scalars are refused before SQL conversion"),
        #[allow(unreachable_patterns)]
        other => {
            return Err(StorageError::value(SqliteRefusal::UnsupportedValue(
                format!("{:?}", other.kind()),
            )))
        }
    })
}

/// An integer read as a float must be that float exactly. A wider integer is refused, never rounded.
fn exact_float(stored: impl Into<i128> + Copy + std::fmt::Display) -> Result<Scalar, StorageError> {
    let wide: i128 = stored.into();
    let float = wide as f64;
    if float as i128 == wide {
        Ok(Scalar::F64(Real(float)))
    } else {
        Err(StorageError::engine(format!(
            "the stored integer {stored} is not exactly a 64-bit float"
        )))
    }
}

/// Decodes a SQLite-returned scalar into the requested query [`ValueType`].
fn decode(ty: ValueType, raw: Scalar) -> Result<Scalar, StorageError> {
    Ok(match (ty.kind, raw) {
        (_, Scalar::Null) => Scalar::Null,
        (ValueKind::Bool, Scalar::I64(v)) => Scalar::Bool(v != 0),
        (ValueKind::I64, Scalar::I64(v)) => Scalar::I64(v),
        (ValueKind::U64, Scalar::I64(v)) if v >= 0 => Scalar::U64(v as u64),
        (ValueKind::U64, Scalar::Str(text)) => wide_unsigned(text.as_bytes())
            .map(Scalar::U64)
            .map_err(|_| {
                StorageError::engine(format!("`{text}` is not an unsigned 64-bit integer"))
            })?,
        (ValueKind::Str, Scalar::Str(v)) => Scalar::Str(v),
        (ValueKind::Bytes, Scalar::Bytes(v)) => Scalar::Bytes(v),
        (ValueKind::F64, Scalar::F64(v)) => {
            if !v.0.is_finite() {
                return Err(StorageError::value(SqliteRefusal::NonFiniteFloat));
            }
            Scalar::F64(v)
        }
        (ValueKind::F64, Scalar::I64(v)) => exact_float(v)?,
        (ValueKind::Timestamp, Scalar::I64(v)) => Scalar::Timestamp(v),
        (ValueKind::Date, Scalar::I64(v)) if i32::try_from(v).is_ok() => Scalar::Date(v as i32),
        (ValueKind::Uuid, Scalar::Bytes(v)) if v.len() == 16 => {
            Scalar::Uuid(u128::from_be_bytes(v.try_into().expect("16 bytes")))
        }
        (ValueKind::Decimal, Scalar::Bytes(v)) if v.len() == 24 => {
            let arr: [u8; 24] = v.try_into().expect("24 bytes");
            linqr::Decimal::from_ordered_bytes(arr)
                .map(Scalar::Decimal)
                .ok_or_else(|| StorageError::engine("invalid 24-byte decimal blob"))?
        }
        (ValueKind::Enum(meta), Scalar::Str(name)) => match enum_value(meta, &name) {
            Some(value) => value,
            None => {
                return Err(StorageError::engine(format!(
                    "`{name}` is not a variant of the stored enum"
                )))
            }
        },
        (kind, raw) => {
            return Err(StorageError::engine(format!(
                "a stored {:?} is not a value of type {kind:?}",
                raw.kind()
            )))
        }
    })
}

/// Reads one row as stored. A database file holds what any writer put there, and SQLite
/// does not check that a text cell is UTF-8. Such a cell is an error here: the owned
/// conversion of `rusqlite` panics on it.
fn read_scalars(row: &rusqlite::Row<'_>, n: usize) -> rusqlite::Result<Vec<Scalar>> {
    use rusqlite::types::{Type, ValueRef};
    (0..n)
        .map(|i| {
            Ok(match row.get_ref(i)? {
                ValueRef::Null => Scalar::Null,
                ValueRef::Integer(v) => Scalar::I64(v),
                ValueRef::Text(bytes) => match std::str::from_utf8(bytes) {
                    Ok(text) => Scalar::Str(text.to_owned()),
                    Err(error) => {
                        return Err(rusqlite::Error::FromSqlConversionFailure(i, Type::Text, Box::new(error)))
                    }
                },
                ValueRef::Blob(bytes) => Scalar::Bytes(bytes.to_vec()),
                ValueRef::Real(v) => Scalar::F64(Real(v)),
            })
        })
        .collect()
}

fn decode_row(raw: Vec<Scalar>, outputs: &[ValueType]) -> Result<Vec<Scalar>, StorageError> {
    raw.into_iter()
        .zip(outputs)
        .map(|(raw, ty)| decode(*ty, raw))
        .collect()
}

fn create_table_on_conn<T: Queryable>(conn: &Connection, table: &str) -> Result<(), StorageError> {
    let schema = T::schema();
    // SQLite assigns a rowid to NULL in an INTEGER PRIMARY KEY, changing the input.
    if schema.key.is_some_and(|key| schema.col(key).nullable) {
        return Err(StorageError::unsupported(SqliteRefusal::NullableKey));
    }
    let names: Vec<_> = schema
        .columns
        .iter()
        .map(|c| quote_ident(&column_name(c)))
        .collect();
    let cols: Vec<String> = schema
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let ty = match c.ty {
                ColType::U64 | ColType::I64 | ColType::Bool | ColType::Timestamp | ColType::Date => {
                    "INTEGER"
                }
                ColType::Text | ColType::Sym => "TEXT",
                ColType::Bytes | ColType::Uuid | ColType::Decimal => "BLOB",
                ColType::F64 => "REAL",
                #[allow(unreachable_patterns)]
        other => {
                    return Err(StorageError::unsupported(
                        SqliteRefusal::UnsupportedColumnType(format!("{other:?}")),
                    ))
                }
            };
            let constraint = if Some(FieldId(i as u16)) == schema.key {
                "PRIMARY KEY"
            } else if c.nullable {
                "NULL"
            } else {
                "NOT NULL"
            };
            Ok(format!("{} {ty} {constraint}", names[i]))
        })
        .collect::<Result<Vec<_>, _>>()?;

    let quoted = quote_ident(table);
    conn.execute_batch(&format!("CREATE TABLE {quoted} ({});", cols.join(", ")))
        .map_err(engine)
}

fn insert_encoded_on_conn<T: Queryable>(
    conn: &Connection,
    table: &str,
    rows: Vec<Vec<SqlValue>>,
) -> Result<(), StorageError> {
    if rows.is_empty() {
        return Ok(());
    }
    with_savepoint(conn, "_linqr_insert", || {
        write_encoded_rows::<T>(conn, table, rows)
    })
}

fn replace_encoded_on_conn<T: Queryable>(
    conn: &Connection,
    table: &str,
    rows: Vec<Vec<SqlValue>>,
) -> Result<(), StorageError> {
    let quoted = quote_ident(table);
    with_savepoint(conn, "_linqr_replace", || {
        conn.execute(&format!("DELETE FROM {quoted}"), [])
            .map_err(engine)?;
        if !rows.is_empty() {
            write_encoded_rows::<T>(conn, table, rows)?;
        }
        Ok(())
    })
}

fn write_encoded_rows<T: Queryable>(
    conn: &Connection,
    table: &str,
    rows: Vec<Vec<SqlValue>>,
) -> Result<(), StorageError> {
    let schema = T::schema();
    let n = schema.columns.len();
    let names: Vec<_> = schema
        .columns
        .iter()
        .map(|c| quote_ident(&column_name(c)))
        .collect();
    let holes: Vec<String> = (1..=n).map(|i| format!("?{i}")).collect();
    let quoted = quote_ident(table);
    let mut stmt = conn
        .prepare(&format!(
            "INSERT INTO {quoted} ({}) VALUES ({})",
            names.join(", "),
            holes.join(", ")
        ))
        .map_err(engine)?;
    for vals in rows {
        stmt.execute(rusqlite::params_from_iter(vals))
            .map_err(engine)?;
    }
    Ok(())
}

fn with_savepoint<R>(
    conn: &Connection,
    name: &str,
    f: impl FnOnce() -> Result<R, StorageError>,
) -> Result<R, StorageError> {
    conn.execute_batch(&format!("SAVEPOINT {name};"))
        .map_err(engine)?;
    match f() {
        Ok(res) => {
            conn.execute_batch(&format!("RELEASE SAVEPOINT {name};"))
                .map_err(engine)?;
            Ok(res)
        }
        Err(err) => {
            let _ = conn.execute_batch(&format!(
                "ROLLBACK TO SAVEPOINT {name}; RELEASE SAVEPOINT {name};"
            ));
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(linqr::Queryable)]
    struct Sample {
        id: i64,
    }

    #[tokio::test]
    async fn public_rows_resume_a_pending_open_and_refill() -> anyhow::Result<()> {
        use linqr::prelude::*;
        use std::future::IntoFuture;

        let driver = SqliteDriver::from_connection(Connection::open_in_memory()?)?;
        let table = driver.create_table::<Sample>()?;
        driver.insert(&(1..=64).map(|id| Sample { id }).collect::<Vec<_>>())?;
        let monitor = || Monitor::lifecycle().on_start(|_| panic!("unpolled execution started"));
        drop(table.count().monitor(monitor()).into_future());
        drop(table.count().report().monitor(monitor()).into_future());
        drop(
            table
                .seek_after(None, 0)
                .monitor(monitor())
                .into_future(),
        );
        assert!(driver.inner.worker.lock().unwrap().is_none());

        let mut rows = table.order_by(|r| r.id).rows().uncounted();
        for expected in [1, 34] {
            {
                let _busy = driver.lock_conn()?;
                let mut waiting = std::pin::pin!(rows.next());
                assert!(waiting
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending());
            }
            assert!(!rows.is_closed());
            assert_eq!(rows.position(), expected - 1);
            if expected == 1 {
                assert!(matches!(rows.next_sync(), Err(PageError::Opening)));
                assert_eq!(rows.next().await?.unwrap().id, 1);
                for id in 2..=33 {
                    assert_eq!(rows.next_sync()?.unwrap().id, id);
                }
            } else {
                assert_eq!(rows.next_sync()?.unwrap().id, 34);
            }
        }
        assert_eq!(rows.pull(64).await?.unwrap().len(), 30);
        assert_eq!(rows.report().unwrap().progress.yielded, 64);

        let events = Mutex::new(Vec::new());
        {
            let _busy = driver.lock_conn()?;
            let mut opening = table.rows().monitor(
                Monitor::new()
                    .on_start(|_| events.lock().unwrap().push("start"))
                    .on_cancel(|_| events.lock().unwrap().push("cancel")),
            );
            let mut wait = std::pin::pin!(opening.next());
            assert!(wait
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending());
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
            .rows()
            .uncounted()
            .monitor(
                Monitor::new()
                    .on_item(|item: &i64, _| seen.push(*item))
                    .on_error(|_, _| failures += 1)
                    .on_cancel(|_| panic!("only the wait was dropped"))
                    .on_finish(|_| panic!("the query must fail")),
            );
        assert_eq!(rows.next_sync()?, Some(1));
        assert_eq!(rows.next_sync()?, Some(2));
        {
            // The remaining buffered rows can be read, but the next refill must wait.
            let _busy = driver.lock_conn()?;
            let mut page = std::pin::pin!(rows.pull(CURSOR_BUFFER_CAP));
            assert!(page
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending());
        }
        assert_eq!(rows.position(), 2);
        assert_eq!(rows.next().await?, Some(3));
        assert_eq!(
            rows.pull_sync(CURSOR_BUFFER_CAP - 2)?,
            Some((4..bad).collect())
        );
        assert!(matches!(
            rows.next().await,
            Err(PageError::Source(StorageError::Eval(linqr::EvalError::DivisionByZero)))
        ));
        assert!(matches!(rows.next_sync(), Err(PageError::Closed)));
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
        let table = driver.create_table::<Sample>()?;
        driver.insert(&(1..=64).map(|id| Sample { id }).collect::<Vec<_>>())?;
        let reader = || {
            table
                .order_by(|r| r.id)
                .select(|r| r.id)
                .rows()
                .uncounted()
        };
        let mut first = reader();
        let mut second = reader();
        assert_eq!(first.next_sync()?, Some(1));
        assert_eq!(second.next_sync()?, Some(1));
        assert!(driver.with_connection(|_| ()).is_err());
        thread::scope(|scope| {
            scope
                .spawn(move || {
                    assert_eq!(first.next_sync().unwrap(), Some(2));
                    drop(first);
                })
                .join()
                .unwrap();
        });
        assert_eq!(second.next_sync()?, Some(2));
        drop(second);
        driver.with_connection(|_| ())?;
        assert!(driver.inner.worker.lock().unwrap().is_none());
        Ok(())
    }

    #[test]
    fn an_idle_reader_bounds_decoded_rows_and_keeps_one_worker() {
        use linqr_store::{lower_to_physical, Fetch};
        let driver = SqliteDriver::from_connection(Connection::open_in_memory().unwrap()).unwrap();
        driver.create_table_named::<Sample>("samples").unwrap();
        let (template, params) = lower_to_physical(
            None,
            &linqr::Plan::<Sample>::new(),
            Fetch::All,
        )
        .unwrap();
        let worker_id = || {
            driver
                .submit(|_, reply| reply.complete(Ok(thread::current().id())))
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
                assert!(pending
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending());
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
    fn cancelled_job_releases_its_payload_before_admission_and_never_runs() {
        let driver = SqliteDriver::from_connection(Connection::open_in_memory().unwrap()).unwrap();
        let payload = Arc::new(());
        let weak = Arc::downgrade(&payload);
        let conn = driver.lock_conn().unwrap();
        let cancelled = driver
            .submit(move |_, _: CompletionSlot<()>| {
                drop(payload);
                panic!("a cancelled job reached SQLite");
            })
            .unwrap();
        drop(cancelled);
        assert!(weak.upgrade().is_none());
        drop(conn);
        let barrier = driver.submit(|_, reply| reply.complete(Ok(()))).unwrap();
        barrier.wait().unwrap();
    }
}
