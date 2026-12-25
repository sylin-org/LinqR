use super::*;

// A cursor keeps one selection across chunks. A materialized join starts a new
// selection after each sort. Both use the same field expressions and windows.
impl RowSelection<ExprId> {
    pub(super) fn apply_joined<T: Queryable>(
        &mut self,
        plan: &LogicalPlan<T>,
        mut rows: Vec<Vec<Scalar>>,
    ) -> Result<Vec<Vec<Scalar>>, EvalError> {
        self.retain(&mut rows, |id, row| {
            scalar_value(plan.arena(), None, row, *id).map(|v| v == Scalar::Bool(true))
        })?;
        Ok(rows)
    }

    pub(super) fn decode_chunk<T: Queryable, Out: FromRow>(
        &mut self,
        plan: &LogicalPlan<T>,
        rows: Vec<Vec<Scalar>>,
        buffer: &mut VecDeque<Out>,
    ) -> Result<(), SeamError> {
        let kept = self.apply_joined(plan, rows)?;
        project_and_decode(plan, None, kept, |v| buffer.push_back(v))
    }
}

pub(super) fn eval_scalar_stages<T: Queryable>(
    plan: &LogicalPlan<T>,
    rows: Vec<Vec<Scalar>>,
    fetch: Fetch,
) -> Result<(Option<u16>, Vec<Vec<Scalar>>), EvalError> {
    plan.validate()?;
    let limit = match fetch {
        Fetch::First => 1,
        Fetch::All => plan.count_limit().unwrap_or(usize::MAX),
    };
    select_scalar_rows(plan.arena(), plan.stages(), None, rows, limit)
}

fn project_and_decode<T: Queryable, Out: FromRow>(
    plan: &LogicalPlan<T>,
    active_gen: Option<u16>,
    rows: Vec<Vec<Scalar>>,
    mut deliver: impl FnMut(Out),
) -> Result<(), SeamError> {
    let arena = plan.arena();
    let mut project =
        crate::ir::projector(&arena.nodes, &arena.params, active_gen, plan.projections());
    for mut row in rows {
        if !plan.projections().is_empty() {
            project(&mut row)?;
        }
        deliver(Out::take_row(&mut row)?);
    }
    Ok(())
}

pub(super) fn decode_rows<T: Queryable, Out: FromRow>(
    plan: &LogicalPlan<T>,
    rows: Vec<Vec<Scalar>>,
    fetch: Fetch,
) -> Result<Vec<Out>, SeamError> {
    let (active_gen, rows) = eval_scalar_stages(plan, rows, fetch)?;
    let mut out = Vec::with_capacity(rows.len());
    project_and_decode(plan, active_gen, rows, |v| out.push(v))?;
    Ok(out)
}

pub(super) fn count_joined<T: Queryable>(
    plan: &LogicalPlan<T>,
    rows: Vec<Vec<Scalar>>,
) -> Result<usize, SeamError> {
    let (generation, selected) = eval_scalar_stages(plan, rows, Fetch::All)?;
    checked_count(plan, generation, &selected)
}

pub(super) fn checked_count<T: Queryable>(
    plan: &LogicalPlan<T>,
    generation: Option<u16>,
    selected: &[Vec<Scalar>],
) -> Result<usize, SeamError> {
    let checks: Vec<_> = plan.projection_checks().collect();
    if !checks.is_empty() {
        for row in selected {
            for &id in &checks {
                scalar_value(plan.arena(), generation, row, id)?;
            }
        }
    }
    Ok(selected.len())
}

pub(super) fn eval_aggregates_and_decode<T: Queryable, Out: FromRow>(
    plan: &LogicalPlan<T>,
    active_gen: Option<u16>,
    rows: Vec<Vec<Scalar>>,
) -> Result<Out, SeamError> {
    let ops = plan.measures();
    let mut accs: Vec<_> = ops.iter().copied().map(AggregateAcc::from_op).collect();
    for row in &rows {
        AggregateAcc::step_row(&mut accs, ops, plan.projection_checks(), |id| {
            scalar_value(plan.arena(), active_gen, row, id)
        })?;
    }
    let mut vals = accs
        .into_iter()
        .map(AggregateAcc::finish)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Out::take_row(&mut vals)?)
}

// A barrier needs all rows before the first output. Otherwise one
// selection carries the same window across every chunk.
pub(super) fn streaming<T: Queryable>(plan: &LogicalPlan<T>) -> Option<RowSelection<ExprId>> {
    (!plan.stages().iter().any(LogicalStage::is_barrier))
        .then(|| RowSelection::for_stages(plan.stages()))
}

pub(super) fn bounded_fetch<T: Queryable>(
    plan: &LogicalPlan<T>,
    fetch: Fetch,
) -> Option<LogicalPlan<T>> {
    if plan.stages().iter().any(LogicalStage::is_barrier) {
        return None;
    }
    match fetch {
        Fetch::First => {
            let mut effective = plan.clone();
            crate::collections::limit_to_first(&mut effective);
            Some(effective)
        }
        Fetch::All => plan
            .stages()
            .iter()
            .any(|s| matches!(s, LogicalStage::Take(_)))
            .then(|| plan.clone()),
    }
}

pub(super) fn bounded_count<T: Queryable>(plan: &LogicalPlan<T>) -> Option<RowSelection<ExprId>> {
    let limit = plan.count_limit()?;
    let mut selection = streaming(plan)?;
    selection.take(limit);
    Some(selection)
}
