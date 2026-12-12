//! Block-at-a-time selection. A bit identifies a source row in the current block.
//! Sorts buffer their input. Filters, windows and the terminal consume a stream in stage order.
mod block;
mod predicate;

use super::MemSource;
use crate::entity::Queryable;
use crate::ir::{EvalError, ExprId, LogicalPlan, LogicalStage, PlanArena, Scalar};
pub use block::Rows;
use block::{borrowed, drop_first, low_bits, WIDTH};
use predicate::Predicate;
pub use predicate::{scalar_field, scalar_field_by_col, ColumnVisitor, Field, NativeRead, Key};

enum Stage<T> {
    Filter(Predicate<T>),
    Checked(ExprId),
    Skip(usize),
    Take { slot: usize, can_stop: bool },
}

/// A sort consumes all preceding rows. Subsequent stages start a fresh stream over its output.
pub(crate) enum Input<S: MemSource> {
    Source(S),
    Buffered(Vec<S::Item>),
}
impl<S: MemSource> crate::query::LinqSource for Input<S> {
    type Entity = S::Entity;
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
    last: Segment<T>,
}

struct Segment<T> {
    stages: Vec<Stage<T>>,
    windows: Vec<usize>,
    first_checked: Option<usize>,
    empty: bool,
}

impl<T> Default for Segment<T> {
    fn default() -> Self {
        Self { stages: Vec::new(), windows: Vec::new(), first_checked: None, empty: false }
    }
}

impl<T: Queryable> Recipe<T> {
    pub(crate) fn bind(plan: &LogicalPlan<T>) -> Self {
        let mut sorted = Vec::new();
        let mut segment = Segment::default();
        for (i, stage) in plan.stages().iter().enumerate() {
            let op = match stage {
                LogicalStage::Sort(_) => {
                    sorted.push((std::mem::take(&mut segment), i));
                    continue;
                }
                LogicalStage::Filter(id) => match Predicate::bind(plan.arena(), *id) {
                    Some(p) => Stage::Filter(p),
                    None => {
                        segment.first_checked.get_or_insert(segment.stages.len());
                        Stage::Checked(*id)
                    }
                },
                LogicalStage::Skip(n) => {
                    let slot = segment.windows.len();
                    segment.windows.push(*n);
                    Stage::Skip(slot)
                }
                LogicalStage::Take(n) => {
                    let slot = segment.windows.len();
                    segment.windows.push(*n);
                    let can_stop = segment.first_checked.is_none();
                    segment.empty |= can_stop && *n == 0;
                    Stage::Take { slot, can_stop }
                }
                LogicalStage::Group(_) => {
                    unreachable!("grouped plans execute via try_eval_grouped_scalars")
                }
            };
            segment.stages.push(op);
        }
        Self { sorted, last: segment }
    }
}

impl<T: Queryable> LogicalPlan<T> {
    /// Evaluates a filter-only plan in source-order blocks of at most 64 rows.
    /// Each item contains the starting row index and a mask with one bit per selected row.
    pub fn selection_masks<'a>(
        &'a self,
        rows: &'a [T],
    ) -> Result<impl Iterator<Item = (usize, Result<u64, EvalError>)> + 'a, crate::PlanAlgebraError> {
        if !self.is_filter_only() {
            return Err(crate::PlanAlgebraError::ExpectedFilterOnly);
        }
        let segment = &self.recipe().last;
        let arena = self.arena();
        Ok(rows.chunks(WIDTH).enumerate().map(move |(block, rows)| {
            let mut selection = Selection::start(arena, segment);
            let mask = selection.mask(Rows::Values(rows));
            (block * WIDTH, selection.finish().map(|()| mask))
        }))
    }
}

fn single_filter<T: Queryable>(plan: &LogicalPlan<T>) -> Option<Selection<'_, T>> {
    if let Some(p) = plan.known_filter().and_then(Predicate::from_known) {
        return Some(Selection::single(Stage::Filter(p), None));
    }
    // Once ordinary capture has identified a single filter, a one-shot execution
    // can carry its stage inline, too. A shared tree amortizes binding across runs.
    if plan.is_shared() { return None; }
    let [LogicalStage::Filter(id)] = plan.stages() else { return None; };
    let arena = plan.arena();
    let stage = Predicate::bind(arena, *id).map_or(Stage::Checked(*id), Stage::Filter);
    Some(Selection::single(stage, Some(arena)))
}

pub(crate) fn prepare<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
) -> Result<(Input<S>, Selection<'_, S::Entity>), EvalError> {
    prepare_with(source, plan, true, true, |scan, input| scan.collect(input))
}

/// Demand-pruned preparation for cardinality terminals (`count`, `exists`, `at_least`, `is_unique`)
/// where output order is unobserved. Trailing unwindowed sorts whose keys cannot fail are skipped.
pub(crate) fn prepare_unordered<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
) -> Result<(Input<S>, Selection<'_, S::Entity>), EvalError> {
    prepare_with(source, plan, true, false, |scan, input| scan.collect(input))
}

fn sort_key_can_error<T: Queryable>(arena: &PlanArena, key: ExprId) -> bool {
    if arena.can_error(key) {
        return true;
    }
    let mut fallible = false;
    arena.visit_fields(key, &mut |field| fallible |= T::scan_field(field).is_none());
    fallible
}

fn prepare_with<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
    allow_inline: bool,
    order_sensitive: bool,
    mut collect: impl FnMut(&mut Selection<'_, S::Entity>, Input<S>) -> Result<Vec<S::Item>, EvalError>,
) -> Result<(Input<S>, Selection<'_, S::Entity>), EvalError> {
    plan.validate()?;
    let mut input = Input::Source(source);
    if allow_inline {
        if let Some(scan) = single_filter(plan) {
            return Ok((input, scan));
        }
    }
    let recipe = plan.recipe();
    let arena = plan.arena();
    if !order_sensitive
        && recipe.sorted.len() == 1
        && recipe.last.stages.is_empty()
    {
        let (segment, sort_at) = &recipe.sorted[0];
        let LogicalStage::Sort(keys) = &plan.stages()[*sort_at] else { unreachable!() };
        if !keys.iter().any(|k| sort_key_can_error::<S::Entity>(arena, k.expr)) {
            return Ok((input, Selection::start(arena, segment)));
        }
    }
    for (idx, (segment, sort_at)) in recipe.sorted.iter().enumerate() {
        let LogicalStage::Sort(keys) = &plan.stages()[*sort_at] else { unreachable!() };
        let later_windowed = recipe.sorted[idx + 1..]
            .iter()
            .any(|(seg, _)| !seg.windows.is_empty())
            || !recipe.last.windows.is_empty();
        let mut buffer = collect(&mut Selection::start(arena, segment), input)?;
        if order_sensitive
            || later_windowed
            || keys.iter().any(|k| sort_key_can_error::<S::Entity>(arena, k.expr))
        {
            crate::ir::sort_rows_by_keys(&mut buffer, &arena.nodes, &arena.params, keys)?;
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
                ScanEvent::Selected(item) => { buffer.push(item); Ok(()) }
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

/// Retains the mutable scan state between pulls. Each call borrows its immutable recipe
/// from the plan, so a pager can own the plan and resume without self-references.
pub(super) struct ScanPosition {
    windows: Vec<usize>,
    stop_before: usize,
    error: Option<EvalError>,
    done: bool,
}

impl ScanPosition {
    fn from_scan<T>(scan: Selection<'_, T>) -> Self {
        Self {
            windows: scan.windows,
            stop_before: scan.stop_before,
            error: scan.error,
            done: scan.done,
        }
    }

    pub(super) fn next_block<T: Queryable, I: super::MemItem<T>>(
        &mut self,
        plan: &LogicalPlan<T>,
        input: &mut dyn Iterator<Item = I>,
        block: &mut Vec<I>,
    ) -> Result<Option<u64>, EvalError> {
        if self.done {
            return self.error.take().map_or(Ok(None), Err);
        }
        block.extend(input.take(WIDTH));
        if block.is_empty() {
            self.done = true;
            return self.error.take().map_or(Ok(None), Err);
        }
        let segment = &plan.recipe().last;
        let mut scan = Selection {
            arena: Some(plan.arena()),
            stages: Stages::Borrowed(&segment.stages),
            windows: std::mem::take(&mut self.windows),
            first_checked: segment.first_checked,
            stop_before: self.stop_before,
            error: self.error.take(),
            done: self.done,
        };
        let mask = borrowed(block, |rows| scan.mask(rows));
        *self = Self::from_scan(scan);
        Ok(Some(mask))
    }
}

pub(super) fn prepare_paging<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
) -> Result<(Input<S>, ScanPosition), EvalError> {
    let (input, scan) =
        prepare_with(source, plan, false, true, |scan, input| scan.collect(input))?;
    Ok((input, ScanPosition::from_scan(scan)))
}

// `retain_query` builds a filter-only plan. It can reuse the same bound predicates.
pub(super) fn filters<T: Queryable>(plan: &LogicalPlan<T>) -> Selection<'_, T> {
    if let Some(scan) = single_filter(plan) { return scan; }
    let recipe = plan.recipe();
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
        match self { Self::Single(s) => std::slice::from_ref(s), Self::Borrowed(stages) => stages }
    }
}

pub(crate) struct Selection<'a, T> {
    arena: Option<&'a PlanArena>,
    stages: Stages<'a, T>,
    windows: Vec<usize>,
    first_checked: Option<usize>,
    // When a later stage fails or a terminal stops, earlier filters can still produce an error
    // on a later block. Only those preceding stages are allowed to run from then on.
    stop_before: usize,
    error: Option<EvalError>,
    done: bool,
}

impl<'a, T: Queryable> Selection<'a, T> {
    fn start(arena: &'a PlanArena, segment: &'a Segment<T>) -> Self {
        Self { arena: Some(arena), stages: Stages::Borrowed(&segment.stages),
            windows: segment.windows.clone(), first_checked: segment.first_checked,
            stop_before: usize::MAX, error: None, done: segment.empty }
    }

    fn single(stage: Stage<T>, arena: Option<&'a PlanArena>) -> Self {
        let first_checked = matches!(stage, Stage::Checked(_)).then_some(0);
        Self { arena, stages: Stages::Single(stage), windows: Vec::new(),
            first_checked, stop_before: usize::MAX, error: None, done: false }
    }

    fn stop(&mut self, stage: usize, error: Option<EvalError>) {
        self.stop_before = stage;
        self.error = error;
        self.done |= self.first_checked.map_or(true, |first| first >= stage);
    }

    pub(super) fn finish(&mut self) -> Result<(), EvalError> {
        self.error.take().map_or(Ok(()), Err)
    }

    pub(super) fn mask(&mut self, rows: Rows<'_, T>) -> u64 {
        self.refine::<0>(rows, low_bits(rows.len()))
    }

    fn refine<const FIRST: usize>(&mut self, rows: Rows<'_, T>, mut mask: u64) -> u64 {
        for (i, stage) in self
            .stages
            .iter()
            .enumerate()
            .take(self.stop_before)
            .skip(FIRST)
        {
            if mask == 0 {
                break;
            }
            match stage {
                Stage::Filter(p) => mask = p.select(rows, mask),
                Stage::Checked(id) => match rows.checked_mask(mask, |row| {
                    let arena = self.arena.expect("a checked expression has an arena");
                    Ok(crate::ir::eval_expr(&arena.nodes, &arena.params, *id, row)? == Scalar::Bool(true))
                }) {
                    Ok(matched) => mask = matched,
                    Err(error) => {
                        self.stop(i, Some(error));
                        return 0;
                    }
                },
                Stage::Skip(slot) => {
                    let n = &mut self.windows[*slot];
                    if *n != 0 {
                        let drop = (*n).min(mask.count_ones() as usize);
                        *n -= drop;
                        mask = drop_first(mask, drop);
                    }
                }
                Stage::Take { slot, can_stop } => {
                    let remaining = &mut self.windows[*slot];
                    let count = mask.count_ones() as usize;
                    if *remaining < count {
                        mask ^= drop_first(mask, *remaining);
                    }
                    *remaining -= (*remaining).min(count);
                    self.done |= *can_stop && *remaining == 0;
                }
            }
        }
        if self.stop_before == usize::MAX {
            mask
        } else {
            0
        }
    }

    fn consumed(&mut self, result: Result<bool, EvalError>) {
        match result {
            Ok(true) => {}
            Ok(false) => self.stop(self.stages.len(), None),
            Err(error) => self.stop(self.stages.len(), Some(error)),
        }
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
        consume: impl FnMut(Rows<'_, T>, u64) -> Result<bool, EvalError>,
    ) -> Result<(), EvalError> {
        self.scan::<false, S>(source, consume)
    }

    pub(super) fn has_match<S: MemSource<Entity = T>>(
        &mut self,
        source: S,
    ) -> Result<bool, EvalError> {
        let mut found = false;
        self.scan::<true, S>(source, |_, _| {
            found = true;
            Ok(false)
        })?;
        Ok(found)
    }

    fn scan<const FIRST_MATCH: bool, S: MemSource<Entity = T>>(
        &mut self,
        source: S,
        mut consume: impl FnMut(Rows<'_, T>, u64) -> Result<bool, EvalError>,
    ) -> Result<(), EvalError> {
        if let Some(rows) = source.as_rows() {
            let mut start = 0;
            if FIRST_MATCH && !self.done && rows.len() > WIDTH {
                if let Some(skip) = self.rejected_prefix(rows) {
                    if skip == rows.len() {
                        return self.finish();
                    }
                    let row = rows.slice(skip, skip + 1);
                    start = skip + 1;
                    // The leading filter has already selected this row. Later stages
                    // can still exclude it, or require scanning on for an earlier error.
                    if self.refine::<1>(row, 1) != 0 {
                        self.consumed(consume(row, 1));
                    }
                }
            }
            for start in (start..rows.len()).step_by(WIDTH) {
                if self.done {
                    break;
                }
                let chunk = rows.slice(start, rows.len().min(start.saturating_add(WIDTH)));
                let mask = self.mask(chunk);
                if mask != 0 {
                    self.consumed(consume(chunk, mask));
                }
            }
            return self.finish();
        }
        self.batches::<false, S>(source, |items, mask| {
            borrowed(items, |rows| consume(rows, mask))
        })
    }

    // Only a leading filter can discard a source prefix without changing a window
    // or suppressing an error from a preceding stage.
    fn rejected_prefix(&self, rows: Rows<'_, T>) -> Option<usize> {
        match self.stages.first()? {
            Stage::Filter(p) => p.seek(rows),
            _ => None,
        }
    }

    /// Delivers original items (owned or borrowed) to materializers and grouping.
    pub(crate) fn items<S: MemSource<Entity = T>>(
        &mut self,
        source: S,
        mut visit: impl FnMut(S::Item) -> Result<(), EvalError>,
    ) -> Result<(), EvalError> {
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
        if OBSERVE_INPUT && self.done {
            return self.finish();
        }
        self.batches::<OBSERVE_INPUT, S>(source, |items, mask| {
            let len = items.len();
            for (i, item) in items.drain(..).enumerate() {
                if OBSERVE_INPUT {
                    event(ScanEvent::Scanned(1))?;
                }
                if mask & (1 << i) != 0 {
                    if let Err(error) = event(ScanEvent::Selected(item)) {
                        // The prepared mask already visited the rest of this block.
                        if OBSERVE_INPUT && i + 1 < len {
                            event(ScanEvent::Scanned(len - i - 1))?;
                        }
                        return Err(error);
                    }
                }
            }
            Ok(true)
        })
    }

    fn batches<const OBSERVE_INPUT: bool, S: MemSource<Entity = T>>(
        &mut self,
        source: S,
        mut consume: impl FnMut(&mut Vec<S::Item>, u64) -> Result<bool, EvalError>,
    ) -> Result<(), EvalError> {
        let mut items = Vec::with_capacity(WIDTH);
        let mut flush = |items: &mut Vec<S::Item>| {
            if items.is_empty() || self.done {
                return false;
            }
            let mask = borrowed(items, |rows| self.mask(rows));
            if OBSERVE_INPUT || mask != 0 {
                self.consumed(consume(items, mask));
            }
            items.clear();
            !self.done
        };
        source.try_visit_until(|item| {
            items.push(item);
            if items.len() == WIDTH {
                Ok(flush(&mut items))
            } else {
                Ok(true)
            }
        })?;
        flush(&mut items);
        self.finish()
    }
}
