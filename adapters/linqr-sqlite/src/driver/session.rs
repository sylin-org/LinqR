//! One connection, many independently suspended statements. Rust's pinned
//! async frame keeps the statement and its borrowed Rows together without a
//! lifetime cast. The session polls it explicitly once per requested batch.
use super::{
    decode_row, engine, read_scalars, Connection, Scalar, SqlValue, SqliteArtifact, StorageError,
    CURSOR_BUFFER_CAP,
};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::future::{poll_fn, Future};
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
            connection: Rc::new(conn),
            readers: HashMap::new(),
        }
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
    let mut stmt = conn.prepare(&reader.sql).map_err(engine)?;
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
            let raw = read_scalars(row, outputs.len()).map_err(engine)?;
            let values = decode_row(raw, outputs)?;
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
