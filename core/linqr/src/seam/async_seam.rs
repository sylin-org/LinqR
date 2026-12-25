use super::*;

struct SemiAsyncChunkStream<'a, T: Queryable> {
    left_stream: Box<dyn AsyncChunkStream + 'a>,
    right_leaf: SeamAsyncBackend<'a>,
    left_width: usize,
    left_needed: Vec<FieldId>,
    caller_needed: Vec<FieldId>,
    step: JoinStep,
    presence: bool,
    post_plan: LogicalPlan<T>,
    selection: RowSelection<ExprId>,
}

impl<'a, T: Queryable + 'a> AsyncChunkStream for SemiAsyncChunkStream<'a, T> {
    fn next_chunk<'c>(&'c mut self) -> BoxFuture<'c, Result<Option<Vec<ScalarRow>>, SeamError>> {
        if self.selection.exhausted() {
            return Box::pin(ready(Ok(None)));
        }
        Box::pin(async move {
            loop {
                let Some(left_chunk) = self.left_stream.next_chunk().await? else {
                    return Ok(None);
                };
                let left_rows = expand_rows(left_chunk, &self.left_needed, self.left_width);
                let right_rows = self.step.fetch_async(&self.right_leaf, &left_rows).await?;
                let kept = self.step.retain(left_rows, &right_rows, self.presence)?;
                let selected = self.selection.apply_joined(&self.post_plan, kept)?;
                if !selected.is_empty() {
                    return Ok(Some(
                        selected
                            .into_iter()
                            .map(|r| shrink_expanded_row(r, &self.caller_needed))
                            .collect(),
                    ));
                }
                if self.selection.exhausted() {
                    return Ok(None);
                }
            }
        })
    }
}

impl<'a, S> RelationshipBackend<S> for SeamAsyncBackend<'a>
where
    S: JoinSource<Backend = Self>,
    S::Entity: 'a,
{
    type Filtered = AsyncSeam<'a, S::Entity>;

    fn related(
        left: S,
        plan: LogicalPlan<S::Entity>,
        right: Self,
        on: Result<JoinExpression, EvalError>,
        presence: bool,
    ) -> Self::Filtered {
        let left_leaf = left.join_leaf(plan);
        AsyncSeam {
            build: Arc::new(move |post_plan: LogicalPlan<S::Entity>| {
                let left_leaf = left_leaf.clone();
                let right_leaf = right.clone();
                let on_res = on.clone();
                let limit = left_leaf.limit.min(right_leaf.limit);
                let has_skip_or_take = left_leaf.has_skip_or_take || post_plan.has_window();

                let fetch_left = left_leaf.clone();
                let fetch_right = right_leaf.clone();
                let fetch_on = on_res.clone();
                let fetch_post = post_plan.clone();
                let fetch: AsyncLeafFn<'a> =
                    Arc::new(move |caller_needed, caller_pushdown, budget| {
                        let left_leaf = fetch_left.clone();
                        let right_leaf = fetch_right.clone();
                        let on_res = fetch_on.clone();
                        let post_plan = fetch_post.clone();
                        Box::pin(async move {
                            let on_expr = match &on_res {
                                Ok(expr) => expr,
                                Err(err) => return Err(SeamError::Eval(err.clone())),
                            };
                            post_plan.validate()?;
                            let (left_needed, step) = JoinStep::semi(
                                on_expr,
                                left_leaf.width,
                                right_leaf.width,
                                &caller_needed,
                                &post_plan,
                                budget.clone(),
                            );
                            let left_pruned =
                                (left_leaf.fetch)(left_needed.clone(), caller_pushdown, budget)
                                    .await?;
                            if left_pruned.is_empty() {
                                return Ok(Vec::new());
                            }
                            let left_rows = expand_rows(left_pruned, &left_needed, left_leaf.width);
                            let right_rows = step.fetch_async(&right_leaf, &left_rows).await?;
                            let filtered_left = step.retain(left_rows, &right_rows, presence)?;
                            let (_, post_rows) =
                                eval_scalar_stages(&post_plan, filtered_left, Fetch::All)?;
                            Ok(post_rows
                                .into_iter()
                                .map(|r| shrink_expanded_row(r, &caller_needed))
                                .collect())
                        })
                    });

                let stream_left = left_leaf;
                let stream_right = right_leaf;
                let stream_on = on_res;
                let stream_post = post_plan;
                let fallback_fetch = Arc::clone(&fetch);
                let stream: AsyncStreamFn<'a> = Arc::new(move |caller_needed, budget| {
                    let left_leaf = stream_left.clone();
                    let right_leaf = stream_right.clone();
                    let on_res = stream_on.clone();
                    let post_plan = stream_post.clone();
                    let fallback = Arc::clone(&fallback_fetch);
                    Box::pin(async move {
                        if post_plan.stages().iter().any(LogicalStage::is_barrier) {
                            let rows = (fallback)(caller_needed, None, budget).await?;
                            let out: Box<dyn AsyncChunkStream + 'a> =
                                Box::new(VecChunkStream { rows: rows.into() });
                            return Ok(out);
                        }
                        let on_expr = match on_res {
                            Ok(expr) => expr,
                            Err(err) => return Err(SeamError::Eval(err)),
                        };
                        post_plan.validate()?;
                        let (left_needed, step) = JoinStep::semi(
                            &on_expr,
                            left_leaf.width,
                            right_leaf.width,
                            &caller_needed,
                            &post_plan,
                            budget.clone(),
                        );
                        let left_stream = (left_leaf.stream)(left_needed.clone(), budget).await?;
                        let selection = RowSelection::for_stages(post_plan.stages());
                        let out: Box<dyn AsyncChunkStream + 'a> = Box::new(SemiAsyncChunkStream {
                            left_stream,
                            left_width: left_leaf.width,
                            right_leaf,
                            left_needed,
                            caller_needed,
                            step,
                            presence,
                            post_plan,
                            selection,
                        });
                        Ok(out)
                    })
                });

                SeamAsyncBackend {
                    width: S::Entity::LEAVES,
                    limit,
                    has_skip_or_take,
                    fetch,
                    stream,
                }
            }),
            _entity: PhantomData,
        }
    }
}

fn eval_tree_async_checked<'a, 'b: 'a>(
    tree: JoinTree<SeamAsyncBackend<'b>>,
    root_needed: &'a Demand,
) -> BoxFuture<'a, Result<Vec<Vec<Scalar>>, SeamError>> {
    Box::pin(async move {
        let is_left_join = matches!(tree, JoinTree::Left { .. });
        match tree {
            JoinTree::Invalid(err) => Err(SeamError::Eval(err)),
            JoinTree::Source(leaf) => {
                let (needed, budget) = root_needed.leaf(leaf.width);
                let pruned = (leaf.fetch)(needed.clone(), None, budget).await?;
                Ok(expand_rows(pruned, &needed, leaf.width))
            }
            JoinTree::Filter(inner, expr) => {
                let rows = eval_tree_async_checked(*inner, root_needed).await?;
                Ok(filter_rows(rows, &expr)?)
            }
            JoinTree::Inner {
                left,
                right,
                on,
                left_width,
            }
            | JoinTree::Left {
                left,
                right,
                on,
                left_width,
                ..
            } => {
                let rows = eval_tree_async_checked(*left, root_needed).await?;
                if rows.is_empty() && !is_left_join {
                    return Ok(rows);
                }
                let step = root_needed.step(&on, left_width, right.width);
                let other = step.fetch_async(&right, &rows).await?;
                Ok(step.join(rows, &other, is_left_join)?)
            }
        }
    })
}

trait AsyncExpandedChunkStream: Send {
    fn next_expanded<'c>(
        &'c mut self,
    ) -> BoxFuture<'c, Result<Option<Vec<Vec<Scalar>>>, SeamError>>;
}

struct LeafExpandedAsyncStream<'a> {
    inner: Box<dyn AsyncChunkStream + 'a>,
    needed: Vec<FieldId>,
    width: usize,
}

impl<'a> AsyncExpandedChunkStream for LeafExpandedAsyncStream<'a> {
    fn next_expanded<'c>(
        &'c mut self,
    ) -> BoxFuture<'c, Result<Option<Vec<Vec<Scalar>>>, SeamError>> {
        Box::pin(async move {
            let Some(chunk) = self.inner.next_chunk().await? else {
                return Ok(None);
            };
            Ok(Some(expand_rows(chunk, &self.needed, self.width)))
        })
    }
}

struct FilterExpandedAsyncStream<'a> {
    inner: Box<dyn AsyncExpandedChunkStream + 'a>,
    expr: JoinExpression,
}

impl<'a> AsyncExpandedChunkStream for FilterExpandedAsyncStream<'a> {
    fn next_expanded<'c>(
        &'c mut self,
    ) -> BoxFuture<'c, Result<Option<Vec<Vec<Scalar>>>, SeamError>> {
        Box::pin(async move {
            loop {
                let Some(chunk) = self.inner.next_expanded().await? else {
                    return Ok(None);
                };
                let kept = filter_rows(chunk, &self.expr)?;
                if !kept.is_empty() {
                    return Ok(Some(kept));
                }
            }
        })
    }
}

struct JoinExpandedAsyncStream<'a> {
    left: Box<dyn AsyncExpandedChunkStream + 'a>,
    right: SeamAsyncBackend<'a>,
    step: JoinStep,
    is_left_join: bool,
    fixed: Option<Vec<Vec<Scalar>>>,
}

impl<'a> AsyncExpandedChunkStream for JoinExpandedAsyncStream<'a> {
    fn next_expanded<'c>(
        &'c mut self,
    ) -> BoxFuture<'c, Result<Option<Vec<Vec<Scalar>>>, SeamError>> {
        Box::pin(async move {
            loop {
                let Some(left_chunk) = self.left.next_expanded().await? else {
                    return Ok(None);
                };
                if left_chunk.is_empty() {
                    continue;
                }
                let mut batch = None;
                let slot =
                    self.step
                        .right_slot(self.right.has_skip_or_take, &mut self.fixed, &mut batch);
                let rows = match slot {
                    Some(rows) => rows,
                    None => slot.insert(self.step.fetch_async(&self.right, &left_chunk).await?),
                };
                let joined = self.step.join(left_chunk, rows, self.is_left_join)?;
                if !joined.is_empty() {
                    return Ok(Some(joined));
                }
            }
        })
    }
}

fn open_tree_stream_async<'a, 'b: 'a>(
    tree: JoinTree<SeamAsyncBackend<'b>>,
    root_needed: &'a Demand,
) -> BoxFuture<'a, Result<Box<dyn AsyncExpandedChunkStream + 'b>, SeamError>> {
    Box::pin(async move {
        let is_left_join = matches!(tree, JoinTree::Left { .. });
        match tree {
            JoinTree::Invalid(err) => Err(SeamError::Eval(err)),
            JoinTree::Source(leaf) => {
                let (needed, budget) = root_needed.leaf(leaf.width);
                let inner = (leaf.stream)(needed.clone(), budget).await?;
                let out: Box<dyn AsyncExpandedChunkStream + 'b> =
                    Box::new(LeafExpandedAsyncStream {
                        inner,
                        needed,
                        width: leaf.width,
                    });
                Ok(out)
            }
            JoinTree::Filter(inner, expr) => {
                let inner_stream = open_tree_stream_async(*inner, root_needed).await?;
                let out: Box<dyn AsyncExpandedChunkStream + 'b> =
                    Box::new(FilterExpandedAsyncStream {
                        inner: inner_stream,
                        expr,
                    });
                Ok(out)
            }
            JoinTree::Inner {
                left,
                right,
                on,
                left_width,
            }
            | JoinTree::Left {
                left,
                right,
                on,
                left_width,
                ..
            } => {
                let left_stream = open_tree_stream_async(*left, root_needed).await?;
                let step = root_needed.step(&on, left_width, right.width);
                let out: Box<dyn AsyncExpandedChunkStream + 'b> =
                    Box::new(JoinExpandedAsyncStream {
                        left: left_stream,
                        right,
                        step,
                        is_left_join,
                        fixed: None,
                    });
                Ok(out)
            }
        }
    })
}

struct AsyncSeamStreamDriver<'a, Shape: Queryable, Out> {
    stream: Box<dyn AsyncExpandedChunkStream + 'a>,
    plan: LogicalPlan<Shape>,
    selection: RowSelection<ExprId>,
    buffer: VecDeque<Out>,
}

type RefillFuture<'a, Shape, Out> = BoxFuture<
    'a,
    (
        Box<AsyncSeamStreamDriver<'a, Shape, Out>>,
        u64,
        Result<Option<Out>, SeamError>,
    ),
>;

type OpenSeamFuture<'a, Shape, Out> =
    BoxFuture<'a, Result<(RunFacts, AsyncSeamCursor<'a, Shape, Out>), SeamError>>;

enum AsyncSeamInner<'a, Shape: Queryable, Out> {
    Materialized {
        output_total: u64,
        items: VecDeque<Out>,
    },
    Idle(Box<AsyncSeamStreamDriver<'a, Shape, Out>>),
    Refilling(RefillFuture<'a, Shape, Out>),
    Closed,
}

#[doc(hidden)]
pub struct AsyncSeamCursor<'a, Shape: Queryable, Out> {
    inner: AsyncSeamInner<'a, Shape, Out>,
    seen_delta: u64,
}

impl<'a, Shape: Queryable + 'a, Out: FromRow + Send + 'a> AsyncCursor
    for AsyncSeamCursor<'a, Shape, Out>
{
    type Item = Out;
    type Error = SeamError;

    fn output_total(&self) -> Option<u64> {
        match &self.inner {
            AsyncSeamInner::Materialized { output_total, .. } => Some(*output_total),
            _ => None,
        }
    }

    fn take_seen_input(&mut self) -> u64 {
        std::mem::take(&mut self.seen_delta)
    }

    fn poll_next_item(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Self::Item>, Self::Error>> {
        let cursor = self;
        loop {
            match std::mem::replace(&mut cursor.inner, AsyncSeamInner::Closed) {
                AsyncSeamInner::Closed => return Poll::Ready(Ok(None)),
                AsyncSeamInner::Materialized {
                    output_total,
                    mut items,
                } => {
                    let next = items.pop_front();
                    if next.is_some() {
                        cursor.inner = AsyncSeamInner::Materialized {
                            output_total,
                            items,
                        };
                    }
                    return Poll::Ready(Ok(next));
                }
                AsyncSeamInner::Idle(mut driver) => {
                    if let Some(item) = driver.buffer.pop_front() {
                        cursor.inner = AsyncSeamInner::Idle(driver);
                        return Poll::Ready(Ok(Some(item)));
                    }
                    if driver.selection.exhausted() {
                        return Poll::Ready(Ok(None));
                    }
                    let fut: BoxFuture<'a, _> = Box::pin(async move {
                        let mut seen = 0u64;
                        loop {
                            if driver.selection.exhausted() {
                                return (driver, seen, Ok(None));
                            }
                            match driver.stream.next_expanded().await {
                                Ok(Some(chunk)) => {
                                    seen += chunk.len() as u64;
                                    if let Err(err) = driver.selection.decode_chunk(
                                        &driver.plan,
                                        chunk,
                                        &mut driver.buffer,
                                    ) {
                                        return (driver, seen, Err(err));
                                    }
                                    if let Some(first) = driver.buffer.pop_front() {
                                        return (driver, seen, Ok(Some(first)));
                                    }
                                }
                                Ok(None) => return (driver, seen, Ok(None)),
                                Err(err) => return (driver, seen, Err(err)),
                            }
                        }
                    });
                    cursor.inner = AsyncSeamInner::Refilling(fut);
                }
                AsyncSeamInner::Refilling(mut fut) => match fut.as_mut().poll(cx) {
                    Poll::Pending => {
                        cursor.inner = AsyncSeamInner::Refilling(fut);
                        return Poll::Pending;
                    }
                    Poll::Ready((driver, seen, res)) => {
                        cursor.seen_delta += seen;
                        match res {
                            Ok(Some(item)) => {
                                cursor.inner = AsyncSeamInner::Idle(driver);
                                return Poll::Ready(Ok(Some(item)));
                            }
                            Ok(None) => return Poll::Ready(Ok(None)),
                            Err(err) => return Poll::Ready(Err(err)),
                        }
                    }
                },
            }
        }
    }
}

pub(super) fn open_async_seam_cursor<'b, 'a, Shape: Queryable + 'a, Out: FromRow + Send + 'a>(
    tree: JoinTree<SeamAsyncBackend<'b>>,
    plan: LogicalPlan<Shape>,
) -> OpenSeamFuture<'a, Shape, Out>
where
    'b: 'a,
{
    Box::pin(async move {
        plan.validate()?;
        let needed = join_fields(&tree, &plan, true);

        if let Some(selection) = streaming(&plan) {
            if selection.exhausted() {
                return Ok((
                    RunFacts::output(0),
                    AsyncSeamCursor {
                        inner: AsyncSeamInner::Materialized {
                            output_total: 0,
                            items: VecDeque::new(),
                        },
                        seen_delta: 0,
                    },
                ));
            }
            let stream: Box<dyn AsyncExpandedChunkStream + 'b> =
                open_tree_stream_async(tree, &needed).await?;
            let stream: Box<dyn AsyncExpandedChunkStream + 'a> = stream;
            return Ok((
                RunFacts::unknown(),
                AsyncSeamCursor {
                    inner: AsyncSeamInner::Idle(Box::new(AsyncSeamStreamDriver {
                        stream,
                        plan,
                        selection,
                        buffer: VecDeque::new(),
                    })),
                    seen_delta: 0,
                },
            ));
        }

        let rows = eval_tree_async_checked(tree, &needed).await?;
        let decoded: Vec<Out> = decode_rows(&plan, rows, Fetch::All)?;
        let total = decoded.len() as u64;
        Ok((
            RunFacts::output(total),
            AsyncSeamCursor {
                inner: AsyncSeamInner::Materialized {
                    output_total: total,
                    items: decoded.into(),
                },
                seen_delta: 0,
            },
        ))
    })
}

impl<'a, Shape: Queryable> AsyncExecutor for JoinedSource<SeamAsyncBackend<'a>, Shape> {
    type Error = SeamError;
    type FetchFuture<Out: FromRow> = BoxFuture<'a, Result<Vec<Out>, SeamError>>;
    type CountFuture = BoxFuture<'a, Result<usize, SeamError>>;
    type AggregateFuture<Out: FromRow> = BoxFuture<'a, Result<Out, SeamError>>;

    fn fetch_async<Out: FromRow + Send>(
        self,
        plan: LogicalPlan<Shape>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        Box::pin(async move {
            if let Some(effective) = bounded_fetch(&plan, fetch) {
                let (_, mut cursor) =
                    open_async_seam_cursor::<Shape, Out>(self.into_tree(), effective).await?;
                let mut out = Vec::new();
                while let Some(item) = cursor.next_item().await? {
                    out.push(item);
                }
                return Ok(out);
            }
            let needed = join_fields(self.tree(), &plan, true);
            let rows = eval_tree_async_checked(self.into_tree(), &needed).await?;
            decode_rows(&plan, rows, fetch)
        })
    }

    fn count_async(self, plan: LogicalPlan<Shape>) -> Self::CountFuture {
        Box::pin(async move {
            plan.validate()?;
            let needed = join_fields(self.tree(), &plan, false);
            if let Some(mut selection) = bounded_count(&plan) {
                if selection.exhausted() {
                    return Ok(0);
                }
                let mut stream = open_tree_stream_async(self.into_tree(), &needed).await?;
                let mut count = 0;
                while !selection.exhausted() {
                    let Some(chunk) = stream.next_expanded().await? else {
                        break;
                    };
                    let rows = selection.apply_joined(&plan, chunk)?;
                    count += checked_count(&plan, None, &rows)?;
                }
                return Ok(count);
            }
            let rows = eval_tree_async_checked(self.into_tree(), &needed).await?;
            count_joined(&plan, rows)
        })
    }

    fn aggregate_async<Out: FromRow + Send>(
        self,
        question: Question<Shape, Measures<Out>>,
    ) -> Self::AggregateFuture<Out> {
        Box::pin(async move {
            let plan = question.plan();
            let needed = join_fields(self.tree(), plan, false);
            let rows = eval_tree_async_checked(self.into_tree(), &needed).await?;
            let (active_gen, final_rows) = eval_scalar_stages(plan, rows, Fetch::All)?;
            eval_aggregates_and_decode(plan, active_gen, final_rows)
        })
    }
}

impl<'a, T: Queryable + 'a> AsyncExecutor for AsyncSeam<'a, T> {
    type Error = SeamError;
    type FetchFuture<Out: FromRow> = BoxFuture<'a, Result<Vec<Out>, SeamError>>;
    type CountFuture = BoxFuture<'a, Result<usize, SeamError>>;
    type AggregateFuture<Out: FromRow> = BoxFuture<'a, Result<Out, SeamError>>;

    fn fetch_async<Out: FromRow + Send>(
        self,
        plan: LogicalPlan<T>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        JoinedSource::<SeamAsyncBackend<'a>, T>::new(JoinTree::Source(
            self.join_leaf(T::plan().into()),
        ))
        .fetch_async(plan, fetch)
    }

    fn count_async(self, plan: LogicalPlan<T>) -> Self::CountFuture {
        JoinedSource::<SeamAsyncBackend<'a>, T>::new(JoinTree::Source(
            self.join_leaf(T::plan().into()),
        ))
        .count_async(plan)
    }

    fn aggregate_async<Out: FromRow + Send>(
        self,
        question: Question<T, Measures<Out>>,
    ) -> Self::AggregateFuture<Out> {
        JoinedSource::<SeamAsyncBackend<'a>, T>::new(JoinTree::Source(
            self.join_leaf(T::plan().into()),
        ))
        .aggregate_async(question)
    }
}

impl<'a, T: Queryable + 'a> AsyncExecutor for &AsyncSeam<'a, T> {
    type Error = SeamError;
    type FetchFuture<Out: FromRow> = BoxFuture<'a, Result<Vec<Out>, SeamError>>;
    type CountFuture = BoxFuture<'a, Result<usize, SeamError>>;
    type AggregateFuture<Out: FromRow> = BoxFuture<'a, Result<Out, SeamError>>;

    fn fetch_async<Out: FromRow + Send>(
        self,
        plan: LogicalPlan<T>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        self.clone().fetch_async(plan, fetch)
    }

    fn count_async(self, plan: LogicalPlan<T>) -> Self::CountFuture {
        self.clone().count_async(plan)
    }

    fn aggregate_async<Out: FromRow + Send>(
        self,
        question: Question<T, Measures<Out>>,
    ) -> Self::AggregateFuture<Out> {
        self.clone().aggregate_async(question)
    }
}
