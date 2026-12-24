use linqr_store::{AsyncCursor, Scalar, StorageError};
use std::collections::VecDeque;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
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
            if let Some(handle) = worker {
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
        std::future::poll_fn(|cx| self.poll_worker(cx)).await
    }

    fn poll_worker(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StorageError>> {
        if let CursorInner::Stream { worker, .. } = &mut self.inner
            && let Some(handle) = worker.as_mut()
        {
            let result = ready!(Pin::new(handle).poll(cx));
            *worker = None;
            return Poll::Ready(result.map_err(|err| StorageError::engine(err.to_string()))?);
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncCursor for SqlxCursor {
    type Item = Vec<Scalar>;
    type Error = StorageError;

    fn output_total(&self) -> Option<u64> {
        self.total
    }

    fn poll_next_item(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Self::Item>, Self::Error>> {
        match &mut self.inner {
            CursorInner::Stream { rows, .. } => {
                if let Some(row) = ready!(rows.poll_recv(cx)) {
                    return Poll::Ready(Ok(Some(row)));
                }
                ready!(self.poll_worker(cx))?;
                Poll::Ready(Ok(None))
            }
            CursorInner::Buffered { rows } => Poll::Ready(Ok(rows.pop_front())),
        }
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
            assert!(Pin::new(&mut next)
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
