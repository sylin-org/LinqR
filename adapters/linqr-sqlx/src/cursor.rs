use crate::map_sqlx_error;
use futures_core::Stream;
use linqr::RunFacts;
use linqr_store::{
    AsyncCursor, DecodeError, FromRow, RowAccess, Scalar, StorageError, ValueType,
    decode_from_access,
};
use std::collections::VecDeque;
use std::future::poll_fn;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

pub(super) trait NativeRow {
    const CELL_ERROR: &'static str;
    fn cell(&self, idx: usize, ty: ValueType) -> Result<Scalar, StorageError>;
    fn count_at(&self, idx: usize) -> Result<i64, StorageError>;

    fn scalars(&self, outputs: &[ValueType]) -> Result<Vec<Scalar>, StorageError> {
        outputs
            .iter()
            .enumerate()
            .map(|(i, &ty)| self.cell(i, ty))
            .collect()
    }

    fn decode_into<Out: FromRow>(&self, outputs: &[ValueType]) -> Result<Out, StorageError>
    where
        Self: Sized,
    {
        let mut access = Cells {
            row: self,
            outputs,
            col: 0,
            storage_err: None,
        };
        decode_from_access::<Out, _>(&mut access).map_err(|err| {
            access
                .storage_err
                .unwrap_or_else(|| StorageError::engine(err))
        })
    }
}

struct Cells<'a, R> {
    row: &'a R,
    outputs: &'a [ValueType],
    col: usize,
    storage_err: Option<StorageError>,
}

impl<R: NativeRow> RowAccess for Cells<'_, R> {
    #[inline]
    fn next_scalar(&mut self) -> Result<Option<Scalar>, DecodeError> {
        let Some(&ty) = self.outputs.get(self.col) else {
            return Ok(None);
        };
        let idx = self.col;
        self.col += 1;
        match self.row.cell(idx, ty) {
            Ok(scalar) => Ok(Some(scalar)),
            Err(err) => {
                self.storage_err = Some(err);
                Err(DecodeError(R::CELL_ERROR.into()))
            }
        }
    }
}

pub(super) struct RowSink {
    start: oneshot::Sender<Option<u64>>,
    rows: mpsc::Sender<Vec<Scalar>>,
}

impl RowSink {
    pub(super) async fn forward<R: NativeRow>(
        self,
        mut stream: Pin<Box<dyn Stream<Item = Result<R, sqlx::Error>> + Send + '_>>,
        outputs: &[ValueType],
        counted: bool,
    ) -> Result<(), StorageError> {
        if counted {
            let Some(first) = poll_fn(|cx| stream.as_mut().poll_next(cx)).await else {
                let _ = self.start.send(Some(0));
                return Ok(());
            };
            let first = first.map_err(map_sqlx_error)?;
            let total =
                u64::try_from(first.count_at(outputs.len())?).map_err(StorageError::engine)?;
            let decoded = first.scalars(outputs)?;
            if self.start.send(Some(total)).is_err() || self.rows.send(decoded).await.is_err() {
                return Ok(());
            }
        } else if self.start.send(None).is_err() {
            return Ok(());
        }
        while !self.rows.is_closed() {
            let Some(row) = poll_fn(|cx| stream.as_mut().poll_next(cx)).await else {
                break;
            };
            let row = row.map_err(map_sqlx_error)?;
            if self.rows.send(row.scalars(outputs)?).await.is_err() {
                break;
            }
        }
        Ok(())
    }
}

/// Asynchronous row cursor shared by [`PostgresDriver`](crate::PostgresDriver) and
/// [`SqlxSqliteDriver`](crate::SqlxSqliteDriver).
///
/// Streaming pool queries use a bounded channel. Drop closes the receiver and requests
/// worker cancellation. The runtime drives cleanup, and the server may still be executing
/// the statement. Transaction queries buffer rows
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
    pub(super) async fn start<F>(
        closed: &'static str,
        run: impl FnOnce(RowSink) -> F,
    ) -> Result<(RunFacts, Self), StorageError>
    where
        F: Future<Output = Result<(), StorageError>> + Send + 'static,
    {
        let (start, started) = oneshot::channel();
        let (rows, receiver) = mpsc::channel(32);
        let worker = tokio::spawn(run(RowSink { start, rows }));
        // Dropping a pending open must also abort a worker waiting for a
        // connection or its first counted row.
        let mut cursor = Self::stream(receiver, worker);
        match started.await {
            Ok(total) => {
                cursor.total = total;
                Ok((
                    total.map_or_else(RunFacts::unknown, RunFacts::output),
                    cursor,
                ))
            }
            Err(_) => {
                cursor.finish_worker().await?;
                Err(StorageError::engine(closed))
            }
        }
    }

    fn stream(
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

    pub(super) fn buffered(rows: Vec<Vec<Scalar>>, counted: bool) -> (RunFacts, Self) {
        let total = counted.then_some(rows.len() as u64);
        let facts = total.map_or_else(RunFacts::unknown, RunFacts::output);
        (
            facts,
            Self {
                inner: CursorInner::Buffered {
                    rows: VecDeque::from(rows),
                },
                total,
            },
        )
    }

    async fn finish_worker(&mut self) -> Result<(), StorageError> {
        poll_fn(|cx| self.poll_worker(cx)).await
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

    fn poll_next_item(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Self::Item>, Self::Error>> {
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
            assert!(
                Pin::new(&mut next)
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
        }
        release.send(()).unwrap();
        assert!(matches!(
            cursor.next_item().await,
            Err(StorageError::Engine(_))
        ));
        assert!(cursor.next_item().await.unwrap().is_none());
    }
}
