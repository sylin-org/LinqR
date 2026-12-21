use super::*;

// ============================================================================
// 4. `DX4` Domain Terminals (`KeyArg`, `find`, `every`, `none`, `top`, `bottom`)
//    and Canonical `Plan` / `Query` / `LinqSource` Terminal Methods
// ============================================================================

/// Argument conversion for `.find(key)` preserving integer literal inference (`orders.find(42)`,
/// `tenant_orders.find((42, 1))`) while accepting `&K` and `&str` for `String` keys.
pub trait KeyArg<K> {
    fn push_key_scalars(self, out: &mut Vec<Scalar>);
    fn single_scalar(&self) -> Option<Scalar> {
        None
    }
}

impl<K: ColumnType> KeyArg<K> for K {
    fn push_key_scalars(self, out: &mut Vec<Scalar>) {
        out.push(self.to_scalar());
    }
    fn single_scalar(&self) -> Option<Scalar> {
        Some(self.to_scalar())
    }
}

impl<K: ColumnType> KeyArg<K> for &K {
    fn push_key_scalars(self, out: &mut Vec<Scalar>) {
        out.push(self.to_scalar());
    }
    fn single_scalar(&self) -> Option<Scalar> {
        Some(self.to_scalar())
    }
}

impl KeyArg<String> for &str {
    fn push_key_scalars(self, out: &mut Vec<Scalar>) {
        out.push(Scalar::Str(self.to_owned()));
    }
    fn single_scalar(&self) -> Option<Scalar> {
        Some(Scalar::Str((*self).to_owned()))
    }
}

macro_rules! tuple_key_arg {
    ($($k:ident : $a:ident . $i:tt),+) => {
        impl<$($k: ColumnType, $a: KeyArg<$k>),+> KeyArg<($($k,)+)> for ($($a,)+) {
            fn push_key_scalars(self, out: &mut Vec<Scalar>) {
                $(self.$i.push_key_scalars(out);)+
            }
        }
    };
}
tuple_key_arg!(K1: A1.0, K2: A2.1);
tuple_key_arg!(K1: A1.0, K2: A2.1, K3: A3.2);
tuple_key_arg!(K1: A1.0, K2: A2.1, K3: A3.2, K4: A4.3);
tuple_key_arg!(K1: A1.0, K2: A2.1, K3: A3.2, K4: A4.3, K5: A5.4);
tuple_key_arg!(K1: A1.0, K2: A2.1, K3: A3.2, K4: A4.3, K5: A5.4, K6: A6.5);
tuple_key_arg!(K1: A1.0, K2: A2.1, K3: A3.2, K4: A4.3, K5: A5.4, K6: A6.5, K7: A7.6);
tuple_key_arg!(K1: A1.0, K2: A2.1, K3: A3.2, K4: A4.3, K5: A5.4, K6: A6.5, K7: A7.6, K8: A8.7);

fn append_top_order<T: Queryable, O: Queryable, M: StagedMode, K: IntoOrder<O>, F: Fn(&O::Proxy) -> K>(
    plan: Plan<T, O, M>,
    n: usize,
    f: F,
) -> Plan<T, O, M::Staged> {
    let had_error = plan.capture_error().is_some();
    let mut ordered = plan.order_by(f);
    if !had_error && ordered.capture_error().is_none() {
        if let Some(LogicalStage::Sort(keys)) = ordered.logical.data_mut().stages.last_mut() {
            for spec in keys {
                spec.dir = match spec.dir {
                    SortDir::Asc => SortDir::Desc,
                    SortDir::Desc => SortDir::Asc,
                };
            }
        }
    }
    ordered.take(n)
}

impl<T: Queryable, Out, M> Plan<T, Out, M> {
    /// A saved audit selects every row violating any rule in `policy` (`Must` or `Warn`) and
    /// attaches [`Policy::explain`](crate::policy::Policy::explain) diagnostics. Narrow with
    /// [`Policy::only`](crate::policy::Policy::only) to audit a single severity.
    #[cfg(feature = "policy")]
    pub fn audit(self, policy: &crate::policy::Policy<T>) -> Question<T, AuditOp<T>>
    where
        M: WholeRowMode,
    {
        let violations = Plan::<T>::from_logical(self.logical).then(&policy.any_violating_filter());
        Question::new(violations.logical, AuditOp::new(policy.clone()))
    }

    /// Detached question fetching all selected rows.
    pub fn all(self) -> Question<T, AllOp<Out, M>> {
        Question::new(self.logical, AllOp::new())
    }

    /// Detached question fetching at most the first selected row.
    pub fn one(self) -> Question<T, OneOp<Out, M>> {
        Question::new(self.logical, OneOp::new())
    }

    /// Detached question collecting selected rows into `Dest`.
    pub fn collect<Dest>(self) -> Question<T, CollectOp<Out, Dest, M>> {
        Question::new(self.logical, CollectOp::new())
    }

    /// Detached question performing stateless keyset pagination.
    pub fn seek_after(self, cursor: Option<&Cursor>, limit: usize) -> Question<T, SeekOp<Out>>
    where
        Out: FromRow,
    {
        Question::page(self.logical, cursor.cloned(), limit, SeekOp(PhantomData))
    }
}

impl<T: Queryable, O: Queryable, M> Plan<T, O, M> {
    /// Detached question fetching a single row by its primary key (`O::KEY_FIELDS`).
    pub fn find<K: KeyArg<O::Key>>(self, key: K) -> Question<T, OneOp<O, M>>
    where
        O: HasKey,
    {
        if self.logical.is_empty_plan() && O::KEY_FIELDS.len() == 1 {
            if let Some(val) = key.single_scalar() {
                if let Some(known) = crate::ir::KnownExpr::integer(
                    O::KEY_FIELDS[0],
                    crate::ir::CmpOp::Eq,
                    &val,
                ) {
                    return Plan::from_logical(LogicalPlan::from_known_filter(known)).one();
                }
            }
        }
        let mut values = Vec::with_capacity(O::KEY_FIELDS.len());
        key.push_key_scalars(&mut values);
        self.filter_key(values).one()
    }

    /// Detached universal quantifier: `true` iff every surviving row satisfies `f` (vacuously `true` on empty).
    pub fn every<R, F>(self, f: F) -> Question<T, NotExists>
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        self.unless(f).tally(NotExists)
    }

    /// Detached negated existential quantifier: `true` iff zero surviving rows satisfy `f`.
    pub fn none<R, F>(self, f: F) -> Question<T, NotExists>
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        self.query(f).tally(NotExists)
    }

    /// Detached top-`n` question (descending order on `f` followed by `take(n)`).
    pub fn top<K, F>(self, n: usize, f: F) -> Question<T, AllOp<O, M::Staged>>
    where
        M: StagedMode,
        K: IntoOrder<O>,
        F: Fn(&O::Proxy) -> K,
    {
        append_top_order(self, n, f).all()
    }

    /// Detached bottom-`n` question (ascending order on `f` followed by `take(n)`).
    pub fn bottom<K, F>(self, n: usize, f: F) -> Question<T, AllOp<O, M::Staged>>
    where
        M: StagedMode,
        K: IntoOrder<O>,
        F: Fn(&O::Proxy) -> K,
    {
        self.order_by(f).take(n).all()
    }

}

/// A saved row decoder inherits ownership from the prefix just like `Plan::then`.
/// Scalar and page decoders are independent of row ownership.
#[doc(hidden)]
pub trait After<M> {
    type Decoder;
    fn after(&self) -> Self::Decoder;
}
impl<M, Out, N: crate::query::ComposeMode<M>> After<M> for AllOp<Out, N> {
    type Decoder = AllOp<Out, N::Output>;
    fn after(&self) -> Self::Decoder {
        AllOp::new()
    }
}
impl<M, Out, N: crate::query::ComposeMode<M>> After<M> for OneOp<Out, N> {
    type Decoder = OneOp<Out, N::Output>;
    fn after(&self) -> Self::Decoder {
        OneOp::new()
    }
}
impl<M, Out, Dest, N: crate::query::ComposeMode<M>> After<M> for CollectOp<Out, Dest, N> {
    type Decoder = CollectOp<Out, Dest, N::Output>;
    fn after(&self) -> Self::Decoder {
        CollectOp::new()
    }
}
impl<M, C: CountAnswer> After<M> for C {
    type Decoder = Self;
    fn after(&self) -> Self {
        *self
    }
}
impl<M, O> After<M> for Measures<O> {
    type Decoder = Self;
    fn after(&self) -> Self {
        self.clone()
    }
}
impl<M, O> After<M> for SeekOp<O> {
    type Decoder = Self;
    fn after(&self) -> Self { self.clone() }
}
#[cfg(feature = "policy")]
impl<M: WholeRowMode, T: Queryable> After<M> for AuditOp<T> {
    type Decoder = Self;
    fn after(&self) -> Self {
        self.clone()
    }
}

impl<S: LinqSource, O: Queryable, M, I: crate::join::QueryInput<S>> Query<S, O, M, I> {
    /// Compose the saved question with the current output before opening the source.
    pub fn ask<K: After<M>>(
        self,
        suffix: &Question<O, K>,
    ) -> Exec<S, Question<S::Entity, K::Decoder>> {
        let (source, prefix) = self.into_parts();
        Exec::new(source, suffix.prepend(prefix))
    }
}

/// The question a query asks when it is run without a terminal: all of its rows.
type AllRows<S, Out, M> = Question<<S as LinqSource>::Entity, AllOp<Out, M>>;

impl<S: LinqSource, Out, M, I: crate::join::QueryInput<S>> Query<S, Out, M, I> {
    /// Fetches all selected rows on a synchronous source. Shorthand for `.all().run()`.
    #[allow(clippy::type_complexity)]
    pub fn run(
        self,
    ) -> Result<
        <AllRows<S, Out, M> as ExecSync<S>>::Output,
        <AllRows<S, Out, M> as ExecSync<S>>::Error,
    >
    where
        AllRows<S, Out, M>: ExecSync<S>,
    {
        self.all().run()
    }

    /// Observes the fetch of all selected rows. Shorthand for `.all().monitor(monitor)`.
    pub fn monitor<Mon>(self, monitor: Mon) -> Exec<S, AllRows<S, Out, M>, Mon>
    where
        AllRows<S, Out, M>: ExecAsync<S, ()>,
        Mon: Observe<<AllRows<S, Out, M> as ExecAsync<S, ()>>::Item>,
    {
        self.all().monitor(monitor)
    }

    /// Requests the [`RunReport`] beside all selected rows. Shorthand for `.all().report()`.
    pub fn report(self) -> ExecReport<S, AllRows<S, Out, M>, ()> {
        self.all().report()
    }
}

/// Awaiting a query fetches all selected rows. Shorthand for `.all().await`.
impl<S, Out, M, I> IntoFuture for Query<S, Out, M, I>
where
    S: LinqSource,
    I: crate::join::QueryInput<S>,
    AllRows<S, Out, M>: ExecAsync<S>,
{
    type Output = <Exec<S, AllRows<S, Out, M>> as IntoFuture>::Output;
    type IntoFuture = <Exec<S, AllRows<S, Out, M>> as IntoFuture>::IntoFuture;

    fn into_future(self) -> Self::IntoFuture {
        self.all().into_future()
    }
}

impl<S: LinqSource, Out, M, I: crate::join::QueryInput<S>> Query<S, Out, M, I> {
    /// Lazily fetches all selected rows. Call `.await` or `.run()`.
    pub fn all(self) -> Exec<S, Question<S::Entity, AllOp<Out, M>>> {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.all())
    }

    /// Lazily fetches at most the first selected row. Call `.await` or `.run()`.
    pub fn one(self) -> Exec<S, Question<S::Entity, OneOp<Out, M>>> {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.one())
    }

    /// Lazily collects selected rows into `Dest` (`HashSet`, `BTreeSet`, `HashMap`, `BTreeMap`, `VecDeque`, `Vec`, `Option`).
    pub fn collect<Dest>(self) -> Exec<S, Question<S::Entity, CollectOp<Out, Dest, M>>> {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.collect())
    }

    /// Lazily counts the surviving rows (after `skip` / `take` windows).
    pub fn count(self) -> Exec<S, Question<S::Entity, RowCount>> {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.count())
    }

    /// Lazily tests whether at least one row survives.
    pub fn exists(self) -> Exec<S, Question<S::Entity, Exists>> {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.exists())
    }

    /// Lazily tests whether at least `n` rows survive.
    pub fn at_least(self, n: usize) -> Exec<S, Question<S::Entity, Cardinality>> {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.at_least(n))
    }

    /// Lazily tests whether exactly one row survives.
    pub fn is_unique(self) -> Exec<S, Question<S::Entity, Cardinality>> {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.is_unique())
    }

    /// Lazily executes stateless keyset pagination after `cursor` for up to `limit` items.
    pub fn seek_after(
        self,
        cursor: Option<&Cursor>,
        limit: usize,
    ) -> Exec<S, Question<S::Entity, SeekOp<Out>>>
    where
        Out: FromRow,
    {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.seek_after(cursor, limit))
    }

    /// Opens a pull-first [`Rows`](crate::Rows) cursor over the selected rows.
    pub fn rows<'a>(self) -> crate::rows::Rows<'a, S, Out, M>
    where
        S: crate::rows::RowSource<Out, M> + 'a,
        Out: 'a,
        M: 'a,
    {
        let (source, plan) = self.into_parts();
        crate::rows::Rows::new(source, plan)
    }
}

impl<S: LinqSource, O: Queryable, M, I: crate::join::QueryInput<S>> Query<S, O, M, I> {
    /// Fetches a single entity by its primary key (`O::KEY_FIELDS`).
    pub fn find<K: KeyArg<O::Key>>(self, key: K) -> Exec<S, Question<S::Entity, OneOp<O, M>>>
    where
        O: HasKey,
    {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.find(key))
    }

    /// Universal quantifier: `true` iff every surviving row satisfies `f`.
    pub fn every<R, F>(self, f: F) -> Exec<S, Question<S::Entity, NotExists>>
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.every(f))
    }

    /// Negated existential quantifier: `true` iff zero surviving rows satisfy `f`.
    pub fn none<R, F>(self, f: F) -> Exec<S, Question<S::Entity, NotExists>>
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.none(f))
    }

    /// Top-`n` rows ordered descending by `f`.
    pub fn top<K, F>(self, n: usize, f: F) -> Exec<S, Question<S::Entity, AllOp<O, M::Staged>>>
    where
        M: StagedMode,
        K: IntoOrder<O>,
        F: Fn(&O::Proxy) -> K,
    {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.top(n, f))
    }

    /// Bottom-`n` rows ordered ascending by `f`.
    pub fn bottom<K, F>(self, n: usize, f: F) -> Exec<S, Question<S::Entity, AllOp<O, M::Staged>>>
    where
        M: StagedMode,
        K: IntoOrder<O>,
        F: Fn(&O::Proxy) -> K,
    {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.bottom(n, f))
    }

    /// Sums `f` with checked associative accumulation.
    pub fn sum<P, F>(
        self,
        f: F,
    ) -> Exec<S, Question<S::Entity, Measures<crate::group::TotalOf<P::Out>>>>
    where
        P: IntoSelect<O>,
        P::Out: crate::group::Measure,
        <P::Out as crate::group::Measure>::Base: crate::group::Summable,
        F: Fn(&O::Proxy) -> P,
    {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.sum(f))
    }

    /// Computes the arithmetic mean of `f` (`None` on empty or all-null input).
    pub fn avg<P, F>(self, f: F) -> Exec<S, Question<S::Entity, Measures<Option<f64>>>>
    where
        P: IntoSelect<O>,
        P::Out: crate::group::Measure,
        <P::Out as crate::group::Measure>::Base: crate::group::Summable,
        F: Fn(&O::Proxy) -> P,
    {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.avg(f))
    }

    /// Computes the minimum non-null value of `f`.
    pub fn min<P, F>(
        self,
        f: F,
    ) -> Exec<S, Question<S::Entity, Measures<Option<<P::Out as crate::group::Measure>::Base>>>>
    where
        P: IntoSelect<O>,
        P::Out: crate::group::Measure,
        F: Fn(&O::Proxy) -> P,
    {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.min(f))
    }

    /// Computes the maximum non-null value of `f`.
    pub fn max<P, F>(
        self,
        f: F,
    ) -> Exec<S, Question<S::Entity, Measures<Option<<P::Out as crate::group::Measure>::Base>>>>
    where
        P: IntoSelect<O>,
        P::Out: crate::group::Measure,
        F: Fn(&O::Proxy) -> P,
    {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.max(f))
    }

    /// Computes multiple aggregate measures in a single pass.
    pub fn summarize<Sh: crate::group::SummaryShape>(
        self,
        build: impl FnOnce(&Summary<'_, S::Entity, O, M>) -> Sh,
    ) -> Exec<S, Question<S::Entity, Measures<Sh::Out>>> {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.summarize(build))
    }

    /// Pushes a [`Policy`](crate::policy::Policy)'s negated rules (`Must` and `Warn`) down to
    /// the source and attaches [`Policy::explain`](crate::policy::Policy::explain) diagnostics
    /// to every row with at least one violation. Narrow with
    /// [`Policy::only`](crate::policy::Policy::only) to audit a single severity.
    #[cfg(feature = "policy")]
    pub fn audit(
        self,
        policy: &crate::policy::Policy<S::Entity>,
    ) -> Exec<S, Question<S::Entity, AuditOp<S::Entity>>>
    where
        M: WholeRowMode,
    {
        let (source, plan) = self.into_parts();
        Exec::new(source, plan.audit(policy))
    }
}

#[cfg(test)]
mod tests {
    use super::futures::run_sync_scalar;
    use super::*;
    use std::cell::Cell;
    use std::task::Waker;

    #[derive(crate::Queryable)]
    struct Row {
        id: u64,
    }

    // A new synchronous terminal has no async impl or registration list.
    #[derive(Clone)]
    struct Probe<'a>(&'a Cell<u32>);

    impl<S: LinqSource, F: Ready> QuestionSync<S, (), F> for Probe<'_> {
        type Item = u32;
        type Output = u32;
        type Error = EvalError;

        fn answer_sync(
            question: &Question<S::Entity, Self>,
            _: S,
            monitor: (),
        ) -> Result<(u32, RunReport), EvalError> {
            run_sync_scalar(monitor, || {
                let calls = question.terminal().0;
                calls.set(calls.get() + 1);
                Ok(calls.get())
            })
        }
    }

    #[test]
    fn a_sync_only_question_is_lazy_and_awaitable_on_both_ready_families() {
        struct Source;
        impl LinqSource for Source {
            type Entity = Row;
            type Family = SyncAdapter;
        }
        let calls = Cell::new(0);
        let question = Question::new(Plan::<Row>::new().logical, Probe(&calls));
        let rows = vec![Row { id: 1 }];
        let mut memory = std::pin::pin!((&rows).ask(&question).into_future());
        let mut adapter = std::pin::pin!(Source.ask(&question).into_future());
        assert_eq!(calls.get(), 0);
        let mut cx = Context::from_waker(Waker::noop());
        assert_eq!(memory.as_mut().poll(&mut cx), Poll::Ready(Ok(1)));
        assert_eq!(adapter.as_mut().poll(&mut cx), Poll::Ready(Ok(2)));
    }
}
