use super::*;
use super::futures::*;

// ============================================================================
// 2. adapters with synchronous execution synchronous implementations (`Executor`)
// ============================================================================

macro_rules! impl_executor_sync {
    ($family:ty) => {
        impl<S, Out, Mode, Mon> QuestionSync<S, Mon, $family> for AllOp<Out, Mode>
        where
            S: Executor<Family = $family>,
            Out: FromRow,
        {
            type Item = Out;
            type Output = Vec<Out>;
            type Error = S::Error;

            fn answer_sync(
                question: &Question<S::Entity, Self>,
                source: S,
                monitor: Mon,
            ) -> Result<(Vec<Out>, RunReport), S::Error>
            where
                Mon: Observe<Out>,
            {
                run_sync_rows(monitor, || source.exec_fetch(question.plan(), Fetch::All), Ok)
            }
        }

        impl<S, Out, Mode, Mon> QuestionSync<S, Mon, $family> for OneOp<Out, Mode>
        where
            S: Executor<Family = $family>,
            Out: FromRow,
        {
            type Item = Out;
            type Output = Option<Out>;
            type Error = S::Error;

            fn answer_sync(
                question: &Question<S::Entity, Self>,
                source: S,
                monitor: Mon,
            ) -> Result<(Option<Out>, RunReport), S::Error>
            where
                Mon: Observe<Out>,
            {
                run_sync_rows(
                    monitor,
                    || source.exec_fetch(question.plan(), Fetch::First),
                    |rows| Ok(rows.into_iter().next()),
                )
            }
        }

        impl<S, Out, Dest, Mode, Mon> QuestionSync<S, Mon, $family> for CollectOp<Out, Dest, Mode>
        where
            S: Executor<Family = $family>,
            Out: FromRow,
            Dest: Collect<Out>,
        {
            type Item = Out;
            type Output = Dest;
            type Error = S::Error;

            fn answer_sync(
                question: &Question<S::Entity, Self>,
                source: S,
                monitor: Mon,
            ) -> Result<(Dest, RunReport), S::Error>
            where
                Mon: Observe<Out>,
            {
                run_sync_rows(
                    monitor,
                    || source.exec_fetch(question.plan(), Dest::FETCH),
                    |rows| Ok(Dest::from_vec(rows)),
                )
            }
        }

        impl<S, Mon, C: CountAnswer> QuestionSync<S, Mon, $family> for C
        where
            S: Executor<Family = $family>,
        {
            type Item = C::Value;
            type Output = C::Value;
            type Error = S::Error;

            fn answer_sync(
                question: &Question<S::Entity, Self>,
                source: S,
                monitor: Mon,
            ) -> Result<(C::Value, RunReport), S::Error>
            where
                Mon: Observe<C::Value>,
            {
                run_sync_scalar(monitor, || {
                    source
                        .exec_count(question.plan())
                        .map(|n| question.terminal().finish(n))
                })
            }
        }

        impl<S, Out, Mon> QuestionSync<S, Mon, $family> for Measures<Out>
        where
            S: Executor<Family = $family>,
            Out: FromRow,
        {
            type Item = Out;
            type Output = Out;
            type Error = S::Error;

            fn answer_sync(
                question: &Question<S::Entity, Self>,
                source: S,
                monitor: Mon,
            ) -> Result<(Out, RunReport), S::Error>
            where
                Mon: Observe<Out>,
            {
                run_sync_scalar(monitor, || source.exec_aggregate(question))
            }
        }

        impl<S, Out, Mon> QuestionSync<S, Mon, $family> for SeekOp<Out>
        where
            S: Executor<Family = $family>,
            Out: FromRow,
            S::Error: From<EvalError>,
        {
            type Item = SeekPage<Out>;
            type Output = SeekPage<Out>;
            type Error = SeekError<S::Error>;

            fn answer_sync(
                question: &Question<S::Entity, Self>,
                source: S,
                monitor: Mon,
            ) -> Result<(SeekPage<Out>, RunReport), SeekError<S::Error>>
            where
                Mon: Observe<SeekPage<Out>>,
            {
                run_sync_scalar(monitor, || {
                    let layout = question.layout()
                        .map_err(|e| e.map_source(S::Error::from))?;
                    let rows: Vec<ScalarRow> = source
                        .exec_fetch(question.plan(), Fetch::All)
                        .map_err(SeekError::Source)?;
                    layout
                        .finish(rows.into_iter().map(ScalarRow::into_vec))
                        .map_err(|e| SeekError::Source(S::Error::from(EvalError::Decode(e))))
                })
            }
        }

        #[cfg(feature = "policy")]
        impl<S, Mon> QuestionSync<S, Mon, $family> for AuditOp<S::Entity>
        where
            S: Executor<Family = $family>,
            S::Entity: FromRow,
        {
            type Item = (S::Entity, Vec<crate::policy::Violation>);
            type Output = Vec<(S::Entity, Vec<crate::policy::Violation>)>;
            type Error = S::Error;

            fn answer_sync(
                question: &Question<S::Entity, Self>,
                source: S,
                monitor: Mon,
            ) -> Result<(Self::Output, RunReport), S::Error>
            where
                Mon: Observe<Self::Item>,
            {
                let policy = &question.terminal().policy;
                run_sync_rows(
                    monitor,
                    || {
                        let rows: Vec<S::Entity> = source.exec_fetch(question.plan(), Fetch::All)?;
                        Ok(rows
                            .into_iter()
                            .map(|row| {
                                let violations = policy.explain(&row);
                                (row, violations)
                            })
                            .collect())
                    },
                    Ok,
                )
            }
        }
    };
}

impl_executor_sync!(SyncAdapter);
impl_executor_sync!(AsyncAdapter);

impl<S, Mon, Op, F: Ready, Q> QuestionAsync<S, Mon, F, Q> for Op
where
    S: LinqSource<Family = F>,
    Q: Binding<Entity = S::Entity, Op = Op>,
    Op: QuestionSync<S, Mon, F>,
    Mon: Observe<Op::Item>,
{
    type Item = Op::Item;
    type Output = Op::Output;
    type Error = Op::Error;
    type Fut = std::future::Ready<Result<(Op::Output, RunReport), Op::Error>>;

    fn answer_async(binding: Q, source: S, monitor: Mon) -> Self::Fut {
        std::future::ready(binding.exec_sync(source, monitor))
    }
}

// ============================================================================
// 3. native asynchronous implementations (`AsyncExecutor`)
// ============================================================================

/// Decode a bounded count without another provider-specific future.
pub struct FinishCount<F, C>(F, C);

impl<F: Unpin, C> Unpin for FinishCount<F, C> {}

impl<F, C: CountAnswer, E> Future for FinishCount<F, C>
where
    F: Future<Output = Result<usize, E>> + Unpin,
{
    type Output = Result<C::Value, E>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Self(fut, answer) = self.get_mut();
        Pin::new(fut).poll(cx).map_ok(|n| answer.finish(n))
    }
}

/// Maps an async `Vec<ScalarRow>` future into `SeekPage<Out>` without heap boxing.
pub struct FinishSeekFuture<Fut, Out, Err> {
    fut: Fut,
    layout: SeekLayout,
    _types: PhantomData<fn() -> (Out, Err)>,
}

impl<Fut, Out, Err> Future for FinishSeekFuture<Fut, Out, Err>
where
    Out: FromRow,
    Err: From<EvalError>,
    Fut: Future<Output = Result<Vec<ScalarRow>, Err>> + Unpin,
{
    type Output = Result<SeekPage<Out>, SeekError<Err>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Self { fut, layout, .. } = self.get_mut();
        Pin::new(fut).poll(cx).map(|result| {
            let rows = result.map_err(SeekError::Source)?;
            layout
                .finish(rows.into_iter().map(ScalarRow::into_vec))
                .map_err(|e| SeekError::Source(Err::from(EvalError::Decode(e))))
        })
    }
}

#[cfg(feature = "policy")]
pub struct ExplainAuditFuture<Fut, T: Queryable> {
    fut: Fut,
    policy: Option<crate::policy::Policy<T>>,
}

#[cfg(feature = "policy")]
impl<Fut, T, Err> Future for ExplainAuditFuture<Fut, T>
where
    T: Queryable,
    Fut: Future<Output = Result<Vec<T>, Err>> + Unpin,
{
    type Output = Result<Vec<(T, Vec<crate::policy::Violation>)>, Err>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match Pin::new(&mut this.fut).poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => {
                this.policy = None;
                Poll::Ready(Err(err))
            }
            Poll::Ready(Ok(rows)) => {
                let policy = this
                    .policy
                    .take()
                    .expect("ExplainAuditFuture polled after completion");
                let explained = rows
                    .into_iter()
                    .map(|row| {
                        let violations = policy.explain(&row);
                        (row, violations)
                    })
                    .collect();
                Poll::Ready(Ok(explained))
            }
        }
    }
}

impl<S, Out, Mode, Mon, Q> QuestionAsync<S, Mon, AsyncAdapter, Q> for AllOp<Out, Mode>
where
    S: AsyncExecutor<Family = AsyncAdapter>,
    Q: Binding<Entity = S::Entity, Op = Self>,
    Out: FromRow,
    Mon: Observe<Out>,
{
    type Item = Out;
    type Output = Vec<Out>;
    type Error = S::Error;
    type Fut = ObserveRowsFuture<
        S::FetchFuture<Out>,
        Out,
        Vec<Out>,
        Mon,
        fn(Vec<Out>) -> Result<Vec<Out>, S::Error>,
    >;

    fn answer_async(binding: Q, source: S, monitor: Mon) -> Self::Fut {
        let (plan, _op) = binding.detach().into_parts();
        let start = Instant::now();
        ObserveRowsFuture::new(
            source.fetch_async::<Out>(plan, Fetch::All),
            monitor,
            start,
            RunFacts::unknown(),
            Ok,
        )
    }
}

impl<S, Out, Mode, Mon, Q> QuestionAsync<S, Mon, AsyncAdapter, Q> for OneOp<Out, Mode>
where
    S: AsyncExecutor<Family = AsyncAdapter>,
    Q: Binding<Entity = S::Entity, Op = Self>,
    Out: FromRow,
    Mon: Observe<Out>,
{
    type Item = Out;
    type Output = Option<Out>;
    type Error = S::Error;
    type Fut = ObserveRowsFuture<
        S::FetchFuture<Out>,
        Out,
        Option<Out>,
        Mon,
        fn(Vec<Out>) -> Result<Option<Out>, S::Error>,
    >;

    fn answer_async(binding: Q, source: S, monitor: Mon) -> Self::Fut {
        let (plan, _op) = binding.detach().into_parts();
        let start = Instant::now();
        ObserveRowsFuture::new(
            source.fetch_async::<Out>(plan, Fetch::First),
            monitor,
            start,
            RunFacts::unknown(),
            |rows| Ok(rows.into_iter().next()),
        )
    }
}

impl<S, Out, Dest, Mode, Mon, Q> QuestionAsync<S, Mon, AsyncAdapter, Q>
    for CollectOp<Out, Dest, Mode>
where
    S: AsyncExecutor<Family = AsyncAdapter>,
    Q: Binding<Entity = S::Entity, Op = Self>,
    Out: FromRow,
    Dest: Collect<Out>,
    Mon: Observe<Out>,
{
    type Item = Out;
    type Output = Dest;
    type Error = S::Error;
    type Fut = ObserveRowsFuture<
        S::FetchFuture<Out>,
        Out,
        Dest,
        Mon,
        fn(Vec<Out>) -> Result<Dest, S::Error>,
    >;

    fn answer_async(binding: Q, source: S, monitor: Mon) -> Self::Fut {
        let (plan, _op) = binding.detach().into_parts();
        let start = Instant::now();
        ObserveRowsFuture::new(
            source.fetch_async::<Out>(plan, Dest::FETCH),
            monitor,
            start,
            RunFacts::unknown(),
            |rows| Ok(Dest::from_vec(rows)),
        )
    }
}

impl<S, Mon, Q, C: CountAnswer> QuestionAsync<S, Mon, AsyncAdapter, Q> for C
where
    S: AsyncExecutor<Family = AsyncAdapter>,
    Q: Binding<Entity = S::Entity, Op = Self>,
    Mon: Observe<C::Value>,
{
    type Item = C::Value;
    type Output = C::Value;
    type Error = S::Error;
    type Fut = ObserveScalarFuture<FinishCount<S::CountFuture, C>, C::Value, Mon>;

    fn answer_async(binding: Q, source: S, monitor: Mon) -> Self::Fut {
        let (plan, answer) = binding.detach().into_parts();
        let start = Instant::now();
        ObserveScalarFuture::new(
            FinishCount(source.count_async(plan), answer),
            monitor,
            start,
            RunFacts::output(1),
        )
    }
}

impl<S, Out, Mon, Q> QuestionAsync<S, Mon, AsyncAdapter, Q> for Measures<Out>
where
    S: AsyncExecutor<Family = AsyncAdapter>,
    Q: Binding<Entity = S::Entity, Op = Self>,
    Out: FromRow,
    Mon: Observe<Out>,
{
    type Item = Out;
    type Output = Out;
    type Error = S::Error;
    type Fut = ObserveScalarFuture<S::AggregateFuture<Out>, Out, Mon>;

    fn answer_async(binding: Q, source: S, monitor: Mon) -> Self::Fut {
        let question = binding.detach();
        let start = Instant::now();
        ObserveScalarFuture::new(
            source.aggregate_async(question),
            monitor,
            start,
            RunFacts::output(1),
        )
    }
}

impl<S, Out, Mon, Q> QuestionAsync<S, Mon, AsyncAdapter, Q> for SeekOp<Out>
where
    S: AsyncExecutor<Family = AsyncAdapter>,
    Q: Binding<Entity = S::Entity, Op = Self>,
    Out: FromRow,
    S::Error: From<EvalError>,
    Mon: Observe<SeekPage<Out>>,
{
    type Item = SeekPage<Out>;
    type Output = SeekPage<Out>;
    type Error = SeekError<S::Error>;
    type Fut = PrecheckedFuture<
        ObserveScalarFuture<
            FinishSeekFuture<S::FetchFuture<ScalarRow>, Out, S::Error>,
            SeekPage<Out>,
            Mon,
        >,
        SeekError<S::Error>,
    >;

    fn answer_async(binding: Q, source: S, monitor: Mon) -> Self::Fut {
        let start = Instant::now();
        let layout = match binding.question().layout().map_err(|e| e.map_source(S::Error::from)) {
            Ok(layout) => layout,
            Err(err) => {
                if Mon::ACTIVE {
                    ActiveRun::begin(monitor, start, RunFacts::output(1)).fail(&err);
                }
                return PrecheckedFuture::Failed(Some(err));
            }
        };
        let (plan, _) = binding.detach().into_parts();
        let inner = FinishSeekFuture {
            fut: source.fetch_async::<ScalarRow>(plan, Fetch::All),
            layout,
            _types: PhantomData,
        };
        PrecheckedFuture::Running(
            ObserveScalarFuture::new(inner, monitor, start, RunFacts::output(1)),
            std::convert::identity,
        )
    }
}

#[cfg(feature = "policy")]
impl<S, Mon, Q> QuestionAsync<S, Mon, AsyncAdapter, Q> for AuditOp<S::Entity>
where
    S: AsyncExecutor<Family = AsyncAdapter>,
    Q: Binding<Entity = S::Entity, Op = Self>,
    S::Entity: FromRow,
    Mon: Observe<(S::Entity, Vec<crate::policy::Violation>)>,
{
    type Item = (S::Entity, Vec<crate::policy::Violation>);
    type Output = Vec<(S::Entity, Vec<crate::policy::Violation>)>;
    type Error = S::Error;
    type Fut = ObserveRowsFuture<
        ExplainAuditFuture<S::FetchFuture<S::Entity>, S::Entity>,
        (S::Entity, Vec<crate::policy::Violation>),
        Vec<(S::Entity, Vec<crate::policy::Violation>)>,
        Mon,
        fn(
            Vec<(S::Entity, Vec<crate::policy::Violation>)>,
        ) -> Result<Vec<(S::Entity, Vec<crate::policy::Violation>)>, S::Error>,
    >;

    fn answer_async(binding: Q, source: S, monitor: Mon) -> Self::Fut {
        let (plan, _op) = binding.detach().into_parts();
        let start = Instant::now();
        let policy = _op.policy;
        let fut = ExplainAuditFuture {
            fut: source.fetch_async::<S::Entity>(plan, Fetch::All),
            policy: Some(policy),
        };
        ObserveRowsFuture::new(fut, monitor, start, RunFacts::unknown(), Ok)
    }
}

