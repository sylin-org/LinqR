//! One connection, many independently suspended statements. Rust's pinned
//! async frame keeps the statement and its borrowed Rows together without a
//! lifetime cast. The session polls it explicitly once per requested batch.
use super::{
    CURSOR_BUFFER_CAP, Connection, Scalar, SqlValue, SqliteArtifact, StorageError, engine,
    read_decoded_scalars,
};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Arc, Weak};
use std::task::{Context, Poll, Waker};

pub(super) struct Reader {
    pub artifact: Arc<SqliteArtifact>,
    pub sql: String,
    pub values: Vec<SqlValue>,
    pub counted: bool,
}

#[derive(Default)]
pub(super) struct Batch {
    pub rows: VecDeque<Result<Vec<Scalar>, StorageError>>,
    pub done: bool,
    total: Option<u64>,
}

impl Batch {
    pub fn needs_refill(&self) -> bool {
        !self.done && self.rows.is_empty()
    }
    pub fn next(&mut self) -> Result<Option<Vec<Scalar>>, StorageError> {
        self.rows.pop_front().transpose()
    }
}

struct Active {
    key: Weak<()>,
    batch: Rc<RefCell<Batch>>,
    task: Pin<Box<dyn Future<Output = Result<(), StorageError>>>>,
}

pub(super) struct Session {
    tainted: bool,
    expected: crate::catalog::Expected,
    connection: Rc<Connection>,
    readers: HashMap<usize, Active>,
}

// SAFETY: Session owns every Rc to the connection and batch cells. The driver
// serializes access to this whole graph, including polling and reaping. Only
// owned batches and weak cancellation tickets cross the reader boundary.
// Rc::get_mut excludes suspended readers during a raw connection callback.
//
// Only open() installs a task, always read(). It suspends between SQLite calls
// with no RefCell guard held. Its pinned frame keeps Rows and Statement in
// place, and the frame's Rc keeps the Send connection alive through statement
// finalization, even on cancellation or unwind. Moving a Session moves only
// these handles. SQLite permits sequential use of a connection and its
// statements on different threads in multi-thread and serialized modes.
// Revisit the frame and this contract together on rusqlite changes (ADR 0054).
#[expect(unsafe_code, reason = "the private session moves as a unit")]
unsafe impl Send for Session {}

impl std::ops::Deref for Session {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.connection
    }
}

impl Session {
    pub fn new(conn: Connection) -> Self {
        Self {
            tainted: false,
            expected: Default::default(),
            connection: Rc::new(conn),
            readers: HashMap::new(),
        }
    }

    pub fn catalog(&mut self) -> (&Connection, &mut crate::catalog::Expected) {
        (&self.connection, &mut self.expected)
    }

    pub fn check_healthy(&self) -> Result<(), StorageError> {
        if self.tainted {
            return Err(StorageError::engine(
                "SQLite connection is in an uncertain transaction state after failed savepoint cleanup",
            ));
        }
        Ok(())
    }

    pub fn mark_tainted(&mut self) {
        self.tainted = true;
    }

    pub fn exclusive(&mut self) -> Result<&mut Connection, StorageError> {
        Rc::get_mut(&mut self.connection).ok_or_else(|| {
            StorageError::engine("exclusive connection access requires closing active readers")
        })
    }

    pub fn reap(&mut self) {
        self.readers
            .retain(|_, active| active.key.strong_count() != 0);
    }

    pub fn open(
        &mut self,
        key: Weak<()>,
        reader: Reader,
    ) -> Result<(Option<u64>, Batch), StorageError> {
        let batch = Rc::new(RefCell::new(Batch::default()));
        let task = Box::pin(read(
            self.connection.clone(),
            key.clone(),
            reader,
            batch.clone(),
        ));
        self.readers.insert(
            key.as_ptr() as usize,
            Active {
                key: key.clone(),
                task,
                batch,
            },
        );
        let mut batch = self.step(&key)?;
        // Opening must report a failed first row before publishing startup facts.
        if matches!(batch.rows.front(), Some(Err(_))) {
            batch.next()?;
        }
        Ok((batch.total, batch))
    }

    pub fn step(&mut self, key: &Weak<()>) -> Result<Batch, StorageError> {
        let id = key.as_ptr() as usize;
        let active = self
            .readers
            .get_mut(&id)
            .ok_or_else(|| StorageError::engine("closed SQLite cursor"))?;
        let status = active
            .task
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()));
        let mut batch = active.batch.take();
        if let Poll::Ready(result) = status {
            self.readers.remove(&id);
            batch.done = true;
            if let Err(error) = result {
                // Preserve the order of successful rows and a later failure.
                batch.rows.push_back(Err(error));
            }
        }
        Ok(batch)
    }
}

async fn read(
    conn: Rc<Connection>,
    key: Weak<()>,
    reader: Reader,
    batch: Rc<RefCell<Batch>>,
) -> Result<(), StorageError> {
    let mut stmt = conn.prepare_cached(&reader.sql).map_err(engine)?;
    let mut rows = stmt
        .query(rusqlite::params_from_iter(reader.values))
        .map_err(engine)?;
    let outputs = &reader.artifact.outputs;
    // The first row supplies startup facts. Return it immediately, then
    // amortize further connection handoffs over bounded refills.
    let mut first = true;
    loop {
        let limit = if first { 1 } else { CURSOR_BUFFER_CAP };
        for _ in 0..limit {
            if key.strong_count() == 0 {
                return Ok(());
            }
            let Some(row) = rows.next().map_err(engine)? else {
                if first && reader.counted {
                    batch.borrow_mut().total = Some(0);
                }
                return Ok(());
            };
            if first && reader.counted {
                let n: i64 = row.get(outputs.len()).map_err(engine)?;
                batch.borrow_mut().total = Some(
                    u64::try_from(n)
                        .map_err(|_| StorageError::engine("negative SQLite cursor count"))?,
                );
            }
            first = false;
            let values = read_decoded_scalars(row, outputs)?;
            batch.borrow_mut().rows.push_back(Ok(values));
        }
        // Session::step takes this whole batch before polling again.
        poll_fn(|_| {
            if batch.borrow().rows.is_empty() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Pure-Rust mirror of `Session`'s `Rc<Conn>` + pinned-frame + `Weak<()>`
    /// cancellation/reap + cross-thread move state machine, runnable under Miri
    /// without invoking SQLite C FFI.
    struct MockConn {
        rows: Vec<Vec<Scalar>>,
        open_statements: AtomicUsize,
        dropped: Arc<AtomicUsize>,
    }

    impl Drop for MockConn {
        fn drop(&mut self) {
            assert_eq!(
                self.open_statements.load(Ordering::SeqCst),
                0,
                "connection dropped while statements were still open"
            );
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct MockStmt<'c> {
        conn: &'c MockConn,
        pos: usize,
    }

    impl<'c> MockStmt<'c> {
        fn new(conn: &'c MockConn) -> Self {
            conn.open_statements.fetch_add(1, Ordering::SeqCst);
            Self { conn, pos: 0 }
        }
        fn next_row(&mut self) -> Option<Vec<Scalar>> {
            let row = self.conn.rows.get(self.pos)?.clone();
            self.pos += 1;
            Some(row)
        }
    }

    impl Drop for MockStmt<'_> {
        fn drop(&mut self) {
            self.conn.open_statements.fetch_sub(1, Ordering::SeqCst);
        }
    }

    struct MockSession {
        connection: Rc<MockConn>,
        readers: HashMap<usize, Active>,
    }

    // SAFETY: Identical ownership & serialization invariant to `Session`:
    // every `Rc<MockConn>` and `Rc<RefCell<Batch>>` stays inside `MockSession`
    // and moves across threads strictly as one owned unit.
    #[expect(unsafe_code, reason = "Miri verification of Session's Send invariant")]
    unsafe impl Send for MockSession {}

    impl MockSession {
        fn new(conn: MockConn) -> Self {
            Self {
                connection: Rc::new(conn),
                readers: HashMap::new(),
            }
        }

        fn open(&mut self, key: Weak<()>, batch_cap: usize) -> Batch {
            let batch = Rc::new(RefCell::new(Batch::default()));
            let conn = self.connection.clone();
            let k = key.clone();
            let b = batch.clone();
            let task = Box::pin(async move {
                let mut stmt = MockStmt::new(&conn);
                let mut first = true;
                loop {
                    let limit = if first { 1 } else { batch_cap };
                    for _ in 0..limit {
                        if k.strong_count() == 0 {
                            return Ok(());
                        }
                        let Some(row) = stmt.next_row() else {
                            return Ok(());
                        };
                        first = false;
                        b.borrow_mut().rows.push_back(Ok(row));
                    }
                    poll_fn(|_| {
                        if b.borrow().rows.is_empty() {
                            Poll::Ready(())
                        } else {
                            Poll::Pending
                        }
                    })
                    .await;
                }
            });
            self.readers.insert(
                key.as_ptr() as usize,
                Active {
                    key: key.clone(),
                    batch,
                    task,
                },
            );
            self.step(&key)
        }

        fn step(&mut self, key: &Weak<()>) -> Batch {
            let id = key.as_ptr() as usize;
            let active = self.readers.get_mut(&id).expect("active reader");
            let status = active
                .task
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()));
            let mut batch = active.batch.take();
            if let Poll::Ready(res) = status {
                self.readers.remove(&id);
                batch.done = true;
                if let Err(err) = res {
                    batch.rows.push_back(Err(err));
                }
            }
            batch
        }

        fn reap(&mut self) {
            self.readers.retain(|_, a| a.key.strong_count() != 0);
        }
    }

    #[test]
    fn session_pinned_frame_cross_thread_move_and_cancel_drop_order() {
        let dropped = Arc::new(AtomicUsize::new(0));
        let conn = MockConn {
            rows: (0..10).map(|i| vec![Scalar::I64(i)]).collect(),
            open_statements: AtomicUsize::new(0),
            dropped: Arc::clone(&dropped),
        };
        let mut session = MockSession::new(conn);

        // Open two concurrent suspended readers on thread 1.
        let t1 = Arc::new(());
        let t2 = Arc::new(());
        let w1 = Arc::downgrade(&t1);
        let w2 = Arc::downgrade(&t2);

        let b1 = session.open(w1.clone(), 3);
        assert_eq!(b1.rows.len(), 1);
        let b2 = session.open(w2.clone(), 3);
        assert_eq!(b2.rows.len(), 1);
        assert_eq!(session.connection.open_statements.load(Ordering::SeqCst), 2);
        assert!(Rc::get_mut(&mut session.connection).is_none());

        // Move the entire session (with 2 live suspended self-borrowing frames!)
        // to another thread, cancel reader 1 mid-stream, drain reader 2, and drop.
        let handle = std::thread::spawn(move || {
            drop(t1);
            session.reap();
            assert_eq!(session.connection.open_statements.load(Ordering::SeqCst), 1);

            let mut seen = 1usize;
            loop {
                let batch = session.step(&w2);
                seen += batch.rows.len();
                if batch.done {
                    break;
                }
            }
            assert_eq!(seen, 10);
            assert_eq!(session.connection.open_statements.load(Ordering::SeqCst), 0);
            assert!(Rc::get_mut(&mut session.connection).is_some());
            drop(t2);
            drop(session);
        });
        handle.join().unwrap();
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }
}
