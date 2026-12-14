//! One-pass plans use incremental traversal. Only a finite sort or group needs
//! a buffered population. All terminals and cursors operate on the same walker.
use super::{Entries, FileEntry, ScopedEntries};
use linqr::group::MeasureFold;
use linqr::ir::LogicalPlan;
use linqr::question::{Measures, Question};
use linqr::prelude::{LinqSource, ScopeExt};
use linqr::scoped::prepend_scope_logical;
use linqr::streaming::{StreamingSelection, StreamingStages};
use linqr::{
    Cardinality, Executor, Fetch, Filter, FromRow, Plan, ReadyCursor, RowSource,
    RunFacts, SyncCursor, SyncRowSource,
};
use linqr_stream::FeedError;
use std::future::{ready, Ready};
use std::path::PathBuf;

type Result<T> = std::result::Result<T, FeedError>;
type Selection = LogicalPlan<FileEntry>;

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

type EntrySelection<Out> = StreamingSelection<FileEntry, Out, ()>;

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
        let effective = effective_plan(scope, plan);
        let Ok(mut selection) = EntrySelection::from_logical(effective.clone()) else {
            return Ok(self.inventory()?.as_slice().exec_fetch(&effective, fetch)?);
        };
        self.validate_root()?;
        if selection.is_done() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        self.walk_sync(&self.root, false, |entry| {
            if let Some(row) = selection.push(entry)? {
                out.push(row);
                if fetch == Fetch::First {
                    return Ok(false);
                }
            }
            Ok(!selection.is_done())
        })?;
        Ok(out)
    }

    fn exec_count_with(&self, scope: Option<&Filter<FileEntry>>, plan: &Selection) -> Result<usize> {
        validate_inputs(scope, plan)?;
        let effective = effective_plan(scope, plan);
        let Ok(mut stages) = StreamingStages::new(effective.clone()) else {
            return Ok(self.inventory()?.as_slice().exec_count(&effective)?);
        };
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
        let effective = effective_plan(scope, plan);
        let Ok(mut stages) = StreamingStages::new(effective.clone()) else {
            return Ok(self.inventory()?.as_slice().exec_cardinality(&effective, question)?);
        };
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
        question: &Question<FileEntry, Measures<Out>>,
    ) -> Result<Out> {
        let plan = question.plan();
        validate_inputs(scope, plan)?;
        let Ok(mut stages) = StreamingStages::new(effective_plan(scope, plan)) else {
            let rows = self.inventory()?;
            return Ok(match scope {
                Some(scope) => rows.scoped_filter(scope).exec(question).run()?,
                None => rows.as_slice().exec_aggregate(question)?,
            });
        };
        self.validate_root()?;
        let mut fold = MeasureFold::new(question);
        if !stages.is_done() {
            self.walk_sync(&self.root, false, |entry| {
                if stages.accept(&entry)? {
                    fold.push_row(&entry)?;
                }
                Ok(!stages.is_done())
            })?;
        }
        Ok(fold.finish()?)
    }

    fn open_rows_with<Out: FromRow>(
        &self,
        scope: Option<&Filter<FileEntry>>,
        plan: &Selection,
    ) -> Result<(RunFacts, ReadyCursor<FsCursor<Out>>)> {
        validate_inputs(scope, plan)?;
        let effective = effective_plan(scope, plan);
        let Ok(selection) = EntrySelection::from_logical(effective.clone()) else {
            let rows: Vec<Out> = self.inventory()?.as_slice().exec_fetch(&effective, Fetch::All)?;
            let total = rows.len() as u64;
            return Ok((
                RunFacts::output(total),
                ReadyCursor(FsCursor::Buffered {
                    iter: rows.into_iter(),
                    output_total: total,
                }),
            ));
        };
        self.validate_root()?;
        if selection.is_done() {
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
                selection,
                seen_delta: 0,
            }),
        ))
    }
}

/// Pull-first synchronous cursor over filesystem entries.
pub enum FsCursor<Out> {
    Streaming {
        entries: Entries,
        stack: Vec<(PathBuf, u32, bool)>,
        selection: EntrySelection<Out>,
        seen_delta: u64,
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
                selection,
                seen_delta,
            } => {
                while !selection.is_done() {
                    let Some(entry) = entries.step_walk(stack)? else {
                        return Ok(None);
                    };
                    *seen_delta = seen_delta.saturating_add(1);
                    if let Some(out) = selection.push(entry)? {
                        if selection.is_done() {
                            stack.clear();
                        }
                        return Ok(Some(out));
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
                self.exec_cardinality(plan, Cardinality::AtLeast(1))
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
                question: &Question<Self::Entity, Measures<Out>>,
            ) -> Result<Out> {
                let $this = self;
                let (entries, scope) = $parts;
                entries.exec_aggregate_with(scope, question)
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
