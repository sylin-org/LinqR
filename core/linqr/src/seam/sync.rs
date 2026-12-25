use super::*;

impl<'a, S> RelationshipBackend<S> for SeamSyncBackend<'a>
where
    S: JoinSource<Backend = Self>,
{
    type Filtered = Seam<'a, S::Entity>;

    fn related(
        left: S,
        plan: LogicalPlan<S::Entity>,
        right: Self,
        on: Result<JoinExpression, EvalError>,
        presence: bool,
    ) -> Self::Filtered {
        let left_leaf = left.join_leaf(plan);
        Seam {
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
                let fetch: SyncLeafFn<'a> =
                    Arc::new(move |caller_needed, caller_pushdown, budget| {
                        let on_expr = match &fetch_on {
                            Ok(expr) => expr,
                            Err(err) => return Err(SeamError::Eval(err.clone())),
                        };
                        fetch_post.validate()?;
                        let (left_needed, step) = JoinStep::semi(
                            on_expr,
                            fetch_left.width,
                            fetch_right.width,
                            caller_needed,
                            &fetch_post,
                            budget.clone(),
                        );
                        let left_pruned =
                            (fetch_left.fetch)(&left_needed, caller_pushdown, budget)?;
                        if left_pruned.is_empty() {
                            return Ok(Vec::new());
                        }
                        let left_rows = expand_rows(left_pruned, &left_needed, fetch_left.width);
                        let right_rows = step.fetch(&fetch_right, &left_rows)?;
                        let filtered_left = step.retain(left_rows, &right_rows, presence)?;
                        let (_, post_rows) =
                            eval_scalar_stages(&fetch_post, filtered_left, Fetch::All)?;
                        Ok(post_rows
                            .into_iter()
                            .map(|r| shrink_expanded_row(r, caller_needed))
                            .collect())
                    });

                let stream_left = left_leaf;
                let stream_right = right_leaf;
                let stream_on = on_res;
                let stream_post = post_plan;
                let fallback_fetch = Arc::clone(&fetch);
                let stream: SyncStreamFn<'a> = Arc::new(move |caller_needed, budget| {
                    let needed_vec = caller_needed.to_vec();
                    if stream_post.stages().iter().any(LogicalStage::is_barrier) {
                        let mut rows: VecDeque<ScalarRow> =
                            (fallback_fetch)(&needed_vec, None, budget)?.into();
                        return Ok(Box::new(move || {
                            if rows.is_empty() {
                                return Ok(None);
                            }
                            let n = rows.len().min(SEAM_IN_BATCH);
                            Ok(Some(rows.drain(..n).collect()))
                        }));
                    }
                    let on_expr = match &stream_on {
                        Ok(expr) => expr,
                        Err(err) => return Err(SeamError::Eval(err.clone())),
                    };
                    stream_post.validate()?;
                    let (left_needed, step) = JoinStep::semi(
                        on_expr,
                        stream_left.width,
                        stream_right.width,
                        &needed_vec,
                        &stream_post,
                        budget.clone(),
                    );
                    let mut left_pull = (stream_left.stream)(&left_needed, budget)?;
                    let right_leaf = stream_right.clone();
                    let left_width = stream_left.width;
                    let mut selection = RowSelection::for_stages(stream_post.stages());
                    let post_for_chunk = stream_post.clone();

                    Ok(Box::new(move || {
                        if selection.exhausted() {
                            return Ok(None);
                        }
                        loop {
                            let Some(left_chunk) = left_pull()? else {
                                return Ok(None);
                            };
                            let left_rows = expand_rows(left_chunk, &left_needed, left_width);
                            let right_rows = step.fetch(&right_leaf, &left_rows)?;
                            let kept = step.retain(left_rows, &right_rows, presence)?;
                            let selected = selection.apply_joined(&post_for_chunk, kept)?;
                            if !selected.is_empty() {
                                return Ok(Some(
                                    selected
                                        .into_iter()
                                        .map(|r| shrink_expanded_row(r, &needed_vec))
                                        .collect(),
                                ));
                            }
                            if selection.exhausted() {
                                return Ok(None);
                            }
                        }
                    }))
                });

                SeamSyncBackend {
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

fn eval_tree_sync(
    tree: &JoinTree<SeamSyncBackend<'_>>,
    root_needed: &Demand,
) -> Result<Vec<Vec<Scalar>>, SeamError> {
    match tree {
        JoinTree::Invalid(err) => Err(SeamError::Eval(err.clone())),
        JoinTree::Source(leaf) => {
            let (needed, budget) = root_needed.leaf(leaf.width);
            let pruned = (leaf.fetch)(&needed, None, budget)?;
            Ok(expand_rows(pruned, &needed, leaf.width))
        }
        JoinTree::Filter(inner, expr) => {
            Ok(filter_rows(eval_tree_sync(inner, root_needed)?, expr)?)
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
            let is_left_join = matches!(tree, JoinTree::Left { .. });
            let rows = eval_tree_sync(left, root_needed)?;
            if rows.is_empty() && !is_left_join {
                return Ok(rows);
            }
            let step = root_needed.step(on, *left_width, right.width);
            let other = step.fetch(right, &rows)?;
            Ok(step.join(rows, &other, is_left_join)?)
        }
    }
}

type SyncExpandedChunkPull<'a> =
    Box<dyn FnMut() -> Result<Option<Vec<Vec<Scalar>>>, SeamError> + 'a>;

fn open_tree_stream_sync<'a>(
    tree: &JoinTree<SeamSyncBackend<'a>>,
    root_needed: &Demand,
) -> Result<SyncExpandedChunkPull<'a>, SeamError> {
    match tree {
        JoinTree::Invalid(err) => Err(SeamError::Eval(err.clone())),
        JoinTree::Source(leaf) => {
            let (needed, budget) = root_needed.leaf(leaf.width);
            let width = leaf.width;
            let mut pull = (leaf.stream)(&needed, budget)?;
            Ok(Box::new(move || {
                let Some(chunk) = pull()? else {
                    return Ok(None);
                };
                Ok(Some(expand_rows(chunk, &needed, width)))
            }))
        }
        JoinTree::Filter(inner, expr) => {
            let mut inner_pull = open_tree_stream_sync(inner, root_needed)?;
            let expr = expr.clone();
            Ok(Box::new(move || {
                loop {
                    let Some(chunk) = inner_pull()? else {
                        return Ok(None);
                    };
                    let kept = filter_rows(chunk, &expr)?;
                    if !kept.is_empty() {
                        return Ok(Some(kept));
                    }
                }
            }))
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
            let is_left_join = matches!(tree, JoinTree::Left { .. });
            let mut left_pull = open_tree_stream_sync(left, root_needed)?;
            let right = right.clone();
            let step = root_needed.step(on, *left_width, right.width);
            let mut fixed = None;
            Ok(Box::new(move || {
                loop {
                    let Some(left_chunk) = left_pull()? else {
                        return Ok(None);
                    };
                    if left_chunk.is_empty() {
                        continue;
                    }
                    let mut batch = None;
                    let slot = step.right_slot(right.has_skip_or_take, &mut fixed, &mut batch);
                    let rows = match slot {
                        Some(rows) => rows,
                        None => slot.insert(step.fetch(&right, &left_chunk)?),
                    };
                    let joined = step.join(left_chunk, rows, is_left_join)?;
                    if !joined.is_empty() {
                        return Ok(Some(joined));
                    }
                }
            }))
        }
    }
}

enum SyncSeamMode<'a, Shape: Queryable, Out> {
    Materialized {
        output_total: u64,
        items: VecDeque<Out>,
    },
    Stream {
        pull: SyncExpandedChunkPull<'a>,
        plan: LogicalPlan<Shape>,
        selection: RowSelection<ExprId>,
        buffer: VecDeque<Out>,
        seen_delta: u64,
    },
    Closed,
}

#[doc(hidden)]
pub struct SyncSeamCursor<'a, Shape: Queryable, Out> {
    mode: SyncSeamMode<'a, Shape, Out>,
}

impl<'a, Shape: Queryable, Out: FromRow> SyncCursor for SyncSeamCursor<'a, Shape, Out> {
    type Item = Out;
    type Error = SeamError;

    fn output_total(&self) -> Option<u64> {
        match &self.mode {
            SyncSeamMode::Materialized { output_total, .. } => Some(*output_total),
            SyncSeamMode::Stream { .. } | SyncSeamMode::Closed => None,
        }
    }

    fn take_seen_input(&mut self) -> u64 {
        match &mut self.mode {
            SyncSeamMode::Stream { seen_delta, .. } => std::mem::take(seen_delta),
            SyncSeamMode::Materialized { .. } | SyncSeamMode::Closed => 0,
        }
    }

    fn next_item(&mut self) -> Result<Option<Out>, SeamError> {
        loop {
            match &mut self.mode {
                SyncSeamMode::Closed => return Ok(None),
                SyncSeamMode::Materialized { items, .. } => {
                    let next = items.pop_front();
                    if next.is_none() {
                        self.mode = SyncSeamMode::Closed;
                    }
                    return Ok(next);
                }
                SyncSeamMode::Stream {
                    pull,
                    plan,
                    selection,
                    buffer,
                    seen_delta,
                } => {
                    if let Some(item) = buffer.pop_front() {
                        return Ok(Some(item));
                    }
                    if selection.exhausted() {
                        self.mode = SyncSeamMode::Closed;
                        return Ok(None);
                    }
                    match pull() {
                        Ok(Some(chunk)) => {
                            *seen_delta += chunk.len() as u64;
                            if let Err(err) = selection.decode_chunk(plan, chunk, buffer) {
                                self.mode = SyncSeamMode::Closed;
                                return Err(err);
                            }
                        }
                        Ok(None) => {
                            self.mode = SyncSeamMode::Closed;
                            return Ok(None);
                        }
                        Err(err) => {
                            self.mode = SyncSeamMode::Closed;
                            return Err(err);
                        }
                    }
                }
            }
        }
    }
}

pub(super) fn open_sync_seam_cursor<'a, Shape: Queryable, Out: FromRow>(
    tree: &JoinTree<SeamSyncBackend<'a>>,
    plan: LogicalPlan<Shape>,
) -> Result<(RunFacts, ReadyCursor<SyncSeamCursor<'a, Shape, Out>>), SeamError> {
    plan.validate()?;
    let needed = join_fields(tree, &plan, true);

    // A streaming join has no exact total until the input is drained.
    if let Some(selection) = streaming(&plan) {
        if selection.exhausted() {
            return Ok((
                RunFacts::output(0),
                ReadyCursor(SyncSeamCursor {
                    mode: SyncSeamMode::Materialized {
                        output_total: 0,
                        items: VecDeque::new(),
                    },
                }),
            ));
        }
        let pull = open_tree_stream_sync(tree, &needed)?;
        return Ok((
            RunFacts::unknown(),
            ReadyCursor(SyncSeamCursor {
                mode: SyncSeamMode::Stream {
                    pull,
                    plan,
                    selection,
                    buffer: VecDeque::new(),
                    seen_delta: 0,
                },
            }),
        ));
    }

    let rows = eval_tree_sync(tree, &needed)?;
    let decoded: Vec<Out> = decode_rows(&plan, rows, Fetch::All)?;
    let total = decoded.len() as u64;
    Ok((
        RunFacts::output(total),
        ReadyCursor(SyncSeamCursor {
            mode: SyncSeamMode::Materialized {
                output_total: total,
                items: decoded.into(),
            },
        }),
    ))
}

impl<'a, Shape: Queryable> Executor for JoinedSource<SeamSyncBackend<'a>, Shape> {
    type Error = SeamError;

    fn exec_fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<Shape>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, Self::Error> {
        if let Some(effective) = bounded_fetch(plan, fetch) {
            let (_, mut cursor) = open_sync_seam_cursor::<Shape, Out>(self.tree(), effective)?;
            let mut out = Vec::new();
            while let Some(item) = SyncCursor::next_item(&mut cursor)? {
                out.push(item);
            }
            return Ok(out);
        }
        let needed = join_fields(self.tree(), plan, true);
        let rows = eval_tree_sync(self.tree(), &needed)?;
        decode_rows(plan, rows, fetch)
    }

    fn exec_count(&self, plan: &LogicalPlan<Shape>) -> Result<usize, Self::Error> {
        plan.validate()?;
        let needed = join_fields(self.tree(), plan, false);
        if let Some(mut selection) = bounded_count(plan) {
            if selection.exhausted() {
                return Ok(0);
            }
            let mut stream = open_tree_stream_sync(self.tree(), &needed)?;
            let mut count = 0;
            while !selection.exhausted() {
                let Some(chunk) = stream()? else { break };
                let rows = selection.apply_joined(plan, chunk)?;
                count += checked_count(plan, None, &rows)?;
            }
            return Ok(count);
        }
        let rows = eval_tree_sync(self.tree(), &needed)?;
        count_joined(plan, rows)
    }

    fn exec_aggregate<Out: FromRow>(
        &self,
        question: &Question<Shape, Measures<Out>>,
    ) -> Result<Out, Self::Error> {
        let plan = question.plan();
        let needed = join_fields(self.tree(), plan, false);
        let rows = eval_tree_sync(self.tree(), &needed)?;
        let (active_gen, final_rows) = eval_scalar_stages(plan, rows, Fetch::All)?;
        eval_aggregates_and_decode(plan, active_gen, final_rows)
    }
}

impl<'a, T: Queryable> Executor for Seam<'a, T> {
    type Error = SeamError;

    fn exec_fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<T>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, Self::Error> {
        JoinedSource::<SeamSyncBackend<'a>, T>::new(JoinTree::Source(
            self.clone().join_leaf(T::plan().into()),
        ))
        .exec_fetch(plan, fetch)
    }

    fn exec_count(&self, plan: &LogicalPlan<T>) -> Result<usize, Self::Error> {
        JoinedSource::<SeamSyncBackend<'a>, T>::new(JoinTree::Source(
            self.clone().join_leaf(T::plan().into()),
        ))
        .exec_count(plan)
    }

    fn exec_aggregate<Out: FromRow>(
        &self,
        question: &Question<T, Measures<Out>>,
    ) -> Result<Out, Self::Error> {
        JoinedSource::<SeamSyncBackend<'a>, T>::new(JoinTree::Source(
            self.clone().join_leaf(T::plan().into()),
        ))
        .exec_aggregate(question)
    }
}

impl<'a, T: Queryable> Executor for &Seam<'a, T> {
    type Error = SeamError;

    fn exec_fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<T>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, Self::Error> {
        (*self).exec_fetch(plan, fetch)
    }

    fn exec_count(&self, plan: &LogicalPlan<T>) -> Result<usize, Self::Error> {
        (*self).exec_count(plan)
    }

    fn exec_aggregate<Out: FromRow>(
        &self,
        question: &Question<T, Measures<Out>>,
    ) -> Result<Out, Self::Error> {
        (*self).exec_aggregate(question)
    }
}
