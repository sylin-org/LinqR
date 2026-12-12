//! One-pass plans use the feed executor. Only a finite sort or group needs
//! a buffered population. All these terminals operate on the same traversal.
use super::{Entries, FileEntry, Input};
use linqr::cardinality::{Cardinality, CardinalitySource};
use linqr::group::AggregateSource;
use linqr::ir::{AggregateOp, LogicalPlan, LogicalStage, Plan};
use linqr::paging::{AsyncPager, AsyncRows, OpenRows, PagingSource};
use linqr::query::{AsyncExecutor, Fetch, Terminals};
use linqr::watch::{Progress, RunFacts, WatchSource, Watcher};
use linqr::{BoxFuture, EvalError, FromRow, LinqSource};
use linqr_storage::{eval_fused_projected, lower_to_physical, ProjectionShape, TerminalDemand};
use linqr_stream::{Feed, FeedError, FeedRows};

type Result<T> = std::result::Result<T, FeedError>;
type Task<T> = BoxFuture<'static, Result<T>>;
type Selection = LogicalPlan<FileEntry>;

fn buffered(plan: &Selection) -> bool {
    plan.stages()
        .iter()
        .any(|s| matches!(s, LogicalStage::Sort(_) | LogicalStage::Group(_)))
}

impl Entries {
    fn feed(self) -> Feed<Input<FileEntry>> {
        Feed::new(Input::scan(self))
    }

    async fn inventory(self) -> Result<Vec<FileEntry>> {
        self.feed().all().await
    }
}

impl AsyncExecutor for Entries {
    type Error = FeedError;
    type FetchFuture<Out: FromRow> = Task<Vec<Out>>;
    fn fetch_async<Out: FromRow>(self, plan: Selection, fetch: Fetch) -> Task<Vec<Out>> {
        if let Err(error) = plan.validate() {
            return Box::pin(async move { Err(FeedError::Evaluation(error)) });
        }
        if !buffered(&plan) {
            return Box::pin(self.feed().fetch_async(plan, fetch));
        }
        Box::pin(async move {
            let rows = self.inventory().await?;
            let shape = if plan.projections().is_empty() {
                ProjectionShape::AllEntityColumns
            } else {
                ProjectionShape::Exprs(plan.projections().to_vec())
            };
            let demand = match fetch {
                Fetch::First => TerminalDemand::First(shape),
                Fetch::All => TerminalDemand::Rows(shape),
            };
            let (template, params) =
                lower_to_physical(None, &plan, demand).map_err(FeedError::Evaluation)?;
            let selected = eval_fused_projected(&template, &params, &rows)?;
            selected
                .into_iter()
                .map(|row| {
                    Out::try_from_row(&mut row.into_iter())
                        .map_err(|e| FeedError::Evaluation(EvalError::from(e)))
                })
                .collect()
        })
    }
}
impl Terminals for Entries {
    type Count = Task<usize>;
    type Exists = Task<bool>;
    fn run_count(self, plan: Selection) -> Self::Count {
        if let Err(error) = plan.validate() {
            return Box::pin(async move { Err(FeedError::Evaluation(error)) });
        }
        if buffered(&plan) {
            Box::pin(async move { Ok(self.inventory().await?.run_count(plan)?) })
        } else {
            Box::pin(self.feed().run_count(plan))
        }
    }
    fn run_exists(self, plan: Selection) -> Self::Exists {
        self.run_cardinality(plan, Cardinality::AtLeast(1))
    }
}
impl CardinalitySource for Entries {
    type Decision = Task<bool>;
    fn run_cardinality(self, plan: Selection, q: Cardinality) -> Self::Decision {
        if let Err(error) = plan.validate() {
            return Box::pin(async move { Err(FeedError::Evaluation(error)) });
        }
        if buffered(&plan) {
            Box::pin(async move { Ok(self.inventory().await?.run_cardinality(plan, q)?) })
        } else {
            Box::pin(self.feed().run_cardinality(plan, q))
        }
    }
}
impl AggregateSource for Entries {
    type AggregateResult<Out: FromRow> = Task<Out>;
    fn run_aggregate<Out: FromRow>(self, plan: Selection, ops: Vec<AggregateOp>) -> Task<Out> {
        if let Err(error) = plan.validate() {
            return Box::pin(async move { Err(FeedError::Evaluation(error)) });
        }
        if buffered(&plan) {
            Box::pin(async move { Ok(self.inventory().await?.run_aggregate(plan, ops)?) })
        } else {
            Box::pin(self.feed().run_aggregate(plan, ops))
        }
    }
}

impl<Out: FromRow + Send, M: Send> WatchSource<Out, M> for Entries {
    type Item = Out;
    type Error = FeedError;
    type Run<'a>
        = BoxFuture<'a, Result<Progress>>
    where
        M: 'a;
    fn run_watch<'a>(
        self,
        plan: Plan<FileEntry, Out, M>,
        watcher: Watcher<'a, Out>,
    ) -> Self::Run<'a>
    where
        Self: 'a,
        Out: 'a,
        M: 'a,
    {
        if let Err(error) = plan.validate() {
            return Box::pin(async move { Err(FeedError::Evaluation(error)) });
        }
        if !buffered(&plan) {
            return Box::pin(self.feed().run_watch(plan, watcher));
        }
        Box::pin(async move {
            let rows = self
                .fetch_async::<Out>(LogicalPlan::clone(&plan), Fetch::All)
                .await?;
            let mut observer = watcher.begin(RunFacts::output(rows.len() as u64));
            for row in rows {
                observer.emit(row);
            }
            Ok(observer.finish())
        })
    }
}

pub enum Cursor<Out, M> {
    Scan(FeedRows<Input<FileEntry>, Out, M>),
    Buffered(std::vec::IntoIter<Out>),
}
impl<Out: FromRow + Send, M: Send> AsyncRows for Cursor<Out, M> {
    type Row = Out;
    type Error = FeedError;
    async fn next(&mut self) -> Result<Option<Out>> {
        match self {
            Self::Scan(rows) => rows.next().await,
            Self::Buffered(rows) => Ok(rows.next()),
        }
    }
}

impl<Out: FromRow + Send, M: Send> PagingSource<Out, M> for Entries {
    type Pager<'a>
        = AsyncPager<OpenRows<'a, Cursor<Out, M>, FeedError>, Cursor<Out, M>>
    where
        M: 'a;
    fn open_pager<'a>(self, plan: Plan<FileEntry, Out, M>) -> Self::Pager<'a>
    where
        Self: 'a,
        Out: 'a,
        M: 'a,
    {
        AsyncPager::new(Box::pin(async move {
            plan.validate()
                .map_err(|error| FeedError::Evaluation(error))?;
            if buffered(&plan) {
                let rows = self
                    .fetch_async::<Out>(LogicalPlan::clone(&plan), Fetch::All)
                    .await?;
                Ok((
                    RunFacts::output(rows.len() as u64),
                    Cursor::Buffered(rows.into_iter()),
                ))
            } else {
                Ok((
                    RunFacts::stream(),
                    Cursor::Scan(FeedRows::new(Input::scan(self), plan)?),
                ))
            }
        }))
    }
}
