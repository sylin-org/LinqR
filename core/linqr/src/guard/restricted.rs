use super::*;
use crate::exec::{ExecAsync, ExecSync};

/// Execution family marker for boundary [`Restricted`] handles.
#[doc(hidden)]
pub struct GuardedFamily<F>(PhantomData<fn() -> F>);

/// A single-entity base source bound to flat row and column restrictions at the boundary.
///
/// Over reusable handles such as `Scoped<&[T]>`,
/// `&Restricted<'g, S>` implements [`LinqSource`], so querying, counting, or streaming a
/// `Restricted` handle borrows it automatically without consuming it.
/// Over one-shot handles such as `Scoped<Owned<C>>`, `Restricted<'g, S>` executes
/// once by value.
/// Join roles accept row rules only. A full permit cannot lose its column checks.
///
/// ```compile_fail
/// use linqr::prelude::*;
/// #[derive(Queryable)]
/// struct Task { id: i64 }
/// let tasks = vec![Task { id: 1 }];
/// let permit = Permit::from_guard(Guard::new(), ());
/// let guarded = tasks.under(&permit);
/// let _ = tasks.join(guarded.on(|a, b| a.id == b.id));
/// ```
///
/// A derived relation cannot acquire a permit after a window.
///
/// ```compile_fail
/// use linqr::prelude::*;
/// #[derive(Queryable)]
/// struct Task { id: i64 }
/// let tasks = vec![Task { id: 1 }];
/// let (related, _) = tasks.take(1).with(tasks.on(|a, b| a.id == b.id)).into_parts();
/// let _ = related.under(&Permit::<Task>::unrestricted());
/// ```
pub struct Restricted<'g, S: NarrowScope> {
    pub(super) source: S,
    pub(super) parts: Vec<Arc<Rule<S::Entity>>>,
    pub(super) columns: Columns<'g, S::Entity>,
}

/// Owned execution handle for a checked question.
#[doc(hidden)]
pub struct OwnedRestricted<'g, S: NarrowScope>(pub(crate) Restricted<'g, S>);

impl<C, S: OneShotSource + crate::Refine<C>> crate::Refine<C> for Restricted<'_, S> {
    fn refine(self, choice: C) -> Self {
        Self {
            source: self.source.refine(choice),
            ..self
        }
    }
}

impl<C, S: NarrowScope + crate::Refine<C>> crate::Refine<C> for OwnedRestricted<'_, S> {
    fn refine(mut self, choice: C) -> Self {
        self.0.source = self.0.source.refine(choice);
        self
    }
}

impl<S: NarrowScope + Clone> Clone for Restricted<'_, S> {
    fn clone(&self) -> Self {
        Self {
            source: self.source.clone(),
            parts: self.parts.clone(),
            columns: self.columns.clone(),
        }
    }
}

impl<S: NarrowScope + Clone> Clone for OwnedRestricted<'_, S> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<'g, S: NarrowScope> OwnedRestricted<'g, S> {
    pub fn columns(&self) -> &Columns<'g, S::Entity> {
        self.0.columns()
    }
}

impl<S: OneShotSource> LinqSource for Restricted<'_, S> {
    type Entity = <S as NarrowScope>::Entity;
    type Family = GuardedFamily<S::Family>;
}

impl<S: OneShotSource> crate::FirstRow for Restricted<'_, S> {}

impl<S: ReusableScope> LinqSource for &Restricted<'_, S> {
    type Entity = S::Entity;
    type Family = GuardedFamily<S::Family>;
}

impl<S: ReusableScope> crate::FirstRow for &Restricted<'_, S> {}

impl<S: NarrowScope> LinqSource for OwnedRestricted<'_, S> {
    type Entity = S::Entity;
    type Family = GuardedFamily<<S::OwnedSource as LinqSource>::Family>;
}

impl<S: NarrowScope> crate::FirstRow for OwnedRestricted<'_, S> {}

/// Internal split contract turning any runnable restricted source (`Restricted<OneShot>`,
/// `&Restricted<Reusable>`, or `OwnedRestricted<S>`) into its underlying `LinqSource` after
/// verifying column policies.
#[doc(hidden)]
pub(super) trait AsRestricted: LinqSource {
    type Inner: LinqSource<Entity = Self::Entity>;
    fn split_restricted(
        self,
        check: impl FnOnce(&Columns<'_, Self::Entity>) -> Result<(), Denied>,
    ) -> Result<Self::Inner, Denied>;
}

impl<S: OneShotSource> AsRestricted for Restricted<'_, S> {
    type Inner = S;
    fn split_restricted(
        self,
        check: impl FnOnce(&Columns<'_, Self::Entity>) -> Result<(), Denied>,
    ) -> Result<S, Denied> {
        check(&self.columns)?;
        Ok(self.source)
    }
}

impl<'r, S: ReusableScope> AsRestricted for &'r Restricted<'_, S> {
    type Inner = S::Borrowed<'r>;
    fn split_restricted(
        self,
        check: impl FnOnce(&Columns<'_, Self::Entity>) -> Result<(), Denied>,
    ) -> Result<Self::Inner, Denied> {
        check(&self.columns)?;
        Ok(self.source.borrow_source())
    }
}

impl<S: NarrowScope> AsRestricted for OwnedRestricted<'_, S> {
    type Inner = S::OwnedSource;
    fn split_restricted(
        self,
        check: impl FnOnce(&Columns<'_, Self::Entity>) -> Result<(), Denied>,
    ) -> Result<Self::Inner, Denied> {
        check(&self.0.columns)?;
        Ok(self.0.source.into_owned_source())
    }
}

impl<'g, S: NarrowScope> Restricted<'g, S> {
    fn add_permit(mut self, permit: &Permit<'g, S::Entity>) -> Self {
        self.source = permit.narrow(self.source, &mut self.parts, &mut self.columns, S::narrow);
        self
    }

    fn add_rule(mut self, rule: &Rule<S::Entity>) -> Self {
        self.source = self.source.narrow(rule);
        self
    }

    /// Access to column decisions and presentation, never to mandatory predicates.
    pub fn columns(&self) -> &Columns<'g, S::Entity> {
        &self.columns
    }

    #[doc(hidden)]
    pub fn into_owned(self) -> OwnedRestricted<'g, S> {
        OwnedRestricted(self)
    }
}

// Full grants cannot be turned into join leaves. Only a bare row rule
// can use the source's ordinary scoped join implementation.
impl<'g, S: ScopeExt> Under<&Permit<'g, S::Entity>> for S {
    type Output = Restricted<'g, S::Scoped>;

    fn under(self, permit: &Permit<'g, S::Entity>) -> Self::Output {
        Restricted {
            source: self.seal(&permit.scope),
            parts: permit.parts.clone(),
            columns: permit.columns.clone(),
        }
    }
}

impl<'g, S: ScopeExt> Under<Permit<'g, S::Entity>> for S {
    type Output = Restricted<'g, S::Scoped>;

    fn under(self, permit: Permit<'g, S::Entity>) -> Self::Output {
        self.under(&permit)
    }
}

impl<'a: 'g, 'g, S: OneShotSource> Under<&Permit<'g, <S as NarrowScope>::Entity>>
    for Restricted<'a, S>
{
    type Output = Restricted<'g, S>;

    fn under(self, permit: &Permit<'g, <S as NarrowScope>::Entity>) -> Self::Output {
        self.add_permit(permit)
    }
}

impl<'a: 'g, 'g, S: OneShotSource> Under<Permit<'g, <S as NarrowScope>::Entity>>
    for Restricted<'a, S>
{
    type Output = Restricted<'g, S>;

    fn under(self, permit: Permit<'g, <S as NarrowScope>::Entity>) -> Self::Output {
        self.add_permit(&permit)
    }
}

impl<'a: 'g, 'g, S: ReusableScope> Under<&Permit<'g, S::Entity>> for &Restricted<'a, S> {
    type Output = Restricted<'g, S>;

    fn under(self, permit: &Permit<'g, S::Entity>) -> Self::Output {
        self.clone().add_permit(permit)
    }
}

impl<'a: 'g, 'g, S: ReusableScope> Under<Permit<'g, S::Entity>> for &Restricted<'a, S> {
    type Output = Restricted<'g, S>;

    fn under(self, permit: Permit<'g, S::Entity>) -> Self::Output {
        self.clone().add_permit(&permit)
    }
}

impl<'g, S: OneShotSource> Under<&Rule<<S as NarrowScope>::Entity>> for Restricted<'g, S> {
    type Output = Self;

    fn under(self, rule: &Rule<<S as NarrowScope>::Entity>) -> Self {
        self.add_rule(rule)
    }
}

impl<'g, S: OneShotSource> Under<Rule<<S as NarrowScope>::Entity>> for Restricted<'g, S> {
    type Output = Self;

    fn under(self, rule: Rule<<S as NarrowScope>::Entity>) -> Self {
        self.add_rule(&rule)
    }
}

impl<'g, S: ReusableScope> Under<&Rule<S::Entity>> for &Restricted<'g, S> {
    type Output = Restricted<'g, S>;

    fn under(self, rule: &Rule<S::Entity>) -> Self::Output {
        self.clone().add_rule(rule)
    }
}

impl<'g, S: ReusableScope> Under<Rule<S::Entity>> for &Restricted<'g, S> {
    type Output = Restricted<'g, S>;

    fn under(self, rule: Rule<S::Entity>) -> Self::Output {
        self.clone().add_rule(&rule)
    }
}

/// A reviewed question retains its permit, including the private row scope.
/// Execution checks the current grant together with any restrictions on the source.
pub struct Checked<'q, T: Queryable, K> {
    question: &'q Question<T, K>,
    permit: &'q Permit<'q, T>,
}

impl<T: Queryable, K> Copy for Checked<'_, T, K> {}
impl<T: Queryable, K> Clone for Checked<'_, T, K> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: Queryable, K: Terminal> Question<T, K> {
    /// Check the complete question without opening a source or reporting a read.
    pub fn under<'q>(&'q self, permit: &'q Permit<'q, T>) -> Result<Checked<'q, T, K>, Denied> {
        permit.columns.check_question(self, false)?;
        Ok(Checked {
            question: self,
            permit,
        })
    }
}

impl<T: Queryable, K: Terminal> Checked<'_, T, K> {
    /// Describes the underlying checked question with captured parameters redacted.
    pub fn describe(&self) -> String {
        self.question.describe()
    }
}

// Bind the reviewed grant before the ordinary question reaches the executor.
// Keep the checked handle opaque. A bare Binding would expose the unguarded question.
impl<'a, T: Queryable, K, S, B, Mon, O, E: Display> ExecSync<S, Mon> for &'a Checked<'_, T, K>
where
    S: Under<&'a Permit<'a, T>, Output = Restricted<'a, B>> + 'a,
    B: NarrowScope<Entity = T> + 'a,
    &'a Question<T, K>: ExecSync<OwnedRestricted<'a, B>, Mon, Output = O, Error = E>,
{
    type Item = <&'a Question<T, K> as ExecSync<OwnedRestricted<'a, B>, Mon>>::Item;
    type Output = O;
    type Error = E;

    fn exec_sync(self, source: S, monitor: Mon) -> Result<(O, RunReport), E>
    where
        Mon: Observe<Self::Item>,
    {
        self.question
            .exec_sync(source.under(self.permit).into_owned(), monitor)
    }
}

impl<'a, T: Queryable, K, S, B, Mon, O, E: Display> ExecAsync<S, Mon> for &'a Checked<'_, T, K>
where
    S: Under<&'a Permit<'a, T>, Output = Restricted<'a, B>> + 'a,
    B: NarrowScope<Entity = T> + 'a,
    &'a Question<T, K>: ExecAsync<OwnedRestricted<'a, B>, Mon, Output = O, Error = E>,
{
    type Item = <&'a Question<T, K> as ExecAsync<OwnedRestricted<'a, B>, Mon>>::Item;
    type Output = O;
    type Error = E;
    type Fut = <&'a Question<T, K> as ExecAsync<OwnedRestricted<'a, B>, Mon>>::Fut;

    fn exec_async(self, source: S, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<Self::Item>,
    {
        self.question
            .exec_async(source.under(self.permit).into_owned(), monitor)
    }
}

impl<'q, S, B, M, D, T, K> crate::exec::AskTarget<S, T, M, D> for &Checked<'q, T, K>
where
    S: LinqSource<Entity = T> + Under<&'q Permit<'q, T>, Output = Restricted<'q, B>> + 'q,
    B: NarrowScope<Entity = T> + 'q,
    T: Queryable,
    K: crate::exec::After<M>,
    D: crate::exec::Answer<OwnedRestricted<'q, B>, Question<T, K::Decoder>>,
{
    type Output = crate::exec::AnswerOf<OwnedRestricted<'q, B>, Question<T, K::Decoder>, D>;
    fn ask_on(self, source: S, plan: Plan<T, T, M>, delivery: D) -> Self::Output {
        let restricted = source.under(self.permit).into_owned();
        delivery.answer(restricted, self.question.prepend(plan))
    }
}
