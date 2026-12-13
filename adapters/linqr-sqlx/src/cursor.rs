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
            if let Some(handle) = worker.as_mut() {
                // A cancelled wait must leave the worker and any final error on the cursor.
                let result = handle.await;
                *worker = None;
                return result.map_err(|err| StorageError::engine(err.to_string()))?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::{Context, Waker};

    #[tokio::test]
    async fn cancelled_wait_for_worker_preserves_its_failure() {
        let (tx, rx) = mpsc::channel(1);
        drop(tx);
        let (release, blocked) = tokio::sync::oneshot::channel();
        let mut cursor = SqlxCursor::stream(
            rx,
            tokio::spawn(async move {
                blocked.await.unwrap();
                Err(StorageError::engine("late failure"))
            }),
        );
        {
            let mut next = cursor.next_item();
            assert!(next
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending());
        }
        release.send(()).unwrap();
        assert!(matches!(
            cursor.next_item().await,
            Err(StorageError::Engine(_))
        ));
        assert!(cursor.next_item().await.unwrap().is_none());
    }
}
