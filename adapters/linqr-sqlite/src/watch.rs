use super::{
    compile_cached_sqlite, decode_row, engine, lower_to_physical, open_connection, read_scalars,
    validate_and_bind_params, ArtifactCache, AsyncSqliteDb, FromRow, LogicalPlan, PhysicalTemplate,
    PhysicalWindow, Plan, PlanCompiler, ProjectionShape, Queryable, Scalar, ScopedSqliteDb,
    SqlValue, SqliteArtifact, SqliteCompiler, SqliteRefusal, SqliteStore, StorageError,
    TerminalDemand,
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

struct Statement {
    artifact: Arc<SqliteArtifact>,
    values: Vec<SqlValue>,
    counted_window: Option<PhysicalWindow>,
}

struct CountedCompiler;

impl PlanCompiler for CountedCompiler {
    type Artifact = SqliteArtifact;
    type Refusal = SqliteRefusal;

    fn compile(template: &PhysicalTemplate) -> Result<Self::Artifact, Self::Refusal> {
        SqliteCompiler::compile_with_output_total(template, true)
    }
}

static COUNTED_CACHE: ArtifactCache<SqliteArtifact> = ArtifactCache::new();

impl Statement {
    fn compile<T: Queryable>(
        scope: Option<&Plan<T>>,
        plan: &LogicalPlan<T>,
        exact_output_total: bool,
    ) -> Result<Self, StorageError> {
        let (template, params) = lower_to_physical(
            scope,
            plan,
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        );
        let counted_window = exact_output_total.then(|| template.blocks.last().unwrap().window);
        let (artifact, _) = if exact_output_total {
            COUNTED_CACHE.get_or_compile::<CountedCompiler>(&template)
        } else {
            compile_cached_sqlite(&template)
        }
        .map_err(StorageError::unsupported)?;
        let values = validate_and_bind_params(&artifact.binds, &params)?;
        Ok(Self {
            artifact,
            values,
            counted_window,
        })
    }

    fn bind(&self) -> impl rusqlite::Params + '_ {
        rusqlite::params_from_iter(&self.values)
    }
}

// The window function counts the filtered rows before the final OFFSET and LIMIT.
// Earlier windows already apply inside subqueries.
fn after_window(total: u64, window: PhysicalWindow) -> u64 {
    match window {
        PhysicalWindow::Unbounded => total,
        PhysicalWindow::Empty => 0,
        PhysicalWindow::Take(take) => total.min(take.get() as u64),
        PhysicalWindow::Offset { skip, take } => {
            let left = total.saturating_sub(skip.get() as u64);
            take.map_or(left, |take| left.min(take.get() as u64))
        }
    }
}

#[derive(Default)]
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn read<T: Queryable>(
    store: Arc<SqliteStore<T>>,
    selection: Statement,
    cancelled: Arc<AtomicBool>,
    started: oneshot::Sender<RunFacts>,
    output: mpsc::Sender<Vec<Scalar>>,
) -> Result<(), StorageError> {
    if cancelled.load(Ordering::Relaxed) {
        return Ok(());
    }
    let conn = open_connection(&store.uri)?;
    conn.progress_handler(1_000, Some(move || cancelled.load(Ordering::Relaxed)));
    let mut statement = conn.prepare(&selection.artifact.sql).map_err(engine)?;
    let mut cursor = statement.query(selection.bind()).map_err(engine)?;
    let width = selection.artifact.outputs.len();
    if let Some(window) = selection.counted_window {
        let Some(first) = cursor.next().map_err(engine)? else {
            let _ = started.send(RunFacts::output(0));
            return Ok(());
        };
        let total: i64 = first.get(width).map_err(engine)?;
        if started
            .send(RunFacts::output(after_window(total as u64, window)))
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

async fn open<T: Queryable, Out>(
    store: &Arc<SqliteStore<T>>,
    scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    exact_output_total: bool,
) -> Result<(RunFacts, SqliteRows<Out>), StorageError> {
    let runtime = Handle::try_current()
        .map_err(|_| StorageError::engine("SQLite watches require a Tokio runtime"))?;
    let selection = Statement::compile(scope, plan, exact_output_total)?;
    let outputs = Arc::clone(&selection.artifact);
    let cancel = CancelOnDrop::default();
    let cancelled = Arc::clone(&cancel.0);
    let (start_tx, start_rx) = oneshot::channel();
    let (row_tx, rows) = mpsc::channel(32);
    let store = Arc::clone(store);
    let worker =
        runtime.spawn_blocking(move || read(store, selection, cancelled, start_tx, row_tx));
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

async fn run<T: Queryable, Out: FromRow>(
    store: &Arc<SqliteStore<T>>,
    scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    exact_output_total: bool,
    watcher: Watcher<'_, Out>,
) -> Result<Progress, StorageError> {
    let (facts, mut rows) = open(store, scope, plan, exact_output_total).await?;
    let mut observer = watcher.begin(facts);
    while let Some(row) = rows.next().await? {
        observer.emit(row);
    }
    Ok(observer.finish())
}

type SqliteWatch<'a> = Pin<Box<dyn Future<Output = Result<Progress, StorageError>> + Send + 'a>>;
type SqlitePager<'a, O> = AsyncPager<OpenRows<'a, SqliteRows<O>, StorageError>, SqliteRows<O>>;

macro_rules! sqlite_watch_source {
    ($handle:ident, |$db:ident| $scope:expr) => {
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
