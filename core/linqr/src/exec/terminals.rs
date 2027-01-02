use super::*;

// ============================================================================
// 4. `DX4` Domain Terminals (`KeyArg`, `find`, `every`, `none`, `top`, `bottom`)
//    and Canonical `Plan` / `Query` / `LinqSource` Terminal Methods
// ============================================================================

/// Argument conversion for `.find(key)` preserving integer literal inference (`orders.find(42)`,
/// `tenant_orders.find((42, 1))`) while accepting `&K` and `&str` for `String` keys.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be used as a lookup key for `{K}` in `.find(key)`",
    note = "pass a value (or reference / `&str` for `String`, or tuple for composite `#[linqr(key)]`) matching the entity's key type `{K}`"
)]
pub trait KeyArg<K> {
    /// Appends the scalar values composing this lookup key to `out`.
    fn push_key_scalars(self, out: &mut Vec<Scalar>);
    /// Returns the single scalar value if this key consists of a single column.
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

impl KeyArg<Vec<u8>> for &[u8] {
    fn push_key_scalars(self, out: &mut Vec<Scalar>) {
        out.push(Scalar::Bytes(self.to_vec()));
    }
}

impl<const N: usize> KeyArg<Vec<u8>> for &[u8; N] {
    fn push_key_scalars(self, out: &mut Vec<Scalar>) {
        self.as_slice().push_key_scalars(out);
    }
}

// A borrowed batch of borrowed keys yields a second shared reference.
impl<K: ColumnType> KeyArg<K> for &&K {
    fn push_key_scalars(self, out: &mut Vec<Scalar>) {
        (*self).push_key_scalars(out);
    }
}

impl KeyArg<String> for &&str {
    fn push_key_scalars(self, out: &mut Vec<Scalar>) {
        (*self).push_key_scalars(out);
    }
}

impl KeyArg<Vec<u8>> for &&[u8] {
    fn push_key_scalars(self, out: &mut Vec<Scalar>) {
        (*self).push_key_scalars(out);
    }
}

macro_rules! tuple_key_arg {
    ($($k:ident : $a:ident . $i:tt),+) => {
        impl<$($k: ColumnType, $a: KeyArg<$k>),+> KeyArg<($($k,)+)> for ($($a,)+) {
            fn push_key_scalars(self, out: &mut Vec<Scalar>) {
                $(self.$i.push_key_scalars(out);)+
            }
        }
        impl<'a, $($k: ColumnType, $a),+> KeyArg<($($k,)+)> for &'a ($($a,)+)
        where $(&'a $a: KeyArg<$k>),+ {
            fn push_key_scalars(self, out: &mut Vec<Scalar>) {
                $((&self.$i).push_key_scalars(out);)+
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

fn append_top_order<
    T: Queryable,
    O: Queryable,
    M: StagedMode,
    K: IntoOrder<O>,
    F: Fn(&O::Proxy) -> K,
>(
    plan: Plan<T, O, M>,
    n: usize,
    f: F,
) -> Plan<T, O, M::Staged> {
    let had_error = plan.capture_error().is_some();
    let mut ordered = plan.sort(f);
    if !had_error
        && ordered.capture_error().is_none()
        && let Some(LogicalStage::Sort(keys)) = ordered.logical.data_mut().stages.last_mut()
    {
        for spec in keys {
            spec.dir = match spec.dir {
                SortDir::Asc => SortDir::Desc,
                SortDir::Desc => SortDir::Asc,
            };
        }
    }
    ordered.take(n)
}

impl<T: Queryable, Out, M> Plan<T, Out, M> {
    /// A saved audit selects every row violating any rule in `policy` (`Must` or `Warn`) and
    /// attaches [`Policy::explain`] diagnostics. Narrow with
    /// [`Policy::only`] to audit a single severity.
    #[cfg(feature = "policy")]
    pub fn audit(&self, policy: &Policy<T>) -> Question<T, Policy<T>>
    where
        M: WholeRowMode,
    {
        let violations = Plan::<T>::from_logical(self.logical.clone()).then(&policy.audit_filter());
        Question::new(violations.logical, policy.clone())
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

    /// Detach a resumable page for review or execution with `ask`.
    pub fn page(&self, size: usize) -> Question<T, SeekOp<Out>>
    where
        Out: FromRow,
    {
        Question::page(
            self.logical.clone(),
            crate::seek::Position::First,
            size,
            SeekOp(PhantomData),
        )
    }
}

impl<T: Queryable, O: Queryable, M> Plan<T, O, M> {
    /// Detached question fetching a single row by its primary key (`O::KEY_FIELDS`).
    pub fn find<K: KeyArg<O::Key>>(&self, key: K) -> Question<T, FirstOp<O, M>>
    where
        O: HasKey,
    {
        if self.logical.is_empty_plan()
            && O::KEY_FIELDS.len() == 1
            && let Some(val) = key.single_scalar()
            && let Some(known) =
                crate::ir::KnownExpr::integer(O::KEY_FIELDS[0], crate::ir::CmpOp::Eq, &val)
        {
            return Plan::from_logical(LogicalPlan::from_known_filter(known)).first();
        }
        let mut values = Vec::with_capacity(O::KEY_FIELDS.len());
        key.push_key_scalars(&mut values);
        self.clone().filter_key(values).first()
    }

    /// Detached universal quantifier: `true` iff every surviving row satisfies `f` (vacuously `true` on empty).
    pub fn every<R, F>(&self, f: F) -> Question<T, NotExists>
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        self.unless(f).tally(NotExists)
    }

    /// Detached negated existential quantifier: `true` iff zero surviving rows satisfy `f`.
    pub fn none<R, F>(&self, f: F) -> Question<T, NotExists>
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        self.query(f).tally(NotExists)
    }

    /// Detached top-`n` question (descending order on `f` followed by `take(n)`).
    pub fn top<K, F>(&self, n: usize, f: F) -> Question<T, AllOp<O, M::Staged>>
    where
        M: StagedMode,
        K: IntoOrder<O>,
        F: Fn(&O::Proxy) -> K,
    {
        append_top_order(self.clone(), n, f).all()
    }

    /// Detached bottom-`n` question (ascending order on `f` followed by `take(n)`).
    pub fn bottom<K, F>(&self, n: usize, f: F) -> Question<T, AllOp<O, M::Staged>>
    where
        M: StagedMode,
        K: IntoOrder<O>,
        F: Fn(&O::Proxy) -> K,
    {
        self.clone().sort(f).take(n).all()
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
impl<M, O, C> After<M> for SeekOp<O, C> {
    type Decoder = Self;
    fn after(&self) -> Self {
        self.clone()
    }
}
#[cfg(feature = "policy")]
impl<M: WholeRowMode, T: Queryable> After<M> for Policy<T> {
    type Decoder = Self;
    fn after(&self) -> Self {
        self.clone()
    }
}

/// Target accepted by [`Query::ask`]: a saved [`Question`] or a reviewed [`Checked`](crate::guard::Checked) question.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a saved question that can be passed to `.ask(...)`",
    note = "finish a `Rule` or `Plan` with a terminal such as `.all()`, `.first()`, or `.count()`, or use `.query(rule.test())`"
)]
pub trait AskTarget<S: LinqSource, O: Queryable, M, D> {
    type Output;
    fn ask_on(self, source: S, plan: Plan<S::Entity, O, M>, delivery: D) -> Self::Output;
}

impl<S: LinqSource, O: Queryable, M, D, K: After<M>> AskTarget<S, O, M, D> for &Question<O, K>
where
    D: Answer<S, Question<S::Entity, K::Decoder>>,
{
    type Output = AnswerOf<S, Question<S::Entity, K::Decoder>, D>;
    fn ask_on(self, source: S, plan: Plan<S::Entity, O, M>, delivery: D) -> Self::Output {
        delivery.answer(source, self.prepend(plan))
    }
}

impl<S: LinqSource, O: Queryable, M, I: crate::join::QueryInput<S>, D> Query<S, O, M, I, D> {
    /// Compose the saved question with the current output before opening the source.
    pub fn ask<Q: AskTarget<S, O, M, D>>(self, suffix: Q) -> Q::Output {
        suffix.ask_on(self.source.resolve(), self.plan, self.delivery)
    }
}

type QueryAnswer<S, Op, D = ()> = AnswerOf<S, Question<<S as LinqSource>::Entity, Op>, D>;

/// Directly awaiting a bound query asks for all surviving rows.
/// The source determines whether that answer can be awaited.
impl<S, Out, M, I, D> IntoFuture for Query<S, Out, M, I, D>
where
    S: LinqSource,
    I: crate::join::QueryInput<S>,
    D: Answer<S, Question<S::Entity, AllOp<Out, M>>>,
    QueryAnswer<S, AllOp<Out, M>, D>: IntoFuture,
{
    type Output = <QueryAnswer<S, AllOp<Out, M>, D> as IntoFuture>::Output;
    type IntoFuture = <QueryAnswer<S, AllOp<Out, M>, D> as IntoFuture>::IntoFuture;

    fn into_future(self) -> Self::IntoFuture {
        self.all().into_future()
    }
}

type MeasureAnswer<S, Out, D = ()> = QueryAnswer<S, Measures<Out>, D>;
type ExtremaAnswer<S, O, P, D = ()> =
    MeasureAnswer<S, Option<<<P as IntoSelect<O>>::Out as crate::group::Measure>::Base>, D>;

impl<S: LinqSource, Out, M, I: crate::join::QueryInput<S>, D> Query<S, Out, M, I, D> {
    /// Fetches all selected rows.
    pub fn all(self) -> QueryAnswer<S, AllOp<Out, M>, D>
    where
        D: Answer<S, Question<S::Entity, AllOp<Out, M>>>,
    {
        self.delivery.answer(self.source.resolve(), self.plan.all())
    }

    /// Fetches at most the first selected row.
    pub fn first(self) -> QueryAnswer<S, FirstOp<Out, M>, D>
    where
        D: Answer<S, Question<S::Entity, FirstOp<Out, M>>>,
    {
        self.delivery
            .answer(self.source.resolve(), self.plan.first())
    }

    /// Collects selected rows into `Dest` (`HashSet`, `BTreeSet`, `HashMap`, `BTreeMap`, `VecDeque`, `Vec`).
    pub fn collect<Dest>(self) -> QueryAnswer<S, CollectOp<Out, Dest, M>, D>
    where
        D: Answer<S, Question<S::Entity, CollectOp<Out, Dest, M>>>,
    {
        self.delivery
            .answer(self.source.resolve(), self.plan.collect())
    }

    /// Counts the surviving rows (after `skip` / `take` windows).
    pub fn count(self) -> QueryAnswer<S, RowCount, D>
    where
        D: Answer<S, Question<S::Entity, RowCount>>,
    {
        self.delivery
            .answer(self.source.resolve(), self.plan.count())
    }

    /// Tests whether at least one row survives.
    pub fn exists(self) -> QueryAnswer<S, Exists, D>
    where
        D: Answer<S, Question<S::Entity, Exists>>,
    {
        self.delivery
            .answer(self.source.resolve(), self.plan.exists())
    }

    /// Tests whether at least `n` rows survive.
    pub fn at_least(self, n: usize) -> QueryAnswer<S, Cardinality, D>
    where
        D: Answer<S, Question<S::Entity, Cardinality>>,
    {
        self.delivery
            .answer(self.source.resolve(), self.plan.at_least(n))
    }

    /// Tests whether exactly `n` rows survive.
    pub fn exactly(self, n: usize) -> QueryAnswer<S, Cardinality, D>
    where
        D: Answer<S, Question<S::Entity, Cardinality>>,
    {
        self.delivery
            .answer(self.source.resolve(), self.plan.exactly(n))
    }

    /// Start a stateless page. Call `.run()?` on sync sources or `.await?` on async sources.
    pub fn page(self, size: usize) -> PageRequest<S, SeekOp<Out>, I, D>
    where
        Out: FromRow,
    {
        PageRequest {
            source: self.source,
            question: self.plan.page(size),
            delivery: self.delivery,
        }
    }
}

/// A lazy, source-bound page. A position can be chosen at most once.
///
/// ```compile_fail
/// use linqr::prelude::*;
/// let rows = vec![1i64, 2];
/// let _ = rows.order_by(|n| *n).page(1).number(2).after("token");
/// ```
#[must_use = "run or await the page to execute it"]
pub struct PageRequest<S: LinqSource, K, I = S, D = (), const POSITIONED: bool = false> {
    source: I,
    question: Question<S::Entity, K>,
    delivery: D,
}

impl<S: LinqSource, O, C, I, D> PageRequest<S, SeekOp<O, C>, I, D> {
    /// Continue from an opaque token or an optional token.
    pub fn after(
        self,
        token: impl crate::seek::CursorInput,
    ) -> PageRequest<S, SeekOp<O, C>, I, D, true> {
        PageRequest {
            source: self.source,
            question: self.question.after(token),
            delivery: self.delivery,
        }
    }

    /// Jump to a one-based page with the same deterministic order and resumable cursor.
    pub fn number(self, number: usize) -> PageRequest<S, SeekOp<O, C>, I, D, true> {
        PageRequest {
            source: self.source,
            question: self.question.number(number),
            delivery: self.delivery,
        }
    }
}

impl<S: LinqSource, O, I, D, const P: bool> PageRequest<S, SeekOp<O>, I, D, P> {
    /// Count the full matching population before pagination. Requires a repeatable source.
    /// The source determines whether both reads share a snapshot.
    pub fn with_total(self) -> PageRequest<S, SeekOp<O, RowCount>, I, D, P> {
        PageRequest {
            source: self.source,
            question: self.question.with_total(),
            delivery: self.delivery,
        }
    }
}

impl<S: LinqSource, K, I: crate::join::QueryInput<S>, D, const P: bool> PageRequest<S, K, I, D, P>
where
    D: Answer<S, Question<S::Entity, K>>,
{
    /// Execute on a synchronous source.
    pub fn run<R, E>(self) -> Result<R, E>
    where
        D: Answer<S, Question<S::Entity, K>, Output = Result<R, E>>,
    {
        self.delivery.answer(self.source.resolve(), self.question)
    }
}

impl<S: LinqSource, K, I: crate::join::QueryInput<S>, D, const P: bool> IntoFuture
    for PageRequest<S, K, I, D, P>
where
    D: Answer<S, Question<S::Entity, K>>,
    QueryAnswer<S, K, D>: IntoFuture,
{
    type Output = <QueryAnswer<S, K, D> as IntoFuture>::Output;
    type IntoFuture = <QueryAnswer<S, K, D> as IntoFuture>::IntoFuture;

    fn into_future(self) -> Self::IntoFuture {
        self.delivery
            .answer(self.source.resolve(), self.question)
            .into_future()
    }
}

impl<S: LinqSource, O: Queryable, M, I: crate::join::QueryInput<S>, D> Query<S, O, M, I, D> {
    /// Fetches a single entity by its primary key (`O::KEY_FIELDS`).
    pub fn find<K: KeyArg<O::Key>>(self, key: K) -> QueryAnswer<S, FirstOp<O, M>, D>
    where
        O: HasKey,
        D: Answer<S, Question<S::Entity, FirstOp<O, M>>>,
    {
        self.delivery
            .answer(self.source.resolve(), self.plan.find(key))
    }

    /// Universal quantifier: `true` iff every surviving row satisfies `f`.
    pub fn every<R, F>(self, f: F) -> QueryAnswer<S, NotExists, D>
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
        D: Answer<S, Question<S::Entity, NotExists>>,
    {
        self.delivery
            .answer(self.source.resolve(), self.plan.every(f))
    }

    /// Negated existential quantifier: `true` iff zero surviving rows satisfy `f`.
    pub fn none<R, F>(self, f: F) -> QueryAnswer<S, NotExists, D>
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
        D: Answer<S, Question<S::Entity, NotExists>>,
    {
        self.delivery
            .answer(self.source.resolve(), self.plan.none(f))
    }

    /// Top-`n` rows ordered descending by `f`.
    pub fn top<K, F>(self, n: usize, f: F) -> QueryAnswer<S, AllOp<O, M::Staged>, D>
    where
        M: StagedMode,
        K: IntoOrder<O>,
        F: Fn(&O::Proxy) -> K,
        D: Answer<S, Question<S::Entity, AllOp<O, M::Staged>>>,
    {
        self.delivery
            .answer(self.source.resolve(), self.plan.top(n, f))
    }

    /// Bottom-`n` rows ordered ascending by `f`.
    pub fn bottom<K, F>(self, n: usize, f: F) -> QueryAnswer<S, AllOp<O, M::Staged>, D>
    where
        M: StagedMode,
        K: IntoOrder<O>,
        F: Fn(&O::Proxy) -> K,
        D: Answer<S, Question<S::Entity, AllOp<O, M::Staged>>>,
    {
        self.delivery
            .answer(self.source.resolve(), self.plan.bottom(n, f))
    }

    /// Sums `f` with checked associative accumulation.
    pub fn sum<P, F>(self, f: F) -> MeasureAnswer<S, crate::group::TotalOf<P::Out>, D>
    where
        P: IntoSelect<O>,
        P::Out: crate::group::Measure,
        <P::Out as crate::group::Measure>::Base: crate::group::Summable,
        F: Fn(&O::Proxy) -> P,
        D: Answer<S, Question<S::Entity, Measures<crate::group::TotalOf<P::Out>>>>,
    {
        self.delivery
            .answer(self.source.resolve(), self.plan.sum(f))
    }

    /// Computes the arithmetic mean of `f` (`None` on empty or all-null input).
    pub fn avg<P, F>(self, f: F) -> MeasureAnswer<S, Option<f64>, D>
    where
        P: IntoSelect<O>,
        P::Out: crate::group::Measure,
        <P::Out as crate::group::Measure>::Base: crate::group::Summable,
        F: Fn(&O::Proxy) -> P,
        D: Answer<S, Question<S::Entity, Measures<Option<f64>>>>,
    {
        self.delivery
            .answer(self.source.resolve(), self.plan.avg(f))
    }

    /// Computes the minimum non-null value of `f`.
    pub fn min<P, F>(self, f: F) -> ExtremaAnswer<S, O, P, D>
    where
        P: IntoSelect<O>,
        P::Out: crate::group::Measure,
        F: Fn(&O::Proxy) -> P,
        D: Answer<
                S,
                Question<S::Entity, Measures<Option<<P::Out as crate::group::Measure>::Base>>>,
            >,
    {
        self.delivery
            .answer(self.source.resolve(), self.plan.min(f))
    }

    /// Computes the maximum non-null value of `f`.
    pub fn max<P, F>(self, f: F) -> ExtremaAnswer<S, O, P, D>
    where
        P: IntoSelect<O>,
        P::Out: crate::group::Measure,
        F: Fn(&O::Proxy) -> P,
        D: Answer<
                S,
                Question<S::Entity, Measures<Option<<P::Out as crate::group::Measure>::Base>>>,
            >,
    {
        self.delivery
            .answer(self.source.resolve(), self.plan.max(f))
    }

    /// Computes multiple aggregate measures in a single pass.
    pub fn aggregate<Sh: crate::group::PortableGroupShape>(
        self,
        build: impl Fn(Group<O>) -> Sh,
    ) -> MeasureAnswer<S, Sh::Out, D>
    where
        D: Answer<S, Question<S::Entity, Measures<Sh::Out>>>,
    {
        self.delivery
            .answer(self.source.resolve(), self.plan.reduce(build))
    }

    /// Pushes a [`Policy`]'s negated rules (`Must` and `Warn`) down to
    /// the source and attaches [`Policy::explain`] diagnostics
    /// to every row with at least one violation. Narrow with
    /// [`Policy::only`] to audit a single severity.
    #[cfg(feature = "policy")]
    pub fn audit(self, policy: &Policy<S::Entity>) -> QueryAnswer<S, Policy<S::Entity>, D>
    where
        M: WholeRowMode,
        D: Answer<S, Question<S::Entity, Policy<S::Entity>>>,
    {
        self.delivery
            .answer(self.source.resolve(), self.plan.audit(policy))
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
