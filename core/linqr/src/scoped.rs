//! Sealed mandatory row scoping for in-memory and streaming sources.
//!
//! [`Scoped`] keeps its [`Filter`] private so user query stages — including `.or(..)` and
//! leading `.take(..)` / `.skip(..)` windows — can never inspect, widen, or bypass it.
//! Database adapters enforce their own `Scoped*` handles on the server via `lower_to_physical`.

use crate::collections::{run, try_run, MemSource};
use crate::entity::Queryable;
use crate::ir::{
    eval_expr, EvalError, Filter, LogicalPlan, LogicalStage, OrderState, Plan, PlanArena, Scalar,
};
use crate::query::{IntoFilter, LinqSource, PlanAlgebraError};
use std::borrow::Borrow;

/// A source wrapper carrying a private, mandatory row filter ahead of stage 0.
pub struct Scoped<S: LinqSource> {
    source: S,
    mandatory_scope: Filter<S::Entity>,
}

impl<S: LinqSource + Clone> Clone for Scoped<S> {
    fn clone(&self) -> Self {
        Self {
            source: self.source.clone(),
            mandatory_scope: self.mandatory_scope.clone(),
        }
    }
}

impl<S: LinqSource + Clone> Scoped<S> {
    /// Narrows this scoped source further by conjoining an additional mandatory predicate.
    pub fn scoped<R, F>(&self, f: F) -> Self
    where
        R: IntoFilter<S::Entity>,
        F: Fn(&<S::Entity as Queryable>::Proxy) -> R,
    {
        Self {
            source: self.source.clone(),
            mandatory_scope: self.mandatory_scope.clone().query(f),
        }
    }

    /// Narrows this scoped source further by conjoining another typed [`Filter`].
    pub fn scoped_filter(&self, filter: &Filter<S::Entity>) -> Self {
        Self {
            source: self.source.clone(),
            mandatory_scope: self.mandatory_scope.clone().then(filter),
        }
    }
}

impl<S: LinqSource> Scoped<S> {
    pub(crate) fn new(source: S, mandatory_scope: Filter<S::Entity>) -> Self {
        Self {
            source,
            mandatory_scope,
        }
    }

    pub(crate) fn into_scoped_parts(self) -> (S, Filter<S::Entity>) {
        (self.source, self.mandatory_scope)
    }
}

/// Extension methods attaching a sealed mandatory row scope to any in-memory collection source.
pub trait ScopeExt: MemSource {
    /// Returns a source that can only observe rows matching `f`.
    /// The scope is sealed ahead of stage 0: `.or(..)` and `.take(..)` cannot escape or leak across it.
    fn scoped<R, F>(self, f: F) -> Scoped<Self>
    where
        R: IntoFilter<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> R,
    {
        Scoped::new(self, Self::Entity::filter(f))
    }

    /// Seals a reusable [`Filter`] ahead of all caller-supplied query stages.
    fn scoped_filter(self, filter: &Filter<Self::Entity>) -> Scoped<Self> {
        Scoped::new(self, filter.clone())
    }

    /// Seals a filter-only [`Plan`] ahead of all caller-supplied query stages.
    fn try_scoped_plan(self, plan: &Plan<Self::Entity>) -> Result<Scoped<Self>, PlanAlgebraError> {
        let filter = Filter::try_from(plan.clone())?;
        Ok(Scoped::new(self, filter))
    }
}

impl<S: MemSource> ScopeExt for S {}

fn scope_matches<T: Queryable>(scope: &Filter<T>, row: &T) -> Result<bool, EvalError> {
    let arena = scope.arena();
    for stage in scope.stages() {
        if let LogicalStage::Filter(expr) = stage {
            if eval_expr(&arena.nodes, &arena.params, *expr, row)? != Scalar::Bool(true) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

impl<S: MemSource> LinqSource for Scoped<S> {
    type Entity = S::Entity;
}

impl<S: MemSource> MemSource for Scoped<S> {
    type Item = S::Item;
    const ORDER: OrderState = S::ORDER;

    fn into_items(self) -> Vec<Self::Item> {
        run(self.source, &self.mandatory_scope)
    }

    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> {
        try_run(self.source, &self.mandatory_scope)
    }

    fn try_visit_until(
        self,
        mut visit: impl FnMut(Self::Item) -> Result<bool, EvalError>,
    ) -> Result<(), EvalError> {
        let scope = self.mandatory_scope;
        self.source.try_visit_until(|item| {
            if scope_matches(&scope, item.borrow())? {
                visit(item)
            } else {
                Ok(true)
            }
        })
    }

    fn any_item(self, mut test: impl FnMut(Self::Item) -> bool) -> bool {
        let mut found = false;
        self.try_visit_until(|item| {
            if test(item) {
                found = true;
                Ok(false)
            } else {
                Ok(true)
            }
        })
        .expect("in-memory query succeeded");
        found
    }

    fn try_for_each_item(
        self,
        mut visit: impl FnMut(Self::Item) -> Result<(), EvalError>,
    ) -> Result<(), EvalError> {
        let scope = self.mandatory_scope;
        self.source.try_for_each_item(|item| {
            if scope_matches(&scope, item.borrow())? {
                visit(item)
            } else {
                Ok(())
            }
        })
    }
}

impl<S: MemSource + Clone> LinqSource for &Scoped<S> {
    type Entity = S::Entity;
}

impl<S: MemSource + Clone> MemSource for &Scoped<S> {
    type Item = S::Item;
    const ORDER: OrderState = S::ORDER;

    fn into_items(self) -> Vec<Self::Item> {
        Scoped::clone(self).into_items()
    }

    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> {
        Scoped::clone(self).try_into_items()
    }

    fn try_visit_until(
        self,
        visit: impl FnMut(Self::Item) -> Result<bool, EvalError>,
    ) -> Result<(), EvalError> {
        Scoped::clone(self).try_visit_until(visit)
    }

    fn any_item(self, test: impl FnMut(Self::Item) -> bool) -> bool {
        Scoped::clone(self).any_item(test)
    }

    fn try_for_each_item(
        self,
        visit: impl FnMut(Self::Item) -> Result<(), EvalError>,
    ) -> Result<(), EvalError> {
        Scoped::clone(self).try_for_each_item(visit)
    }
}

/// Prepends `scope`'s filter stages ahead of stage 0 of `user_plan`, shifting `projection_start`
/// so downstream stages and projections remain aligned. Used by stream and guard contributors.
#[doc(hidden)]
pub fn prepend_scope_logical<T: Queryable>(
    scope: &Filter<T>,
    user_plan: &LogicalPlan<T>,
) -> LogicalPlan<T> {
    let mut out = Plan::<T>::new();
    let data = out.logical.data_mut();
    data.arena = PlanArena::for_schema(T::schema());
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
    let mut merged = prepend_scope_plan(scope, &Plan::<T>::from_logical(user_plan.clone()));
    let mapped = ops
        .iter()
        .map(|op| op.import_into(&mut merged.logical.data_mut().arena, user_plan.arena()))
        .collect();
    merged.logical.data_mut().refresh_mask();
    (merged.logical, mapped)
}

/// Typed [`Plan`] form of [`prepend_scope_logical`].
#[doc(hidden)]
pub fn prepend_scope_plan<T: Queryable, Out, M>(
    scope: &Filter<T>,
    user_plan: &Plan<T, Out, M>,
) -> Plan<T, Out, M> {
    Plan::from_logical(prepend_scope_logical(scope, user_plan))
}
