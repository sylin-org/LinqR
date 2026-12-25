//! Block-at-a-time selection. A bit identifies a source row in the current block.
//! Sorts buffer their input. Filters, windows and the terminal consume a stream in stage order.
mod block;
mod predicate;

use super::MemSource;

type RowConsumer<'a, T> = &'a mut dyn FnMut(Rows<'_, T>, u64) -> Result<bool, EvalError>;
type BatchConsumer<'a, Item> = &'a mut dyn FnMut(&mut Vec<Item>, u64) -> Result<bool, EvalError>;
use crate::entity::Queryable;
use crate::ir::{EvalError, ExprId, LogicalPlan, LogicalStage, PlanArena, PreparedPlan, Scalar};
pub use block::{MatchRows, Rows};
use block::{WIDTH, borrowed, drop_first, low_bits};
use predicate::Predicate;
pub use predicate::{
    ColumnVisitor, Comparison, Field, Key, NativeRead, scalar_field, scalar_field_by_col,
};

enum Test<T> {
    Native(Predicate<T>),
    Interpreted { id: ExprId, can_error: bool },
}

impl<T> Test<T> {
    fn can_error(&self) -> bool {
        matches!(
            self,
            Self::Interpreted {
                can_error: true,
                ..
            }
        )
    }
}

enum Step<F> {
    Filter(F),
    Skip(usize),
    Take(usize),
}

type Stage<T> = Step<Test<T>>;
type Segment<T> = RowSelection<Test<T>>;

/// A sort consumes all preceding rows. Subsequent stages start a fresh stream over its output.
pub(crate) enum Input<S: MemSource> {
    Source(S),
    Buffered(Vec<S::Item>),
}
impl<S: MemSource> crate::query::LinqSource for Input<S> {
    type Entity = S::Entity;
    type Family = crate::exec::InMemory;
}
impl<S: MemSource> MemSource for Input<S> {
    type Item = S::Item;
    const ORDER: crate::ir::OrderState = S::ORDER;
    fn try_into_items(self) -> Result<Vec<S::Item>, EvalError> {
        match self {
            Self::Source(s) => s.try_into_items(),
            Self::Buffered(items) => Ok(items),
        }
    }
    fn page_items<'a>(self) -> Result<Box<dyn Iterator<Item = S::Item> + 'a>, EvalError>
    where
        Self: 'a,
        Self::Item: 'a,
    {
        match self {
            Self::Source(s) => s.page_items(),
            Self::Buffered(items) => Ok(Box::new(items.into_iter())),
        }
    }
    fn as_rows(&self) -> Option<Rows<'_, S::Entity>> {
        match self {
            Self::Source(s) => s.as_rows(),
            Self::Buffered(_) => None,
        }
    }
    fn try_visit_until(
        self,
        visit: impl FnMut(S::Item) -> Result<bool, EvalError>,
    ) -> Result<(), EvalError> {
        match self {
            Self::Source(s) => s.try_visit_until(visit),
            Self::Buffered(items) => super::visit_until(items, visit),
        }
    }
}

/// Bound operations between sort barriers. Their operands and parameter values belong to the
/// immutable plan snapshot. No source rows or execution cursors are retained.
pub(crate) struct Recipe<T> {
    sorted: Vec<(Segment<T>, usize)>,
    ordered_prefix: usize,
    last: Segment<T>,
}

/// Compact survivors in encounter order. Stop at the first failed predicate.
#[doc(hidden)]
pub fn try_retain<R, E>(
    rows: &mut Vec<R>,
    mut keep: impl FnMut(&R) -> Result<bool, E>,
) -> Result<(), E> {
    let mut kept = 0;
    for i in 0..rows.len() {
        if keep(&rows[i])? {
            if kept != i {
                rows.swap(kept, i);
            }
            kept += 1;
        }
    }
    rows.truncate(kept);
    Ok(())
}

/// Ordered operations between materialization boundaries. A provider that
/// interprets its own scalar expressions can reuse the same row demand rules.
#[doc(hidden)]
pub struct RowSelection<F> {
    stages: Vec<Step<F>>,
    start: ScanPosition,
    checked: bool,
}

impl<F> Default for RowSelection<F> {
    fn default() -> Self {
        Self {
            stages: Vec::new(),
            start: ScanPosition::default(),
            checked: false,
        }
    }
}

impl<F> RowSelection<F> {
    pub fn filter(&mut self, predicate: F) {
        self.stages.push(Step::Filter(predicate));
    }

    pub fn skip(&mut self, n: usize) {
        self.stages.push(Step::Skip(self.start.windows.len()));
        self.start.windows.push(n);
    }

    pub fn take(&mut self, n: usize) {
        self.stages.push(Step::Take(self.start.windows.len()));
        self.start.windows.push(n);
        self.start.done |= n == 0;
    }

    pub(crate) fn exhausted(&self) -> bool {
        self.start.done
    }

    /// Carry window positions across batches. A take can finish even when a later
    /// filter or skip discards the last row it accepted.
    pub fn retain<R, E>(
        &mut self,
        rows: &mut Vec<R>,
        mut test: impl FnMut(&F, &R) -> Result<bool, E>,
    ) -> Result<(), E> {
        if !self.stages.is_empty() {
            try_retain(rows, |row| self.accept(row, &mut test))?;
        }
        Ok(())
    }

    fn accept<R, E>(
        &mut self,
        row: &R,
        test: &mut impl FnMut(&F, &R) -> Result<bool, E>,
    ) -> Result<bool, E> {
        Ok(!self.start.done
            && self
                .start
                .refine(&self.stages, 1, |f, _| test(f, row).map(u64::from))?
                != 0)
    }

    /// Pull one selected row. A source error belongs to the pull that reached it.
    pub fn try_next<R, E>(
        &mut self,
        rows: &mut (impl Iterator<Item = Result<R, E>> + ?Sized),
        mut test: impl FnMut(&F, &R) -> Result<bool, E>,
    ) -> Result<Option<R>, E> {
        while !self.start.done {
            let Some(row) = rows.next().transpose()? else {
                break;
            };
            if self.stages.is_empty() || self.accept(&row, &mut test)? {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }
}

impl<T: Queryable> Recipe<T> {
    pub(crate) fn bind(ready: &PreparedPlan<'_, T>) -> Self {
        let plan = ready.plan();
        let mut ordered_prefix = 0;
        let mut sorted = Vec::new();
        let mut segment = Segment::default();
        for (i, stage) in plan.stages().iter().enumerate() {
            match stage {
                LogicalStage::Sort(_) | LogicalStage::GroupWindow(_) => {
                    if sorted.is_empty() {
                        ordered_prefix = ready.ordered_prefix();
                    }
                    sorted.push((std::mem::take(&mut segment), i));
                    continue;
                }
                LogicalStage::Filter(id) => {
                    let test = Predicate::bind(plan.arena(), *id).map_or_else(
                        || Test::Interpreted {
                            id: *id,
                            can_error: plan.arena().can_error(*id),
                        },
                        Test::Native,
                    );
                    segment.checked |= test.can_error();
                    segment.filter(test);
                }
                LogicalStage::Skip(n) => segment.skip(*n),
                LogicalStage::Take(n) => segment.take(*n),
                LogicalStage::Group(_) | LogicalStage::Analytic(_) => {
                    unreachable!("grouped and analytic plans execute via try_eval_grouped_scalars")
                }
            };
        }
        Self {
            sorted,
            ordered_prefix,
            last: segment,
        }
    }
}

impl<T: Queryable> LogicalPlan<T> {
    /// Evaluates a filter-only plan in source-order blocks of at most 64 rows.
    /// Each item contains the starting row index and a mask with one bit per selected row.
    /// A checked expression yields one row at a time so the consumer can fail first.
    pub fn selection_masks<'a>(
        &'a self,
        rows: &'a [T],
    ) -> Result<impl Iterator<Item = (usize, Result<u64, EvalError>)> + 'a, crate::PlanAlgebraError>
    {
        let ready = self.prepare().map_err(crate::PlanAlgebraError::Capture)?;
        if !self.is_filter_only() {
            return Err(crate::PlanAlgebraError::ExpectedFilterOnly);
        }
        let mut selection = filters(ready);
        let width = selection.width();
        Ok(rows
            .chunks(width)
            .enumerate()
            .map(move |(block, rows)| (block * width, selection.mask(Rows::Values(rows)))))
    }
}

fn single_filter<'a, T: Queryable>(ready: &PreparedPlan<'a, T>) -> Option<Selection<'a, T>> {
    let plan = ready.plan();
    if let Some(p) = plan.known_filter().and_then(Predicate::from_known) {
        return Some(Selection::single(Stage::Filter(Test::Native(p)), None));
    }
    // Once ordinary capture has identified a single filter, a one-shot execution
    // can carry its stage inline, too. A shared tree amortizes binding across runs.
    if plan.is_shared() {
        return None;
    }
    let [LogicalStage::Filter(id)] = plan.stages() else {
        return None;
    };
    let arena = plan.arena();
    let stage = Stage::Filter(Predicate::bind(arena, *id).map_or_else(
        || Test::Interpreted {
            id: *id,
            can_error: arena.can_error(*id),
        },
        Test::Native,
    ));
    Some(Selection::single(stage, Some(arena)))
}

pub(crate) fn prepare<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
) -> Result<(Input<S>, Selection<'_, S::Entity>), EvalError> {
    prepare_with(source, plan, true, true, |scan, input| scan.collect(input))
}

/// Demand-pruned preparation for cardinality terminals (`count`, `exists`, `at_least`, `exactly`)
/// where output order is unobserved. Trailing unwindowed sorts whose keys cannot fail are skipped.
pub(crate) fn prepare_unordered<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
) -> Result<(Input<S>, Selection<'_, S::Entity>), EvalError> {
    prepare_with(source, plan, true, false, |scan, input| scan.collect(input))
}

fn prepare_with<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
    allow_inline: bool,
    order_sensitive: bool,
    mut collect: impl FnMut(&mut Selection<'_, S::Entity>, Input<S>) -> Result<Vec<S::Item>, EvalError>,
) -> Result<(Input<S>, Selection<'_, S::Entity>), EvalError> {
    source.validate_input()?;
    let ready = plan.prepare()?;
    let mut input = Input::Source(source);
    if allow_inline && let Some(scan) = single_filter(&ready) {
        return Ok((input, scan));
    }
    let recipe = ready.recipe();
    let arena = plan.arena();
    // Skipping the ordering is distinct from skipping consumption. Direct rows
    // prove that pulling the rest of the input cannot itself run a checked scope.
    if !order_sensitive
        && recipe.ordered_prefix == 0
        && recipe.sorted.len() == 1
        && !recipe.sorted[0].0.checked
        && recipe.last.stages.is_empty()
        && matches!(plan.stages()[recipe.sorted[0].1], LogicalStage::Sort(_))
        && matches!(&input, Input::Source(s) if s.as_rows().is_some())
    {
        return Ok((input, Selection::start(arena, &recipe.sorted[0].0)));
    }
    for (segment, sort_at) in &recipe.sorted {
        let mut buffer = collect(&mut Selection::start(arena, segment), input)?;
        match &plan.stages()[*sort_at] {
            LogicalStage::Sort(keys) => {
                if order_sensitive || *sort_at < recipe.ordered_prefix {
                    crate::ir::sort_rows_by_keys(&mut buffer, &arena.nodes, &arena.params, keys)?;
                }
            }
            LogicalStage::GroupWindow(spec) => {
                buffer =
                    crate::ir::window_rows_by_group(buffer, &arena.nodes, &arena.params, spec)?;
            }
            _ => unreachable!(),
        }
        input = Input::Buffered(buffer);
    }
    Ok((input, Selection::start(arena, &recipe.last)))
}

pub(super) enum ScanEvent<I> {
    Scanned(usize),
    Selected(I),
}

/// Visit original source blocks and the selected output through the same scans used by other
/// terminals. Only the first segment consumes source input; later segments scan sort buffers.
pub(super) fn observe<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
    mut event: impl FnMut(ScanEvent<S::Item>) -> Result<(), EvalError>,
) -> Result<(), EvalError> {
    let (input, mut scan) = prepare_with(source, plan, true, true, |scan, input| match input {
        Input::Source(source) => {
            let mut buffer = Vec::new();
            scan.visit_items::<true, S>(source, |step| match step {
                ScanEvent::Scanned(n) => event(ScanEvent::Scanned(n)),
                ScanEvent::Selected(item) => {
                    buffer.push(item);
                    Ok(())
                }
            })?;
            Ok(buffer)
        }
        Input::Buffered(_) => scan.collect(input),
    })?;
    match input {
        Input::Source(source) => scan.visit_items::<true, S>(source, event),
        Input::Buffered(_) => scan.visit_items::<false, _>(input, event),
    }
}

/// Only window counters and completion belong to a run. A feed, pager or scan can
/// resume the same recipe without retaining a borrow into its own plan.
#[derive(Clone, Default)]
pub(crate) struct ScanPosition {
    windows: Vec<usize>,
    pub(crate) done: bool,
}

impl ScanPosition {
    fn refine<F, E>(
        &mut self,
        stages: &[Step<F>],
        mut mask: u64,
        mut select: impl FnMut(&F, u64) -> Result<u64, E>,
    ) -> Result<u64, E> {
        for stage in stages {
            if mask == 0 {
                break;
            }
            match stage {
                Step::Filter(f) => mask = select(f, mask)?,
                Step::Skip(slot) => {
                    let n = &mut self.windows[*slot];
                    let drop = (*n).min(mask.count_ones() as usize);
                    *n -= drop;
                    mask = drop_first(mask, drop);
                }
                Step::Take(slot) => {
                    let remaining = &mut self.windows[*slot];
                    let count = mask.count_ones() as usize;
                    if *remaining < count {
                        mask ^= drop_first(mask, *remaining);
                    }
                    *remaining -= (*remaining).min(count);
                    self.done |= *remaining == 0;
                }
            }
        }
        Ok(mask)
    }

    pub(crate) fn for_stream<T: Queryable>(plan: &LogicalPlan<T>) -> Result<Self, EvalError> {
        Ok(plan.prepare()?.recipe().last.start.clone())
    }

    pub(crate) fn accept<T: Queryable>(
        &mut self,
        plan: &LogicalPlan<T>,
        row: &T,
    ) -> Result<bool, EvalError> {
        let segment = &plan.prepare()?.recipe().last;
        let mut scan = Selection::resume(plan.arena(), segment, std::mem::take(self));
        let result = scan.mask(Rows::Values(std::slice::from_ref(row)));
        *self = scan.position;
        result.map(|m| m != 0)
    }

    pub(super) fn next_block<T: Queryable, I: super::MemItem<T>>(
        &mut self,
        plan: &LogicalPlan<T>,
        input: &mut dyn Iterator<Item = I>,
        block: &mut Vec<I>,
        single_row: bool,
        seen: Option<&mut u64>,
    ) -> Result<Option<u64>, EvalError> {
        block.clear();
        if self.done {
            return Ok(None);
        }
        let segment = &plan.prepare()?.recipe().last;
        let mut scan = Selection::resume(plan.arena(), segment, std::mem::take(self));
        let width = if single_row { 1 } else { scan.width() };
        block.extend(input.take(width));
        if block.is_empty() {
            self.done = true;
            return Ok(None);
        }
        if let Some(seen) = seen {
            *seen = seen.saturating_add(block.len() as u64);
        }
        let mask = borrowed(block, |rows| scan.mask(rows));
        *self = scan.position;
        mask.map(Some)
    }
}

pub(super) fn prepare_paging_observed<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
) -> Result<(Input<S>, ScanPosition, u64, bool, bool), EvalError> {
    let mut seen_during_sort = 0u64;
    let (input, scan) = prepare_with(source, plan, false, true, |scan, input| match input {
        Input::Source(source) => {
            let mut buffer = Vec::new();
            scan.visit_items::<true, S>(source, |step| match step {
                ScanEvent::Scanned(n) => {
                    seen_during_sort = seen_during_sort.saturating_add(n as u64);
                    Ok(())
                }
                ScanEvent::Selected(item) => {
                    buffer.push(item);
                    Ok(())
                }
            })?;
            Ok(buffer)
        }
        Input::Buffered(_) => scan.collect(input),
    })?;
    let direct_source = matches!(&input, Input::Source(_));
    let single_row = matches!(&input, Input::Source(s) if s.as_rows().is_none());
    Ok((
        input,
        scan.position,
        seen_during_sort,
        direct_source,
        single_row,
    ))
}

// `retain_matching` builds a filter-only plan. It can reuse the same bound predicates.
pub(super) fn filters<'a, T: Queryable>(ready: PreparedPlan<'a, T>) -> Selection<'a, T> {
    if let Some(scan) = single_filter(&ready) {
        return scan;
    }
    let plan = ready.plan();
    let recipe = ready.recipe();
    debug_assert!(recipe.sorted.is_empty());
    Selection::start(plan.arena(), &recipe.last)
}

enum Stages<'a, T> {
    Single(Stage<T>),
    Borrowed(&'a [Stage<T>]),
}

impl<T> std::ops::Deref for Stages<'_, T> {
    type Target = [Stage<T>];
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Single(s) => std::slice::from_ref(s),
            Self::Borrowed(stages) => stages,
        }
    }
}

pub(crate) struct Selection<'a, T> {
    arena: Option<&'a PlanArena>,
    stages: Stages<'a, T>,
    checked: bool,
    position: ScanPosition,
}

impl<'a, T: Queryable> Selection<'a, T> {
    fn start(arena: &'a PlanArena, segment: &'a Segment<T>) -> Self {
        Self::resume(arena, segment, segment.start.clone())
    }

    fn resume(arena: &'a PlanArena, segment: &'a Segment<T>, position: ScanPosition) -> Self {
        Self {
            arena: Some(arena),
            stages: Stages::Borrowed(&segment.stages),
            checked: segment.checked,
            position,
        }
    }

    fn single(stage: Stage<T>, arena: Option<&'a PlanArena>) -> Self {
        Self {
            checked: matches!(&stage, Stage::Filter(t) if t.can_error()),
            arena,
            stages: Stages::Single(stage),
            position: ScanPosition::default(),
        }
    }

    // Infallible masks can safely run ahead. A fallible stage must give the consumer
    // a chance to finish before inspecting another row.
    fn width(&self) -> usize {
        if self.checked { 1 } else { WIDTH }
    }

    pub(super) fn mask(&mut self, rows: Rows<'_, T>) -> Result<u64, EvalError> {
        if self.position.done {
            return Ok(0);
        }
        debug_assert!(rows.len() <= self.width());
        self.refine::<0>(rows, low_bits(rows.len()))
    }

    fn refine<const FIRST: usize>(
        &mut self,
        rows: Rows<'_, T>,
        mask: u64,
    ) -> Result<u64, EvalError> {
        self.position
            .refine(&self.stages[FIRST..], mask, |test, active| match test {
                Test::Native(p) => Ok(p.select(rows, active, self.arena)),
                Test::Interpreted { id, .. } => {
                    let arena = self.arena.expect("an interpreted expression has an arena");
                    rows.checked_mask(active, |row| {
                        Ok(crate::ir::eval_expr(&arena.nodes, &arena.params, *id, row)?
                            == Scalar::Bool(true))
                    })
                }
            })
    }

    pub(crate) fn collect<S: MemSource<Entity = T>>(
        &mut self,
        source: S,
    ) -> Result<Vec<S::Item>, EvalError> {
        if self.stages.is_empty() {
            return source.try_into_items();
        }
        let mut output = Vec::new();
        self.items(source, |item| {
            output.push(item);
            Ok(())
        })?;
        Ok(output)
    }

    /// Each block is offered to a consumer once, with its selected indices in source order.
    pub(crate) fn blocks<S: MemSource<Entity = T>>(
        &mut self,
        source: S,
        mut consume: impl FnMut(Rows<'_, T>, u64) -> Result<bool, EvalError>,
    ) -> Result<(), EvalError> {
        self.scan_dyn::<false, S>(source, &mut consume)
    }

    // Only the last streaming segment is bounded. Preparation has already
    // consumed any earlier sort inputs. Keep the native first-match search.
    pub(super) fn count<S: MemSource<Entity = T>>(
        &mut self,
        source: S,
        limit: usize,
    ) -> Result<usize, EvalError> {
        let mut selected = 0;
        match limit {
            0 => {}
            1 => self.scan_dyn::<true, S>(source, &mut |_, _| {
                selected = 1;
                Ok(false)
            })?,
            _ => self.blocks(source, |_, mask| {
                selected += mask.count_ones() as usize;
                Ok(selected < limit)
            })?,
        }
        Ok(selected.min(limit))
    }

    fn scan_dyn<const FIRST_MATCH: bool, S: MemSource<Entity = T>>(
        &mut self,
        source: S,
        consume: RowConsumer<'_, T>,
    ) -> Result<(), EvalError> {
        if let Some(rows) = source.as_rows() {
            let mut start = 0;
            if FIRST_MATCH
                && !self.position.done
                && rows.len() > WIDTH
                && let Some(skip) = self.rejected_prefix(rows)
            {
                if skip == rows.len() {
                    return Ok(());
                }
                let row = rows.slice(skip, skip + 1);
                start = skip + 1;
                if self.refine::<1>(row, 1)? != 0 && !consume(row, 1)? {
                    return Ok(());
                }
            }
            for start in (start..rows.len()).step_by(self.width()) {
                if self.position.done {
                    break;
                }
                let chunk = rows.slice(start, rows.len().min(start.saturating_add(self.width())));
                let mask = self.mask(chunk)?;
                if mask != 0 && !consume(chunk, mask)? {
                    break;
                }
            }
            return Ok(());
        }
        self.batches_dyn::<false, S>(source, &mut |items, mask| {
            borrowed(items, |rows| consume(rows, mask))
        })
    }

    // Only a leading filter can discard a source prefix without changing a window
    // or suppressing an error from a preceding stage.
    fn rejected_prefix(&self, rows: Rows<'_, T>) -> Option<usize> {
        match self.stages.first()? {
            Stage::Filter(Test::Native(p)) => p.seek(rows, self.arena),
            _ => None,
        }
    }

    /// Returns the first selected item without cloning the plan or buffering subsequent rows.
    pub(crate) fn first_item<S: MemSource<Entity = T>>(
        &mut self,
        source: S,
    ) -> Result<Option<S::Item>, EvalError> {
        if let Some(rows) = source.as_rows() {
            let mut target: Option<usize> = None;
            let mut start = 0usize;
            if !self.position.done
                && rows.len() > WIDTH
                && let Some(skip) = self.rejected_prefix(rows)
            {
                if skip == rows.len() {
                    return Ok(None);
                }
                let row = rows.slice(skip, skip + 1);
                start = skip + 1;
                if self.refine::<1>(row, 1)? != 0 {
                    target = Some(skip);
                }
            }
            if target.is_none() {
                for chunk_start in (start..rows.len()).step_by(self.width()) {
                    if self.position.done {
                        break;
                    }
                    let chunk = rows.slice(
                        chunk_start,
                        rows.len().min(chunk_start.saturating_add(self.width())),
                    );
                    let mask = self.mask(chunk)?;
                    if mask != 0 {
                        target = Some(chunk_start + mask.trailing_zeros() as usize);
                        break;
                    }
                }
            }
            let Some(idx) = target else {
                return Ok(None);
            };
            let mut seen = 0usize;
            let mut found = None;
            source.try_visit_until(|item| {
                if seen == idx {
                    found = Some(item);
                    return Ok(false);
                }
                seen += 1;
                Ok(true)
            })?;
            return Ok(found);
        }
        let mut found = None;
        self.batches_dyn::<false, S>(source, &mut |items, mask| {
            if mask != 0 {
                let idx = mask.trailing_zeros() as usize;
                found = Some(items.swap_remove(idx));
                return Ok(false);
            }
            Ok(true)
        })?;
        Ok(found)
    }

    /// Delivers original items (owned or borrowed) to materializers and grouping.
    pub(crate) fn items<S: MemSource<Entity = T>>(
        &mut self,
        source: S,
        mut visit: impl FnMut(S::Item) -> Result<(), EvalError>,
    ) -> Result<(), EvalError> {
        // Nothing remains to select. Leave any upstream scope and its
        // errors with the source, and hand each item straight to the terminal.
        if self.stages.is_empty() {
            return source.try_visit_until(|item| visit(item).map(|()| true));
        }
        self.visit_items::<false, S>(source, |step| match step {
            ScanEvent::Selected(item) => visit(item),
            ScanEvent::Scanned(_) => unreachable!(),
        })
    }

    fn visit_items<const OBSERVE_INPUT: bool, S: MemSource<Entity = T>>(
        &mut self,
        source: S,
        mut event: impl FnMut(ScanEvent<S::Item>) -> Result<(), EvalError>,
    ) -> Result<(), EvalError> {
        if OBSERVE_INPUT && self.position.done {
            return Ok(());
        }
        self.batches_dyn::<OBSERVE_INPUT, S>(source, &mut |items, mask| {
            let len = items.len();
            for (i, item) in items.drain(..).enumerate() {
                if OBSERVE_INPUT {
                    event(ScanEvent::Scanned(1))?;
                }
                if mask & (1 << i) != 0
                    && let Err(error) = event(ScanEvent::Selected(item))
                {
                    // The prepared mask already visited the rest of this block.
                    if OBSERVE_INPUT && i + 1 < len {
                        event(ScanEvent::Scanned(len - i - 1))?;
                    }
                    return Err(error);
                }
            }
            Ok(true)
        })
    }

    fn batches_dyn<const OBSERVE_INPUT: bool, S: MemSource<Entity = T>>(
        &mut self,
        source: S,
        consume: BatchConsumer<'_, S::Item>,
    ) -> Result<(), EvalError> {
        if self.position.done {
            return Ok(());
        }
        // Pulling an opaque input can itself run a checked scope. Never prefetch it.
        let width = if source.as_rows().is_some() {
            self.width()
        } else {
            1
        };
        let mut items = Vec::with_capacity(width);
        let mut flush = |items: &mut Vec<S::Item>| -> Result<bool, EvalError> {
            let mask = borrowed(items, |rows| self.mask(rows))?;
            let more = !(OBSERVE_INPUT || mask != 0) || consume(items, mask)?;
            items.clear();
            Ok(more && !self.position.done)
        };
        source.try_visit_until(|item| {
            items.push(item);
            if items.len() == width {
                flush(&mut items)
            } else {
                Ok(true)
            }
        })?;
        if !items.is_empty() {
            flush(&mut items)?;
        }
        Ok(())
    }
}
