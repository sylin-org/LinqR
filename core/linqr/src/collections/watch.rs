use super::{prepared, project_item, MemSource};
use crate::entity::FromRow;
use crate::ir::{EvalError, LogicalPlan, LogicalStage, Plan, Projected, WholeRowMode};
use crate::watch::{Progress, RunFacts, WatchSource, Watcher};

pub(super) fn facts<S: MemSource>(source: &S, plan: &LogicalPlan<S::Entity>) -> RunFacts {
    let input = source.exact_len();
    let mut upper = input;
    let mut exact = input.is_some();
    if plan.known_filter().is_some() {
        exact = false;
    } else if !plan.is_empty_plan() {
        for stage in plan.stages() {
            match stage {
                LogicalStage::Filter(_) | LogicalStage::Group(_) => exact = false,
                LogicalStage::Sort(_) => {}
                LogicalStage::Skip(n) => upper = upper.map(|limit| limit.saturating_sub(*n)),
                LogicalStage::Take(n) => upper = Some(upper.map_or(*n, |limit| limit.min(*n))),
            }
        }
    }
    let output = if exact || upper == Some(0) {
        upper
    } else {
        None
    };
    match (input, output) {
        (Some(input), output) => RunFacts::collection(input as u64, output.map(|n| n as u64)),
        (None, Some(output)) => RunFacts::stream().with_output_total(output as u64),
        (None, None) => RunFacts::stream(),
    }
}

fn run<S: MemSource, T>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
    watcher: Watcher<'_, T>,
    mut output: impl FnMut(S::Item) -> Result<T, EvalError>,
) -> Result<Progress, EvalError> {
    let mut observer = watcher.begin(facts(&source, plan));
    prepared::observe(source, plan, |event| {
        match event {
            prepared::ScanEvent::Scanned(n) => observer.advance_input(n as u64),
            prepared::ScanEvent::Selected(item) => observer.emit(output(item)?),
        }
        Ok(())
    })?;
    Ok(observer.finish())
}

impl<S: MemSource, M: WholeRowMode> WatchSource<S::Entity, M> for S {
    type Item = <S as MemSource>::Item;
    type Error = EvalError;
    type Run<'a>
        = Result<Progress, EvalError>
    where
        Self: 'a,
        M: 'a,
        <Self as WatchSource<S::Entity, M>>::Item: 'a;

    fn run_watch<'a>(
        self,
        plan: Plan<S::Entity, S::Entity, M>,
        watcher: Watcher<'a, <Self as WatchSource<S::Entity, M>>::Item>,
    ) -> Self::Run<'a>
    where
        Self: 'a,
        M: 'a,
        <Self as WatchSource<S::Entity, M>>::Item: 'a,
        S::Entity: 'a,
    {
        run(self, &plan, watcher, Ok)
    }
}

impl<S: MemSource, Out: FromRow> WatchSource<Out, Projected> for S {
    type Item = Out;
    type Error = EvalError;
    type Run<'a>
        = Result<Progress, EvalError>
    where
        Self: 'a,
        Out: 'a;

    fn run_watch<'a>(
        self,
        plan: Plan<S::Entity, Out, Projected>,
        watcher: Watcher<'a, Out>,
    ) -> Self::Run<'a>
    where
        Self: 'a,
        Out: 'a,
    {
        if plan.has_group() {
            let mut observer = watcher.begin(facts(&self, &plan));
            let (generation, groups) = super::grouped_population(self, &plan, usize::MAX,
                Some(&mut |n| observer.advance_input(n as u64)))?;
            let arena = plan.arena();
            let rows = crate::ir::project_group_rows(
                &arena.nodes, &arena.params, generation, groups, plan.projections(),
            )?;
            for row in rows {
                observer.emit(Out::try_from_row(&mut row.into_iter())?);
            }
            return Ok(observer.finish());
        }
        let mut values = Vec::new();
        run(self, &plan, watcher, |item| {
            project_item(item, &plan, &mut values)
        })
    }
}
