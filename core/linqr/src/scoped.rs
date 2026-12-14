//! Sealed mandatory row scoping for in-memory and streaming sources.
//!
//! [`Scoped`] keeps its [`Filter`] private so user query stages — including `.or(..)` and
//! leading `.take(..)` / `.skip(..)` windows — can never inspect, widen, or bypass it.
//! Storage enforces mandatory row filters on each relation before lowering its user stages.

use crate::collections::{try_run, MemSource, Owned};
use crate::entity::Queryable;
use crate::ir::{
    EvalError, Filter, LogicalPlan, LogicalStage, OrderState, Plan, PlanArena,
};
use crate::query::{IntoFilter, LinqSource, PlanAlgebraError};
use std::borrow::Borrow;

/// A source carrying a private mandatory row filter ahead of stage 0.
pub struct Scoped<S: LinqSource> {
    source: S,
    filter: Filter<S::Entity>,
}

impl<S: LinqSource + Clone> Clone for Scoped<S> {
    fn clone(&self) -> Self {
        Self::new(self.source.clone(), self.filter.clone())
    }
}

impl<S: LinqSource> LinqSource for Scoped<S> {
    type Entity = S::Entity;
    type Family = S::Family;
}

impl<S: LinqSource + Clone> LinqSource for &Scoped<S> {
    type Entity = S::Entity;
    type Family = S::Family;
}

impl<S: LinqSource> Scoped<S> {
    pub(crate) fn new(source: S, mandatory_scope: Filter<S::Entity>) -> Self {
        Self {
            source,
            filter: mandatory_scope,
        }
    }

    fn narrow(self, filter: &Filter<S::Entity>) -> Self {
        Self::new(self.source, self.filter.then(filter))
    }

    pub(crate) fn into_scoped_parts(self) -> (S, Filter<S::Entity>) {
        (self.source, self.filter)
    }
}

/// Marker for base in-memory collections that accept mandatory row scopes and boundary permits.
/// Intermediate pipeline nodes (`MemoryRelated`, `JoinedSource`, `Aggregated`, projected `Query`)
/// intentionally do not implement this trait so scopes cannot attach mid-pipeline after a window.
#[doc(hidden)]
pub trait BaseMemSource: MemSource {}

/// Shared capture and validation for a sealed source. Each provider
/// determines where its private filter belongs (for example, on a join input).
pub trait ScopeExt: LinqSource {
    type Scoped: LinqSource<Entity = Self::Entity>;

    fn scoped<R, F>(self, f: F) -> Self::Scoped
    where
        R: IntoFilter<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> R,
    {
        self.scoped_filter(&Self::Entity::filter(f))
    }

    /// Apply this restriction before the first user stage. Existing restrictions remain.
    fn scoped_filter(self, filter: &Filter<Self::Entity>) -> Self::Scoped;

    fn try_scoped_plan(self, plan: &Plan<Self::Entity>) -> Result<Self::Scoped, PlanAlgebraError> {
        Ok(self.scoped_filter(&Filter::try_from(plan.clone())?))
    }
}

impl<S: BaseMemSource> ScopeExt for S {
    type Scoped = Scoped<S>;

    fn scoped_filter(self, filter: &Filter<S::Entity>) -> Self::Scoped {
        Scoped::new(self, filter.clone())
    }
}

impl<S: LinqSource + Clone> ScopeExt for &Scoped<S> {
    type Scoped = Scoped<S>;

    fn scoped_filter(self, filter: &Filter<S::Entity>) -> Self::Scoped {
        self.clone().narrow(filter)
    }
}

// Owned collections move their rows. Narrowing them never requires a clone.
impl<C> ScopeExt for Scoped<Owned<C>>
where
    Owned<C>: MemSource,
{
    type Scoped = Self;

    fn scoped_filter(self, filter: &Filter<Self::Entity>) -> Self {
        self.narrow(filter)
    }
}

impl<S: MemSource> MemSource for Scoped<S> {
    type Item = S::Item;
    const ORDER: OrderState = S::ORDER;

    fn validate_input(&self) -> Result<(), EvalError> {
        self.source.validate_input()?;
        self.filter.validate()
    }

    fn exact_len(&self) -> Option<usize> {
        if self.filter.is_identity() { self.source.exact_len() } else { None }
    }

    fn as_rows(&self) -> Option<crate::collections::prepared::Rows<'_, Self::Entity>> {
        if self.filter.is_identity() { self.source.as_rows() } else { None }
    }

    fn open_mem_cursor<'a, Out: 'a>(
        self,
        plan: LogicalPlan<Self::Entity>,
        facts: crate::monitor::RunFacts,
        map: impl FnMut(Self::Item, &LogicalPlan<Self::Entity>) -> Result<Out, EvalError> + 'a,
    ) -> Result<(crate::monitor::RunFacts, crate::collections::MemRowCursor<'a, Out>), EvalError>
    where
        Self: 'a,
        Self::Item: 'a,
    {
        self.validate_input()?;
        let merged = if self.filter.is_identity() {
            plan
        } else {
            prepend_scope_logical(&self.filter, &plan)
        };
        self.source.open_mem_cursor(merged, facts, map)
    }

    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> {
        try_run(self.source, &self.filter)
    }

    fn try_visit_until(
        self,
        mut visit: impl FnMut(Self::Item) -> Result<bool, EvalError>,
    ) -> Result<(), EvalError> {
        if self.filter.is_identity() {
            return self.source.try_visit_until(visit);
        }
        let mut keep = crate::collections::keeper(self.filter.prepare()?);
        self.source.try_visit_until(|item| {
            if keep(item.borrow())? {
                visit(item)
            } else {
                Ok(true)
            }
        })
    }

    fn try_for_each_item(
        self,
        mut visit: impl FnMut(Self::Item) -> Result<(), EvalError>,
    ) -> Result<(), EvalError> {
        self.try_visit_until(|item| visit(item).map(|()| true))
    }
}

impl<S: MemSource + Clone> MemSource for &Scoped<S> {
    type Item = S::Item;
    const ORDER: OrderState = S::ORDER;

    fn validate_input(&self) -> Result<(), EvalError> {
        Scoped::<S>::validate_input(self)
    }

    fn exact_len(&self) -> Option<usize> {
        Scoped::<S>::exact_len(self)
    }

    fn as_rows(&self) -> Option<crate::collections::prepared::Rows<'_, Self::Entity>> {
        Scoped::<S>::as_rows(self)
    }

    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> {
        Scoped::clone(self).try_into_items()
    }

    fn open_mem_cursor<'a, Out: 'a>(
        self,
        plan: LogicalPlan<Self::Entity>,
        facts: crate::monitor::RunFacts,
        map: impl FnMut(Self::Item, &LogicalPlan<Self::Entity>) -> Result<Out, EvalError> + 'a,
    ) -> Result<(crate::monitor::RunFacts, crate::collections::MemRowCursor<'a, Out>), EvalError>
    where
        Self: 'a,
        Self::Item: 'a,
    {
        Scoped::clone(self).open_mem_cursor(plan, facts, map)
    }

    fn try_visit_until(
        self,
        visit: impl FnMut(Self::Item) -> Result<bool, EvalError>,
    ) -> Result<(), EvalError> {
        Scoped::clone(self).try_visit_until(visit)
    }

    fn try_for_each_item(
        self,
        visit: impl FnMut(Self::Item) -> Result<(), EvalError>,
    ) -> Result<(), EvalError> {
        Scoped::clone(self).try_for_each_item(visit)
    }
}

/// Prepends `scope`'s filter stages ahead of stage 0 of `user_plan`, shifting `projection_start`
/// so downstream stages and projections remain aligned. Used by scoped sources.
#[doc(hidden)]
pub fn prepend_scope_logical<T: Queryable>(
    scope: &Filter<T>,
    user_plan: &LogicalPlan<T>,
) -> LogicalPlan<T> {
    let mut out = Plan::<T>::new();
    let data = out.logical.data_mut();
    data.arena = PlanArena::for_schema(T::schema());
    if let Some(error) = scope.capture_error().or(user_plan.capture_error()) { data.arena.refuse(error); }
    let mut prepended = 0usize;
    for stage in scope.stages() {
        if let LogicalStage::Filter(id) = stage {
            let imported = data.arena.import_expr(scope.arena(), *id);
            data.stages.push(LogicalStage::Filter(imported));
            prepended += 1;
        }
    }
    for stage in user_plan.stages() {
        data.stages.push(match stage {
            LogicalStage::Filter(id) => {
                LogicalStage::Filter(data.arena.import_expr(user_plan.arena(), *id))
            }
            LogicalStage::Sort(keys) => LogicalStage::Sort(
                keys.iter()
                    .map(|k| crate::ir::SortSpec {
                        expr: data.arena.import_expr(user_plan.arena(), k.expr),
                        dir: k.dir,
                    })
                    .collect(),
            ),
            LogicalStage::Skip(n) => LogicalStage::Skip(*n),
            LogicalStage::Take(n) => LogicalStage::Take(*n),
            LogicalStage::Group(spec) => LogicalStage::Group(spec.import_into(&mut data.arena, user_plan.arena())),
        });
    }
    data.cursor_keys.extend(user_plan.cursor_keys().iter()
        .map(|&id| data.arena.import_expr(user_plan.arena(), id)));
    if !user_plan.projections().is_empty() {
        data.projections = user_plan
            .projections()
            .iter()
            .map(|&id| data.arena.import_expr(user_plan.arena(), id))
            .collect();
        data.projection_start = prepended + user_plan.projection_start();
    }
    data.refresh_mask();
    out.logical
}

/// Prepends `scope` onto `user_plan` and remaps a list of [`crate::ir::AggregateOp`] expressions
/// from `user_plan.arena()` into the merged plan's arena.
#[doc(hidden)]
pub fn prepend_scope_logical_ops<T: Queryable>(
    scope: &Filter<T>,
    user_plan: &LogicalPlan<T>,
    ops: &[crate::ir::AggregateOp],
) -> (LogicalPlan<T>, Vec<crate::ir::AggregateOp>) {
    let (merged, measures) = scoped_measures::<T, ()>(scope, user_plan, ops);
    (merged, measures.into_ops())
}

pub(crate) fn scoped_measures<T: Queryable, Out>(
    scope: &Filter<T>,
    plan: &LogicalPlan<T>,
    ops: &[crate::ir::AggregateOp],
) -> (LogicalPlan<T>, crate::question::Measures<Out>) {
    let mut merged = prepend_scope_logical(scope, plan);
    let measures = crate::question::Measures::build(|emit| {
        for op in ops {
            emit(op.import_into(&mut merged.data_mut().arena, plan.arena()));
        }
    });
    merged.data_mut().refresh_mask();
    (merged, measures)
}

/// Typed [`Plan`] form of [`prepend_scope_logical`].
#[doc(hidden)]
pub fn prepend_scope_plan<T: Queryable, Out, M>(
    scope: &Filter<T>,
    user_plan: &Plan<T, Out, M>,
) -> Plan<T, Out, M> {
    Plan::from_logical(prepend_scope_logical(scope, user_plan))
}
