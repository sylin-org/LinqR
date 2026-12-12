use super::{
    compile_cached_sqlite, decode_row, engine, lower_to_physical, open_connection, read_scalars,
    validate_and_bind_params, ArtifactCache, AsyncSqliteDb, FromRow, LogicalPlan, PhysicalTemplate,
    Plan, PlanCompiler, ProjectionShape, Queryable, Scalar, ScopedSqliteDb,
    SqlValue, SqliteArtifact, SqliteCompiler, SqliteRefusal, SqliteStore, StorageError,
    TerminalDemand, WindowBounds,
};
use linqr::paging::{AsyncPager, AsyncRows, OpenRows, PagingSource};
use linqr::watch::{Progress, RunFacts, WatchSource, Watcher};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::{
    runtime::Handle,
    sync::{mpsc, oneshot},
};

impl<T: Queryable> AsyncSqliteDb<T> {
    /// Computes the exact result count in the same statement as the watched rows.
    pub fn with_exact_output_total(mut self) -> Self {
        self.exact_output_total = true;
        self
    }
}

impl<T: Queryable> ScopedSqliteDb<T> {
    /// Computes the exact result count within this handle's scope.
    pub fn with_exact_output_total(mut self) -> Self {
        self.exact_output_total = true;
        self
    }
}

pub(crate) struct Statement {
    cache_hit: bool,
    pub(crate) sql: String,
    pub(crate) artifact: Arc<SqliteArtifact>,
    pub(crate) values: Vec<SqlValue>,
    pub(crate) counted_window: Option<WindowBounds>,
}

pub(crate) struct CountedCompiler;

impl PlanCompiler for CountedCompiler {
    type Artifact = SqliteArtifact;
    type Refusal = SqliteRefusal;

    fn compile(template: &PhysicalTemplate) -> Result<Self::Artifact, Self::Refusal> {
        SqliteCompiler::compile_with_output_total(template, true)
    }
}

pub(crate) static COUNTED_CACHE: ArtifactCache<SqliteArtifact> = ArtifactCache::new();

impl Statement {
    pub(crate) fn from_template(
        template: &PhysicalTemplate,
        params: &[Scalar],
        tables: Option<&[String]>,
        exact_output_total: bool,
    ) -> Result<Self, StorageError> {
        let (artifact, cache_hit) = if exact_output_total {
            COUNTED_CACHE.get_or_compile::<CountedCompiler>(template)
        } else {
            compile_cached_sqlite(template)
        }
        .map_err(StorageError::unsupported)?;
        let sql = match tables {
            Some(t) => artifact
                .chunks
                .render_with_tables(crate::PlaceholderStyle::QuestionNumbered, t),
            None => artifact.sql.clone(),
        };
        let values = validate_and_bind_params(&artifact.binds, params)?;
        let counted_window = exact_output_total
            .then(|| template.blocks.last().unwrap().window.resolve(params));
        Ok(Self {
            cache_hit,
            sql,
            artifact,
            values,
            counted_window,
        })
    }

    fn compile<T: Queryable>(
        scope: Option<&Plan<T>>,
        plan: &LogicalPlan<T>,
        exact_output_total: bool,
    ) -> Result<Self, StorageError> {
        let (template, params) = lower_to_physical(
            scope,
            plan,
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        )?;
        Self::from_template(&template, &params, None, exact_output_total)
    }

    pub(crate) fn explain(
        self,
        conn: &std::sync::Mutex<rusqlite::Connection>,
        logical: String,
    ) -> Result<linqr_storage::ExecutionPlan, StorageError> {
        use linqr_storage::{ExecutionPlan, PlanStep, StepKind};
        let guard = conn.lock().map_err(|_| StorageError::engine(std::io::Error::other("connection lock poisoned")))?;
        let mut query = guard.prepare(&format!("EXPLAIN QUERY PLAN {}", self.sql)).map_err(engine)?;
        let rows = query.query_map(self.bind(), |row| row.get::<_, String>(3)).map_err(engine)?;
        let mut steps = Vec::new();
        for row in rows {
            let detail = row.map_err(engine)?;
            let (name, kind) = if detail.starts_with("USE TEMP B-TREE FOR ORDER BY")
                || detail.starts_with("USE TEMP B-TREE FOR LAST ") {
                ("USE TEMP B-TREE FOR ORDER BY", StepKind::Sort)
            } else if detail.starts_with("SEARCH ") || detail.starts_with("SCAN ") {
                let search = detail.starts_with("SEARCH ");
                if detail.contains(" USING ") && (detail.contains("INDEX ") || detail.contains("PRIMARY KEY")) {
                    (if search { "SEARCH USING INDEX" } else { "SCAN USING INDEX" }, StepKind::Index)
                } else if search {
                    ("SEARCH", StepKind::Other)
                } else {
                    ("SCAN", StepKind::Scan)
                }
            } else {
                (detail.split_whitespace().next().unwrap_or("OTHER"), StepKind::Other)
            };
            steps.push(PlanStep::new(name, kind));
        }
        Ok(ExecutionPlan { engine: "SQLite", logical, cache_hit: self.cache_hit, steps })
    }

    fn bind(&self) -> impl rusqlite::Params + '_ {
        rusqlite::params_from_iter(&self.values)
    }
}

#[derive(Default)]
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn read_uri(
    uri: String,
    _keepalive: Arc<dyn std::any::Any + Send + Sync>,
    selection: Statement,
    cancelled: Arc<AtomicBool>,
    started: oneshot::Sender<RunFacts>,
    output: mpsc::Sender<Vec<Scalar>>,
) -> Result<(), StorageError> {
    if cancelled.load(Ordering::Relaxed) {
        return Ok(());
    }
    let conn = open_connection(&uri)?;
    conn.progress_handler(1_000, Some(move || cancelled.load(Ordering::Relaxed)));
    let mut statement = conn.prepare(&selection.sql).map_err(engine)?;
    let mut cursor = statement.query(selection.bind()).map_err(engine)?;
    let width = selection.artifact.outputs.len();
    if let Some(window) = selection.counted_window {
        let Some(first) = cursor.next().map_err(engine)? else {
            let _ = started.send(RunFacts::output(0));
            return Ok(());
        };
        let total: i64 = first.get(width).map_err(engine)?;
        if started
            .send(RunFacts::output(window.count(total as u64)))
            .is_err()
            || output
                .blocking_send(read_scalars(first, width).map_err(engine)?)
                .is_err()
        {
            return Ok(());
        }
    } else if started.send(RunFacts::unknown()).is_err() {
        return Ok(());
    }
    while !output.is_closed() {
        let Some(row) = cursor.next().map_err(engine)? else {
            break;
        };
        let scalars = read_scalars(row, width).map_err(engine)?;
        if output.blocking_send(scalars).is_err() {
            break;
        }
    }
    Ok(())
}

pub(crate) async fn open_statement<Out>(
    uri: String,
    keepalive: Arc<dyn std::any::Any + Send + Sync>,
    selection: Statement,
) -> Result<(RunFacts, SqliteRows<Out>), StorageError> {
    let runtime = Handle::try_current()
        .map_err(|_| StorageError::engine("SQLite watches require a Tokio runtime"))?;
    let outputs = Arc::clone(&selection.artifact);
    let cancel = CancelOnDrop::default();
    let cancelled = Arc::clone(&cancel.0);
    let (start_tx, start_rx) = oneshot::channel();
    let (row_tx, rows) = mpsc::channel(32);
    let worker =
        runtime.spawn_blocking(move || read_uri(uri, keepalive, selection, cancelled, start_tx, row_tx));
    let Ok(facts) = start_rx.await else {
        worker
            .await
            .map_err(|err| StorageError::engine(err.to_string()))??;
        return Err(StorageError::engine("SQLite reader closed before startup"));
    };
    Ok((
        facts,
        SqliteRows {
            rows,
            worker: Some(worker),
            outputs,
            _cancel: cancel,
            row: std::marker::PhantomData,
        },
    ))
}

async fn open<T: Queryable, Out>(
    store: &Arc<SqliteStore<T>>,
    scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    exact_output_total: bool,
) -> Result<(RunFacts, SqliteRows<Out>), StorageError> {
    let selection = Statement::compile(scope, plan, exact_output_total)?;
    open_statement(
        store.uri.clone(),
        Arc::clone(store) as Arc<dyn std::any::Any + Send + Sync>,
        selection,
    )
    .await
}

#[doc(hidden)]
pub struct SqliteRows<Out> {
    rows: mpsc::Receiver<Vec<Scalar>>,
    worker: Option<tokio::task::JoinHandle<Result<(), StorageError>>>,
    outputs: Arc<SqliteArtifact>,
    _cancel: CancelOnDrop,
    row: std::marker::PhantomData<fn() -> Out>,
}

impl<Out: FromRow> AsyncRows for SqliteRows<Out> {
    type Row = Out;
    type Error = StorageError;

    async fn next(&mut self) -> Result<Option<Out>, StorageError> {
        if let Some(row) = self.rows.recv().await {
            let decoded = decode_row(row, &self.outputs.outputs)?;
            return Out::try_from_row(&mut decoded.into_iter())
                .map(Some)
                .map_err(StorageError::engine);
        }
        if let Some(worker) = self.worker.take() {
            worker
                .await
                .map_err(|err| StorageError::engine(err.to_string()))??;
        }
        Ok(None)
    }
}

pub(crate) async fn run_statement<Out: FromRow>(
    uri: String,
    keepalive: Arc<dyn std::any::Any + Send + Sync>,
    selection: Statement,
    watcher: Watcher<'_, Out>,
) -> Result<Progress, StorageError> {
    let (facts, rows) = open_statement(uri, keepalive, selection).await?;
    watcher.deliver_async(facts, rows).await
}

async fn run<T: Queryable, Out: FromRow>(
    store: &Arc<SqliteStore<T>>,
    scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    exact_output_total: bool,
    watcher: Watcher<'_, Out>,
) -> Result<Progress, StorageError> {
    let selection = Statement::compile(scope, plan, exact_output_total)?;
    run_statement(
        store.uri.clone(),
        Arc::clone(store) as Arc<dyn std::any::Any + Send + Sync>,
        selection,
        watcher,
    )
    .await
}

pub(crate) type SqliteWatch<'a> = Pin<Box<dyn Future<Output = Result<Progress, StorageError>> + Send + 'a>>;
pub(crate) type SqlitePager<'a, O> = AsyncPager<OpenRows<'a, SqliteRows<O>, StorageError>, SqliteRows<O>>;

macro_rules! sqlite_watch_source {
    ($handle:ident, |$db:ident| $scope:expr) => {
        impl<T: Queryable> linqr::inspect::ExplainSource for &$handle<T> {
            type Explanation = linqr_storage::ExplainFuture<'static>;

            type Demand = linqr_storage::Inspection;
            fn explain_plan(self, plan: LogicalPlan<T>, demand: Self::Demand, logical: String) -> Self::Explanation {
                let $db = self;
                let store = Arc::clone(&$db.store);
                let scope = Option::<&Plan<T>>::cloned($scope);
                Box::pin(super::run_sqlite_async(move || {
                    let (template, params) = demand.lower(scope.as_ref(), &plan)?;
                    Statement::from_template(&template, &params, None, false)?.explain(&store.conn, logical)
                }))
            }
        }

        impl<T: Queryable, Out: FromRow, M> PagingSource<Out, M> for &$handle<T> {
            type Pager<'a>
                = SqlitePager<'a, Out>
            where
                Self: 'a,
                M: 'a;

            fn open_pager<'a>(self, plan: Plan<T, Out, M>) -> Self::Pager<'a>
            where
                Self: 'a,
                Out: 'a,
                M: 'a,
            {
                let $db = self;
                AsyncPager::new(Box::pin(async move {
                    open(&$db.store, $scope, &plan, $db.exact_output_total).await
                }))
            }
        }

        impl<T: Queryable, Out: FromRow, M> WatchSource<Out, M> for &$handle<T> {
            type Item = Out;
            type Error = StorageError;
            type Run<'a>
                = SqliteWatch<'a>
            where
                Self: 'a,
                M: 'a;

            fn run_watch<'a>(
                self,
                plan: Plan<T, Out, M>,
                watcher: Watcher<'a, Out>,
            ) -> Self::Run<'a>
            where
                Self: 'a,
                Out: 'a,
                M: 'a,
            {
                let $db = self;
                Box::pin(async move {
                    run(&$db.store, $scope, &plan, $db.exact_output_total, watcher).await
                })
            }
        }
    };
}

sqlite_watch_source!(AsyncSqliteDb, |db| None);
sqlite_watch_source!(ScopedSqliteDb, |db| Some(&db.mandatory_scope));
