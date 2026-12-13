//! Pull selected rows from a single execution.

use crate::ir::Plan;
use crate::query::{LinqSource, Query};
use crate::watch::{RunFacts, RunObserver, Watcher};
use std::future::Future;
use std::pin::Pin;

/// A failed pull. An interrupted or failed read closes its execution.
#[derive(Debug, PartialEq, Eq)]
pub enum PageError<E> {
    ZeroSize,
    Closed,
    Source(E),
}

impl<E: std::fmt::Display> std::fmt::Display for PageError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ZeroSize => f.write_str("a page size must be positive"),
            Self::Closed => f.write_str("the pager was closed by an interrupted or failed pull"),
            Self::Source(error) => error.fmt(f),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for PageError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Source(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Default)]
struct Delivery {
    run: Option<RunObserver<'static, ()>>,
    exhausted: bool,
}

impl Delivery {
    fn begin(&mut self, facts: RunFacts) {
        self.run = Some(Watcher::default().begin(facts));
    }

    fn deliver<T>(&mut self, page: Vec<T>, exhausted: bool) -> Option<Vec<T>> {
        let run = self
            .run
            .as_mut()
            .expect("the source has supplied its startup facts");
        run.advance_output(page.len() as u64);
        if exhausted {
            run.complete();
            self.exhausted = true;
        }
        (!page.is_empty()).then_some(page)
    }
}

macro_rules! accessors {
    () => {
        /// Selected rows returned to the caller so far.
        pub fn position(&self) -> u64 {
            self.delivery
                .run
                .as_ref()
                .map_or(0, |run| run.progress().yielded)
        }

        /// Exact output total reported by this execution so far.
        pub fn total(&self) -> Option<u64> {
            self.delivery.run.as_ref()?.progress().facts.output_total
        }

        /// Whole percentage of selected rows returned, if the output total is known.
        pub fn percent(&self) -> Option<u8> {
            self.delivery.run.as_ref()?.progress().output_percent()
        }
    };
}

/// A synchronous pager.
pub struct Pager<I> {
    reader: Option<I>,
    delivery: Delivery,
}

impl<I> Pager<I> {
    pub fn new(facts: RunFacts, reader: I) -> Self {
        let mut delivery = Delivery::default();
        delivery.begin(facts);
        Self {
            reader: Some(reader),
            delivery,
        }
    }

    accessors!();

    /// Return up to the requested number of rows from this execution.
    pub fn pull<T, E>(&mut self, size: usize) -> Result<Option<Vec<T>>, PageError<E>>
    where
        I: Iterator<Item = Result<T, E>>,
    {
        if size == 0 {
            return Err(PageError::ZeroSize);
        }
        if self.delivery.exhausted {
            return Ok(None);
        }
        let mut reader = self.reader.take().ok_or(PageError::Closed)?;
        let page: Vec<_> = reader
            .by_ref()
            .take(size)
            .collect::<Result<_, _>>()
            .map_err(PageError::Source)?;
        let exhausted = page.len() < size;
        if !exhausted {
            self.reader = Some(reader);
        }
        Ok(self.delivery.deliver(page, exhausted))
    }
}

/// Cursor I/O for async adapters. The caller opens it together with its startup facts.
pub trait AsyncRows: Send {
    type Row;
    type Error;
    /// The selected count, if the cursor learns it while stepping a result.
    /// This accessor performs no additional I/O.
    fn output_total(&self) -> Option<u64> { None }
    fn next(&mut self) -> impl Future<Output = Result<Option<Self::Row>, Self::Error>> + Send;
}

enum AsyncReader<F, C> {
    Opening(F),
    Reading(C),
}

/// An asynchronous pager. Dropping an in-flight pull closes the cursor.
pub struct AsyncPager<F, C> {
    reader: Option<AsyncReader<F, C>>,
    delivery: Delivery,
}

impl<F, C> AsyncPager<F, C>
where
    C: AsyncRows,
    F: Future<Output = Result<(RunFacts, C), C::Error>>,
{
    pub fn new(open: F) -> Self {
        Self {
            reader: Some(AsyncReader::Opening(open)),
            delivery: Delivery::default(),
        }
    }

    accessors!();

    /// Return up to the requested number of rows from this execution.
    pub async fn pull(&mut self, size: usize) -> Result<Option<Vec<C::Row>>, PageError<C::Error>> {
        if size == 0 {
            return Err(PageError::ZeroSize);
        }
        if self.delivery.exhausted {
            return Ok(None);
        }
        let mut reader = match self.reader.take().ok_or(PageError::Closed)? {
            AsyncReader::Opening(open) => {
                let (facts, reader) = open.await.map_err(PageError::Source)?;
                self.delivery.begin(facts);
                reader
            }
            AsyncReader::Reading(reader) => reader,
        };
        let mut page = Vec::new();
        let run = self.delivery.run.as_mut().expect("the cursor is open");
        while page.len() < size {
            match run.read(&mut reader).await.map_err(PageError::Source)? {
                Some(row) => page.push(row),
                None => return Ok(self.delivery.deliver(page, true)),
            }
        }
        self.reader = Some(AsyncReader::Reading(reader));
        Ok(self.delivery.deliver(page, false))
    }
}

/// The boxed opening future used by async adapter handles.
pub type OpenRows<'a, C, E> = Pin<Box<dyn Future<Output = Result<(RunFacts, C), E>> + Send + 'a>>;

/// A source that can keep one ordered traversal open across page requests.
pub trait PagingSource<Out, M>: LinqSource {
    type Pager<'a>
    where
        Self: 'a,
        Out: 'a,
        M: 'a;

    fn open_pager<'a>(self, plan: Plan<Self::Entity, Out, M>) -> Self::Pager<'a>
    where
        Self: 'a,
        Out: 'a,
        M: 'a;
}

impl<S: PagingSource<O, M>, O, M, I: crate::join::QueryInput<S>> Query<S, O, (), M, I> {
    pub fn paging<'a>(self) -> S::Pager<'a>
    where
        S: 'a,
        O: 'a,
        M: 'a,
    {
        let (source, plan) = self.into_parts();
        source.open_pager(plan)
    }
}

/// Opens a pager directly on any [`PagingSource`] without an intermediate stage.
pub trait PagingExt<E: crate::entity::Queryable>:
    PagingSource<E, crate::ir::WholeRow, Entity = E>
{
    fn paging<'a>(self) -> Self::Pager<'a>
    where
        Self: 'a,
        E: 'a,
    {
        self.open_pager(Plan::new())
    }
}

impl<E: crate::entity::Queryable, S: PagingSource<E, crate::ir::WholeRow, Entity = E>> PagingExt<E>
    for S
{
}
