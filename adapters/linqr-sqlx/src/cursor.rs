use linqr_store::{AsyncCursor, BoxFuture, Scalar, StorageError};
use std::collections::VecDeque;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// Asynchronous row cursor shared by [`PostgresDriver`](crate::PostgresDriver) and
/// [`SqlxSqliteDriver`](crate::SqlxSqliteDriver).
///
/// Pool queries stream rows lazily over a bounded channel from a spawned worker task (aborting
/// the worker immediately on drop so pool waiters are released). Transaction queries buffer rows
/// under the transaction mutex and release the lock before returning the cursor so subsequent
/// queries on the same transaction cannot deadlock.
pub struct SqlxCursor {
    inner: CursorInner,
    total: Option<u64>,
}

enum CursorInner {
    Stream {
        rows: mpsc::Receiver<Vec<Scalar>>,
        worker: Option<JoinHandle<Result<(), StorageError>>>,
    },
    Buffered {
        rows: VecDeque<Vec<Scalar>>,
    },
}

impl Drop for SqlxCursor {
    fn drop(&mut self) {
        if let CursorInner::Stream { rows, worker } = &mut self.inner {
            rows.close();
            if let Some(ref handle) = worker {
                handle.abort();
            }
        }
    }
}

impl SqlxCursor {
    pub(crate) fn stream(
        rows: mpsc::Receiver<Vec<Scalar>>,
        worker: JoinHandle<Result<(), StorageError>>,
    ) -> Self {
        Self {
            inner: CursorInner::Stream {
                rows,
                worker: Some(worker),
            },
            total: None,
        }
    }

    pub(crate) fn buffered(rows: Vec<Vec<Scalar>>, total: Option<u64>) -> Self {
        Self {
            inner: CursorInner::Buffered {
                rows: VecDeque::from(rows),
            },
            total,
        }
    }

    pub(crate) fn set_total(&mut self, total: Option<u64>) {
        self.total = total;
    }

    pub(crate) async fn finish_worker(&mut self) -> Result<(), StorageError> {
        if let CursorInner::Stream { worker, .. } = &mut self.inner {
            if let Some(handle) = worker.take() {
                return handle
                    .await
                    .map_err(|err| StorageError::engine(err.to_string()))?;
            }
        }
        Ok(())
    }
}

impl AsyncCursor for SqlxCursor {
    type Item = Vec<Scalar>;
    type Error = StorageError;
    type NextFuture<'c> = BoxFuture<'c, Result<Option<Vec<Scalar>>, StorageError>>;

    fn output_total(&self) -> Option<u64> {
        self.total
    }

    fn next_item(&mut self) -> Self::NextFuture<'_> {
        Box::pin(async move {
            match &mut self.inner {
                CursorInner::Stream { rows, .. } => {
                    if let Some(row) = rows.recv().await {
                        return Ok(Some(row));
                    }
                    self.finish_worker().await?;
                    Ok(None)
                }
                CursorInner::Buffered { rows } => Ok(rows.pop_front()),
            }
        })
    }
}
