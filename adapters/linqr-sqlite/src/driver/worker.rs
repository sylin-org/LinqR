use super::Session;
use linqr_store::StorageError;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex, Weak, mpsc};
use std::task::{Context, Poll, Waker};
use std::thread::{self, JoinHandle};

// ============================================================================
// Worker thread & zero-dependency Future for AsyncDriver<'static>
// ============================================================================

pub(super) type WorkerJob = Box<dyn FnOnce(&mut Session) + Send + 'static>;

pub(super) struct WorkerHandle {
    pub(super) tx: Option<mpsc::Sender<WorkerJob>>,
    pub(super) thread: Option<JoinHandle<()>>,
}

impl WorkerHandle {
    pub(super) fn spawn(conn: Arc<Mutex<Session>>) -> Result<Self, StorageError> {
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
                    let _ =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&mut guard)));
                    guard.reap();
                }
            })
            .map_err(StorageError::engine)?;
        Ok(Self {
            tx: Some(tx),
            thread: Some(thread),
        })
    }

    pub(super) fn send(&self, job: WorkerJob) -> Result<(), StorageError> {
        self.tx
            .as_ref()
            .ok_or_else(|| StorageError::engine("SQLite worker channel closed"))?
            .send(job)
            .map_err(|_| StorageError::engine("SQLite worker thread terminated"))
    }
}

// The caller owns the queued payload. The worker holds only a weak ticket
// until it has the connection, so cancelling also discards parameters and wakers.
pub(super) type Pending<R> = Box<dyn FnOnce(&mut Session, CompletionSlot<R>) + Send>;

pub(super) struct SharedState<R> {
    pub(super) pending: Option<Pending<R>>,
    pub(super) result: Option<Result<R, StorageError>>,
    pub(super) waker: Option<Waker>,
}

pub(super) struct Reply<R> {
    pub(super) state: Mutex<SharedState<R>>,
    pub(super) cv: Condvar,
}

pub(super) struct WorkerFuture<R>(pub(super) Arc<Reply<R>>);

impl<R> WorkerFuture<R> {
    pub(super) fn wait(self) -> Result<R, StorageError> {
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

pub(super) struct CompletionSlot<R>(pub(super) Weak<Reply<R>>);

impl<R> CompletionSlot<R> {
    pub(super) fn run(self, conn: &mut Session) {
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

    pub(super) fn complete(mut self, value: Result<R, StorageError>) {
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
