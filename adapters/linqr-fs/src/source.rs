//! One-pass plans use incremental traversal. Only a finite sort or group needs
//! a buffered population. All terminals and cursors operate on the same walker.
use super::{Entries, FileEntry, ScopedEntries};
use linqr::collections::MemItem;
use linqr::ir::{eval_expr, AggregateAcc, AggregateOp, LogicalPlan, LogicalStage, Scalar};
use linqr::scoped::prepend_scope_logical;
use linqr::streaming::{eval_projected_scalars, StreamingStages};
use linqr::{
    Cardinality, EvalError, Executor, Fetch, Filter, FromRow, Plan, ReadyCursor, RowSource,
    RunFacts, SyncCursor, SyncRowSource,
};
use linqr_store::{
    eval_fused_aggregate, eval_fused_count, eval_fused_projected, lower_bounded_count,
    lower_to_physical, ProjectionShape, StorageError, TerminalDemand,
};
use linqr_stream::FeedError;
use std::future::{ready, Ready};
use std::marker::PhantomData;
use std::path::PathBuf;

type Result<T> = std::result::Result<T, FeedError>;
type Selection = LogicalPlan<FileEntry>;

fn buffered(plan: &Selection) -> bool {
    plan.stages()
        .iter()
        .any(|s| matches!(s, LogicalStage::Sort(_) | LogicalStage::Group(_)))
}

fn map_storage_err(err: StorageError) -> FeedError {
    match err {
        StorageError::Eval(e) => FeedError::Evaluation(e),
        other => FeedError::Input(std::io::ErrorKind::Other, other.to_string()),
    }
}

fn validate_inputs(scope: Option<&Filter<FileEntry>>, plan: &Selection) -> Result<()> {
    if let Some(s) = scope {
        s.validate()?;
    }
    plan.validate()?;
    Ok(())
}

fn effective_plan(scope: Option<&Filter<FileEntry>>, plan: &Selection) -> Selection {
    match scope {
        Some(s) => prepend_scope_logical(s, plan),
        None => plan.clone(),
    }
}

fn project_entry<Out: FromRow>(entry: FileEntry, plan: &Selection) -> Result<Out> {
    if plan.projections().is_empty() {
        return entry.into_out().map_err(FeedError::from);
    }
    let vals = eval_projected_scalars(&entry, plan)?.expect("projected plan has projections");
    Out::try_from_row(&mut vals.into_iter()).map_err(|e| FeedError::Evaluation(EvalError::from(e)))
}

fn decode_scalar_rows<Out: FromRow>(rows: Vec<Vec<Scalar>>) -> Result<Vec<Out>> {
    rows.into_iter()
        .map(|row| {
            Out::try_from_row(&mut row.into_iter())
                .map_err(|e| FeedError::Evaluation(EvalError::from(e)))
        })
        .collect()
}

impl Entries {
    fn inventory(&self) -> Result<Vec<FileEntry>> {
        self.validate_root()?;
        let mut rows = Vec::new();
        self.walk_sync(&self.root, false, |entry| {
            rows.push(entry);
            Ok(true)
        })?;
        Ok(rows)
    }

    fn exec_fetch_with<Out: FromRow>(
        &self,
        scope: Option<&Filter<FileEntry>>,
        plan: &Selection,
        fetch: Fetch,
    ) -> Result<Vec<Out>> {
        validate_inputs(scope, plan)?;
        if buffered(plan) {
            let rows = self.inventory()?;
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
                lower_to_physical(scope.map(|s| &**s), plan, demand)?;
            let selected = eval_fused_projected(&template, &params, &rows)?;
            return decode_scalar_rows(selected);
        }
        let effective = effective_plan(scope, plan);
        let mut stages =
            StreamingStages::new(effective.clone()).expect("unbuffered plan is streaming");
        self.validate_root()?;
        if stages.is_done() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let first_only = fetch == Fetch::First;
        self.walk_sync(&self.root, false, |entry| {
            if stages.accept(&entry)? {
                out.push(project_entry(entry, &effective)?);
                if first_only || stages.is_done() {
                    return Ok(false);
                }
            }
            Ok(!stages.is_done())
        })?;
        Ok(out)
    }

    fn exec_count_with(&self, scope: Option<&Filter<FileEntry>>, plan: &Selection) -> Result<usize> {
        validate_inputs(scope, plan)?;
        if buffered(plan) {
            let rows = self.inventory()?;
            let (template, params) =
                lower_to_physical(scope.map(|s| &**s), plan, TerminalDemand::Count)?;
            return Ok(eval_fused_count(&template, &params, &rows)?);
        }
        let effective = effective_plan(scope, plan);
        let mut stages = StreamingStages::new(effective).expect("unbuffered plan is streaming");
        self.validate_root()?;
        if stages.is_done() {
            return Ok(0);
        }
        let mut count = 0usize;
        self.walk_sync(&self.root, false, |entry| {
            if stages.accept_for_count(&entry)? {
                count += 1;
            }
            Ok(!stages.is_done())
        })?;
        Ok(count)
    }

    fn exec_exists_with(&self, scope: Option<&Filter<FileEntry>>, plan: &Selection) -> Result<bool> {
        validate_inputs(scope, plan)?;
        if buffered(plan) {
            let rows = self.inventory()?;
            let (template, params) =
                lower_to_physical(scope.map(|s| &**s), plan, TerminalDemand::Exists)?;
            return Ok(eval_fused_count(&template, &params, &rows)? > 0);
        }
        let effective = effective_plan(scope, plan);
        let mut stages = StreamingStages::new(effective).expect("unbuffered plan is streaming");
        self.validate_root()?;
        if stages.is_done() {
            return Ok(false);
        }
        let mut found = false;
        self.walk_sync(&self.root, false, |entry| {
            if stages.accept_for_count(&entry)? {
                found = true;
                return Ok(false);
            }
            Ok(!stages.is_done())
        })?;
        Ok(found)
    }

    fn exec_cardinality_with(
        &self,
        scope: Option<&Filter<FileEntry>>,
        plan: &Selection,
        question: Cardinality,
    ) -> Result<bool> {
        validate_inputs(scope, plan)?;
        let bound = question.bound();
        if bound == 0 {
            self.validate_root()?;
            return Ok(true);
        }
        if buffered(plan) {
            let rows = self.inventory()?;
            let (template, params) = lower_bounded_count(scope.map(|s| &**s), plan, bound)?;
            let count = eval_fused_count(&template, &params, &rows)?;
            return Ok(question.finish(count));
        }
        let effective = effective_plan(scope, plan);
        let mut stages = StreamingStages::new(effective).expect("unbuffered plan is streaming");
        self.validate_root()?;
        if stages.is_done() {
            return Ok(question.finish(0));
        }
        let mut count = 0usize;
        self.walk_sync(&self.root, false, |entry| {
            if stages.accept_for_count(&entry)? {
                count += 1;
                if count >= bound {
                    return Ok(false);
                }
            }
            Ok(!stages.is_done())
        })?;
        Ok(question.finish(count))
    }

    fn exec_aggregate_with<Out: FromRow>(
        &self,
        scope: Option<&Filter<FileEntry>>,
        plan: &Selection,
        ops: &[AggregateOp],
    ) -> Result<Out> {
        validate_inputs(scope, plan)?;
        if buffered(plan) {
            let rows = self.inventory()?;
            let (template, params) = lower_to_physical(
                scope.map(|s| &**s),
                plan,
                TerminalDemand::Aggregate(ops.to_vec()),
            )?;
            let row = eval_fused_aggregate(&template, &params, &rows).map_err(map_storage_err)?;
            return Out::try_from_row(&mut row.into_iter())
                .map_err(|e| FeedError::Evaluation(EvalError::from(e)));
        }
        let effective = effective_plan(scope, plan);
        let mut stages =
            StreamingStages::new(effective.clone()).expect("unbuffered plan is streaming");
        self.validate_root()?;
        let mut accs: Vec<AggregateAcc> = ops.iter().copied().map(AggregateAcc::from_op).collect();
        if !stages.is_done() {
            self.walk_sync(&self.root, false, |entry| {
                if stages.accept(&entry)? {
                    let arena = effective.arena();
                    for (acc, &op) in accs.iter_mut().zip(ops) {
                        let val = match op.expr() {
                            None => Scalar::Null,
                            Some(expr) => eval_expr(&arena.nodes, &arena.params, expr, &entry)?,
                        };
                        acc.step_scalar(val)?;
                    }
                }
                Ok(!stages.is_done())
            })?;
        }
        let values = accs
            .into_iter()
            .map(AggregateAcc::finish)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Out::try_from_row(&mut values.into_iter())
            .map_err(|e| FeedError::Evaluation(EvalError::from(e)))
    }

    fn open_rows_with<Out: FromRow>(
        &self,
        scope: Option<&Filter<FileEntry>>,
        plan: &Selection,
    ) -> Result<(RunFacts, ReadyCursor<FsCursor<Out>>)> {
        validate_inputs(scope, plan)?;
        if buffered(plan) {
            let rows: Vec<Out> = self.exec_fetch_with(scope, plan, Fetch::All)?;
            let total = rows.len() as u64;
            return Ok((
                RunFacts::output(total),
                ReadyCursor(FsCursor::Buffered {
                    iter: rows.into_iter(),
                    output_total: total,
                }),
            ));
        }
        let effective = effective_plan(scope, plan);
        let stages =
            StreamingStages::new(effective.clone()).expect("unbuffered plan is streaming");
        self.validate_root()?;
        if stages.is_done() {
            return Ok((
                RunFacts::output(0),
                ReadyCursor(FsCursor::Buffered {
                    iter: Vec::new().into_iter(),
                    output_total: 0,
                }),
            ));
        }
        let stack = self.initial_stack(&self.root, false)?;
        Ok((
            RunFacts::stream(),
            ReadyCursor(FsCursor::Streaming {
                entries: self.clone(),
                stack,
                plan: effective,
                stages,
                seen_delta: 0,
                _out: PhantomData,
            }),
        ))
    }
}

/// Pull-first synchronous cursor over filesystem entries.
pub enum FsCursor<Out> {
    Streaming {
        entries: Entries,
        stack: Vec<(PathBuf, u32, bool)>,
        plan: Selection,
        stages: StreamingStages<FileEntry>,
        seen_delta: u64,
        _out: PhantomData<fn() -> Out>,
    },
    Buffered {
        iter: std::vec::IntoIter<Out>,
        output_total: u64,
    },
}

impl<Out: FromRow> SyncCursor for FsCursor<Out> {
    type Item = Out;
    type Error = FeedError;

    fn output_total(&self) -> Option<u64> {
        match self {
            Self::Streaming { .. } => None,
            Self::Buffered { output_total, .. } => Some(*output_total),
        }
    }

    fn take_seen_input(&mut self) -> u64 {
        match self {
            Self::Streaming { seen_delta, .. } => std::mem::take(seen_delta),
            Self::Buffered { .. } => 0,
        }
    }

    fn next_item(&mut self) -> Result<Option<Self::Item>> {
        match self {
            Self::Buffered { iter, .. } => Ok(iter.next()),
            Self::Streaming {
                entries,
                stack,
                plan,
                stages,
                seen_delta,
                ..
            } => {
                while !stages.is_done() {
                    let Some(entry) = entries.step_walk(stack)? else {
                        return Ok(None);
                    };
                    *seen_delta = seen_delta.saturating_add(1);
                    if stages.accept(&entry)? {
                        if stages.is_done() {
                            stack.clear();
                        }
                        return project_entry(entry, plan).map(Some);
                    }
                }
                stack.clear();
                Ok(None)
            }
        }
    }
}

macro_rules! impl_fs_source {
    ($ty:ty, |$this:ident| $parts:expr) => {
        impl Executor for $ty {
            type Error = FeedError;

            fn exec_fetch<Out: FromRow>(
                &self,
                plan: &LogicalPlan<Self::Entity>,
                fetch: Fetch,
            ) -> Result<Vec<Out>> {
                let $this = self;
                let (entries, scope) = $parts;
                entries.exec_fetch_with(scope, plan, fetch)
            }

            fn exec_count(&self, plan: &LogicalPlan<Self::Entity>) -> Result<usize> {
                let $this = self;
                let (entries, scope) = $parts;
                entries.exec_count_with(scope, plan)
            }

            fn exec_exists(&self, plan: &LogicalPlan<Self::Entity>) -> Result<bool> {
                let $this = self;
                let (entries, scope) = $parts;
                entries.exec_exists_with(scope, plan)
            }

            fn exec_cardinality(
                &self,
                plan: &LogicalPlan<Self::Entity>,
                question: Cardinality,
            ) -> Result<bool> {
                let $this = self;
                let (entries, scope) = $parts;
                entries.exec_cardinality_with(scope, plan, question)
            }

            fn exec_aggregate<Out: FromRow>(
                &self,
                plan: &LogicalPlan<Self::Entity>,
                ops: &[AggregateOp],
            ) -> Result<Out> {
                let $this = self;
                let (entries, scope) = $parts;
                entries.exec_aggregate_with(scope, plan, ops)
            }
        }

        impl<Out: FromRow, Mode> RowSource<Out, Mode> for $ty {
            type Item = Out;
            type Error = FeedError;
            type Cursor<'a>
                = ReadyCursor<FsCursor<Out>>
            where
                Self: 'a,
                Out: 'a,
                Mode: 'a;
            type OpenFuture<'a>
                = Ready<Result<(RunFacts, Self::Cursor<'a>)>>
            where
                Self: 'a,
                Out: 'a,
                Mode: 'a;

            fn open_rows<'a>(self, plan: Plan<Self::Entity, Out, Mode>) -> Self::OpenFuture<'a>
            where
                Self: 'a,
                Out: 'a,
                Mode: 'a,
            {
                ready(Self::open_rows_sync(self, plan))
            }
        }

        impl<Out: FromRow, Mode> SyncRowSource<Out, Mode> for $ty {
            fn open_rows_sync<'a>(
                self,
                plan: Plan<Self::Entity, Out, Mode>,
            ) -> Result<(RunFacts, Self::Cursor<'a>)>
            where
                Self: 'a,
                Out: 'a,
                Mode: 'a,
            {
                let $this = &self;
                let (entries, scope) = $parts;
                entries.open_rows_with(scope, &plan)
            }

            fn next_row_sync<'a>(cursor: &mut Self::Cursor<'a>) -> Result<Option<Self::Item>>
            where
                Self: 'a,
                Out: 'a,
                Mode: 'a,
            {
                SyncCursor::next_item(cursor)
            }
        }
    };
}

impl_fs_source!(Entries, |this| (this, None));
impl_fs_source!(&Entries, |this| (*this, None));
impl_fs_source!(ScopedEntries, |this| (&this.entries, Some(&this.mandatory_scope)));
impl_fs_source!(&ScopedEntries, |this| (&this.entries, Some(&this.mandatory_scope)));
