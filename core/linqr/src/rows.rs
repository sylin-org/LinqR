//! Pull-first row and chunk cursors (`Rows` and `Chunks`).
//!
//! Sources implement [`RowSource`] (and optionally [`SyncRowSource`]) to open a single cursor
//! backed by [`AsyncCursor`] or [`SyncCursor`]. Callers pull individual rows or variable/fixed
//! batches while [`Rows`] tracks progress, lifecycle monitoring, and cancellation safety.

use crate::ir::{LogicalPlan, Plan, WholeRow};
use crate::monitor::{ActiveRun, Observe, Progress, RunFacts, RunReport};
use crate::query::LinqSource;
use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::mem;
use std::ops::AsyncFnMut;
use std::time::Instant;

const MAX_BATCH_RESERVE: usize = 1024;

/// A failed row or page request. Only source errors close the traversal.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PageError<E> {
    /// A batch or page size of zero was requested.
    ZeroSize,
    /// The cursor was already closed after a previous source error.
    Closed,
    /// The underlying row source returned an error.
    Source(E),
}

impl<E: fmt::Display> fmt::Display for PageError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroSize => f.write_str("a page size must be positive"),
            Self::Closed => f.write_str("the cursor was closed by a failed read"),
            Self::Source(error) => error.fmt(f),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for PageError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Source(error) => Some(error),
            Self::ZeroSize | Self::Closed => None,
        }
    }
}

/// Synchronous row-by-row cursor produced by a [`SyncRowSource`].
pub trait SyncCursor {
    /// Row item yielded by this cursor.
    type Item;
    /// Error type returned if reading the next item fails.
    type Error: fmt::Display;

    /// Returns an exact output total learned after opening, if known.
    fn output_total(&self) -> Option<u64> {
        None
    }

    /// Returns and resets the count of newly observed input rows since the last pull.
    fn take_seen_input(&mut self) -> u64 {
        0
    }

    /// Pulls the next item from the cursor, or `Ok(None)` when exhausted.
    fn next_item(&mut self) -> Result<Option<Self::Item>, Self::Error>;
}

/// Asynchronous row-by-row cursor produced by a [`RowSource`].
pub trait AsyncCursor {
    /// Row item yielded by this cursor.
    type Item;
    /// Error type returned if polling the next item fails.
    type Error: fmt::Display;
    /// Returns an exact output total learned after opening, if known.
    fn output_total(&self) -> Option<u64> {
        None
    }

    /// Returns and resets the count of newly observed input rows since the last pull.
    fn take_seen_input(&mut self) -> u64 {
        0
    }

    /// Validate the current conditions for releasing rows, without advancing the cursor.
    ///
    /// A traversal calls this once per nonempty delivery before observing any item.
    /// This includes retained rows after an interrupted wait and a short batch
    /// after exhaustion. An error discards undelivered rows and closes the traversal.
    /// Keep read-time checks in [`Self::poll_next_item`] and forward this hook
    /// through cursor wrappers. A delivery check must never block or start I/O.
    fn check_delivery(&self) -> Result<(), Self::Error> {
        Ok(())
    }

    /// Poll the next row. Keep pending work and the registered waker in the
    /// cursor. Cancelling a wait must preserve the next result, including errors.
    fn poll_next_item(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<Option<Self::Item>, Self::Error>>;

    /// Wait for one row, or `None` on clean exhaustion.
    fn next_item(
        &mut self,
    ) -> impl Future<Output = Result<Option<Self::Item>, Self::Error>> + Unpin {
        std::future::poll_fn(|cx| {
            let item = std::task::ready!(self.poll_next_item(cx))?;
            if item.is_some() {
                self.check_delivery()?;
            }
            std::task::Poll::Ready(Ok(item))
        })
    }
}

/// Adapts any [`SyncCursor`] into both a [`SyncCursor`] and an immediately-ready [`AsyncCursor`].
pub struct ReadyCursor<C>(pub C);

impl<C: SyncCursor> SyncCursor for ReadyCursor<C> {
    type Item = C::Item;
    type Error = C::Error;

    fn output_total(&self) -> Option<u64> {
        self.0.output_total()
    }

    fn take_seen_input(&mut self) -> u64 {
        self.0.take_seen_input()
    }

    fn next_item(&mut self) -> Result<Option<Self::Item>, Self::Error> {
        self.0.next_item()
    }
}

impl<C: SyncCursor> AsyncCursor for ReadyCursor<C> {
    type Item = C::Item;
    type Error = C::Error;

    fn output_total(&self) -> Option<u64> {
        self.0.output_total()
    }

    fn take_seen_input(&mut self) -> u64 {
        self.0.take_seen_input()
    }

    fn poll_next_item(
        &mut self,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<Option<Self::Item>, Self::Error>> {
        std::task::Poll::Ready(self.0.next_item())
    }
}

/// A source capable of opening an asynchronous pull cursor for a logical plan.
pub trait RowSource<Out, Mode>: LinqSource {
    /// Row item yielded by cursors opened from this source.
    type Item;
    /// Error type returned when opening or reading from this source fails.
    type Error: fmt::Display;
    /// Asynchronous cursor type returned when opening this source.
    type Cursor<'a>: AsyncCursor<Item = Self::Item, Error = Self::Error>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;
    /// Stored by the traversal so the caller can move it between waits.
    /// A self-referential provider future can use `Pin<Box<...>>` here.
    type OpenFuture<'a>: Future<Output = Result<(RunFacts, Self::Cursor<'a>), Self::Error>> + Unpin
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;

    /// Estimates execution facts before opening the source.
    fn initial_facts(&self, _plan: &LogicalPlan<Self::Entity>) -> RunFacts {
        RunFacts::unknown()
    }

    /// Open once, computing a selected total only when requested. Always forward
    /// totals that are already known without additional work.
    fn open_rows<'a>(
        self,
        plan: Plan<Self::Entity, Out, Mode>,
        with_total: bool,
    ) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;
}

/// A [`RowSource`] that can also be opened and pulled synchronously without an async runtime.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is an asynchronous row source and cannot be pulled synchronously",
    note = "use `.next().await`, `.pull(size).await`, or `.try_for_each(async |item| ..).await` inside an `async` context"
)]
pub trait SyncRowSource<Out, Mode>: RowSource<Out, Mode> {
    /// Opens a cursor synchronously, computing an exact selected total only when `with_total` is requested.
    fn open_rows_sync<'a>(
        self,
        plan: Plan<Self::Entity, Out, Mode>,
        with_total: bool,
    ) -> Result<(RunFacts, Self::Cursor<'a>), Self::Error>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;

    /// Pulls the next row synchronously from an open cursor.
    fn next_row_sync<'a>(cursor: &mut Self::Cursor<'a>) -> Result<Option<Self::Item>, Self::Error>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;
}

/// A source keeps its timing even behind a guard.
#[doc(hidden)]
pub trait RowFamily {
    type Timing;
}

impl<F: crate::exec::Ready> RowFamily for F {
    type Timing = crate::exec::SyncAdapter;
}

impl RowFamily for crate::exec::AsyncAdapter {
    type Timing = Self;
}

#[cfg(feature = "guard")]
impl<F: RowFamily> RowFamily for crate::guard::GuardedFamily<F> {
    type Timing = F::Timing;
}

use crate::exec::{AsyncAdapter, SyncAdapter};
use crate::join::QueryInput;
use crate::monitor::Reporting;
use crate::query::Query;
use std::num::NonZeroUsize;

enum State<S: RowSource<O, M>, O, M, D: Observe<S::Item>, F, C> {
    New(S, Plan<S::Entity, O, M>, D, RunFacts, bool),
    Opening(F, ActiveRun<S::Item, D>),
    Active(C, ActiveRun<S::Item, D>),
    Finished(RunReport),
    Failed(Progress),
}

/// A single, lazy traversal. The source determines whether a read needs an await.
/// Dropping a wait preserves the open, the cursor and any undelivered rows.
/// Dropping the traversal cancels a started, unfinished run.
pub type Rows<
    'a,
    S,
    O = <S as LinqSource>::Entity,
    M = WholeRow,
    D = (),
    Step = (),
    Timing = <<S as LinqSource>::Family as RowFamily>::Timing,
> = Traversal<
    S,
    O,
    M,
    D,
    Step,
    Timing,
    <S as RowSource<O, M>>::OpenFuture<'a>,
    <S as RowSource<O, M>>::Cursor<'a>,
>;

// Resolve the provider's associated cursor and opening future once. Auto
// traits then depend on the concrete state carried across each suspension.
#[doc(hidden)]
pub struct Traversal<S: RowSource<O, M>, O, M, D: Observe<S::Item>, Step, Timing, F, C> {
    state: State<S, O, M, D, F, C>,
    buffer: VecDeque<S::Item>,
    step: Step,
    timing: PhantomData<fn() -> Timing>,
}

/// A fixed-size view of a traversal. The last chunk can be short.
pub type Chunks<'a, S, O = <S as LinqSource>::Entity, M = WholeRow, D = ()> =
    Rows<'a, S, O, M, D, NonZeroUsize>;

impl<'a, S, O: 'a, M: 'a, D, Step, F> Rows<'a, S, O, M, D, Step, F>
where
    S: RowSource<O, M> + 'a,
    D: Observe<S::Item>,
{
    pub(crate) fn start(
        source: S,
        plan: Plan<S::Entity, O, M>,
        monitor: D,
        total: bool,
        step: Step,
    ) -> Self {
        let facts = source.initial_facts(&plan);
        Self {
            state: State::New(source, plan, monitor, facts, total),
            buffer: VecDeque::new(),
            step,
            timing: PhantomData,
        }
    }
}

impl<S: RowSource<O, M>, O, M, D: Observe<S::Item>, Step, Timing, F, C>
    Traversal<S, O, M, D, Step, Timing, F, C>
where
    C: AsyncCursor<Item = S::Item, Error = S::Error>,
{
    /// Only delivered rows count toward the output position.
    pub fn progress(&self) -> Progress {
        match &self.state {
            State::New(_, _, _, facts, _) => Progress::initial(*facts),
            State::Opening(_, run) | State::Active(_, run) => run.progress(),
            State::Finished(report) => report.progress,
            State::Failed(progress) => *progress,
        }
    }

    pub fn position(&self) -> u64 {
        self.progress().yielded
    }
    pub fn total(&self) -> Option<u64> {
        self.progress().facts.output_total
    }
    pub fn percent(&self) -> Option<u8> {
        self.progress().output_percent()
    }

    /// Available only after clean exhaustion.
    pub fn report(&self) -> Option<RunReport> {
        match self.state {
            State::Finished(report) => Some(report),
            _ => None,
        }
    }

    pub fn is_closed(&self) -> bool {
        matches!(self.state, State::Failed(_))
    }

    fn take_state(&mut self) -> State<S, O, M, D, F, C> {
        let progress = self.progress();
        mem::replace(&mut self.state, State::Failed(progress))
    }

    fn opened(
        &mut self,
        mut run: ActiveRun<S::Item, D>,
        result: Result<(RunFacts, C), S::Error>,
    ) -> Result<(), S::Error> {
        match result {
            Ok((facts, cursor)) => {
                run.opened(facts);
                self.state = State::Active(cursor, run);
                Ok(())
            }
            Err(err) => {
                run.fail(&err);
                Err(err)
            }
        }
    }

    fn read(
        &mut self,
        step: Result<Option<S::Item>, S::Error>,
    ) -> Result<Option<S::Item>, S::Error> {
        let State::Active(cursor, run) = &mut self.state else {
            unreachable!()
        };
        run.advance_input(cursor.take_seen_input());
        match step {
            Ok(item) => {
                if let Some(total) = cursor.output_total() {
                    run.report_output_total(total);
                }
                Ok(item)
            }
            Err(error) => Err(self.fail_read(error)),
        }
    }

    fn fail_read(&mut self, error: S::Error) -> S::Error {
        self.buffer.clear();
        let State::Active(_, run) = self.take_state() else {
            unreachable!()
        };
        run.fail(&error);
        error
    }

    fn deliver(&mut self, items: &[S::Item], exhausted: bool) -> Result<(), S::Error> {
        if let State::Active(cursor, run) = &mut self.state {
            if !items.is_empty()
                && let Err(error) = cursor.check_delivery()
            {
                return Err(self.fail_read(error));
            }
            for item in items {
                run.observe_item(item);
            }
            if exhausted {
                let State::Active(_, run) = self.take_state() else {
                    unreachable!()
                };
                self.state = State::Finished(run.complete());
            }
        }
        Ok(())
    }

    // The buffer belongs to the traversal throughout every wait. An interrupted
    // pull may resume at a different size, including a single next().
    fn batch(&mut self, size: usize) -> Result<Option<Vec<S::Item>>, S::Error> {
        let exhausted = self.buffer.len() < size;
        let batch = if self.buffer.len() <= size {
            Vec::from(mem::take(&mut self.buffer))
        } else {
            self.buffer.drain(..size).collect()
        };
        self.deliver(&batch, exhausted)?;
        Ok((!batch.is_empty()).then_some(batch))
    }
}

impl<'a, S, O: 'a, M: 'a, D, Step, F, C> Traversal<S, O, M, D, Step, AsyncAdapter, F, C>
where
    S: RowSource<O, M, Cursor<'a> = C, OpenFuture<'a> = F> + 'a,
    C: AsyncCursor<Item = S::Item, Error = S::Error>,
    F: Future<Output = Result<(RunFacts, C), S::Error>> + Unpin,
    D: Observe<S::Item>,
{
    async fn read_one(&mut self) -> Result<Option<S::Item>, S::Error> {
        if matches!(self.state, State::New(..)) {
            let State::New(source, plan, monitor, facts, total) = self.take_state() else {
                unreachable!()
            };
            let run = ActiveRun::opening(monitor, Instant::now(), facts);
            self.state = State::Opening(source.open_rows(plan, total), run);
        }
        if let State::Opening(pending, _) = &mut self.state {
            let result = pending.await;
            let State::Opening(_, run) = self.take_state() else {
                unreachable!()
            };
            self.opened(run, result)?;
        }
        match &mut self.state {
            State::Active(cursor, _) => {
                let step = std::future::poll_fn(|cx| cursor.poll_next_item(cx)).await;
                self.read(step)
            }
            State::Finished(_) => Ok(None),
            _ => unreachable!(),
        }
    }
}

impl<'a, S, O: 'a, M: 'a, D, Step, F, C> Traversal<S, O, M, D, Step, SyncAdapter, F, C>
where
    S: SyncRowSource<O, M, Cursor<'a> = C, OpenFuture<'a> = F> + 'a,
    C: AsyncCursor<Item = S::Item, Error = S::Error>,
    F: Future<Output = Result<(RunFacts, C), S::Error>> + Unpin,
    D: Observe<S::Item>,
{
    fn read_one(&mut self) -> Result<Option<S::Item>, S::Error> {
        if matches!(self.state, State::New(..)) {
            let State::New(source, plan, monitor, facts, total) = self.take_state() else {
                unreachable!()
            };
            let run = ActiveRun::opening(monitor, Instant::now(), facts);
            self.opened(run, source.open_rows_sync(plan, total))?;
        }
        match &mut self.state {
            State::Active(cursor, _) => {
                let step = S::next_row_sync(cursor);
                self.read(step)
            }
            State::Finished(_) => Ok(None),
            _ => unreachable!(),
        }
    }
}

/// Execution options stay on the bound query. Only the source can supply a total.
#[doc(hidden)]
pub struct WithTotal<D>(D);

#[doc(hidden)]
pub trait RowDelivery {
    type Observer;
    const TOTAL: bool;
    fn observer(self) -> Self::Observer;
}

impl RowDelivery for () {
    type Observer = ();
    const TOTAL: bool = false;
    fn observer(self) {}
}

impl<M> RowDelivery for Reporting<M> {
    type Observer = M;
    const TOTAL: bool = false;
    fn observer(self) -> M {
        self.0
    }
}

impl<D: RowDelivery> RowDelivery for WithTotal<D> {
    type Observer = D::Observer;
    const TOTAL: bool = true;
    fn observer(self) -> Self::Observer {
        self.0.observer()
    }
}

impl<S: LinqSource, O, M, I: QueryInput<S>, D: crate::exec::Delivery> Query<S, O, M, I, D> {
    /// Request an exact selected count if the cursor supports it.
    pub fn with_total(self) -> Query<S, O, M, I, WithTotal<D>> {
        self.map_delivery(WithTotal)
    }
}

impl<S: LinqSource, O, M, I: QueryInput<S>> Query<S, O, M, I, WithTotal<()>> {
    /// Attaches an observer to a total-tracking query.
    pub fn observe<D>(self, observer: D) -> Query<S, O, M, I, WithTotal<Reporting<D>>> {
        self.map_delivery(|_| WithTotal(Reporting(observer)))
    }

    /// Registers a progress callback on a total-tracking query.
    pub fn on_progress<'p>(
        self,
        f: impl FnMut(Progress) + Send + 'p,
    ) -> Query<S, O, M, I, WithTotal<Reporting<crate::Monitor<'p>>>> {
        self.observe(crate::Monitor::new().on_progress(f))
    }
}

impl<S, O, M, I, D> Query<S, O, M, I, D>
where
    S: RowSource<O, M>,
    S::Family: RowFamily,
    I: QueryInput<S>,
    D: RowDelivery<Observer: Observe<S::Item>>,
{
    /// Open on the first read. Dropping an unopened traversal does no work.
    pub fn stream<'a>(self) -> Rows<'a, S, O, M, D::Observer>
    where
        S: 'a,
        O: 'a,
        M: 'a,
    {
        Rows::start(
            self.source.resolve(),
            self.plan,
            self.delivery.observer(),
            D::TOTAL,
            (),
        )
    }

    /// Choose a positive batch size before opening the source.
    #[allow(clippy::type_complexity)]
    pub fn chunks<'a>(
        self,
        size: usize,
    ) -> Result<Chunks<'a, S, O, M, D::Observer>, PageError<S::Error>>
    where
        S: 'a,
        O: 'a,
        M: 'a,
    {
        let size = NonZeroUsize::new(size).ok_or(PageError::ZeroSize)?;
        Ok(Rows::start(
            self.source.resolve(),
            self.plan,
            self.delivery.observer(),
            D::TOTAL,
            size,
        ))
    }
}

/// Pull unfiltered rows directly from a source.
pub trait RowsExt<E: crate::entity::Queryable>:
    RowSource<E, WholeRow, Entity = E, Family: RowFamily>
{
    /// Opens a lazy row traversal over all rows of this source.
    fn stream<'a>(self) -> Rows<'a, Self, E>
    where
        Self: 'a,
        E: 'a,
    {
        Query::start(self, Plan::new()).stream()
    }

    /// Requests an exact selected total on an unfiltered query over this source.
    fn with_total(self) -> Query<Self, E, WholeRow, Self, WithTotal<()>> {
        Query::start(self, Plan::new()).with_total()
    }
}

impl<E: crate::entity::Queryable, S: RowSource<E, WholeRow, Entity = E, Family: RowFamily>>
    RowsExt<E> for S
{
}

/// Families that offer `.chunks(size)` directly on a source handle.
/// In-memory collections keep native slice chunking. A bound query always
/// supports LinqR chunking when its source supports traversal.
pub trait ChunkFamily: RowFamily {}
impl ChunkFamily for crate::exec::SyncAdapter {}
impl ChunkFamily for crate::exec::AsyncAdapter {}
#[cfg(feature = "guard")]
impl<F: RowFamily> ChunkFamily for crate::guard::GuardedFamily<F> {}

/// Batched traversal on adapter and guarded handles.
pub trait ChunksExt<E: crate::entity::Queryable>: RowsExt<E> {
    /// Opens a lazy traversal yielding batches of up to `size` rows.
    fn chunks<'a>(self, size: usize) -> Result<Chunks<'a, Self, E>, PageError<Self::Error>>
    where
        Self: 'a,
        E: 'a,
    {
        Query::start(self, Plan::new()).chunks(size)
    }
}

impl<E: crate::entity::Queryable, S: RowsExt<E, Family: ChunkFamily>> ChunksExt<E> for S {}

// The open and read endpoints differ. Delivery, cancellation and batching do not.
macro_rules! traversal {
    ($timing:ty, $source:ident, $each:ident, $callback:ident, [$($async:tt)*], [$($wait:tt)*]) => {
        impl<'a, S, O: 'a, M: 'a, D, F, C> Traversal<S, O, M, D, (), $timing, F, C>
        where
            S: $source<O, M, Cursor<'a> = C, OpenFuture<'a> = F> + 'a,
            C: AsyncCursor<Item = S::Item, Error = S::Error>,
            F: Future<Output = Result<(RunFacts, C), S::Error>> + Unpin,
            D: Observe<S::Item>,
        {
            /// Deliver a single row, or None on clean exhaustion.
            #[allow(clippy::should_implement_trait)]
            pub $($async)* fn next(&mut self) -> Result<Option<S::Item>, PageError<S::Error>> {
                if self.is_closed() { return Err(PageError::Closed); }
                self.advance()$($wait)*.map_err(PageError::Source)
            }

            $($async)* fn advance(&mut self) -> Result<Option<S::Item>, S::Error> {
                let item = match self.buffer.pop_front() {
                    Some(item) => Some(item),
                    None => self.read_one()$($wait)*?,
                };
                self.deliver(item.as_slice(), item.is_none())?;
                Ok(item)
            }

            /// Pull up to size rows. An interrupted wait preserves the partial batch.
            pub $($async)* fn pull(&mut self, size: usize) -> Result<Option<Vec<S::Item>>, PageError<S::Error>> {
                self.pull_batch(NonZeroUsize::new(size).ok_or(PageError::ZeroSize)?)$($wait)*
            }

        }

        impl<'a, S, O: 'a, M: 'a, D, Step, F, C> Traversal<S, O, M, D, Step, $timing, F, C>
        where
            S: $source<O, M, Cursor<'a> = C, OpenFuture<'a> = F> + 'a,
            C: AsyncCursor<Item = S::Item, Error = S::Error>,
            F: Future<Output = Result<(RunFacts, C), S::Error>> + Unpin,
            D: Observe<S::Item>,
        {
            $($async)* fn pull_batch(&mut self, size: NonZeroUsize) -> Result<Option<Vec<S::Item>>, PageError<S::Error>> {
                if self.is_closed() { return Err(PageError::Closed); }
                let size = size.get();
                while self.buffer.len() < size {
                    let Some(item) = self.read_one()$($wait)*.map_err(PageError::Source)? else { break };
                    if self.buffer.is_empty() {
                        self.buffer.reserve(size.min(MAX_BATCH_RESERVE));
                    }
                    self.buffer.push_back(item);
                }
                self.batch(size).map_err(PageError::Source)
            }
        }

        impl<'a, S, O: 'a, M: 'a, D, F, C> Traversal<S, O, M, D, NonZeroUsize, $timing, F, C>
        where
            S: $source<O, M, Cursor<'a> = C, OpenFuture<'a> = F> + 'a,
            C: AsyncCursor<Item = S::Item, Error = S::Error>,
            F: Future<Output = Result<(RunFacts, C), S::Error>> + Unpin,
            D: Observe<S::Item>,
        {
            /// Read one page without looking ahead into the next.
            #[allow(clippy::should_implement_trait)]
            pub $($async)* fn next(&mut self) -> Result<Option<Vec<S::Item>>, PageError<S::Error>> {
                self.pull_batch(self.step)$($wait)*
            }
        }

        /// Consume a query one row at a time, without collecting its answer.
        #[allow(async_fn_in_trait)]
        pub trait $each: Sized {
            /// Row item delivered to the consumer callback.
            type Item;
            /// Source error type returned if reading fails.
            type Error;
            /// Feeds each surviving row to `f`, stopping early on the first error.
            $($async)* fn try_for_each<E: From<Self::Error>, F: $callback(Self::Item) -> Result<(), E>>(
                self, f: F,
            ) -> Result<RunReport, E>;

            /// Feeds each surviving row to `f` until the query is exhausted.
            $($async)* fn for_each<F: $callback(Self::Item)>(self, f: F) -> Result<RunReport, Self::Error>;
        }

        impl<S, O, M, I, D> $each for Query<S, O, M, I, D>
        where
            S: $source<O, M, Family: RowFamily<Timing = $timing>>,
            I: QueryInput<S>,
            D: RowDelivery<Observer: Observe<S::Item>>,
        {
            type Item = S::Item;
            type Error = S::Error;

            $($async)* fn for_each<F: $callback(Self::Item)>(self, mut f: F) -> Result<RunReport, Self::Error> {
                self.try_for_each($($async)* move |item| {
                    f(item)$($wait)*;
                    Ok(())
                })$($wait)*
            }

            $($async)* fn try_for_each<E: From<Self::Error>, F: $callback(Self::Item) -> Result<(), E>>(
                self, mut f: F,
            ) -> Result<RunReport, E> {
                let mut rows = self.stream();
                while let Some(item) = rows.advance()$($wait)*? {
                    f(item)$($wait)*?;
                }
                Ok(rows.report().expect("clean exhaustion completes the run"))
            }
        }

        impl<S, E> $each for S
        where
            E: crate::Queryable,
            S: $source<E, WholeRow, Entity = E, Family: RowFamily<Timing = $timing>>,
        {
            type Item = S::Item;
            type Error = S::Error;

            $($async)* fn for_each<F: $callback(Self::Item)>(self, f: F) -> Result<RunReport, Self::Error> {
                Query::start(self, Plan::<E>::new()).for_each(f)$($wait)*
            }

            $($async)* fn try_for_each<Err: From<Self::Error>, F: $callback(Self::Item) -> Result<(), Err>>(
                self, f: F,
            ) -> Result<RunReport, Err> {
                Query::start(self, Plan::<E>::new()).try_for_each(f)$($wait)*
            }
        }
    };
}

traversal!(SyncAdapter, SyncRowSource, ForEach, FnMut, [], []);
traversal!(AsyncAdapter, RowSource, AsyncForEach, AsyncFnMut, [async], [.await]);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Queryable;
    use crate::monitor::Monitor;
    use std::collections::VecDeque;
    use std::future::{Ready, ready};
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};

    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct ItemRow {
        id: i64,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct MockError(&'static str);

    impl fmt::Display for MockError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }
    }

    impl std::error::Error for MockError {}

    struct MockSource {
        initial: RunFacts,
        opened: RunFacts,
        steps: VecDeque<Step>,
        open_error: Option<MockError>,
        delivery: Arc<Mutex<Delivery>>,
    }

    #[derive(Default)]
    struct Delivery {
        refuse: bool,
        checks: usize,
        polls: usize,
    }

    enum Step {
        Item(ItemRow),
        Err(MockError),
        PendingThenItem(ItemRow),
    }

    impl MockSource {
        fn new(initial: RunFacts, opened: RunFacts, steps: Vec<Step>) -> Self {
            Self {
                initial,
                opened,
                steps: steps.into(),
                open_error: None,
                delivery: Arc::default(),
            }
        }
    }

    struct MockCursor {
        steps: VecDeque<Step>,
        seen_pending: bool,
        delivery: Arc<Mutex<Delivery>>,
    }

    impl AsyncCursor for MockCursor {
        type Item = ItemRow;
        type Error = MockError;

        fn check_delivery(&self) -> Result<(), MockError> {
            let mut state = self.delivery.lock().unwrap();
            state.checks += 1;
            if state.refuse {
                Err(MockError("delivery"))
            } else {
                Ok(())
            }
        }

        fn poll_next_item(
            &mut self,
            _: &mut Context<'_>,
        ) -> Poll<Result<Option<ItemRow>, MockError>> {
            self.delivery.lock().unwrap().polls += 1;
            match self.steps.front() {
                Some(Step::PendingThenItem(_)) if !self.seen_pending => {
                    self.seen_pending = true;
                    Poll::Pending
                }
                _ => Poll::Ready(match self.steps.pop_front() {
                    Some(Step::Item(row)) | Some(Step::PendingThenItem(row)) => Ok(Some(row)),
                    Some(Step::Err(err)) => Err(err),
                    None => Ok(None),
                }),
            }
        }
    }

    impl LinqSource for MockSource {
        type Entity = ItemRow;
        type Family = crate::exec::AsyncAdapter;
    }

    impl RowSource<ItemRow, WholeRow> for MockSource {
        type Item = ItemRow;
        type Error = MockError;
        type Cursor<'a> = MockCursor;
        type OpenFuture<'a> = Ready<Result<(RunFacts, Self::Cursor<'a>), Self::Error>>;

        fn initial_facts(&self, _plan: &LogicalPlan<Self::Entity>) -> RunFacts {
            self.initial
        }

        fn open_rows<'a>(
            self,
            _plan: Plan<Self::Entity, ItemRow, WholeRow>,
            _: bool,
        ) -> Self::OpenFuture<'a> {
            if let Some(err) = self.open_error {
                ready(Err(err))
            } else {
                ready(Ok((
                    self.opened,
                    MockCursor {
                        steps: self.steps,
                        seen_pending: false,
                        delivery: self.delivery,
                    },
                )))
            }
        }
    }

    fn poll_once<F: Future>(fut: Pin<&mut F>) -> Poll<F::Output> {
        let mut cx = Context::from_waker(Waker::noop());
        fut.poll(&mut cx)
    }

    fn block_on_ready<F: Future>(fut: F) -> F::Output {
        let mut pinned = Box::pin(fut);
        match poll_once(pinned.as_mut()) {
            Poll::Ready(out) => out,
            Poll::Pending => panic!("test future did not resolve immediately"),
        }
    }

    #[test]
    fn direct_cursor_wait_checks_only_nonempty_delivery() {
        let mut cursor = MockCursor {
            steps: VecDeque::from([Step::Item(ItemRow { id: 1 })]),
            seen_pending: false,
            delivery: Arc::default(),
        };
        cursor.delivery.lock().unwrap().refuse = true;
        assert_eq!(
            block_on_ready(cursor.next_item()),
            Err(MockError("delivery"))
        );
        assert_eq!(block_on_ready(cursor.next_item()), Ok(None));
        assert_eq!(cursor.delivery.lock().unwrap().checks, 1);
    }

    #[test]
    fn interrupted_delivery_checks_retained_rows_before_observation() {
        for single in [false, true] {
            for refuse in [false, true] {
                let source = MockSource::new(
                    RunFacts::unknown(),
                    RunFacts::unknown(),
                    vec![
                        Step::Item(ItemRow { id: 1 }),
                        Step::Item(ItemRow { id: 2 }),
                        Step::Item(ItemRow { id: 3 }),
                        Step::PendingThenItem(ItemRow { id: 4 }),
                    ],
                );
                let state = source.delivery.clone();
                let events = Arc::new(Mutex::new(Vec::new()));
                let monitor = Monitor::new()
                    .on_item(|item: &ItemRow, _| {
                        events.lock().unwrap().push(format!("item {}", item.id))
                    })
                    .on_error(|e, p| {
                        events
                            .lock()
                            .unwrap()
                            .push(format!("{e} error {}", p.yielded))
                    })
                    .on_cancel(|_| events.lock().unwrap().push("cancel".into()))
                    .on_finish(|_| events.lock().unwrap().push("finish".into()));
                let mut rows = source.observe(monitor).stream();
                assert_eq!(block_on_ready(rows.next()), Ok(Some(ItemRow { id: 1 })));
                assert!(poll_once(Box::pin(rows.pull(3)).as_mut()).is_pending());
                assert_eq!(rows.position(), 1);
                assert_eq!(state.lock().unwrap().checks, 1);
                state.lock().unwrap().refuse = refuse;
                let resumed = if single {
                    block_on_ready(rows.next()).map(|v| v.map(|item| vec![item]))
                } else {
                    block_on_ready(rows.pull(1))
                };
                assert_eq!(state.lock().unwrap().polls, 4);
                assert_eq!(state.lock().unwrap().checks, 2);
                if refuse {
                    assert_eq!(resumed, Err(PageError::Source(MockError("delivery"))));
                    assert_eq!(rows.position(), 1);
                    assert!(rows.is_closed() && rows.buffer.is_empty());
                    assert!(rows.report().is_none());
                    state.lock().unwrap().refuse = false;
                    assert_eq!(block_on_ready(rows.next()), Err(PageError::Closed));
                    assert_eq!(block_on_ready(rows.pull(1)), Err(PageError::Closed));
                    drop(rows);
                    assert_eq!(*events.lock().unwrap(), ["item 1", "delivery error 1"]);
                    assert_eq!(state.lock().unwrap().checks, 2);
                } else {
                    assert_eq!(resumed, Ok(Some(vec![ItemRow { id: 2 }])));
                    assert_eq!(
                        block_on_ready(rows.pull(2)),
                        Ok(Some(vec![ItemRow { id: 3 }, ItemRow { id: 4 }]))
                    );
                    assert_eq!(block_on_ready(rows.next()), Ok(None));
                    assert_eq!(rows.position(), 4);
                    drop(rows);
                    assert_eq!(
                        *events.lock().unwrap(),
                        ["item 1", "item 2", "item 3", "item 4", "finish"]
                    );
                    assert_eq!(state.lock().unwrap().checks, 3);
                }
            }
        }
    }

    #[test]
    fn chunks_check_once_on_resumption_even_after_input_exhaustion() {
        for size in [2, 3] {
            let source = MockSource::new(
                RunFacts::unknown(),
                RunFacts::unknown(),
                vec![
                    Step::Item(ItemRow { id: 1 }),
                    Step::PendingThenItem(ItemRow { id: 2 }),
                ],
            );
            let state = source.delivery.clone();
            let mut chunks = source.chunks(size).unwrap();
            assert!(poll_once(Box::pin(chunks.next()).as_mut()).is_pending());
            assert_eq!(state.lock().unwrap().checks, 0);
            state.lock().unwrap().refuse = true;
            assert_eq!(
                block_on_ready(chunks.next()),
                Err(PageError::Source(MockError("delivery")))
            );
            assert_eq!(chunks.position(), 0);
            assert_eq!(block_on_ready(chunks.next()), Err(PageError::Closed));
            assert_eq!(state.lock().unwrap().checks, 1);
        }
    }

    #[test]
    fn variable_pulls_zero_size_partial_discard_and_empty_percent() {
        let source = MockSource::new(
            RunFacts::output(3),
            RunFacts::output(3),
            vec![
                Step::Item(ItemRow { id: 1 }),
                Step::Item(ItemRow { id: 2 }),
                Step::Item(ItemRow { id: 3 }),
            ],
        );
        let mut rows = source.stream();
        assert_eq!(rows.position(), 0);
        assert_eq!(rows.total(), Some(3));
        assert_eq!(rows.percent(), Some(0));

        assert_eq!(block_on_ready(rows.pull(0)), Err(PageError::ZeroSize));
        assert!(!rows.is_closed());

        assert_eq!(
            block_on_ready(rows.pull(2)),
            Ok(Some(vec![ItemRow { id: 1 }, ItemRow { id: 2 }]))
        );
        assert_eq!(rows.position(), 2);
        assert_eq!(rows.percent(), Some(66));

        assert_eq!(block_on_ready(rows.pull(0)), Err(PageError::ZeroSize));
        assert!(!rows.is_closed());

        assert_eq!(
            block_on_ready(rows.pull(5)),
            Ok(Some(vec![ItemRow { id: 3 }]))
        );
        assert_eq!(rows.position(), 3);
        assert_eq!(rows.percent(), Some(100));
        assert!(rows.report().is_some());
        assert_eq!(block_on_ready(rows.pull(2)), Ok(None));

        // Partial page failure discards the partial batch and closes the cursor.
        let failing = MockSource::new(
            RunFacts::output(2),
            RunFacts::output(2),
            vec![Step::Item(ItemRow { id: 10 }), Step::Err(MockError("boom"))],
        );
        let mut failing_rows = failing.stream();
        assert_eq!(
            block_on_ready(failing_rows.pull(2)),
            Err(PageError::Source(MockError("boom")))
        );
        assert!(failing_rows.is_closed());
        assert_eq!(failing_rows.position(), 0);
        assert_eq!(failing_rows.percent(), Some(0));
        assert_eq!(block_on_ready(failing_rows.pull(1)), Err(PageError::Closed));
        assert_eq!(block_on_ready(failing_rows.next()), Err(PageError::Closed));
        // Exact empty run moves from 0% to 100% upon exhaustion.
        let empty = MockSource::new(RunFacts::output(0), RunFacts::output(0), vec![]);
        let mut empty_rows = empty.stream();
        assert_eq!(empty_rows.percent(), Some(0));
        assert!(!empty_rows.progress().is_finished());
        assert_eq!(block_on_ready(empty_rows.pull(2)), Ok(None));
        assert!(empty_rows.progress().is_finished());
        assert_eq!(empty_rows.percent(), Some(100));
    }

    #[test]
    fn monitor_lifecycle_tracks_start_item_finish_error_and_cancel() {
        let events = Arc::new(Mutex::new(Vec::<String>::new()));

        let make_monitor = |log: Arc<Mutex<Vec<String>>>| {
            Monitor::new()
                .on_start({
                    let log = log.clone();
                    move |facts| {
                        log.lock()
                            .unwrap()
                            .push(format!("start:{:?}", facts.output_total))
                    }
                })
                .on_item({
                    let log = log.clone();
                    move |item: &ItemRow, p| {
                        log.lock()
                            .unwrap()
                            .push(format!("item:{}:{}", item.id, p.yielded))
                    }
                })
                .on_finish({
                    let log = log.clone();
                    move |report| {
                        log.lock()
                            .unwrap()
                            .push(format!("finish:{}", report.progress.yielded))
                    }
                })
                .on_error({
                    let log = log.clone();
                    move |err, p| {
                        log.lock()
                            .unwrap()
                            .push(format!("error:{err}:{}", p.yielded))
                    }
                })
                .on_cancel(move |p| log.lock().unwrap().push(format!("cancel:{}", p.yielded)))
        };

        // Interrupt the same partial page, then resume to either terminal.
        // The buffered item counts only on delivery. Failure discards the page.
        for fail in [false, true] {
            let mut steps = vec![
                Step::Item(ItemRow { id: 1 }),
                Step::Item(ItemRow { id: 2 }),
                Step::PendingThenItem(ItemRow { id: 3 }),
            ];
            if fail {
                steps.push(Step::Err(MockError("read")));
            }
            let mut rows = MockSource::new(RunFacts::unknown(), RunFacts::unknown(), steps)
                .observe(make_monitor(events.clone()))
                .stream();
            assert_eq!(block_on_ready(rows.next()), Ok(Some(ItemRow { id: 1 })));
            assert!(poll_once(Box::pin(rows.pull(4)).as_mut()).is_pending());
            assert_eq!(rows.position(), 1);
            assert_eq!(*events.lock().unwrap(), ["start:None", "item:1:1"]);
            if fail {
                assert_eq!(
                    block_on_ready(rows.pull(3)),
                    Err(PageError::Source(MockError("read")))
                );
                assert_eq!(block_on_ready(rows.next()), Err(PageError::Closed));
                drop(rows);
                assert_eq!(
                    *events.lock().unwrap(),
                    ["start:None", "item:1:1", "error:read:1"]
                );
            } else {
                assert_eq!(
                    block_on_ready(rows.pull(3)),
                    Ok(Some(vec![ItemRow { id: 2 }, ItemRow { id: 3 }]))
                );
                assert_eq!(block_on_ready(rows.next()), Ok(None));
                drop(rows);
                assert_eq!(
                    *events.lock().unwrap(),
                    ["start:None", "item:1:1", "item:2:2", "item:3:3", "finish:3"]
                );
            }
            events.lock().unwrap().clear();
        }

        // 1. Clean completion via Chunks.
        let ok_source = MockSource::new(
            RunFacts::output(2),
            RunFacts::output(2),
            vec![Step::Item(ItemRow { id: 1 }), Step::Item(ItemRow { id: 2 })],
        );
        let mut pages = ok_source
            .observe(make_monitor(events.clone()))
            .chunks(2)
            .unwrap();
        assert_eq!(
            block_on_ready(pages.next()),
            Ok(Some(vec![ItemRow { id: 1 }, ItemRow { id: 2 }]))
        );
        assert_eq!(block_on_ready(pages.next()), Ok(None));
        assert_eq!(
            *events.lock().unwrap(),
            vec!["start:Some(2)", "item:1:1", "item:2:2", "finish:2"]
        );

        // 2. Source error fires on_error and not on_cancel.
        events.lock().unwrap().clear();
        let err_source = MockSource::new(
            RunFacts::unknown(),
            RunFacts::unknown(),
            vec![Step::Item(ItemRow { id: 7 }), Step::Err(MockError("disk"))],
        );
        let mut err_rows = err_source.observe(make_monitor(events.clone())).stream();
        assert_eq!(block_on_ready(err_rows.next()), Ok(Some(ItemRow { id: 7 })));
        assert_eq!(
            block_on_ready(err_rows.next()),
            Err(PageError::Source(MockError("disk")))
        );
        assert!(err_rows.is_closed());
        assert_eq!(
            *events.lock().unwrap(),
            vec!["start:None", "item:7:1", "error:disk:1"]
        );

        // 3. A pending page owns its buffered rows until delivery or traversal drop.
        events.lock().unwrap().clear();
        let cancel_source = MockSource::new(
            RunFacts::output(2),
            RunFacts::output(2),
            vec![
                Step::Item(ItemRow { id: 11 }),
                Step::PendingThenItem(ItemRow { id: 12 }),
            ],
        );
        let mut cancel_rows = cancel_source.observe(make_monitor(events.clone())).stream();
        {
            let fut = cancel_rows.pull(2);
            let mut pinned = Box::pin(fut);
            assert!(matches!(poll_once(pinned.as_mut()), Poll::Pending));
        }
        assert!(!cancel_rows.is_closed());
        assert_eq!(cancel_rows.position(), 0);
        assert_eq!(
            block_on_ready(cancel_rows.next()),
            Ok(Some(ItemRow { id: 11 }))
        );
        assert_eq!(
            block_on_ready(cancel_rows.next()),
            Ok(Some(ItemRow { id: 12 }))
        );
        assert_eq!(cancel_rows.position(), 2);
        drop(cancel_rows);
        assert_eq!(
            *events.lock().unwrap(),
            vec!["start:Some(2)", "item:11:1", "item:12:2", "cancel:2"]
        );
    }

    #[test]
    fn ready_cursor_and_try_for_each_work_sync_and_async() {
        struct VecSyncCursor {
            items: VecDeque<ItemRow>,
            seen: u64,
            total: Option<u64>,
        }

        impl SyncCursor for VecSyncCursor {
            type Item = ItemRow;
            type Error = MockError;

            fn output_total(&self) -> Option<u64> {
                self.total
            }

            fn take_seen_input(&mut self) -> u64 {
                mem::take(&mut self.seen)
            }

            fn next_item(&mut self) -> Result<Option<Self::Item>, Self::Error> {
                self.seen += 1;
                Ok(self.items.pop_front())
            }
        }

        let mut ready_cursor = ReadyCursor(VecSyncCursor {
            items: VecDeque::from([ItemRow { id: 42 }]),
            seen: 0,
            total: Some(1),
        });
        assert_eq!(SyncCursor::output_total(&ready_cursor), Some(1));
        assert_eq!(
            block_on_ready(AsyncCursor::next_item(&mut ready_cursor)),
            Ok(Some(ItemRow { id: 42 }))
        );
        assert_eq!(AsyncCursor::take_seen_input(&mut ready_cursor), 1);
        assert_eq!(SyncCursor::next_item(&mut ready_cursor), Ok(None));

        let input = vec![ItemRow { id: 1 }, ItemRow { id: 2 }];
        let mut collected = Vec::new();
        let report = input
            .query(|_| true)
            .for_each(|row| collected.push(row.id))
            .unwrap();
        assert_eq!(collected, [1, 2]);
        assert_eq!(report.progress.yielded, 2);

        let async_source = MockSource::new(
            RunFacts::output(2),
            RunFacts::output(2),
            vec![Step::Item(ItemRow { id: 3 }), Step::Item(ItemRow { id: 4 })],
        );
        let mut async_collected = Vec::new();
        let async_report = block_on_ready(async_source.try_for_each::<MockError, _>(async |row| {
            async_collected.push(row.id);
            Ok(())
        }))
        .unwrap();
        assert_eq!(async_collected, vec![3, 4]);
        assert_eq!(async_report.progress.yielded, 2);
    }

    #[test]
    fn cancelled_pull_defers_monitor_on_item_until_delivery_and_aligns_on_cancel() {
        let seen_items: Arc<Mutex<Vec<i64>>> = Arc::new(Mutex::new(Vec::new()));
        let cancelled_yielded: Arc<Mutex<Option<u64>>> = Arc::new(Mutex::new(None));

        let monitor = Monitor::new()
            .on_item({
                let seen_items = Arc::clone(&seen_items);
                move |row: &ItemRow, _progress: Progress| seen_items.lock().unwrap().push(row.id)
            })
            .on_cancel({
                let cancelled_yielded = Arc::clone(&cancelled_yielded);
                move |progress: Progress| {
                    *cancelled_yielded.lock().unwrap() = Some(progress.yielded);
                }
            });

        let source = MockSource::new(
            RunFacts::output(5),
            RunFacts::output(5),
            vec![
                Step::Item(ItemRow { id: 1 }),
                Step::Item(ItemRow { id: 2 }),
                Step::Item(ItemRow { id: 3 }),
                Step::PendingThenItem(ItemRow { id: 4 }),
                Step::Item(ItemRow { id: 5 }),
            ],
        );

        let mut rows = source.observe(monitor).stream();
        {
            let mut fut = Box::pin(rows.pull(5));
            assert!(matches!(poll_once(fut.as_mut()), Poll::Pending));
            // Dropping `fut` cancels the pull after 3 items were buffered internally.
        }
        // Monitor has seen 0 items because nothing was delivered to the caller yet.
        assert_eq!(*seen_items.lock().unwrap(), Vec::<i64>::new());
        assert_eq!(rows.position(), 0);

        // Resuming with a smaller batch delivers items 1..=2 once and fires on_item for 1..=2.
        let batch = block_on_ready(rows.pull(2)).unwrap().unwrap();
        assert_eq!(batch, vec![ItemRow { id: 1 }, ItemRow { id: 2 }]);
        assert_eq!(*seen_items.lock().unwrap(), vec![1, 2]);
        assert_eq!(rows.position(), 2);

        // Dropping `rows` fires on_cancel with yielded == rows.position() == 2.
        drop(rows);
        assert_eq!(*cancelled_yielded.lock().unwrap(), Some(2));
    }
}
