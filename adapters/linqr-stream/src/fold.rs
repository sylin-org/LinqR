//! One source-order driver for final answers and incremental answers.
use super::*;
use linqr::group::MeasureFold;
use linqr::question::{Exists, NotExists, RowCount};

pub type FeedDecision<S> = FeedFold<S, Tally<Cardinality>>;
pub type FeedCount<S> = FeedFold<S, Tally<()>>;
pub type FeedNotExists<S> = FeedFold<S, Tally<NotExists>>;
pub type FeedAggregate<S, O> = FeedFold<S, MeasureFold<Question<<S as RowStream>::Item, Measures<O>>>>;

pub trait Reduction<T: Queryable> {
    type Value;
    fn decisive(&self) -> bool {
        false
    }
    fn push(&mut self, stages: &mut StreamingStages<T>, row: &T) -> Result<bool, EvalError>;
    fn answer(&self) -> Result<Self::Value, FeedError>;
}

pub struct Tally<Q> {
    question: Q,
    selected: usize,
}

impl<Q> Tally<Q> {
    pub(super) fn new(question: Q) -> Self {
        Self {
            question,
            selected: 0,
        }
    }
}

pub trait CountAnswer: Copy {
    type Value;
    fn bound(self) -> usize;
    fn finish(self, n: usize) -> Self::Value;
}

impl CountAnswer for () {
    type Value = usize;
    fn bound(self) -> usize {
        usize::MAX
    }
    fn finish(self, n: usize) -> usize {
        n
    }
}

impl CountAnswer for Cardinality {
    type Value = bool;
    fn bound(self) -> usize {
        self.bound()
    }
    fn finish(self, n: usize) -> bool {
        self.finish(n)
    }
}

impl CountAnswer for NotExists {
    type Value = bool;
    fn bound(self) -> usize {
        1
    }
    fn finish(self, n: usize) -> bool {
        n == 0
    }
}

impl<T: Queryable, Q: CountAnswer> Reduction<T> for Tally<Q> {
    type Value = Q::Value;
    fn decisive(&self) -> bool {
        self.selected >= self.question.bound()
    }
    fn push(&mut self, stages: &mut StreamingStages<T>, row: &T) -> Result<bool, EvalError> {
        let selected = stages.accept_for_count(row)?;
        self.selected += usize::from(selected);
        Ok(selected)
    }
    fn answer(&self) -> Result<Self::Value, FeedError> {
        Ok(self.question.finish(self.selected))
    }
}

impl<T: Queryable, O: FromRow> Reduction<T> for MeasureFold<Question<T, Measures<O>>> {
    type Value = O;

    fn push(&mut self, stages: &mut StreamingStages<T>, row: &T) -> Result<bool, EvalError> {
        if !stages.accept(row)? {
            return Ok(false);
        }
        self.push_row(row)?;
        Ok(true)
    }

    fn answer(&self) -> Result<O, FeedError> {
        Ok(self.snapshot()?)
    }
}

/// A future yields the final answer. A stream offers prefixes and the final answer
/// to the same transition detector, including the empty result.
pub struct FeedFold<S: RowStream, R>
where
    S::Item: Queryable,
{
    stream: Option<Pin<Box<S>>>,
    stages: Result<Option<StreamingStages<S::Item>>, FeedError>,
    reducer: R,
    opened: bool,
    yielded: bool,
}

enum Advance {
    Selected,
    Last,
    Exhausted,
}

impl<S: RowStream, R: Reduction<S::Item>> FeedFold<S, R>
where
    S::Item: Queryable,
{
    pub(super) fn start(stream: S, plan: LogicalPlan<S::Item>, reducer: R) -> Self {
        let stages = if reducer.decisive() {
            plan.validate().map(|()| None).map_err(FeedError::from)
        } else {
            prepare_stages(plan).map(Some)
        };
        Self {
            stream: Some(Box::pin(stream)),
            stages,
            reducer,
            opened: false,
            yielded: false,
        }
    }

    fn advance(&mut self, cx: &mut Context<'_>, running: bool) -> Poll<Result<Advance, FeedError>> {
        let Some(stages) = self.stages.as_mut().map_err(|e| e.clone())? else {
            return Poll::Ready(Ok(Advance::Exhausted));
        };
        if stages.is_done() {
            return Poll::Ready(Ok(Advance::Exhausted));
        }
        let stream = self.stream.as_mut().expect("polled after completion");
        if !self.opened {
            match std::task::ready!(stream.as_mut().poll_open(cx)) {
                Ok(()) => self.opened = true,
                Err(err) => return Poll::Ready(Err(err)),
            }
        }
        for _ in 0..ROWS_PER_POLL {
            if stages.is_done() {
                return Poll::Ready(Ok(Advance::Exhausted));
            }
            let Some(row) = std::task::ready!(stream.as_mut().poll_row(cx))? else {
                return Poll::Ready(Ok(Advance::Exhausted));
            };
            if self.reducer.push(stages, &row)? {
                let done = self.reducer.decisive() || stages.is_done();
                if done {
                    return Poll::Ready(Ok(Advance::Last));
                }
                if running {
                    return Poll::Ready(Ok(Advance::Selected));
                }
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

impl<S: RowStream, R: Reduction<S::Item> + Unpin> Future for FeedFold<S, R>
where
    S::Item: Queryable,
{
    type Output = Result<R::Value, FeedError>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let result = std::task::ready!(this.advance(cx, false));
        this.stream = None;
        Poll::Ready(result.and_then(|_| this.reducer.answer()))
    }
}

impl<S: RowStream, R: Reduction<S::Item> + Unpin> Stream for FeedFold<S, R>
where
    S::Item: Queryable,
{
    type Item = Result<R::Value, FeedError>;
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.stream.is_none() {
            return Poll::Ready(None);
        }
        let result = std::task::ready!(this.advance(cx, true));
        if !matches!(result, Ok(Advance::Selected)) {
            this.stream = None;
        }
        if this.yielded && matches!(result, Ok(Advance::Exhausted)) {
            return Poll::Ready(None);
        }
        this.yielded = true;
        let answer = result.and_then(|_| this.reducer.answer());
        if answer.is_err() {
            this.stream = None;
        }
        Poll::Ready(Some(answer))
    }
}

/// A [`Question`] terminal capable of emitting rolling incremental answers as rows arrive on a [`Feed`].
pub trait RollingQuestion<T: Queryable>: Sized {
    type Value;
    type Reducer: Reduction<T, Value = Self::Value> + Unpin;

    #[doc(hidden)]
    fn reducer(question: Question<T, Self>) -> Self::Reducer;
}

// Only selection needs the scope. The reducer keeps its original question
// and uses the same expression IDs for final and incremental answers.
pub(super) fn start_question<S, K>(
    stream: S,
    scope: Option<&Filter<S::Item>>,
    question: Question<S::Item, K>,
) -> FeedFold<S, K::Reducer>
where
    S: RowStream,
    S::Item: Queryable,
    K: RollingQuestion<S::Item>,
{
    let selection = match scope {
        Some(scope) => prepend_scope_logical(scope, question.plan()),
        None => question.plan().clone(),
    };
    FeedFold::start(stream, selection, K::reducer(question))
}

impl<T: Queryable> RollingQuestion<T> for RowCount {
    type Value = usize;
    type Reducer = Tally<()>;
    fn reducer(_: Question<T, Self>) -> Self::Reducer {
        Tally::new(())
    }
}

impl<T: Queryable> RollingQuestion<T> for Exists {
    type Value = bool;
    type Reducer = Tally<Cardinality>;
    fn reducer(_: Question<T, Self>) -> Self::Reducer {
        Tally::new(Cardinality::AtLeast(1))
    }
}

impl<T: Queryable> RollingQuestion<T> for NotExists {
    type Value = bool;
    type Reducer = Tally<NotExists>;
    fn reducer(_: Question<T, Self>) -> Self::Reducer {
        Tally::new(NotExists)
    }
}

impl<T: Queryable> RollingQuestion<T> for Cardinality {
    type Value = bool;
    type Reducer = Tally<Cardinality>;
    fn reducer(question: Question<T, Self>) -> Self::Reducer {
        Tally::new(*question.terminal())
    }
}

impl<T: Queryable, Out: FromRow> RollingQuestion<T> for Measures<Out> {
    type Value = Out;
    type Reducer = MeasureFold<Question<T, Self>>;
    fn reducer(question: Question<T, Self>) -> Self::Reducer {
        MeasureFold::new(question)
    }
}
