use super::*;
use linqr::monitor::InputCounter;

// ============================================================================
// Shared lowering & execution kernel
// ============================================================================

pub(super) struct PreparedRequest<D> {
    driver: D,
    template: PhysicalTemplate,
    params: Vec<Scalar>,
    relations: Vec<String>,
    exact_output_total: bool,
}

impl<D> PreparedRequest<D> {
    fn dispatch<R>(self, run: impl FnOnce(D, PhysicalRequest<'_>) -> R) -> R {
        run(
            self.driver,
            PhysicalRequest {
                template: self.template,
                params: self.params,
                relations: &self.relations,
                exact_output_total: self.exact_output_total,
            },
        )
    }

    fn fetch_sync<Out: FromRow>(self) -> Result<Vec<Out>, StorageError>
    where
        D: SyncDriver,
    {
        self.dispatch(|d, req| d.query_decoded_sync::<Out>(req))
    }

    fn count_sync(self) -> Result<usize, StorageError>
    where
        D: SyncDriver,
    {
        if matches!(self.template.demand, TerminalDemand::Exists) {
            self.dispatch(|d, req| d.query_exists_sync(req))
                .map(usize::from)
        } else {
            self.dispatch(|d, req| d.query_count_sync(req))
        }
    }

    fn aggregate_sync<Out: FromRow>(self) -> Result<Out, StorageError>
    where
        D: SyncDriver,
    {
        aggregate_row(self.fetch_sync()?)
    }

    fn fetch_async<'d, Out: FromRow + Send>(
        res: Result<Self, StorageError>,
    ) -> BoxFuture<'d, Result<Vec<Out>, StorageError>>
    where
        D: AsyncDriver<'d> + 'd,
    {
        match res {
            Ok(req) => req.driver.query_decoded_async::<Out>(
                req.template,
                req.params,
                req.relations,
                req.exact_output_total,
            ),
            Err(err) => Box::pin(async move { Err(err) }),
        }
    }

    fn count_async<'d>(
        res: Result<Self, StorageError>,
    ) -> BoxFuture<'d, Result<usize, StorageError>>
    where
        D: AsyncDriver<'d>,
    {
        match res {
            Ok(req) if matches!(req.template.demand, TerminalDemand::Exists) => {
                let fut = req
                    .driver
                    .query_exists_async(req.template, req.params, req.relations);
                Box::pin(async move { fut.await.map(usize::from) })
            }
            Ok(req) => req
                .driver
                .query_count_async(req.template, req.params, req.relations),
            Err(err) => Box::pin(ready(Err(err))),
        }
    }

    fn aggregate_async<'d, Out: FromRow + Send>(
        res: Result<Self, StorageError>,
    ) -> BoxFuture<'d, Result<Out, StorageError>>
    where
        D: AsyncDriver<'d> + 'd,
    {
        match res {
            Ok(req) => {
                let fut = req.driver.query_decoded_async::<Out>(
                    req.template,
                    req.params,
                    req.relations,
                    req.exact_output_total,
                );
                Box::pin(async move { aggregate_row(fut.await?) })
            }
            Err(err) => Box::pin(async move { Err(err) }),
        }
    }

    fn open_async<'d, 'c, F, Out: FromRow>(
        res: Result<Self, StorageError>,
    ) -> OpenDecodedFuture<D::OpenRowFuture<'c>, Out>
    where
        D: DriverBase<Family = F> + FamilyRowDriver<'d, F> + 'c,
    {
        match res {
            Ok(req) => OpenDecodedFuture::Opening {
                fut: req.driver.open_row_cursor_async(
                    req.template,
                    req.params,
                    req.relations,
                    req.exact_output_total,
                ),
                _out: PhantomData,
            },
            Err(err) => OpenDecodedFuture::Failed(Some(err)),
        }
    }

    fn explain_with(res: Result<Self, StorageError>, description: String) -> D::Explanation
    where
        D: DriverBase,
    {
        match res {
            Ok(req) => req.dispatch(|d, req| d.explain_request(req, description)),
            Err(err) => D::explain_error(err),
        }
    }
}

// Input types describe only the part of lowering that depends on topology.
// A bounded count and a request for progress mean the same thing for every input.
pub(super) trait Input<D: DriverBase, T: Queryable>: Clone {
    fn lower(
        &self,
        plan: &LogicalPlan<T>,
        fetch: Fetch,
    ) -> Result<(D, PhysicalTemplate, Vec<Scalar>, Vec<String>), StorageError>;

    fn prepare_request(
        &self,
        plan: &LogicalPlan<T>,
        fetch: Fetch,
        exact_output_total: bool,
    ) -> Result<PreparedRequest<D>, StorageError> {
        let (driver, template, params, relations) = self.lower(plan, fetch)?;
        Ok(PreparedRequest {
            driver,
            template,
            params,
            relations,
            exact_output_total,
        })
    }
}

impl<D: DriverBase> StoreJoin<'_, D> {
    fn with_plan<T: Queryable>(mut self, plan: &LogicalPlan<T>) -> Self {
        let relation = Arc::make_mut(&mut self.relation);
        if plan.cursor_requires_entity_key() {
            relation.meta_mut().seek = Some(seek_key(relation));
        }
        relation.push_plan(plan);
        self
    }

    fn bind_inputs(&self, bindings: Vec<Binding>) -> Result<(D, Vec<String>), StorageError> {
        let mut driver = self.driver.clone();
        let names = bindings
            .into_iter()
            .enumerate()
            .map(|(slot, binding)| {
                if let Some(key) = binding.seek {
                    driver.require_unique_key(slot, key.map_err(StorageError::unsupported)?)?;
                }
                Ok(binding.name)
            })
            .collect::<Result<_, StorageError>>()?;
        Ok((driver, names))
    }
}

fn seek_key(relation: &StorageRelation<Binding>) -> Result<&'static Schema, &'static str> {
    relation
        .has_unique_keys()
        .then_some(relation.schema())
        .ok_or("seek_after requires a source with unique entity keys")
}

impl<D: DriverBase, T: Queryable> Input<D, T> for StoreJoin<'_, D> {
    fn lower(
        &self,
        plan: &LogicalPlan<T>,
        fetch: Fetch,
    ) -> Result<(D, PhysicalTemplate, Vec<Scalar>, Vec<String>), StorageError> {
        if self.cross_database {
            return Err(D::cross_database_error());
        }
        let (template, params, mut bindings) =
            lower_dataset(&self.relation, plan, fetch, D::ASSUME_UNIQUE_KEYS)?;
        if plan.cursor_requires_entity_key() {
            bindings[0].seek = Some(seek_key(&self.relation));
        }
        let (driver, names) = self.bind_inputs(bindings)?;
        Ok((driver, template, params, names))
    }
}

impl<D: DriverBase, T: Queryable> Input<D, T> for JoinTree<StoreJoin<'_, D>> {
    fn lower(
        &self,
        plan: &LogicalPlan<T>,
        fetch: Fetch,
    ) -> Result<(D, PhysicalTemplate, Vec<Scalar>, Vec<String>), StorageError> {
        let (first, template, params, bindings) = lower_join(
            self,
            plan,
            fetch,
            D::ASSUME_UNIQUE_KEYS,
            |leaf| &leaf.relation,
            |a, b| {
                (!a.cross_database && !b.cross_database && a.driver.same_database(&b.driver))
                    .then_some(())
                    .ok_or_else(D::cross_database_error)
            },
        )?;
        if first.cross_database {
            return Err(D::cross_database_error());
        }
        let (driver, names) = first.bind_inputs(bindings)?;
        Ok((driver, template, params, names))
    }
}

impl<D: DriverBase, T: Queryable, A: DerivedAccess, I: Input<D, T>> LinqSource
    for Dataset<'_, D, T, A, I>
{
    type Entity = T;
    type Family = D::Family;
    const COUNTS_INPUT: bool = D::COUNTS_INPUT;
}

impl<D, T, A, I> linqr::FirstRow for Dataset<'_, D, T, A, I> where Self: LinqSource {}

impl<D: DriverBase, T: Queryable, A, I: Input<D, T>> LinqSource for &Dataset<'_, D, T, A, I> {
    type Entity = T;
    type Family = D::Family;
    const COUNTS_INPUT: bool = D::COUNTS_INPUT;
}

impl<D, T, A, I> linqr::FirstRow for &Dataset<'_, D, T, A, I> where Self: LinqSource {}

impl<'a, D: DriverBase, T: Queryable, A: DerivedAccess> JoinSource for Dataset<'a, D, T, A> {
    type Backend = StoreJoin<'a, D>;

    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        self.input.with_plan(&plan)
    }
}

impl<'a, D: DriverBase, T: Queryable, A> JoinSource for &Dataset<'a, D, T, A> {
    type Backend = StoreJoin<'a, D>;

    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        self.input.clone().with_plan(&plan)
    }
}

impl<'a, D: DriverBase, T: Queryable, A: DerivedAccess> JoinStart for Dataset<'a, D, T, A> {}
impl<'a, D: DriverBase, T: Queryable, A> JoinStart for &Dataset<'a, D, T, A> {}

impl<D: DriverBase> PreparedRequest<D> {
    fn reporting(mut self, input: InputCounter) -> Self {
        self.driver.track_input(input);
        self
    }
}

// Direct and monitored terminals share preparation. Each run attaches its
// own observer to the driver clone, never to the dataset or a saved plan.
macro_rules! dataset_executors {
    ([$($access:tt)*] $($borrow:tt)*) => {
        impl<D: SyncDriver, T: Queryable, A: $($access)*, I: Input<D, T>> Executor for $($borrow)* Dataset<'_, D, T, A, I> {
            type Error = StorageError;
            fn exec_fetch<Out: FromRow>(&self, plan: &LogicalPlan<T>, fetch: Fetch) -> Result<Vec<Out>, Self::Error> {
                self.fetch_reporting(plan, fetch, InputCounter::default())
            }
            fn exec_count(&self, plan: &LogicalPlan<T>) -> Result<usize, Self::Error> {
                self.count_reporting(plan, InputCounter::default())
            }
            fn exec_aggregate<Out: FromRow>(&self, question: &Question<T, Measures<Out>>) -> Result<Out, Self::Error> {
                self.aggregate_reporting(question, InputCounter::default())
            }
            fn fetch_reporting<Out: FromRow>(&self, plan: &LogicalPlan<T>, fetch: Fetch, input: InputCounter) -> Result<Vec<Out>, Self::Error> {
                self.input.prepare_request(plan, fetch, false)?.reporting(input).fetch_sync()
            }
            fn count_reporting(&self, plan: &LogicalPlan<T>, input: InputCounter) -> Result<usize, Self::Error> {
                self.input.prepare_request(plan, Fetch::All, false)?.reporting(input).count_sync()
            }
            fn aggregate_reporting<Out: FromRow>(&self, question: &Question<T, Measures<Out>>, input: InputCounter) -> Result<Out, Self::Error> {
                self.input.prepare_request(question.plan(), Fetch::All, false)?.reporting(input).aggregate_sync()
            }
        }

        impl<'d, D: AsyncDriver<'d> + 'd, T: Queryable, A: $($access)*, I: Input<D, T>> AsyncExecutor for $($borrow)* Dataset<'d, D, T, A, I> {
            type Error = StorageError;
            type FetchFuture<Out: FromRow> = BoxFuture<'d, Result<Vec<Out>, StorageError>>;
            type CountFuture = BoxFuture<'d, Result<usize, StorageError>>;
            type AggregateFuture<Out: FromRow> = BoxFuture<'d, Result<Out, StorageError>>;
            fn fetch_async<Out: FromRow + Send>(self, plan: LogicalPlan<T>, fetch: Fetch) -> Self::FetchFuture<Out> {
                self.fetch_reporting_async(plan, fetch, InputCounter::default())
            }
            fn count_async(self, plan: LogicalPlan<T>) -> Self::CountFuture {
                self.count_reporting_async(plan, InputCounter::default())
            }
            fn aggregate_async<Out: FromRow + Send>(self, question: Question<T, Measures<Out>>) -> Self::AggregateFuture<Out> {
                self.aggregate_reporting_async(question, InputCounter::default())
            }
            fn fetch_reporting_async<Out: FromRow + Send>(self, plan: LogicalPlan<T>, fetch: Fetch, input: InputCounter) -> Self::FetchFuture<Out> {
                PreparedRequest::fetch_async(self.input.prepare_request(&plan, fetch, false).map(|req| req.reporting(input)))
            }
            fn count_reporting_async(self, plan: LogicalPlan<T>, input: InputCounter) -> Self::CountFuture {
                PreparedRequest::count_async(self.input.prepare_request(&plan, Fetch::All, false).map(|req| req.reporting(input)))
            }
            fn aggregate_reporting_async<Out: FromRow + Send>(self, question: Question<T, Measures<Out>>, input: InputCounter) -> Self::AggregateFuture<Out> {
                PreparedRequest::aggregate_async(self.input.prepare_request(question.plan(), Fetch::All, false).map(|req| req.reporting(input)))
            }
        }
    }
}
dataset_executors!([DerivedAccess]);
dataset_executors!([Sized] &);

// Both receiver forms prepare directly from a borrow. A cursor on &dataset
// must not clone the input tree just to dispatch an owned physical request.
macro_rules! dataset_readers {
    ([$($access:tt)*] $($borrow:tt)*) => {
        impl<'d, D, F, T, Out, Mode, A: $($access)*, I: Input<D, T>> RowSource<Out, Mode> for $($borrow)* Dataset<'d, D, T, A, I>
        where
            D: DriverBase<Family = F> + FamilyRowDriver<'d, F>,
            T: Queryable,
            Out: FromRow,
        {
            type Item = Out;
            type Error = StorageError;
            type Cursor<'c>
                = DecodedCursor<D::RowCursor<'c>, Out>
            where
                Self: 'c,
                Out: 'c,
                Mode: 'c;
            type OpenFuture<'c>
                = OpenDecodedFuture<D::OpenRowFuture<'c>, Out>
            where
                Self: 'c,
                Out: 'c,
                Mode: 'c;

            fn open_rows<'c>(
                self,
                plan: Plan<Self::Entity, Out, Mode>,
                exact_output_total: bool,
            ) -> Self::OpenFuture<'c>
            where
                Self: 'c,
                Out: 'c,
                Mode: 'c,
            {
                PreparedRequest::open_async(self.input.prepare_request(
                    &plan,
                    Fetch::All,
                    exact_output_total,
                ))
            }
        }

        impl<'d, D, T, Out, Mode, A: $($access)*, I: Input<D, T>> SyncRowSource<Out, Mode> for $($borrow)* Dataset<'d, D, T, A, I>
        where
            D: SyncDriver,
            T: Queryable,
            Out: FromRow,
        {
            fn open_rows_sync<'c>(
                self,
                plan: Plan<Self::Entity, Out, Mode>,
                exact_output_total: bool,
            ) -> Result<(RunFacts, Self::Cursor<'c>), Self::Error>
            where
                Self: 'c,
                Out: 'c,
                Mode: 'c,
            {
                let request = self.input.prepare_request(&plan, Fetch::All, exact_output_total)?;
                let (facts, cursor) = request.dispatch(|d, req| d.open_cursor_sync(req))?;
                Ok((facts, DecodedCursor { inner: ReadyCursor(cursor), _out: PhantomData }))
            }

            fn next_row_sync<'c>(
                cursor: &mut Self::Cursor<'c>,
            ) -> Result<Option<Self::Item>, Self::Error>
            where
                Self: 'c,
                Out: 'c,
                Mode: 'c,
            {
                SyncCursor::next_item(&mut cursor.inner)?
                    .map(decode_row::<Out>)
                    .transpose()
            }
        }

        impl<D: DriverBase, T: Queryable, A: $($access)*, I: Input<D, T>> ExplainSource for $($borrow)* Dataset<'_, D, T, A, I> {
            type Explanation = D::Explanation;

            fn explain_error(error: linqr::question::PreparationError) -> Self::Explanation {
                D::explain_error(StorageError::unsupported(error))
            }

            fn explain_plan(
                self,
                plan: LogicalPlan<Self::Entity>,
                fetch: Fetch,
                description: String,
            ) -> Self::Explanation {
                PreparedRequest::explain_with(
                    self.input.prepare_request(&plan, fetch, false),
                    description,
                )
            }
        }
    };
}
dataset_readers!([DerivedAccess]);
dataset_readers!([Sized] &);
