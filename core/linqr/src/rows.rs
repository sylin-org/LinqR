//! Unified pull-first row and page cursors (`Rows` and `Pages`).
//!
//! Sources implement [`RowSource`] (and optionally [`SyncRowSource`]) to open a single cursor
//! backed by [`AsyncCursor`] or [`SyncCursor`]. Callers pull individual rows or variable/fixed
//! batches while [`Rows`] tracks progress, lifecycle monitoring, and cancellation safety.

use crate::ir::{LogicalPlan, Plan, WholeRow};
use crate::monitor::{ActiveRun, Observe, Progress, RunFacts, RunReport};
use crate::query::LinqSource;
use std::fmt;
use std::future::{ready, Future, Ready};
use std::mem;
use std::ops::AsyncFnMut;
use std::time::Instant;

/// A failed row or page request. Only source errors close the traversal.
#[derive(Debug, PartialEq, Eq)]
pub enum PageError<E> {
    ZeroSize,
    Opening,
    Closed,
    Source(E),
}

impl<E: fmt::Display> fmt::Display for PageError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroSize => f.write_str("a page size must be positive"),
            Self::Opening => f.write_str("resume the pending open with an asynchronous read"),
            Self::Closed => f.write_str("the cursor was closed by a failed read"),
            Self::Source(error) => error.fmt(f),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for PageError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Source(error) => Some(error),
            Self::ZeroSize | Self::Opening | Self::Closed => None,
        }
    }
}

impl<E> PageError<E> {
    fn map_source<F: From<E>>(self) -> PageError<F> {
        match self {
            Self::ZeroSize => PageError::ZeroSize,
            Self::Opening => PageError::Opening,
            Self::Closed => PageError::Closed,
            Self::Source(e) => PageError::Source(e.into()),
        }
    }
}

/// Synchronous row-by-row cursor produced by a [`SyncRowSource`].
pub trait SyncCursor {
    type Item;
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
    type Item;
    type Error: fmt::Display;
    type NextFuture<'c>: Future<Output = Result<Option<Self::Item>, Self::Error>>
    where
        Self: 'c;

    /// Returns an exact output total learned after opening, if known.
    fn output_total(&self) -> Option<u64> {
        None
    }

    /// Returns and resets the count of newly observed input rows since the last pull.
    fn take_seen_input(&mut self) -> u64 {
        0
    }

    /// Returns a future resolving to the next item, or `Ok(None)` when exhausted.
    /// Pending work belongs to the cursor. Dropping a pending future must
    /// preserve the next result, including any error, for a subsequent wait.
    fn next_item(&mut self) -> Self::NextFuture<'_>;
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
    type NextFuture<'c>
        = Ready<Result<Option<Self::Item>, Self::Error>>
    where
        Self: 'c;

    fn output_total(&self) -> Option<u64> {
        self.0.output_total()
    }

    fn take_seen_input(&mut self) -> u64 {
        self.0.take_seen_input()
    }

    fn next_item(&mut self) -> Self::NextFuture<'_> {
        ready(self.0.next_item())
    }
}

/// A source capable of opening an asynchronous pull cursor for a logical plan.
pub trait RowSource<Out, Mode>: LinqSource {
    type Item;
    type Error: fmt::Display;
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

    /// Opens a cursor for `plan` and returns its startup facts.
    fn open_rows<'a>(self, plan: Plan<Self::Entity, Out, Mode>) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;

    /// Opens a cursor for `plan`, allowing the caller to opt out of computing `output_total`
    /// (`exact_output_total = false` via [`Rows::uncounted`]).
    fn open_rows_with_options<'a>(
        self,
        plan: Plan<Self::Entity, Out, Mode>,
        exact_output_total: bool,
    ) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
        Self: Sized,
    {
        let _ = exact_output_total;
        self.open_rows(plan)
    }
}

/// A [`RowSource`] that can also be opened and pulled synchronously without an async runtime.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is an asynchronous row source and cannot be pulled synchronously",
    note = "use `.next().await`, `.pull(size).await`, or `.try_for_each(async |item| ..).await` inside an `async` context"
)]
pub trait SyncRowSource<Out, Mode>: RowSource<Out, Mode> {
    /// Opens a cursor synchronously for `plan` and returns its startup facts.
    fn open_rows_sync<'a>(
        self,
        plan: Plan<Self::Entity, Out, Mode>,
    ) -> Result<(RunFacts, Self::Cursor<'a>), Self::Error>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;

    /// Opens a cursor synchronously for `plan`, allowing the caller to opt out of computing
    /// `output_total` (`exact_output_total = false` via [`Rows::uncounted`]).
    fn open_rows_sync_with_options<'a>(
        self,
        plan: Plan<Self::Entity, Out, Mode>,
        exact_output_total: bool,
    ) -> Result<(RunFacts, Self::Cursor<'a>), Self::Error>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
        Self: Sized,
    {
        let _ = exact_output_total;
        self.open_rows_sync(plan)
    }

    /// Pulls the next row synchronously from an open cursor.
    fn next_row_sync<'a>(
        cursor: &mut Self::Cursor<'a>,
    ) -> Result<Option<Self::Item>, Self::Error>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;
}

enum State<'a, S, Out, Mode, Mon>
where
    S: RowSource<Out, Mode> + 'a,
    Out: 'a,
    Mode: 'a,
    Mon: Observe<S::Item>,
{
    Unopened {
        source: S,
        plan: Plan<S::Entity, Out, Mode>,
        monitor: Mon,
        facts: RunFacts,
    },
    Opening {
        pending: S::OpenFuture<'a>,
        monitor: Mon,
        facts: RunFacts,
        start: Instant,
    },
    Active {
        cursor: S::Cursor<'a>,
        run: ActiveRun<S::Item, Mon>,
    },
    Exhausted {
        report: RunReport,
    },
    Closed {
        progress: Progress,
    },
}

/// Pull-first execution handle yielding individual rows or batches from a [`RowSource`].
pub struct Rows<'a, S, Out = <S as LinqSource>::Entity, Mode = WholeRow, Mon = ()>
where
    S: RowSource<Out, Mode> + 'a,
    Out: 'a,
    Mode: 'a,
    Mon: Observe<S::Item>,
{
    state: State<'a, S, Out, Mode, Mon>,
    buffer: std::collections::VecDeque<S::Item>,
    delivered_to_caller: u64,
    exact_output_total: bool,
}

impl<'a, S, Out, Mode> Rows<'a, S, Out, Mode, ()>
where
    S: RowSource<Out, Mode> + 'a,
    Out: 'a,
    Mode: 'a,
{
    /// Creates an unopened `Rows` cursor with `source`'s initial facts.
    pub fn new(source: S, plan: Plan<S::Entity, Out, Mode>) -> Self {
        let facts = source.initial_facts(&plan);
        Self {
            state: State::Unopened {
                source,
                plan,
                monitor: (),
                facts,
            },
            buffer: Default::default(),
            delivered_to_caller: 0,
            exact_output_total: true,
        }
    }
}

impl<'a, S, Out, Mode, Mon> Rows<'a, S, Out, Mode, Mon>
where
    S: RowSource<Out, Mode> + 'a,
    Out: 'a,
    Mode: 'a,
    Mon: Observe<S::Item>,
{
    /// Attaches an execution monitor before the cursor is opened.
    ///
    /// Panics if called after pulling has already started or completed.
    pub fn monitor<M: Observe<S::Item>>(mut self, monitor: M) -> Rows<'a, S, Out, Mode, M> {
        let State::Unopened {
            source,
            plan,
            facts,
            ..
        } = self.take_state()
        else {
            panic!("monitor must be attached before pulling from Rows");
        };
        Rows {
            state: State::Unopened {
                source,
                plan,
                monitor,
                facts,
            },
            buffer: Default::default(),
            delivered_to_caller: self.delivered_to_caller,
            exact_output_total: self.exact_output_total,
        }
    }

    /// Skips computing an exact `output_total` (`COUNT(*) OVER ()` / `$facet`) on database
    /// drivers so unwindowed scans stream immediately without a counting pass.
    ///
    /// Panics if called after pulling has already started or completed.
    pub fn uncounted(mut self) -> Self {
        assert!(
            matches!(self.state, State::Unopened { .. }),
            "uncounted() must be called before pulling from Rows"
        );
        self.exact_output_total = false;
        self
    }

    /// Converts this cursor into a fixed-size page cursor pulling `size` rows per step.
    pub fn pages(self, size: usize) -> Pages<'a, S, Out, Mode, Mon> {
        Pages { rows: self, size }
    }

    /// Returns the current progress snapshot, with `yielded` reflecting items delivered to the caller.
    pub fn progress(&self) -> Progress {
        let mut progress = match &self.state {
            State::Unopened { facts, .. } | State::Opening { facts, .. } => Progress::initial(*facts),
            State::Active { run, .. } => run.progress(),
            State::Exhausted { report } => report.progress,
            State::Closed { progress } => *progress,
        };
        progress.yielded = self.delivered_to_caller;
        progress
    }

    /// Selected rows returned to the caller so far.
    pub fn position(&self) -> u64 {
        self.progress().yielded
    }

    /// Exact output total reported by this execution so far.
    pub fn total(&self) -> Option<u64> {
        self.progress().facts.output_total
    }

    /// Whole percentage of selected rows returned, if the output total is known.
    pub fn percent(&self) -> Option<u8> {
        self.progress().output_percent()
    }

    /// Returns the final [`RunReport`] once the cursor has completed cleanly.
    pub fn report(&self) -> Option<RunReport> {
        match &self.state {
            State::Exhausted { report } => Some(*report),
            _ => None,
        }
    }

    /// Returns `true` if the cursor was closed by a source error.
    pub fn is_closed(&self) -> bool {
        matches!(self.state, State::Closed { .. })
    }

    fn take_state(&mut self) -> State<'a, S, Out, Mode, Mon> {
        let progress = self.progress();
        mem::replace(&mut self.state, State::Closed { progress })
    }

    fn opened(
        &mut self,
        monitor: Mon,
        start: Instant,
        facts: RunFacts,
        result: Result<(RunFacts, S::Cursor<'a>), S::Error>,
    ) -> Result<(), PageError<S::Error>> {
        match result {
            Ok((facts, cursor)) => {
                self.state = State::Active {
                    cursor,
                    run: ActiveRun::begin(monitor, start, facts),
                };
                Ok(())
            }
            Err(err) => {
                ActiveRun::begin(monitor, start, facts).fail(&err);
                Err(PageError::Source(err))
            }
        }
    }

    // Keep the opening future in the traversal. It owns the source and cannot
    // be recreated after an interrupted first wait (in particular on feeds).
    async fn read(&mut self) -> Result<Option<S::Item>, PageError<S::Error>> {
        if matches!(self.state, State::Unopened { .. }) {
            let State::Unopened {
                source,
                plan,
                monitor,
                facts,
            } = self.take_state()
            else {
                unreachable!()
            };
            self.state = State::Opening {
                start: Instant::now(),
                pending: source.open_rows_with_options(plan, self.exact_output_total),
                monitor,
                facts,
            };
        }
        if let State::Opening { pending, .. } = &mut self.state {
            let result = pending.await;
            let State::Opening {
                monitor,
                start,
                facts,
                ..
            } = self.take_state()
            else {
                unreachable!()
            };
            self.opened(monitor, start, facts, result)?;
        }
        match &mut self.state {
            State::Active { cursor, .. } => {
                let step = cursor.next_item().await;
                self.finish_step(step)
            }
            State::Exhausted { .. } => Ok(None),
            State::Closed { .. } => Err(PageError::Closed),
            _ => unreachable!(),
        }
    }

    fn read_sync(&mut self) -> Result<Option<S::Item>, PageError<S::Error>>
    where
        S: SyncRowSource<Out, Mode>,
    {
        if matches!(self.state, State::Unopened { .. }) {
            let State::Unopened {
                source,
                plan,
                monitor,
                facts,
            } = self.take_state()
            else {
                unreachable!()
            };
            let start = Instant::now();
            let result = source.open_rows_sync_with_options(plan, self.exact_output_total);
            self.opened(monitor, start, facts, result)?;
        }
        match &mut self.state {
            State::Active { cursor, .. } => {
                let step = S::next_row_sync(cursor);
                self.finish_step(step)
            }
            State::Exhausted { .. } => Ok(None),
            State::Closed { .. } => Err(PageError::Closed),
            State::Opening { .. } => Err(PageError::Opening),
            State::Unopened { .. } => unreachable!(),
        }
    }

    fn finish_step(
        &mut self,
        step: Result<Option<S::Item>, S::Error>,
    ) -> Result<Option<S::Item>, PageError<S::Error>> {
        let State::Active { cursor, run } = &mut self.state else {
            unreachable!()
        };
        let seen = cursor.take_seen_input();
        if seen > 0 {
            run.advance_input(seen);
        }
        if step.is_ok() {
            if let Some(total) = cursor.output_total() {
                run.report_output_total(total);
            }
        }
        if let Ok(Some(item)) = step {
            run.observe_item(&item);
            return Ok(Some(item));
        }
        let State::Active { run, .. } = self.take_state() else {
            unreachable!()
        };
        if let Err(err) = step {
            self.buffer.clear();
            run.fail(&err);
            return Err(PageError::Source(err));
        }
        self.state = State::Exhausted {
            report: run.complete(),
        };
        Ok(None)
    }

    fn deliver(&mut self, item: Option<S::Item>) -> Option<S::Item> {
        self.delivered_to_caller = self
            .delivered_to_caller
            .saturating_add(u64::from(item.is_some()));
        item
    }

    /// Waits for one row. Dropping the wait leaves the traversal resumable.
    pub async fn next(&mut self) -> Result<Option<S::Item>, PageError<S::Error>> {
        let item = match self.buffer.pop_front() {
            Some(item) => Some(item),
            None => self.read().await?,
        };
        Ok(self.deliver(item))
    }

    /// Pulls one row. An interrupted asynchronous open must first resume asynchronously.
    pub fn next_sync(&mut self) -> Result<Option<S::Item>, PageError<S::Error>>
    where
        S: SyncRowSource<Out, Mode>,
    {
        let item = match self.buffer.pop_front() {
            Some(item) => Some(item),
            None => self.read_sync()?,
        };
        Ok(self.deliver(item))
    }

    // A caller may retry an interrupted pull with a different page size, or
    // switch to single reads. Only commit the rows actually handed over.
    fn commit_batch(&mut self, size: usize) -> Option<Vec<S::Item>> {
        if self.buffer.is_empty() {
            return None;
        }
        let batch: Vec<_> = if self.buffer.len() <= size {
            mem::take(&mut self.buffer).into()
        } else {
            self.buffer.drain(..size).collect()
        };
        self.delivered_to_caller = self.delivered_to_caller.saturating_add(batch.len() as u64);
        Some(batch)
    }

    /// Pulls up to `size` rows. The traversal retains a partially filled batch across waits.
    pub async fn pull(&mut self, size: usize) -> Result<Option<Vec<S::Item>>, PageError<S::Error>> {
        if size == 0 {
            return Err(PageError::ZeroSize);
        }
        while self.buffer.len() < size {
            let Some(item) = self.read().await? else { break };
            self.buffer.push_back(item);
        }
        Ok(self.commit_batch(size))
    }

    /// Pulls a batch synchronously, including rows buffered by an interrupted wait.
    pub fn pull_sync(&mut self, size: usize) -> Result<Option<Vec<S::Item>>, PageError<S::Error>>
    where
        S: SyncRowSource<Out, Mode>,
    {
        if size == 0 {
            return Err(PageError::ZeroSize);
        }
        while self.buffer.len() < size {
            let Some(item) = self.read_sync()? else { break };
            self.buffer.push_back(item);
        }
        Ok(self.commit_batch(size))
    }

    /// Consumes all remaining rows asynchronously, returning the [`RunReport`] on completion.
    pub async fn try_for_each<E, F>(mut self, mut f: F) -> Result<RunReport, PageError<E>>
    where
        E: From<S::Error>,
        F: AsyncFnMut(S::Item) -> Result<(), E>,
    {
        while let Some(item) = self.next().await.map_err(PageError::map_source)? {
            f(item).await.map_err(PageError::Source)?;
        }
        Ok(self
            .report()
            .expect("exhausted rows cursor must produce a RunReport"))
    }

    /// Consumes all remaining rows synchronously, returning the [`RunReport`] on completion.
    pub fn try_for_each_sync<E, F>(mut self, mut f: F) -> Result<RunReport, PageError<E>>
    where
        S: SyncRowSource<Out, Mode>,
        E: From<S::Error>,
        F: FnMut(S::Item) -> Result<(), E>,
    {
        while let Some(item) = self.next_sync().map_err(PageError::map_source)? {
            f(item).map_err(PageError::Source)?;
        }
        Ok(self
            .report()
            .expect("exhausted rows cursor must produce a RunReport"))
    }
}

impl<'a, S, Out, Mode, Mon> Drop for Rows<'a, S, Out, Mode, Mon>
where
    S: RowSource<Out, Mode> + 'a,
    Out: 'a,
    Mode: 'a,
    Mon: Observe<S::Item>,
{
    fn drop(&mut self) {
        // An opening that never returned facts has no ActiveRun to cancel.
        if let State::Opening { monitor, facts, .. } = &mut self.state {
            monitor.on_cancel(Progress::initial(*facts));
        }
    }
}

/// Fixed-size page cursor over [`Rows`].
pub struct Pages<'a, S, Out = <S as LinqSource>::Entity, Mode = WholeRow, Mon = ()>
where
    S: RowSource<Out, Mode> + 'a,
    Out: 'a,
    Mode: 'a,
    Mon: Observe<S::Item>,
{
    rows: Rows<'a, S, Out, Mode, Mon>,
    size: usize,
}

impl<'a, S, Out, Mode, Mon> Pages<'a, S, Out, Mode, Mon>
where
    S: RowSource<Out, Mode> + 'a,
    Out: 'a,
    Mode: 'a,
    Mon: Observe<S::Item>,
{
    /// Attaches an execution monitor before pulling begins.
    pub fn monitor<M: Observe<S::Item>>(self, monitor: M) -> Pages<'a, S, Out, Mode, M> {
        Pages {
            rows: self.rows.monitor(monitor),
            size: self.size,
        }
    }

    /// Skips computing an exact `output_total` on database drivers before pulling begins.
    pub fn uncounted(self) -> Self {
        Pages {
            rows: self.rows.uncounted(),
            size: self.size,
        }
    }

    /// Returns the current progress snapshot.
    pub fn progress(&self) -> Progress {
        self.rows.progress()
    }

    /// Selected rows returned to the caller so far.
    pub fn position(&self) -> u64 {
        self.rows.position()
    }

    /// Exact output total reported by this execution so far.
    pub fn total(&self) -> Option<u64> {
        self.rows.total()
    }

    /// Whole percentage of selected rows returned, if the output total is known.
    pub fn percent(&self) -> Option<u8> {
        self.rows.percent()
    }

    /// Returns the final [`RunReport`] once the cursor has completed cleanly.
    pub fn report(&self) -> Option<RunReport> {
        self.rows.report()
    }

    /// Returns `true` if the underlying cursor was closed by a source error.
    pub fn is_closed(&self) -> bool {
        self.rows.is_closed()
    }

    /// Pulls the next fixed-size page asynchronously.
    pub async fn next(&mut self) -> Result<Option<Vec<S::Item>>, PageError<S::Error>> {
        self.rows.pull(self.size).await
    }

    /// Pulls the next fixed-size page synchronously.
    pub fn next_sync(&mut self) -> Result<Option<Vec<S::Item>>, PageError<S::Error>>
    where
        S: SyncRowSource<Out, Mode>,
    {
        self.rows.pull_sync(self.size)
    }
}

/// Extension trait opening a pull-first [`Rows`] cursor directly on any [`RowSource`] without intermediate stages.
pub trait RowsExt<E: crate::entity::Queryable>: RowSource<E, WholeRow, Entity = E> {
    fn rows<'a>(self) -> Rows<'a, Self, E, WholeRow>
    where
        Self: 'a,
        E: 'a,
    {
        Rows::new(self, Plan::new())
    }
}

impl<E: crate::entity::Queryable, S: RowSource<E, WholeRow, Entity = E>> RowsExt<E> for S {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::Monitor;
    use crate::Queryable;
    use std::collections::VecDeque;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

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
    }

    enum Step {
        Item(ItemRow),
        Err(MockError),
        PendingThenItem(ItemRow),
    }

    impl MockSource {
        fn sync(initial: RunFacts, opened: RunFacts, steps: Vec<Step>) -> Self {
            Self {
                initial,
                opened,
                steps: steps.into(),
                open_error: None,
            }
        }
    }

    struct MockCursor {
        steps: VecDeque<Step>,
        seen_pending: bool,
    }

    impl AsyncCursor for MockCursor {
        type Item = ItemRow;
        type Error = MockError;
        type NextFuture<'c>
            = MockNext<'c>
        where
            Self: 'c;

        fn next_item(&mut self) -> Self::NextFuture<'_> {
            MockNext { cursor: self }
        }
    }

    struct MockNext<'c> {
        cursor: &'c mut MockCursor,
    }

    impl Future for MockNext<'_> {
        type Output = Result<Option<ItemRow>, MockError>;

        fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
            match self.cursor.steps.front() {
                Some(Step::PendingThenItem(_)) if !self.cursor.seen_pending => {
                    self.cursor.seen_pending = true;
                    Poll::Pending
                }
                _ => Poll::Ready(match self.cursor.steps.pop_front() {
                    Some(Step::Item(row)) | Some(Step::PendingThenItem(row)) => Ok(Some(row)),
                    Some(Step::Err(err)) => Err(err),
                    None => Ok(None),
                }),
            }
        }
    }

    impl LinqSource for MockSource {
        type Entity = ItemRow;
        type Family = crate::exec::SyncAdapter;
    }

    impl RowSource<ItemRow, WholeRow> for MockSource {
        type Item = ItemRow;
        type Error = MockError;
        type Cursor<'a> = MockCursor;
        type OpenFuture<'a> = Ready<Result<(RunFacts, Self::Cursor<'a>), Self::Error>>;

        fn initial_facts(&self, _plan: &LogicalPlan<Self::Entity>) -> RunFacts {
            self.initial
        }

        fn open_rows<'a>(self, _plan: Plan<Self::Entity, ItemRow, WholeRow>) -> Self::OpenFuture<'a> {
            if let Some(err) = self.open_error {
                ready(Err(err))
            } else {
                ready(Ok((
                    self.opened,
                    MockCursor {
                        steps: self.steps,
                        seen_pending: false,
                    },
                )))
            }
        }
    }

    impl SyncRowSource<ItemRow, WholeRow> for MockSource {
        fn open_rows_sync<'a>(
            self,
            _plan: Plan<Self::Entity, ItemRow, WholeRow>,
        ) -> Result<(RunFacts, Self::Cursor<'a>), Self::Error> {
            if let Some(err) = self.open_error {
                Err(err)
            } else {
                Ok((
                    self.opened,
                    MockCursor {
                        steps: self.steps,
                        seen_pending: false,
                    },
                ))
            }
        }

        fn next_row_sync<'a>(
            cursor: &mut Self::Cursor<'a>,
        ) -> Result<Option<Self::Item>, Self::Error>
        where
            Self: 'a,
            ItemRow: 'a,
            WholeRow: 'a,
        {
            match cursor.steps.pop_front() {
                Some(Step::Item(row)) | Some(Step::PendingThenItem(row)) => Ok(Some(row)),
                Some(Step::Err(err)) => Err(err),
                None => Ok(None),
            }
        }
    }

    fn noop_waker() -> Waker {
        fn clone(_: *const ()) -> RawWaker {
            RawWaker::new(std::ptr::null(), &VTABLE)
        }
        fn noop(_: *const ()) {}
        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
        unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
    }

    fn poll_once<F: Future>(fut: Pin<&mut F>) -> Poll<F::Output> {
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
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
    fn variable_pulls_zero_size_partial_discard_and_empty_percent() {
        let source = MockSource::sync(
            RunFacts::output(3),
            RunFacts::output(3),
            vec![
                Step::Item(ItemRow { id: 1 }),
                Step::Item(ItemRow { id: 2 }),
                Step::Item(ItemRow { id: 3 }),
            ],
        );
        let mut rows = Rows::new(source, Plan::new());
        assert_eq!(rows.position(), 0);
        assert_eq!(rows.total(), Some(3));
        assert_eq!(rows.percent(), Some(0));

        assert_eq!(rows.pull_sync(0), Err(PageError::ZeroSize));
        assert!(!rows.is_closed());

        assert_eq!(
            rows.pull_sync(2),
            Ok(Some(vec![ItemRow { id: 1 }, ItemRow { id: 2 }]))
        );
        assert_eq!(rows.position(), 2);
        assert_eq!(rows.percent(), Some(66));

        assert_eq!(rows.pull_sync(0), Err(PageError::ZeroSize));
        assert!(!rows.is_closed());

        assert_eq!(rows.pull_sync(5), Ok(Some(vec![ItemRow { id: 3 }])));
        assert_eq!(rows.position(), 3);
        assert_eq!(rows.percent(), Some(100));
        assert!(rows.report().is_some());
        assert_eq!(rows.pull_sync(2), Ok(None));

        // Partial page failure discards the partial batch and closes the cursor.
        let failing = MockSource::sync(
            RunFacts::output(2),
            RunFacts::output(2),
            vec![
                Step::Item(ItemRow { id: 10 }),
                Step::Err(MockError("boom")),
            ],
        );
        let mut failing_rows = Rows::new(failing, Plan::new());
        assert_eq!(
            failing_rows.pull_sync(2),
            Err(PageError::Source(MockError("boom")))
        );
        assert!(failing_rows.is_closed());
        assert_eq!(failing_rows.position(), 0);
        assert_eq!(failing_rows.percent(), Some(0));
        assert_eq!(failing_rows.pull_sync(1), Err(PageError::Closed));
        assert_eq!(failing_rows.next_sync(), Err(PageError::Closed));
        assert_eq!(block_on_ready(failing_rows.next()), Err(PageError::Closed));
        assert!(matches!(
            failing_rows.try_for_each_sync(|_| Ok::<_, MockError>(())),
            Err(PageError::Closed)
        ));

        // Exact empty run moves from 0% to 100% upon exhaustion.
        let empty = MockSource::sync(RunFacts::output(0), RunFacts::output(0), vec![]);
        let mut empty_rows = Rows::new(empty, Plan::new());
        assert_eq!(empty_rows.percent(), Some(0));
        assert!(!empty_rows.progress().is_finished());
        assert_eq!(empty_rows.pull_sync(2), Ok(None));
        assert!(empty_rows.progress().is_finished());
        assert_eq!(empty_rows.percent(), Some(100));
    }

    #[test]
    fn monitor_lifecycle_tracks_start_item_finish_error_and_cancel() {
        let events = Arc::new(Mutex::new(Vec::<String>::new()));

        let make_monitor = |log: Arc<Mutex<Vec<String>>>| {
            Monitor::<ItemRow>::new()
                .on_start({
                    let log = log.clone();
                    move |facts| log.lock().unwrap().push(format!("start:{:?}", facts.output_total))
                })
                .on_item({
                    let log = log.clone();
                    move |item, p| log.lock().unwrap().push(format!("item:{}:{}", item.id, p.yielded))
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
                    move |err, p| log.lock().unwrap().push(format!("error:{err}:{}", p.yielded))
                })
                .on_cancel({
                    let log = log;
                    move |p| log.lock().unwrap().push(format!("cancel:{}", p.yielded))
                })
        };

        // 1. Clean completion via Pages.
        let ok_source = MockSource::sync(
            RunFacts::output(2),
            RunFacts::output(2),
            vec![
                Step::Item(ItemRow { id: 1 }),
                Step::Item(ItemRow { id: 2 }),
            ],
        );
        let mut pages = Rows::new(ok_source, Plan::new())
            .monitor(make_monitor(events.clone()))
            .pages(2);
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
        let err_source = MockSource::sync(
            RunFacts::unknown(),
            RunFacts::unknown(),
            vec![Step::Item(ItemRow { id: 7 }), Step::Err(MockError("disk"))],
        );
        let mut err_rows = Rows::new(err_source, Plan::new()).monitor(make_monitor(events.clone()));
        assert_eq!(err_rows.next_sync(), Ok(Some(ItemRow { id: 7 })));
        assert_eq!(
            err_rows.next_sync(),
            Err(PageError::Source(MockError("disk")))
        );
        assert!(err_rows.is_closed());
        assert_eq!(
            *events.lock().unwrap(),
            vec!["start:None", "item:7:1", "error:disk:1"]
        );

        // 3. A pending page owns its buffered rows until delivery or traversal drop.
        events.lock().unwrap().clear();
        let cancel_source = MockSource::sync(
            RunFacts::output(2),
            RunFacts::output(2),
            vec![
                Step::Item(ItemRow { id: 11 }),
                Step::PendingThenItem(ItemRow { id: 12 }),
            ],
        );
        let mut cancel_rows =
            Rows::new(cancel_source, Plan::new()).monitor(make_monitor(events.clone()));
        {
            let fut = cancel_rows.pull(2);
            let mut pinned = Box::pin(fut);
            assert!(matches!(poll_once(pinned.as_mut()), Poll::Pending));
        }
        assert!(!cancel_rows.is_closed());
        assert_eq!(cancel_rows.position(), 0);
        assert_eq!(cancel_rows.next_sync(), Ok(Some(ItemRow { id: 11 })));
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

        let sync_source = MockSource::sync(
            RunFacts::output(2),
            RunFacts::output(2),
            vec![
                Step::Item(ItemRow { id: 1 }),
                Step::Item(ItemRow { id: 2 }),
            ],
        );
        let mut collected = Vec::new();
        let report = Rows::new(sync_source, Plan::new())
            .try_for_each_sync::<MockError, _>(|row| {
                collected.push(row.id);
                Ok(())
            })
            .unwrap();
        assert_eq!(collected, vec![1, 2]);
        assert_eq!(report.progress.yielded, 2);

        let async_source = MockSource::sync(
            RunFacts::output(2),
            RunFacts::output(2),
            vec![
                Step::Item(ItemRow { id: 3 }),
                Step::Item(ItemRow { id: 4 }),
            ],
        );
        let mut async_collected = Vec::new();
        let async_report = block_on_ready(
            Rows::new(async_source, Plan::new()).try_for_each::<MockError, _>(async |row| {
                async_collected.push(row.id);
                Ok(())
            }),
        )
        .unwrap();
        assert_eq!(async_collected, vec![3, 4]);
        assert_eq!(async_report.progress.yielded, 2);
    }
}
