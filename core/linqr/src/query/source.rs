use super::*;

// Sources
// ============================================================================

/// Pure relational query pipeline bound to a source `I` resolving to `S`.
/// `plan` is private so callers cannot mutate it directly or strip a handle's mandatory scope.
/// Terminals return a result on synchronous sources and a future on async sources.
/// On an asynchronous source, `query.await` is shorthand for `query.all().await`.
///
/// Cloning shares the plan until edited and clones the input and delivery handles.
/// It does not resolve inputs, run the query or guarantee a shared snapshot.
/// Each branch retains the scopes carried by its handles.
///
/// A single-use input prevents branching.
/// ```compile_fail,E0599
/// use linqr::prelude::*;
/// #[derive(Queryable)]
/// struct Ticket { id: i64 }
/// struct Once;
/// impl LinqSource for Once {
///     type Entity = Ticket;
///     type Family = ();
/// }
/// let _ = Once.take(1).clone();
/// ```
///
/// Attach a stateful observer after branching.
/// ```compile_fail,E0599
/// use linqr::prelude::*;
/// #[derive(Queryable)]
/// struct Ticket { id: i64 }
/// let rows = [Ticket { id: 1 }];
/// let _ = rows.as_slice().take(1).on_progress(|_| {}).clone();
/// ```
pub struct Query<S: LinqSource, Out = <S as LinqSource>::Entity, Mode = WholeRow, I = S, D = ()> {
    pub(crate) delivery: D,
    pub(crate) source: I,
    pub(crate) plan: Plan<S::Entity, Out, Mode>,
    _marker: PhantomData<fn() -> Out>,
}

impl<S: LinqSource, Out, Mode, I: Clone, D: Clone> Clone for Query<S, Out, Mode, I, D> {
    fn clone(&self) -> Self {
        Self {
            source: self.source.clone(),
            delivery: self.delivery.clone(),
            plan: self.plan.clone(),
            _marker: PhantomData,
        }
    }
}

impl<S: LinqSource, O, M, I, D> Query<S, O, M, I, D> {
    pub(crate) fn map_delivery<N>(self, f: impl FnOnce(D) -> N) -> Query<S, O, M, I, N> {
        Query {
            delivery: f(self.delivery),
            source: self.source,
            plan: self.plan,
            _marker: PhantomData,
        }
    }
}

/// A source that accepts a configuration choice before execution.
///
/// Implementors must preserve all existing row and column restrictions. A choice
/// may narrow access but must never reset a grant or open the source.
pub trait Refine<C>: LinqSource {
    /// Apply the choice to this handle, retaining its authority.
    fn refine(self, choice: C) -> Self;
}

impl<S: LinqSource, Out, M, D> Query<S, Out, M, S, D> {
    /// Borrow the bound handle, including any scope or permit wrapper.
    pub fn source(&self) -> &S {
        &self.source
    }

    /// Apply a source-defined choice without changing the stages or observer.
    pub fn refine<C>(self, choice: C) -> Self
    where
        S: Refine<C>,
    {
        Self {
            source: self.source.refine(choice),
            ..self
        }
    }
}

impl<S: LinqSource, Out, M> Query<S, Out, M> {
    pub(crate) fn start(source: S, plan: Plan<S::Entity, Out, M>) -> Self {
        Self::from_input(source, plan)
    }

    /// Save a reusable plan. The stages are shared until an edit and scopes stay on the handle.
    pub fn plan(&self) -> Plan<S::Entity, Out, M> {
        self.plan.clone()
    }
}

impl<S: LinqSource, Out, M, I: QueryInput<S>> Query<S, Out, M, I> {
    /// Include the execution report with the answer.
    pub fn measure(self) -> Query<S, Out, M, I, crate::monitor::Reporting<()>> {
        self.observe(())
    }

    /// Observe execution and return the report alongside the answer.
    pub fn observe<Mon>(
        self,
        observer: Mon,
    ) -> Query<S, Out, M, I, crate::monitor::Reporting<Mon>> {
        self.map_delivery(|_| crate::monitor::Reporting(observer))
    }

    /// Observe progress without retaining rows.
    pub fn on_progress<'p>(
        self,
        f: impl FnMut(crate::Progress) + Send + 'p,
    ) -> Query<S, Out, M, I, crate::monitor::Reporting<crate::Monitor<'p>>> {
        self.observe(crate::Monitor::new().on_progress(f))
    }

    /// Resolves the input graph for execution and returns its remaining output stages.
    pub fn into_parts(self) -> (S, Plan<S::Entity, Out, M>) {
        (self.source.resolve(), self.plan)
    }

    #[doc(hidden)]
    pub fn from_input(source: I, plan: Plan<S::Entity, Out, M>) -> Self {
        Query {
            source,
            plan,
            delivery: (),
            _marker: PhantomData,
        }
    }

    /// Appends an offset stage skipping `n` rows, or leaves the query unchanged when `None`.
    pub fn skip(self, n: impl Into<Option<usize>>) -> Query<S, Out, M::Staged, I>
    where
        M: StagedMode,
    {
        Query::from_input(
            self.source,
            self.plan.slice_window(n.into().map(LogicalStage::Skip)),
        )
    }

    /// Appends a limit stage capping results at `n` rows, or leaves the query unchanged when `None`.
    pub fn take(self, n: impl Into<Option<usize>>) -> Query<S, Out, M::Staged, I>
    where
        M: StagedMode,
    {
        Query::from_input(
            self.source,
            self.plan.slice_window(n.into().map(LogicalStage::Take)),
        )
    }
}

/// Any collection, database handle, stream, or scoped view that can answer LinqR queries.
pub trait LinqSource: Sized {
    /// Queryable row entity exposed by this source.
    type Entity: Queryable;

    /// Execution family marker for coherence-safe sync/async dispatch.
    #[doc(hidden)]
    type Family;

    /// Whether monitored materializations can report input progress.
    #[doc(hidden)]
    const COUNTS_INPUT: bool = false;

    /// Ask a saved question without taking ownership of it.
    fn ask<'q, Q>(self, question: &'q Q) -> AnswerOf<Self, &'q Q>
    where
        (): Answer<Self, &'q Q>,
    {
        ().answer(self, question)
    }

    /// Include a report alongside the answer.
    fn measure(self) -> Query<Self, Self::Entity, WholeRow, Self, crate::monitor::Reporting<()>> {
        Query::start(self, Plan::new()).measure()
    }

    /// Observe this execution and return its report with the answer.
    fn observe<Mon>(
        self,
        observer: Mon,
    ) -> Query<Self, Self::Entity, WholeRow, Self, crate::monitor::Reporting<Mon>> {
        Query::start(self, Plan::new()).observe(observer)
    }

    /// Observe the progress of a single execution.
    fn on_progress<'p>(
        self,
        f: impl FnMut(crate::Progress) + Send + 'p,
    ) -> Query<Self, Self::Entity, WholeRow, Self, crate::monitor::Reporting<crate::Monitor<'p>>>
    {
        Query::start(self, Plan::new()).on_progress(f)
    }

    /// Select rows using an inline condition or a named calculation.
    /// For a saved rule, bind it with `rule.on(source)` or lend it with
    /// `source.query(rule.test())` after another stage.
    fn query<R, F>(self, f: F) -> Query<Self, Self::Entity>
    where
        R: IntoFilter<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> R,
    {
        Query::start(self, Self::Entity::rule(f).into())
    }

    /// Starts a query, returning capture refusal before any terminal runs.
    fn try_query<R, F>(self, f: F) -> Result<Query<Self, Self::Entity>, CaptureError>
    where
        R: IntoFilter<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> R,
    {
        Ok(Query::start(self, Self::Entity::try_rule(f)?.into()))
    }

    /// Starts a query excluding rows that match `f`.
    fn unless<R, F>(self, f: F) -> Query<Self, Self::Entity>
    where
        R: IntoFilter<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> R,
    {
        Query::start(self, Plan::new().unless(f))
    }

    /// Starts a query applying `f` only when `cond` is `true`.
    fn when<R, F>(self, cond: bool, f: F) -> Query<Self, Self::Entity>
    where
        R: IntoFilter<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> R,
    {
        Query::start(self, Plan::new()).when(cond, f)
    }

    /// Starts a query applying `f` with the unwrapped value when `value` is `Some`.
    fn when_some<V: Clone, R: IntoFilter<Self::Entity>, F>(
        self,
        value: Option<V>,
        f: F,
    ) -> Query<Self, Self::Entity>
    where
        F: Fn(&<Self::Entity as Queryable>::Proxy, V) -> R,
    {
        Query::start(self, Plan::new()).when_some(value, f)
    }

    /// Starts a query sorted by the keys returned by `f`.
    fn order_by<K, F>(self, f: F) -> Query<Self, Self::Entity>
    where
        K: IntoOrder<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> K,
    {
        Query::start(self, Plan::new().sort(f))
    }

    /// Starts a query projecting each row using `f`.
    fn select<P, F>(self, f: F) -> Query<Self, P::Out, Projected>
    where
        P: IntoSelect<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
    {
        Query::<Self, Self::Entity>::start(self, Plan::new()).select(f)
    }

    /// Starts a query deduplicating equal rows.
    fn distinct(self) -> Query<Self, Self::Entity, Projected> {
        Query::start(self, Plan::new().distinct())
    }

    /// Starts a query capped at `n` rows when `Some`.
    fn take(self, n: impl Into<Option<usize>>) -> Query<Self, Self::Entity> {
        Query::start(self, Plan::new().take(n))
    }

    /// Starts a query skipping `n` rows when `Some`.
    fn skip(self, n: impl Into<Option<usize>>) -> Query<Self, Self::Entity> {
        Query::start(self, Plan::new().skip(n))
    }

    // --- Direct terminals on `LinqSource` (delegating to canonical `Query` terminals) ---

    /// Materializes all rows from this source.
    fn all(self) -> SourceAnswer<Self, AllOp<Self::Entity, WholeRow>>
    where
        (): Answer<Self, Question<Self::Entity, AllOp<Self::Entity, WholeRow>>>,
    {
        Query::start(self, Plan::new()).all()
    }

    /// Collects all rows from this source into `Dest`.
    fn collect<Dest>(self) -> SourceAnswer<Self, CollectOp<Self::Entity, Dest, WholeRow>>
    where
        (): Answer<Self, Question<Self::Entity, CollectOp<Self::Entity, Dest, WholeRow>>>,
    {
        Query::start(self, Plan::new()).collect()
    }

    /// Counts all rows in this source.
    fn count(self) -> SourceAnswer<Self, RowCount>
    where
        (): Answer<Self, Question<Self::Entity, RowCount>>,
    {
        Query::start(self, Plan::new()).count()
    }

    /// Tests whether this source contains at least one row.
    fn exists(self) -> SourceAnswer<Self, Exists>
    where
        (): Answer<Self, Question<Self::Entity, Exists>>,
    {
        Query::start(self, Plan::new()).exists()
    }

    /// Tests whether this source contains at least `n` rows.
    fn at_least(self, n: usize) -> SourceAnswer<Self, Cardinality>
    where
        (): Answer<Self, Question<Self::Entity, Cardinality>>,
    {
        Query::start(self, Plan::new()).at_least(n)
    }

    /// Tests whether this source contains exactly `n` rows.
    fn exactly(self, n: usize) -> SourceAnswer<Self, Cardinality>
    where
        (): Answer<Self, Question<Self::Entity, Cardinality>>,
    {
        Query::start(self, Plan::new()).exactly(n)
    }

    /// Looks up a single row matching the entity's declared `#[linqr(key)]`.
    fn find<K: KeyArg<<Self::Entity as HasKey>::Key>>(
        self,
        key: K,
    ) -> SourceAnswer<Self, FirstOp<Self::Entity, WholeRow>>
    where
        Self::Entity: HasKey,
        (): Answer<Self, Question<Self::Entity, FirstOp<Self::Entity, WholeRow>>>,
    {
        Query::start(self, Plan::new()).find(key)
    }

    /// Tests whether every row in this source satisfies `f`.
    fn every<R, F>(self, f: F) -> SourceAnswer<Self, NotExists>
    where
        R: IntoFilter<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> R,
        (): Answer<Self, Question<Self::Entity, NotExists>>,
    {
        Query::start(self, Plan::new()).every(f)
    }

    /// Tests whether no row in this source satisfies `f`.
    fn none<R, F>(self, f: F) -> SourceAnswer<Self, NotExists>
    where
        R: IntoFilter<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> R,
        (): Answer<Self, Question<Self::Entity, NotExists>>,
    {
        Query::start(self, Plan::new()).none(f)
    }

    /// Fetches the top `n` rows ordered descending by `f`.
    fn top<K, F>(self, n: usize, f: F) -> SourceAnswer<Self, AllOp<Self::Entity, WholeRow>>
    where
        K: IntoOrder<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> K,
        (): Answer<Self, Question<Self::Entity, AllOp<Self::Entity, WholeRow>>>,
    {
        Query::start(self, Plan::new()).top(n, f)
    }

    /// Fetches the bottom `n` rows ordered ascending by `f`.
    fn bottom<K, F>(self, n: usize, f: F) -> SourceAnswer<Self, AllOp<Self::Entity, WholeRow>>
    where
        K: IntoOrder<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> K,
        (): Answer<Self, Question<Self::Entity, AllOp<Self::Entity, WholeRow>>>,
    {
        Query::start(self, Plan::new()).bottom(n, f)
    }

    /// Computes the checked sum of the expression selected by `f`.
    fn sum<P, F>(self, f: F) -> SourceMeasure<Self, crate::group::TotalOf<P::Out>>
    where
        P: IntoSelect<Self::Entity>,
        P::Out: crate::group::Measure,
        <P::Out as crate::group::Measure>::Base: crate::group::Summable,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
        (): Answer<Self, Question<Self::Entity, Measures<crate::group::TotalOf<P::Out>>>>,
    {
        Query::start(self, Plan::new()).sum(f)
    }

    /// Computes the arithmetic mean of the expression selected by `f`.
    fn avg<P, F>(self, f: F) -> SourceMeasure<Self, Option<f64>>
    where
        P: IntoSelect<Self::Entity>,
        P::Out: crate::group::Measure,
        <P::Out as crate::group::Measure>::Base: crate::group::Summable,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
        (): Answer<Self, Question<Self::Entity, Measures<Option<f64>>>>,
    {
        Query::start(self, Plan::new()).avg(f)
    }

    /// Computes the minimum value of the expression selected by `f`.
    fn min<P, F>(self, f: F) -> SourceExtrema<Self, P>
    where
        P: IntoSelect<Self::Entity>,
        P::Out: crate::group::Measure,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
        (): Answer<
                Self,
                Question<Self::Entity, Measures<Option<<P::Out as crate::group::Measure>::Base>>>,
            >,
    {
        Query::start(self, Plan::new()).min(f)
    }

    /// Computes the maximum value of the expression selected by `f`.
    fn max<P, F>(self, f: F) -> SourceExtrema<Self, P>
    where
        P: IntoSelect<Self::Entity>,
        P::Out: crate::group::Measure,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
        (): Answer<
                Self,
                Question<Self::Entity, Measures<Option<<P::Out as crate::group::Measure>::Base>>>,
            >,
    {
        Query::start(self, Plan::new()).max(f)
    }

    /// Computes a composite global aggregate shape built by `build`.
    fn aggregate<Sh: crate::group::PortableGroupShape>(
        self,
        build: impl Fn(crate::group::Group<Self::Entity>) -> Sh,
    ) -> SourceMeasure<Self, Sh::Out>
    where
        (): Answer<Self, Question<Self::Entity, Measures<Sh::Out>>>,
    {
        Query::start(self, Plan::new()).aggregate(build)
    }

    /// Fetches a keyset-paginated page of up to `limit` rows strictly after `cursor`.
    fn seek_after(
        self,
        cursor: Option<&Cursor>,
        limit: usize,
    ) -> SourceAnswer<Self, SeekOp<Self::Entity>>
    where
        Self::Entity: FromRow,
        (): Answer<Self, Question<Self::Entity, SeekOp<Self::Entity>>>,
    {
        Query::start(self, Plan::new()).seek_after(cursor, limit)
    }

    /// Evaluates `policy` against every row in this source and returns violating rows with reasons.
    #[cfg(feature = "policy")]
    fn audit(
        self,
        policy: &crate::policy::Policy<Self::Entity>,
    ) -> SourceAnswer<Self, crate::policy::Policy<Self::Entity>>
    where
        (): Answer<Self, Question<Self::Entity, crate::policy::Policy<Self::Entity>>>,
    {
        Query::start(self, Plan::new()).audit(policy)
    }
}

type SourceAnswer<S, Op> = AnswerOf<S, Question<<S as LinqSource>::Entity, Op>>;
type SourceMeasure<S, Out> = SourceAnswer<S, Measures<Out>>;
type SourceExtrema<S, P> = SourceMeasure<
    S,
    Option<<<P as IntoSelect<<S as LinqSource>::Entity>>::Out as crate::group::Measure>::Base>,
>;

/// Source handles that can answer `.first()` directly.
///
/// Borrowed standard collections keep their own methods. For a vector,
/// `tickets.first()` gives an `Option<&Ticket>`. To ask for the first match,
/// use `tickets.query(|t| t.open).first()?` or `tickets.query(open.test()).first()?`.
/// Generic sources can use `source.ask(&T::plan().first())`.
#[diagnostic::on_unimplemented(
    message = "`.first()` on `{Self}` is reserved for the standard collection method or requires a query pipeline",
    note = "call `.query(...)` or `.plan().on(source)` first, or use `LinqSource::ask(&source, &Entity::plan().first())`"
)]
pub trait FirstRow: LinqSource {
    /// Return the first matching row, or `None` if there is no match.
    fn first(self) -> SourceAnswer<Self, FirstOp<Self::Entity, WholeRow>>
    where
        (): Answer<Self, Question<Self::Entity, FirstOp<Self::Entity, WholeRow>>>,
    {
        Query::start(self, Plan::new()).first()
    }
}

impl<S: LinqSource, O: Queryable, M, I: QueryInput<S>> Query<S, O, M, I> {
    /// Appends an ordered `Filter` stage. Takes an unadorned closure or `q!(|p| ..)`.
    pub fn query<R, F>(mut self, f: F) -> Self
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        self.plan = self.plan.filter_by(f);
        self
    }

    /// Appends a predicate, returning capture refusal before any terminal runs.
    pub fn try_query<R, F>(mut self, f: F) -> Result<Self, CaptureError>
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        self.plan = self.plan.filter_by(f).checked()?;
        Ok(self)
    }

    /// Appends the two-valued negation of `f` as an ordered filter stage.
    pub fn unless<R, F>(mut self, f: F) -> Self
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        self.plan = self.plan.exclude(f);
        self
    }

    /// Conditionally appends filter `f` when `cond` is `true`.
    pub fn when<R, F>(self, cond: bool, f: F) -> Self
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        if cond { self.query(f) } else { self }
    }

    /// Conditionally appends filter `f` with the unwrapped value when `opt` is `Some`.
    pub fn when_some<V, R, F>(self, opt: Option<V>, f: F) -> Self
    where
        V: Clone,
        R: IntoFilter<O>,
        F: Fn(&O::Proxy, V) -> R,
    {
        match opt {
            Some(v) => self.query(|p| f(p, v.clone())),
            None => self,
        }
    }

    /// See `Plan::order_by` for the ordering law.
    pub fn order_by<K, F>(self, f: F) -> Query<S, O, M::Staged, I>
    where
        M: StagedMode,
        K: IntoOrder<O>,
        F: Fn(&O::Proxy) -> K,
    {
        Query::from_input(self.source, self.plan.sort(f))
    }

    /// Appends a projection stage selecting the fields or tuple returned by `f`.
    pub fn select<P, F>(self, f: F) -> Query<S, P::Out, Projected, I>
    where
        P: IntoSelect<O>,
        F: Fn(&O::Proxy) -> P,
    {
        Query::from_input(self.source, self.plan.project(f))
    }

    /// Appends a deduplication stage removing duplicate output rows.
    pub fn distinct(self) -> Query<S, O, Projected, I> {
        Query::from_input(self.source, self.plan.deduplicate())
    }

    /// Appends a detached [`Plan`] written against the current output type `O`.
    pub fn then<N, Next: ComposeMode<M>>(
        self,
        spec: &Plan<O, N, Next>,
    ) -> Query<S, N, Next::Output, I> {
        Query::from_input(
            self.source,
            Plan::from_logical(self.plan.append_logical(spec)),
        )
    }
}

// ============================================================================
// Sources that run a plan themselves (`Executor` and `AsyncExecutor`)
// ============================================================================

/// How many rows a query is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fetch {
    /// Fetch all matching rows.
    All,
    /// Fetch at most the first matching row.
    First,
}

/// A boxed `'a` future that is `Send` across threads.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Synchronous execution contract for sources that run a finished plan themselves.
pub trait Executor: LinqSource {
    /// Error type returned by this executor.
    type Error: Display;

    /// Executes `plan` and decodes up to `fetch` rows as `Out`.
    fn exec_fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<Self::Entity>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, Self::Error>;

    /// Return the selected count up to `plan.count_limit()`, respecting earlier
    /// materialization boundaries and checked output expressions.
    fn exec_count(&self, plan: &LogicalPlan<Self::Entity>) -> Result<usize, Self::Error>;

    /// Executes a global aggregate `question` and decodes its single output row as `Out`.
    fn exec_aggregate<Out: FromRow>(
        &self,
        question: &Question<Self::Entity, Measures<Out>>,
    ) -> Result<Out, Self::Error>;

    #[doc(hidden)]
    fn fetch_reporting<Out: FromRow>(
        &self,
        plan: &LogicalPlan<Self::Entity>,
        fetch: Fetch,
        _: crate::monitor::InputCounter,
    ) -> Result<Vec<Out>, Self::Error> {
        self.exec_fetch(plan, fetch)
    }
    #[doc(hidden)]
    fn count_reporting(
        &self,
        plan: &LogicalPlan<Self::Entity>,
        _: crate::monitor::InputCounter,
    ) -> Result<usize, Self::Error> {
        self.exec_count(plan)
    }
    #[doc(hidden)]
    fn aggregate_reporting<Out: FromRow>(
        &self,
        question: &Question<Self::Entity, Measures<Out>>,
        _: crate::monitor::InputCounter,
    ) -> Result<Out, Self::Error> {
        self.exec_aggregate(question)
    }
}

/// Asynchronous execution contract for sources that resolve plans without blocking the caller's executor.
///
/// Fetched rows and aggregate results can cross threads after decoding.
/// This bound belongs to async delivery, leaving local entity types unconstrained.
/// Return movable future handles. If a computation needs a stable address,
/// pin it at the source (for example with `Pin<Box<F>>`). A ready answer
/// can use [`std::future::Ready`] inline, even for a `!Unpin` output.
pub trait AsyncExecutor: LinqSource {
    /// Error type returned by this async executor.
    type Error: Display;
    /// Future resolving a row fetch into `Vec<Out>`.
    type FetchFuture<Out: FromRow>: Future<Output = Result<Vec<Out>, Self::Error>> + Unpin;
    /// Future resolving a row count into `usize`.
    type CountFuture: Future<Output = Result<usize, Self::Error>> + Unpin;
    /// Future resolving a global aggregate into `Out`.
    type AggregateFuture<Out: FromRow>: Future<Output = Result<Out, Self::Error>> + Unpin;

    /// Starts an asynchronous row fetch for `plan` with the given `fetch` mode.
    fn fetch_async<Out: FromRow + Send>(
        self,
        plan: LogicalPlan<Self::Entity>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out>;

    /// Async equivalent of [`Executor::exec_count`]. A sequential adapter can
    /// consume [`LogicalPlan::into_count_input`] through its usual stage evaluator.
    fn count_async(self, plan: LogicalPlan<Self::Entity>) -> Self::CountFuture;

    /// Starts an asynchronous global aggregate evaluation for `question`.
    fn aggregate_async<Out: FromRow + Send>(
        self,
        question: Question<Self::Entity, Measures<Out>>,
    ) -> Self::AggregateFuture<Out>;

    #[doc(hidden)]
    fn fetch_reporting_async<Out: FromRow + Send>(
        self,
        plan: LogicalPlan<Self::Entity>,
        fetch: Fetch,
        _: crate::monitor::InputCounter,
    ) -> Self::FetchFuture<Out> {
        self.fetch_async(plan, fetch)
    }
    #[doc(hidden)]
    fn count_reporting_async(
        self,
        plan: LogicalPlan<Self::Entity>,
        _: crate::monitor::InputCounter,
    ) -> Self::CountFuture {
        self.count_async(plan)
    }
    #[doc(hidden)]
    fn aggregate_reporting_async<Out: FromRow + Send>(
        self,
        question: Question<Self::Entity, Measures<Out>>,
        _: crate::monitor::InputCounter,
    ) -> Self::AggregateFuture<Out> {
        self.aggregate_async(question)
    }
}

/// A container that rows can be collected into via `.collect::<Dest>()`.
#[diagnostic::on_unimplemented(
    message = "a query cannot be collected into `{Self}`",
    note = "collect into `Vec<_>`, `VecDeque<_>`, `HashSet<_>`, `BTreeSet<_>`, `HashMap<_, _>`, `BTreeMap<_, _>`, or `Groups<_, _>`; for an optional row call `.first()`"
)]
pub trait Collect<Out>: Sized {
    /// Constructs `Self` from the materialized vector of rows.
    fn from_vec(rows: Vec<Out>) -> Self;
}

impl<Out> Collect<Out> for Vec<Out> {
    fn from_vec(rows: Vec<Out>) -> Self {
        rows
    }
}

macro_rules! collect_all {
    ($(impl[$($g:tt)*] $out:ty => $dest:ty;)+) => {$(
        impl<$($g)*> Collect<$out> for $dest {
            fn from_vec(rows: Vec<$out>) -> Self {
                rows.into_iter().collect()
            }
        }
    )+};
}

collect_all! {
    impl[Out] Out => VecDeque<Out>;
    impl[Out: Eq + Hash, H: BuildHasher + Default] Out => HashSet<Out, H>;
    impl[Out: Ord] Out => BTreeSet<Out>;
    impl[K: Eq + Hash, V, H: BuildHasher + Default] (K, V) => HashMap<K, V, H>;
    impl[K: Ord, V] (K, V) => BTreeMap<K, V>;
}
