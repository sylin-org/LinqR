use super::*;
use linqr::group::{SumSource, SumTotal, SummarySource};
use std::future::Future;
use std::pin::Pin;

impl<T: Queryable> SqliteStore<T> {
    /// Executes a summary artifact and reads its single result row.
    pub fn exec_artifact_summary(
        &self,
        artifact: &SqliteArtifact,
        params: &[Scalar],
    ) -> Result<(u64, i64), StorageError> {
        let values = validate_and_bind_params(&artifact.binds, params)?;
        let conn = self.conn.lock().unwrap();
        conn.query_row(&artifact.sql, rusqlite::params_from_iter(values), |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .map_err(engine)
    }
}

type SqliteSum<'a, V> = Pin<Box<dyn Future<Output = Result<V, StorageError>> + Send + 'a>>;
type SqliteSummary<'a, V> =
    Pin<Box<dyn Future<Output = Result<(u64, V), StorageError>> + Send + 'a>>;

fn sqlite_sum_kind<V: SumTotal>() -> Result<ValueKind, StorageError> {
    match V::ZERO.to_scalar() {
        Scalar::I64(_) => Ok(ValueKind::I64),
        Scalar::F64(_) => Ok(ValueKind::F64),
        _ => Err(StorageError::unsupported(SqliteRefusal::CheckedSum)),
    }
}

macro_rules! sqlite_summary {
    ($handle:ident, |$db:ident| $scope:expr) => {
        impl<'a, T: Queryable> SumSource for &'a $handle<T> {
            type SumResult<V: SumTotal> = SqliteSum<'a, V>;

            fn run_sum<V: SumTotal>(self, plan: LogicalPlan<T>, expr: ExprId) -> Self::SumResult<V> {
                Box::pin(async move {
                    let $db = self;
                    let store = Arc::clone(&$db.store);
                    let total = sqlite_sum_kind::<V>()?;
                    let (tpl, params) =
                        lower_to_physical($scope, &plan, TerminalDemand::Sum { expr, total });
                    let scalar = run_sqlite_async(move || {
                        let (artifact, _) =
                            compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
                        store.exec_artifact_sum(&artifact, &params)
                    })
                    .await?;
                    V::try_from_scalar(scalar).map_err(StorageError::engine)
                })
            }
        }

        impl<'a, T: Queryable> SummarySource for &'a $handle<T> {
            type SummaryResult<V: SumTotal> = SqliteSummary<'a, V>;

            fn run_summary<V: SumTotal>(
                self,
                plan: LogicalPlan<T>,
                expr: ExprId,
            ) -> Self::SummaryResult<V> {
                Box::pin(async move {
                    let $db = self;
                    let store = Arc::clone(&$db.store);
                    if !matches!(V::ZERO.to_scalar(), Scalar::I64(_)) {
                        return Err(StorageError::unsupported(SqliteRefusal::SummaryShape));
                    }
                    let total = ValueKind::I64;
                    let (tpl, params) =
                        lower_to_physical($scope, &plan, TerminalDemand::Summary { expr, total });
                    let runtime = tokio::runtime::Handle::try_current().map_err(|_| {
                        StorageError::engine("SQLite summaries require a Tokio runtime")
                    })?;
                    let (count, sum) = runtime
                        .spawn_blocking(move || {
                            let (artifact, _) =
                                compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
                            store.exec_artifact_summary(&artifact, &params)
                        })
                        .await
                        .map_err(|error| StorageError::engine(error.to_string()))??;
                    let val = V::try_from_scalar(Scalar::I64(sum)).map_err(StorageError::engine)?;
                    Ok((count, val))
                })
            }
        }
    };
}
sqlite_summary!(AsyncSqliteDb, |db| None);
sqlite_summary!(ScopedSqliteDb, |db| Some(&db.mandatory_scope));

#[cfg(test)]
mod tests {
    use super::*;
    use linqr::prelude::*;

    #[derive(Queryable)]
    struct Ticket {
        points: i64,
    }

    #[tokio::test(flavor = "current_thread")]
    async fn locked_connection_leaves_runtime_free() -> anyhow::Result<()> {
        let store = Arc::new(SqliteStore::open_in_memory(&[Ticket { points: 7 }])?);
        let handle = AsyncSqliteDb::new(Arc::clone(&store));
        let (locked, ready) = tokio::sync::oneshot::channel();
        let (release, unlock) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _lock = store.conn.lock().unwrap();
            locked.send(()).unwrap();
            unlock.recv_timeout(std::time::Duration::from_secs(5))
        });
        ready.await?;
        let probe = tokio::spawn(async move {
            tokio::task::yield_now().await;
            release.send(())
        });
        let result = handle.summarize(|g| (g.count(), g.sum(|t| t.points))).await;
        assert!(probe.await?.is_ok());
        assert!(
            holder.join().unwrap().is_ok(),
            "summary blocked the runtime"
        );
        assert_eq!(result?, (1, 7));

        // Verify ordinary `.all().await` and `.count().await` also leave the Tokio runtime free:
        let (locked2, ready2) = tokio::sync::oneshot::channel();
        let (release2, unlock2) = std::sync::mpsc::channel();
        let store2 = Arc::clone(&handle.store);
        let holder2 = std::thread::spawn(move || {
            let _lock = store2.conn.lock().unwrap();
            locked2.send(()).unwrap();
            unlock2.recv_timeout(std::time::Duration::from_secs(5))
        });
        ready2.await?;
        let probe2 = tokio::spawn(async move {
            tokio::task::yield_now().await;
            release2.send(())
        });
        let rows: Vec<i64> = handle.select(|t| t.points).all().await?;
        let cnt = handle.query(|t| t.points > 0).count().await?;
        assert!(probe2.await?.is_ok());
        assert!(holder2.join().unwrap().is_ok(), "fetch_async blocked the runtime");
        assert_eq!(rows, vec![7]);
        assert_eq!(cnt, 1);
        Ok(())
    }
}
