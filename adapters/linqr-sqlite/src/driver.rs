use crate::udf::{engine, register_checked_functions, wide_unsigned};
use crate::{
    column_name, compile_cached_counted_sqlite, compile_cached_sqlite, quote_ident, table_name,
    validate_and_bind_params, PlaceholderStyle, SqliteArtifact, SqliteRefusal,
};
use linqr::{AsyncCursor, BoxFuture, DualAdapter, Queryable, RunFacts, SyncCursor};
use linqr_store::sql::{check_relational_scalar, RelationalValueIssue};
use linqr_store::{
    enum_value, AsyncDriver, ColType, DriverBase, ExecutionPlan, FieldId, PhysicalRequest,
    PhysicalTemplate, PlanStep, Real, Scalar, Schema, StepKind, StorageError, SyncDriver, Table,
    ValueKind, ValueType,
};
use rusqlite::{types::Value as SqlValue, Connection};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::thread::{self, JoinHandle};

// ============================================================================
// Worker thread & zero-dependency Future for AsyncDriver<'static>
// ============================================================================

type WorkerJob = Box<dyn FnOnce(&Connection) + Send + 'static>;

struct WorkerHandle {
    tx: Option<mpsc::Sender<WorkerJob>>,
    thread: Option<JoinHandle<()>>,
}

impl WorkerHandle {
    fn spawn(conn: Arc<Mutex<Connection>>) -> Result<Self, StorageError> {
        let (tx, rx) = mpsc::channel::<WorkerJob>();
        let thread = thread::Builder::new()
            .name("linqr-sqlite-worker".to_owned())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    let guard = match conn.lock() {
                        Ok(g) => g,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    job(&guard);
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

struct SharedState<R> {
    result: Option<R>,
    waker: Option<Waker>,
    completed: bool,
}

/// Zero-dependency oneshot future completed by [`SqliteDriver`]'s background worker thread.
struct WorkerFuture<R> {
    state: Arc<Mutex<SharedState<R>>>,
}

impl<R> Future for WorkerFuture<R> {
    type Output = R;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(res) = guard.result.take() {
            return Poll::Ready(res);
        }
        assert!(
            !guard.completed,
            "SQLite WorkerFuture polled after completion"
        );
        match &mut guard.waker {
            Some(w) if w.will_wake(cx.waker()) => {}
            slot => *slot = Some(cx.waker().clone()),
        }
        Poll::Pending
    }
}

struct CompletionSlot<R>(Option<Arc<Mutex<SharedState<Result<R, StorageError>>>>>);

impl<R> CompletionSlot<R> {
    fn complete(mut self, value: Result<R, StorageError>) {
        if let Some(state) = self.0.take() {
            let waker = {
                let mut guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.result = Some(value);
                guard.completed = true;
                guard.waker.take()
            };
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }
}

impl<R> Drop for CompletionSlot<R> {
    fn drop(&mut self) {
        if let Some(state) = self.0.take() {
            let waker = {
                let mut guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                if !guard.completed {
                    guard.result = Some(Err(StorageError::engine(
                        "SQLite worker job aborted before completion",
                    )));
                    guard.completed = true;
                    guard.waker.take()
                } else {
                    None
                }
            };
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }
}

// ============================================================================
// SqliteDriver
// ============================================================================

struct SqliteInner {
    conn: Arc<Mutex<Connection>>,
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
/// [`AsyncDriver<'static>`] (`DualAdapter`).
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
                conn: Arc::new(Mutex::new(conn)),
                worker: Mutex::new(None),
            }),
        })
    }

    fn lock_conn(&self) -> Result<MutexGuard<'_, Connection>, StorageError> {
        self.inner
            .conn
            .lock()
            .map_err(|_| StorageError::engine("SQLite connection lock poisoned"))
    }

    fn dispatch_async<R: Send + 'static>(
        &self,
        job: impl FnOnce(&Connection) -> Result<R, StorageError> + Send + 'static,
    ) -> BoxFuture<'static, Result<R, StorageError>> {
        let state = Arc::new(Mutex::new(SharedState {
            result: None,
            waker: None,
            completed: false,
        }));
        let slot = CompletionSlot(Some(Arc::clone(&state)));

        let send_res = (|| -> Result<(), StorageError> {
            let mut worker_guard = self
                .inner
                .worker
                .lock()
                .map_err(|_| StorageError::engine("SQLite worker lock poisoned"))?;
            if worker_guard.is_none() {
                *worker_guard = Some(WorkerHandle::spawn(Arc::clone(&self.inner.conn))?);
            }
            worker_guard
                .as_ref()
                .expect("initialized worker")
                .send(Box::new(move |conn| {
                    let res = job(conn);
                    slot.complete(res);
                }))
        })();

        if let Err(err) = send_res {
            return Box::pin(std::future::ready(Err(err)));
        }

        Box::pin(WorkerFuture { state })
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
    pub fn with_connection<R>(
        &self,
        f: impl FnOnce(&mut Connection) -> R,
    ) -> Result<R, StorageError> {
        let mut conn = self.lock_conn()?;
        Ok(f(&mut conn))
    }
}

// ============================================================================
// DriverBase, SyncDriver, AsyncDriver<'static>, and SqliteCursor
// ============================================================================

const CURSOR_BUFFER_CAP: usize = 32;

struct CursorStreamState {
    queue: VecDeque<Result<Vec<Scalar>, StorageError>>,
    closed: bool,
    aborted: bool,
    consumer_waker: Option<Waker>,
}

struct CursorStream {
    state: Mutex<CursorStreamState>,
    cv: Condvar,
}

struct CursorStartup {
    state: Mutex<SharedState<Result<Option<u64>, StorageError>>>,
    cv: Condvar,
}

impl CursorStartup {
    fn complete(&self, res: Result<Option<u64>, StorageError>) {
        let waker = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.result = Some(res);
            guard.completed = true;
            guard.waker.take()
        };
        self.cv.notify_all();
        if let Some(w) = waker {
            w.wake();
        }
    }
}

/// Demand-driven, bounded-memory pull cursor streaming rows from a SQLite statement.
///
/// Buffers at most 32 decoded rows in memory (`Condvar`-backpressured) and immediately aborts
/// the underlying SQLite statement and releases the connection mutex when dropped early.
pub struct SqliteCursor {
    stream: Arc<CursorStream>,
    producer: Option<JoinHandle<()>>,
    total: Option<u64>,
}

impl Drop for SqliteCursor {
    fn drop(&mut self) {
        {
            let mut st = self
                .stream
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            st.aborted = true;
        }
        self.stream.cv.notify_all();
        if let Some(handle) = self.producer.take() {
            let _ = handle.join();
        }
    }
}

pub struct SqliteNextFuture<'c> {
    stream: &'c CursorStream,
}

impl Future for SqliteNextFuture<'_> {
    type Output = Result<Option<Vec<Scalar>>, StorageError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut st = self
            .stream
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(item) = st.queue.pop_front() {
            drop(st);
            self.stream.cv.notify_one();
            return Poll::Ready(item.map(Some));
        }
        if st.closed {
            return Poll::Ready(Ok(None));
        }
        match &mut st.consumer_waker {
            Some(w) if w.will_wake(cx.waker()) => {}
            slot => *slot = Some(cx.waker().clone()),
        }
        Poll::Pending
    }
}

impl SyncCursor for SqliteCursor {
    type Item = Vec<Scalar>;
    type Error = StorageError;

    fn output_total(&self) -> Option<u64> {
        self.total
    }

    fn next_item(&mut self) -> Result<Option<Self::Item>, Self::Error> {
        let mut st = self
            .stream
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(item) = st.queue.pop_front() {
                drop(st);
                self.stream.cv.notify_one();
                return item.map(Some);
            }
            if st.closed {
                return Ok(None);
            }
            st = self
                .stream
                .cv
                .wait(st)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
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
        SqliteNextFuture {
            stream: &self.stream,
        }
    }
}

struct OpenSqliteCursorFuture {
    startup: Arc<CursorStartup>,
    stream: Arc<CursorStream>,
    producer: Option<JoinHandle<()>>,
    completed: bool,
}

impl Future for OpenSqliteCursorFuture {
    type Output = Result<(RunFacts, SqliteCursor), StorageError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let res_opt = {
            let mut guard = self
                .startup
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(res) = guard.result.take() {
                Some(res)
            } else {
                match &mut guard.waker {
                    Some(w) if w.will_wake(cx.waker()) => {}
                    slot => *slot = Some(cx.waker().clone()),
                }
                None
            }
        };
        let Some(res) = res_opt else {
            return Poll::Pending;
        };
        self.completed = true;
        match res {
            Ok(total) => {
                let facts = match total {
                    Some(n) => RunFacts::output(n),
                    None => RunFacts::unknown(),
                };
                let cursor = SqliteCursor {
                    stream: Arc::clone(&self.stream),
                    producer: self.producer.take(),
                    total,
                };
                Poll::Ready(Ok((facts, cursor)))
            }
            Err(err) => {
                if let Some(handle) = self.producer.take() {
                    let _ = handle.join();
                }
                Poll::Ready(Err(err))
            }
        }
    }
}

impl Drop for OpenSqliteCursorFuture {
    fn drop(&mut self) {
        if !self.completed {
            {
                let mut st = self
                    .stream
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                st.aborted = true;
            }
            self.stream.cv.notify_all();
            if let Some(handle) = self.producer.take() {
                let _ = handle.join();
            }
        }
    }
}

fn spawn_streaming_cursor(
    conn_mutex: Arc<Mutex<Connection>>,
    template: &PhysicalTemplate,
    params: &[Scalar],
    relations: &[String],
    exact_output_total: bool,
) -> Result<(Arc<CursorStartup>, Arc<CursorStream>, JoinHandle<()>), StorageError> {
    let (artifact, _) = if exact_output_total {
        compile_cached_counted_sqlite(template)
    } else {
        compile_cached_sqlite(template)
    }
    .map_err(StorageError::unsupported)?;
    let sql = artifact
        .chunks
        .render_with_tables(PlaceholderStyle::QuestionNumbered, relations);
    let sql_params = validate_and_bind_params(&artifact.binds, params)?;

    let startup = Arc::new(CursorStartup {
        state: Mutex::new(SharedState {
            result: None,
            waker: None,
            completed: false,
        }),
        cv: Condvar::new(),
    });
    let stream = Arc::new(CursorStream {
        state: Mutex::new(CursorStreamState {
            queue: VecDeque::with_capacity(CURSOR_BUFFER_CAP),
            closed: false,
            aborted: false,
            consumer_waker: None,
        }),
        cv: Condvar::new(),
    });

    let startup_worker = Arc::clone(&startup);
    let stream_worker = Arc::clone(&stream);
    let handle = thread::Builder::new()
        .name("linqr-sqlite-cursor".to_owned())
        .spawn(move || {
            let conn = match conn_mutex.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            let mut stmt = match conn.prepare(&sql) {
                Ok(s) => s,
                Err(e) => {
                    startup_worker.complete(Err(engine(e)));
                    return;
                }
            };
            let mut rows = match stmt.query(rusqlite::params_from_iter(sql_params)) {
                Ok(r) => r,
                Err(e) => {
                    startup_worker.complete(Err(engine(e)));
                    return;
                }
            };
            let width = artifact.outputs.len();

            if exact_output_total {
                match rows.next() {
                    Ok(None) => {
                        {
                            let mut st = stream_worker
                                .state
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            st.closed = true;
                        }
                        startup_worker.complete(Ok(Some(0)));
                        return;
                    }
                    Err(e) => {
                        startup_worker.complete(Err(engine(e)));
                        return;
                    }
                    Ok(Some(first)) => {
                        let total_i64: i64 = match first.get(width) {
                            Ok(n) => n,
                            Err(e) => {
                                startup_worker.complete(Err(engine(e)));
                                return;
                            }
                        };
                        let total_u64 = match u64::try_from(total_i64) {
                            Ok(n) => n,
                            Err(_) => {
                                startup_worker.complete(Err(StorageError::engine(
                                    "negative SQLite cursor count",
                                )));
                                return;
                            }
                        };
                        let first_decoded = read_scalars(first, width)
                            .map_err(engine)
                            .and_then(|raw| decode_row(raw, &artifact.outputs));
                        match first_decoded {
                            Ok(decoded) => {
                                let mut st = stream_worker
                                    .state
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                st.queue.push_back(Ok(decoded));
                                drop(st);
                                startup_worker.complete(Ok(Some(total_u64)));
                            }
                            Err(err) => {
                                startup_worker.complete(Err(err));
                                return;
                            }
                        }
                    }
                }
            } else {
                startup_worker.complete(Ok(None));
            }

            loop {
                {
                    let mut st = stream_worker
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    while st.queue.len() >= CURSOR_BUFFER_CAP && !st.aborted {
                        st = stream_worker
                            .cv
                            .wait(st)
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                    }
                    if st.aborted {
                        break;
                    }
                }
                let next_res = match rows.next() {
                    Ok(None) => None,
                    Ok(Some(row)) => Some(
                        read_scalars(row, width)
                            .map_err(engine)
                            .and_then(|raw| decode_row(raw, &artifact.outputs)),
                    ),
                    Err(e) => Some(Err(engine(e))),
                };
                let mut st = stream_worker
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match next_res {
                    None => {
                        st.closed = true;
                        let waker = st.consumer_waker.take();
                        drop(st);
                        stream_worker.cv.notify_all();
                        if let Some(w) = waker {
                            w.wake();
                        }
                        break;
                    }
                    Some(item) => {
                        let is_err = item.is_err();
                        st.queue.push_back(item);
                        if is_err {
                            st.closed = true;
                        }
                        let waker = st.consumer_waker.take();
                        drop(st);
                        stream_worker.cv.notify_all();
                        if let Some(w) = waker {
                            w.wake();
                        }
                        if is_err {
                            break;
                        }
                    }
                }
            }
        })
        .map_err(StorageError::engine)?;

    Ok((startup, stream, handle))
}

impl DriverBase for SqliteDriver {
    type Family = DualAdapter;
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
            .render_with_tables(PlaceholderStyle::QuestionNumbered, req.relations);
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
        let (startup, stream, handle) = spawn_streaming_cursor(
            Arc::clone(&self.inner.conn),
            &req.template,
            &req.params,
            req.relations,
            req.exact_output_total,
        )?;
        let res = {
            let mut guard = startup
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            while !guard.completed {
                guard = startup
                    .cv
                    .wait(guard)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            guard.result.take().expect("completed startup result")
        };
        match res {
            Ok(total) => {
                let facts = match total {
                    Some(n) => RunFacts::output(n),
                    None => RunFacts::unknown(),
                };
                Ok((
                    facts,
                    SqliteCursor {
                        stream,
                        producer: Some(handle),
                        total,
                    },
                ))
            }
            Err(err) => {
                let _ = handle.join();
                Err(err)
            }
        }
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
        match spawn_streaming_cursor(
            Arc::clone(&self.inner.conn),
            &template,
            &params,
            &relations,
            exact_output_total,
        ) {
            Ok((startup, stream, handle)) => Box::pin(OpenSqliteCursorFuture {
                startup,
                stream,
                producer: Some(handle),
                completed: false,
            }),
            Err(err) => Box::pin(std::future::ready(Err(err))),
        }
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
        .render_with_tables(PlaceholderStyle::QuestionNumbered, relations);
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
        .render_with_tables(PlaceholderStyle::QuestionNumbered, relations);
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
        (ValueKind::F64, Scalar::I64(v)) => Scalar::F64(Real(v as f64)),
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

fn read_scalars(row: &rusqlite::Row<'_>, n: usize) -> rusqlite::Result<Vec<Scalar>> {
    (0..n)
        .map(|i| {
            Ok(match row.get::<_, SqlValue>(i)? {
                SqlValue::Null => Scalar::Null,
                SqlValue::Integer(v) => Scalar::I64(v),
                SqlValue::Text(t) => Scalar::Str(t),
                SqlValue::Blob(b) => Scalar::Bytes(b),
                SqlValue::Real(v) => Scalar::F64(Real(v)),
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
