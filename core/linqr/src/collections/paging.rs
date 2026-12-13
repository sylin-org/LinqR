use super::{prepared, project_item, watch, MemSource};
use crate::entity::FromRow;
use crate::ir::{EvalError, LogicalPlan, Plan, Projected, WholeRowMode};
use crate::paging::{Pager, PagingSource};
use std::collections::VecDeque;

type Rows<'a, T> = Box<dyn Iterator<Item = Result<T, EvalError>> + 'a>;

fn pager<'a, S: MemSource + 'a, Out: 'a>(
    source: S,
    plan: LogicalPlan<S::Entity>,
    mut project: impl FnMut(S::Item, &LogicalPlan<S::Entity>) -> Result<Out, EvalError> + 'a,
) -> Pager<Rows<'a, Out>>
where
    S::Item: 'a,
{
    let facts = watch::facts(&source, &plan);
    let rows = source.page_rows(plan.clone());
    let reader = rows.map(move |row| project(row?, &plan));
    Pager::new(facts, Box::new(reader))
}

pub(super) fn page_rows<'a, S: MemSource + 'a>(
    source: S, plan: LogicalPlan<S::Entity>,
) -> Rows<'a, S::Item> where S::Item: 'a {
    let mut source = Some(source);
    let mut scan = None;
    let mut block = Vec::new();
    let mut selected = VecDeque::new();
    let reader = std::iter::from_fn(move || {
        if let Some(source) = source.take() {
            let opened = prepared::prepare_paging(source, &plan).and_then(|(input, position)| {
                let rows = match input {
                    prepared::Input::Source(source) => source.page_items()?,
                    prepared::Input::Buffered(rows) => Box::new(rows.into_iter()),
                };
                Ok((rows, position))
            });
            match opened {
                Ok(opened) => scan = Some(opened),
                Err(error) => return Some(Err(error)),
            }
        }
        let (rows, position) = scan.as_mut()?;
        loop {
            if let Some(item) = selected.pop_front() {
                return Some(Ok(item));
            }
            let mask = match position.next_block(&plan, rows.as_mut(), &mut block) {
                Ok(Some(mask)) => mask,
                Ok(None) => return None,
                Err(error) => return Some(Err(error)),
            };
            selected.extend(
                block
                    .drain(..)
                    .enumerate()
                    .filter_map(|(index, item)| (mask & (1 << index) != 0).then_some(item)),
            );
        }
    });
    Box::new(reader)
}

impl<S: MemSource, M: WholeRowMode> PagingSource<S::Entity, M> for S {
    type Pager<'a>
        = Pager<Rows<'a, S::Item>>
    where
        Self: 'a,
        M: 'a;

    fn open_pager<'a>(self, plan: Plan<S::Entity, S::Entity, M>) -> Self::Pager<'a>
    where
        Self: 'a,
        S::Entity: 'a,
        M: 'a,
    {
        pager(self, plan.logical, |item, _| Ok(item))
    }
}

impl<S: MemSource, Out: FromRow> PagingSource<Out, Projected> for S {
    type Pager<'a>
        = Pager<Rows<'a, Out>>
    where
        Self: 'a,
        Out: 'a;

    fn open_pager<'a>(self, plan: Plan<S::Entity, Out, Projected>) -> Self::Pager<'a>
    where
        Self: 'a,
        Out: 'a,
    {
        if plan.has_group() {
            let facts = watch::facts(&self, &plan);
            let mut source = Some((self, plan.logical));
            let mut iter: Option<std::vec::IntoIter<Vec< crate::ir::Scalar >>> = None;
            let reader = std::iter::from_fn(move || {
                if let Some((src, logical)) = source.take() {
                    match super::try_eval_grouped_scalars(src, &logical) {
                        Ok(rows) => iter = Some(rows.into_iter()),
                        Err(err) => return Some(Err(err)),
                    }
                }
                let row = iter.as_mut()?.next()?;
                Some(Out::try_from_row(&mut row.into_iter()).map_err(EvalError::from))
            });
            return Pager::new(facts, Box::new(reader));
        }
        let mut scratch = Vec::new();
        pager(self, plan.logical, move |item, plan| {
            project_item(item, plan, &mut scratch)
        })
    }
}
