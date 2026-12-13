//! Sealed mandatory row scoping for in-memory and streaming sources.
//!
//! [`Scoped`] keeps its [`Filter`] private so user query stages — including `.or(..)` and
//! leading `.take(..)` / `.skip(..)` windows — can never inspect, widen, or bypass it.
//! Storage enforces mandatory row filters on each relation before lowering its user stages.

use crate::collections::{try_run, MemSource};
use crate::entity::Queryable;
use crate::ir::{
    EvalError, Filter, LogicalPlan, LogicalStage, OrderState, Plan, PlanArena,
};
use crate::query::{IntoFilter, LinqSource, PlanAlgebraError};
use std::borrow::Borrow;

/// A source with a private capability. Narrowing never exposes the underlying source.
pub struct Restricted<S: LinqSource, Cap> {
    pub(crate) source: S,
    pub(crate) auth: Cap,
    #[cfg(feature = "guard")]
    pub(crate) sealed: Option<crate::guard::SealedScope<S::Entity>>,
}

impl<S: LinqSource + Clone, Cap: Clone> Clone for Restricted<S, Cap> {
    fn clone(&self) -> Self {
        Self {
            source: self.source.clone(),
            auth: self.auth.clone(),
            #[cfg(feature = "guard")]
            sealed: self.sealed.clone(),
        }
    }
}

/// Row-only scopes keep the source error type. Checked capabilities wrap it.
#[doc(hidden)]
pub trait Capability<T: Queryable> {
    const CHECKED: bool = true;
    #[cfg(feature = "guard")]
    fn presentation(&self, _out: &mut crate::guard::PermitSet<T>) {}
    type Family<F>;
}

impl<T: Queryable> Capability<T> for Filter<T> {
    const CHECKED: bool = false;
    type Family<F> = F;
}

impl<S: LinqSource, Cap: Capability<S::Entity>> LinqSource for Restricted<S, Cap> {
    type Entity = S::Entity;
    type Family = Cap::Family<S::Family>;

    #[cfg(feature = "guard")]
    fn __bind_scope(
        &mut self,
        scope: crate::guard::SealedScope<S::Entity>,
    ) -> Option<crate::guard::SealedScope<S::Entity>> {
        if !Cap::CHECKED {
            return Some(scope);
        }
        if let Some(scope) = self.source.__bind_scope(scope) {
            match &mut self.sealed {
                Some(existing) => existing.append(scope),
                None => self.sealed = Some(scope),
            }
        }
        None
    }

    fn prior_touches(&self, out: &mut Vec<crate::ir::RecordedTouch>) {
        self.source.prior_touches(out);
    }

    #[cfg(feature = "guard")]
    fn __presentation(&self, out: &mut crate::guard::PermitSet<S::Entity>) {
        self.source.__presentation(out);
        self.auth.presentation(out);
    }
}

impl<S: LinqSource + Clone, Cap: Capability<S::Entity> + Clone> LinqSource for &Restricted<S, Cap> {
    type Entity = S::Entity;
    type Family = Cap::Family<S::Family>;

    fn prior_touches(&self, out: &mut Vec<crate::ir::RecordedTouch>) {
        self.source.prior_touches(out);
    }

    #[cfg(feature = "guard")]
    fn __presentation(&self, out: &mut crate::guard::PermitSet<S::Entity>) {
        self.source.__presentation(out);
        self.auth.presentation(out);
    }
}

/// A source carrying a mandatory row filter ahead of stage 0.
pub type Scoped<S> = Restricted<S, Filter<<S as LinqSource>::Entity>>;

impl<S: LinqSource + Clone> Scoped<S> {
    /// Narrows this scoped source further by conjoining an additional mandatory predicate.
    pub fn scoped<R, F>(&self, f: F) -> Self
    where
        R: IntoFilter<S::Entity>,
        F: Fn(&<S::Entity as Queryable>::Proxy) -> R,
    {
        Self {
            source: self.source.clone(),
            #[cfg(feature = "guard")]
            sealed: None,
            auth: self.auth.clone().query(f),
        }
    }

    /// Narrows this scoped source further by conjoining another typed [`Filter`].
    pub fn scoped_filter(&self, filter: &Filter<S::Entity>) -> Self {
        Self {
            source: self.source.clone(),
            #[cfg(feature = "guard")]
            sealed: None,
            auth: self.auth.clone().then(filter),
        }
    }
}

impl<S: LinqSource> Scoped<S> {
    pub(crate) fn new(source: S, mandatory_scope: Filter<S::Entity>) -> Self {
        Self {
            source,
            #[cfg(feature = "guard")]
            sealed: None,
            auth: mandatory_scope,
        }
    }

    pub(crate) fn into_scoped_parts(self) -> (S, Filter<S::Entity>) {
        (self.source, self.auth)
    }
}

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

impl<S: MemSource> ScopeExt for S {
    type Scoped = Scoped<S>;

    fn scoped_filter(self, filter: &Filter<S::Entity>) -> Self::Scoped {
        Scoped::new(self, filter.clone())
    }
}

impl<S: MemSource> MemSource for Scoped<S> {
    type Item = S::Item;
    const ORDER: OrderState = S::ORDER;

    fn validate_input(&self) -> Result<(), EvalError> {
        self.source.validate_input()?;
        self.auth.validate()
    }

    fn authorize_mem_plan(
        &self,
        plan: &LogicalPlan<Self::Entity>,
        projection: crate::ir::ProjectionAccess<'_>,
    ) -> Result<(), EvalError> {
        self.source.authorize_mem_plan(plan, projection)
    }

    fn collect_mem_guards(
        &self,
        out: &mut Vec<(&'static crate::entity::Schema, crate::join::LeafPermitChecker)>,
    ) {
        self.source.collect_mem_guards(out);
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
        let merged = prepend_scope_logical(&self.auth, &plan);
        self.source.open_mem_cursor(merged, facts, map)
    }

    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> {
        try_run(self.source, &self.auth)
    }

    fn try_visit_until(
        self,
        mut visit: impl FnMut(Self::Item) -> Result<bool, EvalError>,
    ) -> Result<(), EvalError> {
        let mut keep = crate::collections::keeper(self.auth.prepare()?);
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

    fn authorize_mem_plan(
        &self,
        plan: &LogicalPlan<Self::Entity>,
        projection: crate::ir::ProjectionAccess<'_>,
    ) -> Result<(), EvalError> {
        Scoped::<S>::authorize_mem_plan(self, plan, projection)
    }

    fn collect_mem_guards(
        &self,
        out: &mut Vec<(&'static crate::entity::Schema, crate::join::LeafPermitChecker)>,
    ) {
        Scoped::<S>::collect_mem_guards(self, out);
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
