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
    let mut ordered = plan.sort(f);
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
    pub fn all(&self) -> Question<T, AllOp<Out, M>> {
        Question::new(self.logical.clone(), AllOp::new())
    }

    /// Detached question fetching at most the first selected row.
    pub fn first(&self) -> Question<T, FirstOp<Out, M>> {
        Question::new(self.logical.clone(), FirstOp::new())
    }

    /// Detached question collecting selected rows into `Dest`.
    pub fn collect<Dest>(&self) -> Question<T, CollectOp<Out, Dest, M>> {
        Question::new(self.logical.clone(), CollectOp::new())
    }

    /// Detached question performing stateless keyset pagination.
    pub fn seek_after(&self, cursor: Option<&Cursor>, limit: usize) -> Question<T, SeekOp<Out>>
    where
        Out: FromRow,
    {
        Question::page(self.logical.clone(), cursor.cloned(), limit, SeekOp(PhantomData))
    }
}

impl<T: Queryable, O: Queryable, M> Plan<T, O, M> {
    /// Detached question fetching a single row by its primary key (`O::KEY_FIELDS`).
    pub fn find<K: KeyArg<O::Key>>(self, key: K) -> Question<T, FirstOp<O, M>>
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
                    return Plan::from_logical(LogicalPlan::from_known_filter(known)).first();
                }
            }
        }
        let mut values = Vec::with_capacity(O::KEY_FIELDS.len());
        key.push_key_scalars(&mut values);
        self.filter_key(values).first()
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
        self.sort(f).take(n).all()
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
impl<M, Out, N: crate::query::ComposeMode<M>> After<M> for FirstOp<Out, N> {
    type Decoder = FirstOp<Out, N::Output>;
    fn after(&self) -> Self::Decoder {
        FirstOp::new()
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

impl<S: LinqSource, O: Queryable, M, I: crate::join::QueryInput<S>, D> Query<S, O, M, I, D> {
    /// Compose the saved question with the current output before opening the source.
    pub fn ask<K: After<M>>(
        self,
        suffix: &Question<O, K>,
    ) -> AnswerOf<S, Question<S::Entity, K::Decoder>, D>
    where
        D: Answer<S, Question<S::Entity, K::Decoder>>,
    {
        self.delivery.answer(self.source.resolve(), suffix.prepend(self.plan))
    }
}

impl<S: LinqSource, Out, M, I: crate::join::QueryInput<S>, D> Query<S, Out, M, I, D> {
    /// Fetches all selected rows.
    pub fn all(self) -> AnswerOf<S, Question<S::Entity, AllOp<Out, M>>, D>
    where
        D: Answer<S, Question<S::Entity, AllOp<Out, M>>>,
    {
        self.delivery.answer(self.source.resolve(), self.plan.all())
    }

    /// Fetches at most the first selected row.
    pub fn first(self) -> AnswerOf<S, Question<S::Entity, FirstOp<Out, M>>, D>
    where
        D: Answer<S, Question<S::Entity, FirstOp<Out, M>>>,
    {
        self.delivery.answer(self.source.resolve(), self.plan.first())
    }

    /// Collects selected rows into `Dest` (`HashSet`, `BTreeSet`, `HashMap`, `BTreeMap`, `VecDeque`, `Vec`).
    pub fn collect<Dest>(self) -> AnswerOf<S, Question<S::Entity, CollectOp<Out, Dest, M>>, D>
    where
        D: Answer<S, Question<S::Entity, CollectOp<Out, Dest, M>>>,
    {
        self.delivery.answer(self.source.resolve(), self.plan.collect())
    }

    /// Counts the surviving rows (after `skip` / `take` windows).
    pub fn count(self) -> AnswerOf<S, Question<S::Entity, RowCount>, D>
    where
        D: Answer<S, Question<S::Entity, RowCount>>,
    {
        self.delivery.answer(self.source.resolve(), self.plan.count())
    }

    /// Tests whether at least one row survives.
    pub fn exists(self) -> AnswerOf<S, Question<S::Entity, Exists>, D>
    where
        D: Answer<S, Question<S::Entity, Exists>>,
    {
        self.delivery.answer(self.source.resolve(), self.plan.exists())
    }

    /// Tests whether at least `n` rows survive.
    pub fn at_least(self, n: usize) -> AnswerOf<S, Question<S::Entity, Cardinality>, D>
    where
        D: Answer<S, Question<S::Entity, Cardinality>>,
    {
        self.delivery.answer(self.source.resolve(), self.plan.at_least(n))
    }

    /// Tests whether exactly `n` rows survive.
    pub fn exactly(self, n: usize) -> AnswerOf<S, Question<S::Entity, Cardinality>, D>
    where
        D: Answer<S, Question<S::Entity, Cardinality>>,
    {
        self.delivery.answer(self.source.resolve(), self.plan.exactly(n))
    }

    /// Executes stateless keyset pagination after `cursor` for up to `limit` items.
    pub fn seek_after(
        self,
        cursor: Option<&Cursor>,
        limit: usize,
    ) -> AnswerOf<S, Question<S::Entity, SeekOp<Out>>, D>
    where
        Out: FromRow,
        D: Answer<S, Question<S::Entity, SeekOp<Out>>>,
    {
        self.delivery.answer(self.source.resolve(), self.plan.seek_after(cursor, limit))
    }
}

impl<S: LinqSource, O: Queryable, M, I: crate::join::QueryInput<S>, D> Query<S, O, M, I, D> {
    /// Fetches a single entity by its primary key (`O::KEY_FIELDS`).
    pub fn find<K: KeyArg<O::Key>>(self, key: K) -> AnswerOf<S, Question<S::Entity, FirstOp<O, M>>, D>
    where
        O: HasKey,
        D: Answer<S, Question<S::Entity, FirstOp<O, M>>>,
    {
        self.delivery.answer(self.source.resolve(), self.plan.find(key))
    }

    /// Universal quantifier: `true` iff every surviving row satisfies `f`.
    pub fn every<R, F>(self, f: F) -> AnswerOf<S, Question<S::Entity, NotExists>, D>
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
        D: Answer<S, Question<S::Entity, NotExists>>,
    {
        self.delivery.answer(self.source.resolve(), self.plan.every(f))
    }

    /// Negated existential quantifier: `true` iff zero surviving rows satisfy `f`.
    pub fn none<R, F>(self, f: F) -> AnswerOf<S, Question<S::Entity, NotExists>, D>
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
        D: Answer<S, Question<S::Entity, NotExists>>,
    {
        self.delivery.answer(self.source.resolve(), self.plan.none(f))
    }

    /// Top-`n` rows ordered descending by `f`.
    pub fn top<K, F>(self, n: usize, f: F) -> AnswerOf<S, Question<S::Entity, AllOp<O, M::Staged>>, D>
    where
        M: StagedMode,
        K: IntoOrder<O>,
        F: Fn(&O::Proxy) -> K,
        D: Answer<S, Question<S::Entity, AllOp<O, M::Staged>>>,
    {
        self.delivery.answer(self.source.resolve(), self.plan.top(n, f))
    }

    /// Bottom-`n` rows ordered ascending by `f`.
    pub fn bottom<K, F>(self, n: usize, f: F) -> AnswerOf<S, Question<S::Entity, AllOp<O, M::Staged>>, D>
    where
        M: StagedMode,
        K: IntoOrder<O>,
        F: Fn(&O::Proxy) -> K,
        D: Answer<S, Question<S::Entity, AllOp<O, M::Staged>>>,
    {
        self.delivery.answer(self.source.resolve(), self.plan.bottom(n, f))
    }

    /// Sums `f` with checked associative accumulation.
    pub fn sum<P, F>(
        self,
        f: F,
    ) -> AnswerOf<S, Question<S::Entity, Measures<crate::group::TotalOf<P::Out>>>, D>
    where
        P: IntoSelect<O>,
        P::Out: crate::group::Measure,
        <P::Out as crate::group::Measure>::Base: crate::group::Summable,
        F: Fn(&O::Proxy) -> P,
        D: Answer<S, Question<S::Entity, Measures<crate::group::TotalOf<P::Out>>>>,
    {
        self.delivery.answer(self.source.resolve(), self.plan.reduce(|g| g.sum(f)))
    }

    /// Computes the arithmetic mean of `f` (`None` on empty or all-null input).
    pub fn avg<P, F>(self, f: F) -> AnswerOf<S, Question<S::Entity, Measures<Option<f64>>>, D>
    where
        P: IntoSelect<O>,
        P::Out: crate::group::Measure,
        <P::Out as crate::group::Measure>::Base: crate::group::Summable,
        F: Fn(&O::Proxy) -> P,
        D: Answer<S, Question<S::Entity, Measures<Option<f64>>>>,
    {
        self.delivery.answer(self.source.resolve(), self.plan.reduce(|g| g.avg(f)))
    }

    /// Computes the minimum non-null value of `f`.
    pub fn min<P, F>(
        self,
        f: F,
    ) -> AnswerOf<S, Question<S::Entity, Measures<Option<<P::Out as crate::group::Measure>::Base>>>, D>
    where
        P: IntoSelect<O>,
        P::Out: crate::group::Measure,
        F: Fn(&O::Proxy) -> P,
        D: Answer<S, Question<S::Entity, Measures<Option<<P::Out as crate::group::Measure>::Base>>>>,
    {
        self.delivery.answer(self.source.resolve(), self.plan.reduce(|g| g.min(f)))
    }

    /// Computes the maximum non-null value of `f`.
    pub fn max<P, F>(
        self,
        f: F,
    ) -> AnswerOf<S, Question<S::Entity, Measures<Option<<P::Out as crate::group::Measure>::Base>>>, D>
    where
        P: IntoSelect<O>,
        P::Out: crate::group::Measure,
        F: Fn(&O::Proxy) -> P,
        D: Answer<S, Question<S::Entity, Measures<Option<<P::Out as crate::group::Measure>::Base>>>>,
    {
        self.delivery.answer(self.source.resolve(), self.plan.reduce(|g| g.max(f)))
    }

    /// Computes multiple aggregate measures in a single pass.
    pub fn summarize<Sh: crate::group::SummaryShape>(
        self,
        build: impl FnOnce(&Summary<'_, S::Entity, O, M>) -> Sh,
    ) -> AnswerOf<S, Question<S::Entity, Measures<Sh::Out>>, D>
    where
        D: Answer<S, Question<S::Entity, Measures<Sh::Out>>>,
    {
        self.delivery.answer(self.source.resolve(), self.plan.reduce(build))
    }

    /// Pushes a [`Policy`](crate::policy::Policy)'s negated rules (`Must` and `Warn`) down to
    /// the source and attaches [`Policy::explain`](crate::policy::Policy::explain) diagnostics
    /// to every row with at least one violation. Narrow with
    /// [`Policy::only`](crate::policy::Policy::only) to audit a single severity.
    #[cfg(feature = "policy")]
    pub fn audit(
        self,
        policy: &crate::policy::Policy<S::Entity>,
    ) -> AnswerOf<S, Question<S::Entity, AuditOp<S::Entity>>, D>
    where
        M: WholeRowMode,
        D: Answer<S, Question<S::Entity, AuditOp<S::Entity>>>,
    {
        self.delivery.answer(self.source.resolve(), self.plan.audit(policy))
    }
}

impl<S: LinqSource, Out, M, I: crate::join::QueryInput<S>> Query<S, Out, M, I> {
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

#[cfg(test)]
mod tests {
    use super::futures::run_sync_scalar;
    use super::*;
    use std::cell::Cell;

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
    fn a_sync_question_answers_directly_on_both_ready_families() {
        struct Source;
        impl LinqSource for Source {
            type Entity = Row;
            type Family = SyncAdapter;
        }
        let calls = Cell::new(0);
        let question = Question::new(Plan::<Row>::new().logical, Probe(&calls));
        let rows = vec![Row { id: 1 }];
        assert_eq!(rows.ask(&question), Ok(1));
        assert_eq!(Source.ask(&question), Ok(2));
    }
}
