use super::*;
use linqr::group::AggregateSource;

macro_rules! sqlite_aggregates {
    ($handle:ident, |$db:ident| $scope:expr) => {
        impl<'a, T: Queryable> AggregateSource for &'a $handle<T> {
            type AggregateResult<Out: FromRow> = TryMapFuture<
                BoxFuture<'a, Result<Vec<Scalar>, StorageError>>,
                fn(Vec<Scalar>) -> Result<Out, StorageError>,
            >;

            fn run_aggregate<Out: FromRow>(
                self,
                plan: LogicalPlan<T>,
                ops: Vec<AggregateOp>,
            ) -> Self::AggregateResult<Out> {
                let $db = self;
                let store = Arc::clone(&$db.store);
                let scope: Option<Plan<T>> = Option::<&Plan<T>>::cloned($scope);
                let fut: BoxFuture<'a, Result<Vec<Scalar>, StorageError>> = Box::pin(async move {
                    run_sqlite_async(move || {
                        let (tpl, params) = lower_to_physical(
                            scope.as_ref(),
                            &plan,
                            TerminalDemand::Aggregate(ops),
                        )?;
                        let (artifact, _) =
                            compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
                        store.exec_artifact_aggregate(&artifact, &params)
                    })
                    .await
                });
                TryMapFuture::new(fut, |scalars| {
                    Out::try_from_row(&mut scalars.into_iter()).map_err(StorageError::engine)
                })
            }
        }
    };
}
sqlite_aggregates!(AsyncSqliteDb, |db| None);
sqlite_aggregates!(ScopedSqliteDb, |db| Some(&db.mandatory_scope));

#[cfg(test)]
mod tests {
    use super::*;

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
