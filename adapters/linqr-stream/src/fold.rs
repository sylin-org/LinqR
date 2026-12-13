//! One source-order driver for final answers and incremental answers.
use super::*;
use linqr::question::{Exists, Measures as MeasuresOp, NotExists, RowCount};

pub type FeedDecision<S> = FeedFold<S, Tally<Cardinality>>;
pub type FeedCount<S> = FeedFold<S, Tally<()>>;
pub type FeedNotExists<S> = FeedFold<S, Tally<NotExists>>;
pub type FeedAggregate<S, O> = FeedFold<S, Measures<<S as RowStream>::Item, O>>;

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

pub struct Measures<T: Queryable, O> {
    plan: LogicalPlan<T>,
    ops: Vec<AggregateOp>,
    accs: Vec<AggregateAcc>,
    out: std::marker::PhantomData<fn() -> O>,
}

impl<T: Queryable, O> Measures<T, O> {
    pub(super) fn new(plan: LogicalPlan<T>, ops: Vec<AggregateOp>) -> Self {
        let accs = ops.iter().copied().map(AggregateAcc::from_op).collect();
        Self {
            plan,
            ops,
            accs,
            out: std::marker::PhantomData,
        }
    }
}

impl<T: Queryable, O: FromRow> Reduction<T> for Measures<T, O> {
    type Value = O;
    fn push(&mut self, stages: &mut StreamingStages<T>, row: &T) -> Result<bool, EvalError> {
        if !stages.accept(row)? {
            return Ok(false);
        }
        let arena = self.plan.arena();
        for (acc, op) in self.accs.iter_mut().zip(&self.ops) {
            let value = match op.expr() {
                None => Scalar::Null,
                Some(expr) => eval_expr(&arena.nodes, &arena.params, expr, row)?,
            };
            acc.step_scalar(value)?;
        }
        Ok(true)
    }
    fn answer(&self) -> Result<Self::Value, FeedError> {
        let values = self
            .accs
            .iter()
            .cloned()
            .map(AggregateAcc::finish)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(O::try_from_row(&mut values.into_iter()).map_err(EvalError::from)?)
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
pub trait RollingQuestion<T: Queryable> {
    type Value;
    type Rolling<S: RowStream<Item = T>>: Stream<Item = Result<Self::Value, FeedError>>;

    #[doc(hidden)]
    fn start_rolling<S: RowStream<Item = T>>(
        self,
        stream: S,
        scope: Option<&Filter<T>>,
        plan: LogicalPlan<T>,
    ) -> Self::Rolling<S>;
}

impl<T: Queryable> RollingQuestion<T> for RowCount {
    type Value = usize;
    type Rolling<S: RowStream<Item = T>> = FeedCount<S>;

    fn start_rolling<S: RowStream<Item = T>>(
        self,
        stream: S,
        scope: Option<&Filter<T>>,
        plan: LogicalPlan<T>,
    ) -> Self::Rolling<S> {
        let effective = match scope {
            Some(s) => prepend_scope_logical(s, &plan),
            None => plan,
        };
        FeedFold::start(stream, effective, Tally::new(()))
    }
}

impl<T: Queryable> RollingQuestion<T> for Exists {
    type Value = bool;
    type Rolling<S: RowStream<Item = T>> = FeedDecision<S>;

    fn start_rolling<S: RowStream<Item = T>>(
        self,
        stream: S,
        scope: Option<&Filter<T>>,
        plan: LogicalPlan<T>,
    ) -> Self::Rolling<S> {
        let effective = match scope {
            Some(s) => prepend_scope_logical(s, &plan),
            None => plan,
        };
        FeedFold::start(stream, effective, Tally::new(Cardinality::AtLeast(1)))
    }
}

impl<T: Queryable> RollingQuestion<T> for NotExists {
    type Value = bool;
    type Rolling<S: RowStream<Item = T>> = FeedNotExists<S>;

    fn start_rolling<S: RowStream<Item = T>>(
        self,
        stream: S,
        scope: Option<&Filter<T>>,
        plan: LogicalPlan<T>,
    ) -> Self::Rolling<S> {
        let effective = match scope {
            Some(s) => prepend_scope_logical(s, &plan),
            None => plan,
        };
        FeedFold::start(stream, effective, Tally::new(NotExists))
    }
}

impl<T: Queryable> RollingQuestion<T> for Cardinality {
    type Value = bool;
    type Rolling<S: RowStream<Item = T>> = FeedDecision<S>;

    fn start_rolling<S: RowStream<Item = T>>(
        self,
        stream: S,
        scope: Option<&Filter<T>>,
        plan: LogicalPlan<T>,
    ) -> Self::Rolling<S> {
        let effective = match scope {
            Some(s) => prepend_scope_logical(s, &plan),
            None => plan,
        };
        FeedFold::start(stream, effective, Tally::new(self))
    }
}

impl<T: Queryable, Out: FromRow> RollingQuestion<T> for MeasuresOp<Out> {
    type Value = Out;
    type Rolling<S: RowStream<Item = T>> = FeedAggregate<S, Out>;

    fn start_rolling<S: RowStream<Item = T>>(
        self,
        stream: S,
        scope: Option<&Filter<T>>,
        plan: LogicalPlan<T>,
    ) -> Self::Rolling<S> {
        let ops = self.into_ops();
        let (effective, ops) = match scope {
            Some(s) => prepend_scope_logical_ops(s, &plan, &ops),
            None => (plan, ops),
        };
        let measures = Measures::new(effective.clone(), ops);
        FeedFold::start(stream, effective, measures)
    }
}
