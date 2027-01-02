//! One-pass plans use incremental traversal. Only a finite sort or group needs
//! a buffered population. All terminals and cursors operate on the same walker.
use super::scan::WalkItem;
use super::{Entries, FileEntry, ScopedEntries};
use linqr::group::MeasureFold;
use linqr::ir::LogicalPlan;
use linqr::prelude::{LinqSource, Under};
use linqr::question::{Measures, Question};
use linqr::scoped::prepend_scope_logical;
use linqr::streaming::{StreamingSelection, StreamingStages};
use linqr::{
    Executor, Fetch, FromRow, Plan, ReadyCursor, RowSource, Rule, RunFacts, SyncCursor,
    SyncRowSource,
};
use linqr_stream::FeedError;
use std::future::{Ready, ready};

type Result<T> = std::result::Result<T, FeedError>;
type Selection = LogicalPlan<FileEntry>;

fn validate_inputs(scope: Option<&Rule<FileEntry>>, plan: &Selection) -> Result<()> {
    if let Some(s) = scope {
        s.validate()?;
    }
    plan.validate()?;
    Ok(())
}

fn effective_plan(scope: Option<&Rule<FileEntry>>, plan: &Selection) -> Selection {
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
        scope: Option<&Rule<FileEntry>>,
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

    fn exec_count_with(&self, scope: Option<&Rule<FileEntry>>, plan: &Selection) -> Result<usize> {
        validate_inputs(scope, plan)?;
        let effective = effective_plan(scope, plan).into_count_input();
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

    fn exec_aggregate_with<Out: FromRow>(
        &self,
        scope: Option<&Rule<FileEntry>>,
        question: &Question<FileEntry, Measures<Out>>,
    ) -> Result<Out> {
        let plan = question.plan();
        validate_inputs(scope, plan)?;
        let Ok(mut stages) = StreamingStages::new(effective_plan(scope, plan)) else {
            let rows = self.inventory()?;
            return Ok(match scope {
                Some(scope) => rows.under(scope).ask(question)?,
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
        scope: Option<&Rule<FileEntry>>,
        plan: &Selection,
        with_total: bool,
    ) -> Result<(RunFacts, ReadyCursor<FsCursor<Out>>)> {
        validate_inputs(scope, plan)?;
        let effective = effective_plan(scope, plan);
        let Ok(selection) = EntrySelection::from_logical(effective.clone()) else {
            let inventory = self.inventory()?;
            let seen_input = inventory.len() as u64;
            let rows: Vec<Out> = inventory.as_slice().exec_fetch(&effective, Fetch::All)?;
            return Ok(FsCursor::buffered(rows, seen_input));
        };
        self.validate_root()?;
        if selection.is_done() {
            return Ok(FsCursor::buffered(Vec::new(), 0));
        }
        let mut cursor = FsCursor(FsCursorInner::Streaming {
            entries: self.clone(),
            stack: self.initial_stack(&self.root, false)?,
            selection,
            seen_delta: 0,
        });
        if !with_total {
            return Ok((RunFacts::stream(), ReadyCursor(cursor)));
        }
        // Finish this walk once. Reopening the directory for a separate count
        // could observe different files and would defeat early window limits.
        let mut rows = Vec::new();
        while let Some(row) = cursor.next_item()? {
            rows.push(row);
        }
        Ok(FsCursor::buffered(rows, cursor.take_seen_input()))
    }
}

/// Pull-first synchronous cursor over filesystem entries.
pub struct FsCursor<Out>(FsCursorInner<Out>);

impl<Out> FsCursor<Out> {
    fn buffered(rows: Vec<Out>, seen_input: u64) -> (RunFacts, ReadyCursor<Self>) {
        let output_total = rows.len() as u64;
        (
            RunFacts::collection(seen_input, Some(output_total)),
            ReadyCursor(Self(FsCursorInner::Buffered {
                iter: rows.into_iter(),
                output_total,
                seen_input,
            })),
        )
    }
}

enum FsCursorInner<Out> {
    Streaming {
        entries: Entries,
        stack: Vec<WalkItem>,
        selection: EntrySelection<Out>,
        seen_delta: u64,
    },
    Buffered {
        iter: std::vec::IntoIter<Out>,
        output_total: u64,
        seen_input: u64,
    },
}

impl<Out: FromRow> SyncCursor for FsCursor<Out> {
    type Item = Out;
    type Error = FeedError;

    fn output_total(&self) -> Option<u64> {
        match &self.0 {
            FsCursorInner::Streaming { .. } => None,
            FsCursorInner::Buffered { output_total, .. } => Some(*output_total),
        }
    }

    fn take_seen_input(&mut self) -> u64 {
        match &mut self.0 {
            FsCursorInner::Streaming { seen_delta, .. } => std::mem::take(seen_delta),
            FsCursorInner::Buffered { seen_input, .. } => std::mem::take(seen_input),
        }
    }

    fn next_item(&mut self) -> Result<Option<Self::Item>> {
        match &mut self.0 {
            FsCursorInner::Buffered { iter, .. } => Ok(iter.next()),
            FsCursorInner::Streaming {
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

            fn open_rows<'a>(
                self,
                plan: Plan<Self::Entity, Out, Mode>,
                with_total: bool,
            ) -> Self::OpenFuture<'a>
            where
                Self: 'a,
                Out: 'a,
                Mode: 'a,
            {
                ready(Self::open_rows_sync(self, plan, with_total))
            }
        }

        impl<Out: FromRow, Mode> SyncRowSource<Out, Mode> for $ty {
            fn open_rows_sync<'a>(
                self,
                plan: Plan<Self::Entity, Out, Mode>,
                with_total: bool,
            ) -> Result<(RunFacts, Self::Cursor<'a>)>
            where
                Self: 'a,
                Out: 'a,
                Mode: 'a,
            {
                let $this = &self;
                let (entries, scope) = $parts;
                entries.open_rows_with(scope, &plan, with_total)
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
impl_fs_source!(super::OwnedScopedEntries, |this| (
    &this.0.entries,
    Some(&this.0.mandatory_scope)
));
impl_fs_source!(&ScopedEntries, |this| (
    &this.entries,
    Some(&this.mandatory_scope)
));

#[cfg(test)]
mod tests {
    use crate::prelude::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn buffered_sorted_rows_reports_scanned_input_count() {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "linqr_fs_buffered_seen_{}_{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        std::fs::write(dir.join("b.txt"), "bb").unwrap();
        std::fs::write(dir.join("c.txt"), "ccc").unwrap();

        let files = fs.files(&dir);
        let mut rows = files.order_by(|f| f.name).query(|f| f.size >= 2).stream();
        let mut names = Vec::new();
        while let Some(entry) = rows.next().unwrap() {
            names.push(entry.name);
        }
        assert_eq!(names, vec!["b.txt", "c.txt"]);
        let report = rows.report().expect("finished run has a report");
        assert_eq!(report.progress.seen, Some(3));
        assert_eq!(report.progress.yielded, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
