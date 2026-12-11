use super::{
    arr, compile_cached_mongo, d, decode_out, engine, lit, Cx, MongoArtifact, MongoCompiler,
    MongoEntity, MongoRefusal, Tpl,
};
use linqr::group::{SumSource, SumTotal, SummarySource};
use linqr::paging::{AsyncPager, AsyncRows, OpenRows, PagingSource};
use linqr::query::IntoFilter;
use linqr::watch::{Progress, RunFacts, WatchSource, Watcher};
use linqr::{LinqSource, Plan};
use linqr_storage::ExprId;
use linqr_storage::{
    lower_bounded_count, lower_to_physical, ArtifactCache, AsyncExecutor, BoxFuture, Fetch,
    FromRow, LogicalPlan, PhysicalTemplate, PlanCompiler, ProjectionShape, Scalar, SortSpec,
    StorageError, TerminalDemand, Terminals, TryMapFuture,
};
use mongodb::bson::{Bson, Document};
use std::future::Future;
use std::marker::PhantomData;
use std::num::NonZeroU32;
use std::pin::Pin;

const ROW: &str = "row";
const TOTAL: &str = "total";

struct CountedMongoCompiler;

impl PlanCompiler for CountedMongoCompiler {
    type Artifact = MongoArtifact;
    type Refusal = MongoRefusal;

    fn compile(tpl: &PhysicalTemplate) -> Result<Self::Artifact, Self::Refusal> {
        MongoCompiler::compile_with_output_total(tpl, true)
    }
}

static COUNTED_CACHE: ArtifactCache<MongoArtifact> = ArtifactCache::new();

pub(super) fn counted_projection(
    cx: &Cx<'_>,
    shape: &ProjectionShape,
    order: &[SortSpec],
    out: &mut Vec<Tpl>,
) -> Option<usize> {
    let (row, projected) = match shape {
        ProjectionShape::AllEntityColumns => (
            d([(
                "$unsetField",
                d([("field", lit("_id")), ("input", lit("$$ROOT"))]),
            )]),
            None,
        ),
        ProjectionShape::Exprs(es) => (Tpl::Doc(cx.projected_fields(es).collect()), Some(es.len())),
    };
    // Retain the established sort keys beside the payload. The window stage does not promise to
    // preserve order, so explicitly restore it, including the usual `_id` tie breaker.
    let (keys, ordering) = cx.sort_fields(order, true);
    let mut envelope = vec![(ROW.to_owned(), row), ("_id".to_owned(), lit("$_id"))];
    envelope.extend(keys);
    out.push(d([("$replaceWith", Tpl::Doc(envelope))]));
    let window = d([("documents", arr([lit("unbounded"), lit("unbounded")]))]);
    let total = d([("$count", d([])), ("window", window)]);
    out.push(d([(
        "$setWindowFields",
        d([("output", d([(TOTAL, total)]))]),
    )]));
    out.push(d([("$sort", Tpl::Doc(ordering))]));
    out.push(d([(
        "$project",
        d([("_id", lit(0)), (ROW, lit(1)), (TOTAL, lit(1))]),
    )]));
    projected
}

/// A reusable watched-query source over a native asynchronous MongoDB collection.
pub struct AsyncMongoCollection<T> {
    coll: mongodb::Collection<Document>,
    entity: PhantomData<fn() -> T>,
    exact_output_total: bool,
    batch_size: Option<NonZeroU32>,
}

impl<T> Clone for AsyncMongoCollection<T> {
    fn clone(&self) -> Self {
        Self {
            coll: self.coll.clone(),
            entity: PhantomData,
            exact_output_total: self.exact_output_total,
            batch_size: self.batch_size,
        }
    }
}

impl<T: MongoEntity> AsyncMongoCollection<T> {
    pub fn new(coll: mongodb::Collection<Document>) -> Self {
        Self {
            coll,
            entity: PhantomData,
            exact_output_total: false,
            batch_size: None,
        }
    }

    pub async fn connect(
        uri: &str,
        database: &str,
        collection: &str,
    ) -> Result<Self, StorageError> {
        let client = mongodb::Client::with_uri_str(uri).await.map_err(engine)?;
        Ok(Self::new(client.database(database).collection(collection)))
    }

    pub fn collection(&self) -> &mongodb::Collection<Document> {
        &self.coll
    }

    /// Requests a cursor batch size. It controls fetching and is reported separately from totals.
    pub fn with_batch_size(mut self, size: NonZeroU32) -> Self {
        self.batch_size = Some(size);
        self
    }

    /// Asks MongoDB 5.0 or later to count the result inside the aggregation. MongoDB must process
    /// the entire result before it can return the first row. By default startup reports no total.
    pub fn with_exact_output_total(mut self) -> Self {
        self.exact_output_total = true;
        self
    }

    /// Binds a private filter that applies before any stages added by the caller.
    pub fn scoped<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(
        &self,
        f: F,
    ) -> ScopedAsyncMongoCollection<T> {
        ScopedAsyncMongoCollection {
            inner: self.clone(),
            mandatory_scope: Plan::new().query(f),
        }
    }

    /// Seals a saved filter ahead of all caller-supplied query stages.
    pub fn scoped_plan(&self, scope: &Plan<T>) -> Result<ScopedAsyncMongoCollection<T>, StorageError> {
        MongoArtifact::validator(scope)?;
        Ok(ScopedAsyncMongoCollection {
            inner: self.clone(),
            mandatory_scope: scope.clone(),
        })
    }

    /// Seals a typed [`linqr::Filter`] ahead of all caller-supplied query stages.
    pub fn scoped_filter(
        &self,
        filter: &linqr::Filter<T>,
    ) -> Result<ScopedAsyncMongoCollection<T>, StorageError> {
        let scope = filter.clone().into_plan();
        MongoArtifact::validator(&scope)?;
        Ok(ScopedAsyncMongoCollection {
            inner: self.clone(),
            mandatory_scope: scope,
        })
    }

    async fn run_docs(
        &self,
        art: &MongoArtifact,
        params: &[Scalar],
        scoped: bool,
    ) -> Result<Vec<Document>, StorageError> {
        let pipeline = art.bind(params)?;
        let mut aggregate = self.coll.aggregate(pipeline);
        if scoped {
            aggregate = aggregate.collation(super::simple_collation());
        }
        if let Some(size) = self.batch_size {
            aggregate = aggregate.batch_size(size.get());
        }
        let mut cursor = aggregate.await.map_err(engine)?;
        let mut docs = Vec::new();
        while cursor.advance().await.map_err(engine)? {
            docs.push(cursor.deserialize_current().map_err(engine)?);
        }
        Ok(docs)
    }

    async fn exec_count_async(
        &self,
        art: &MongoArtifact,
        params: &[Scalar],
        scoped: bool,
    ) -> Result<usize, StorageError> {
        match self.run_docs(art, params, scoped).await?.first().map(|doc| doc.get("n")) {
            None => Ok(0),
            Some(Some(Bson::Int32(n))) => Ok(*n as usize),
            Some(Some(Bson::Int64(n))) => Ok(*n as usize),
            Some(other) => Err(engine(format!("unexpected count result {other:?}"))),
        }
    }

    async fn counted_async(
        &self,
        scope: Option<&Plan<T>>,
        plan: &LogicalPlan<T>,
    ) -> Result<usize, StorageError> {
        let (tpl, params) = lower_to_physical(scope, plan, TerminalDemand::Count);
        let (art, _) = compile_cached_mongo(&tpl).map_err(StorageError::unsupported)?;
        self.exec_count_async(&art, &params, scope.is_some()).await
    }

    async fn exists_async(
        &self,
        scope: Option<&Plan<T>>,
        plan: &LogicalPlan<T>,
    ) -> Result<bool, StorageError> {
        let (tpl, params) = lower_to_physical(scope, plan, TerminalDemand::Exists);
        let (art, _) = compile_cached_mongo(&tpl).map_err(StorageError::unsupported)?;
        Ok(!self.run_docs(&art, &params, scope.is_some()).await?.is_empty())
    }

    async fn cardinality_async(
        &self,
        scope: Option<&Plan<T>>,
        plan: &LogicalPlan<T>,
        question: linqr::cardinality::Cardinality,
    ) -> Result<bool, StorageError> {
        if let Some(answer) = question.decisive(0) {
            return Ok(answer);
        }
        let bound = question.bound();
        let selected = if i64::try_from(bound).is_ok() {
            let (template, params) = lower_bounded_count(scope, plan, bound);
            let (artifact, _) = compile_cached_mongo(&template).map_err(StorageError::unsupported)?;
            self.exec_count_async(&artifact, &params, scope.is_some()).await?
        } else {
            self.counted_async(scope, plan).await?
        };
        Ok(question.finish(selected))
    }

    async fn open<Out>(
        &self,
        scope: Option<&Plan<T>>,
        plan: &LogicalPlan<T>,
    ) -> Result<(RunFacts, MongoRows<T, Out>), StorageError> {
        let (tpl, params) = lower_to_physical(
            scope,
            plan,
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        );
        let (artifact, _) = if self.exact_output_total {
            COUNTED_CACHE.get_or_compile::<CountedMongoCompiler>(&tpl)
        } else {
            compile_cached_mongo(&tpl)
        }
        .map_err(StorageError::unsupported)?;
        let mut aggregate = self.coll.aggregate(artifact.bind(&params)?);
        if scope.is_some() {
            aggregate = aggregate.collation(super::simple_collation());
        }
        let mut cursor = match self.batch_size {
            Some(size) => aggregate.batch_size(size.get()),
            None => aggregate,
        }
        .await
        .map_err(engine)?;

        let with_batch = |facts: RunFacts| match self.batch_size {
            Some(size) => facts.with_batch_size(size.get()),
            None => facts,
        };
        let (facts, first, exhausted) = if self.exact_output_total {
            if cursor.advance().await.map_err(engine)? {
                let doc = cursor.deserialize_current().map_err(engine)?;
                (RunFacts::output(output_total(&doc)?), Some(doc), false)
            } else {
                (RunFacts::output(0), None, true)
            }
        } else {
            (RunFacts::unknown(), None, false)
        };
        Ok((
            with_batch(facts),
            MongoRows {
                cursor,
                artifact,
                first,
                exhausted,
                counted: self.exact_output_total,
                row: PhantomData,
            },
        ))
    }

    async fn run<Out: FromRow>(
        &self,
        scope: Option<&Plan<T>>,
        plan: &LogicalPlan<T>,
        watcher: Watcher<'_, Out>,
    ) -> Result<Progress, StorageError> {
        let (facts, mut rows) = self.open(scope, plan).await?;
        let mut observer = watcher.begin(facts);
        while let Some(row) = rows.next().await? {
            observer.emit(row);
        }
        Ok(observer.finish())
    }
}

#[doc(hidden)]
pub struct MongoRows<T, Out> {
    cursor: mongodb::Cursor<Document>,
    artifact: std::sync::Arc<MongoArtifact>,
    first: Option<Document>,
    exhausted: bool,
    counted: bool,
    row: PhantomData<fn() -> (T, Out)>,
}

impl<T: MongoEntity, Out: FromRow> AsyncRows for MongoRows<T, Out> {
    type Row = Out;
    type Error = StorageError;

    async fn next(&mut self) -> Result<Option<Out>, StorageError> {
        let doc = match self.first.take() {
            Some(first) => first,
            None if !self.exhausted && self.cursor.advance().await.map_err(engine)? => {
                self.cursor.deserialize_current().map_err(engine)?
            }
            None => return Ok(None),
        };
        let row = if self.counted { payload(&doc)? } else { &doc };
        decode_out::<T, Out>(&self.artifact, row).map(Some)
    }
}

fn output_total(doc: &Document) -> Result<u64, StorageError> {
    let count = match doc.get(TOTAL) {
        Some(Bson::Int32(n)) => i64::from(*n),
        Some(Bson::Int64(n)) => *n,
        value => return Err(engine(format!("unexpected MongoDB cursor total {value:?}"))),
    };
    u64::try_from(count).map_err(engine)
}

fn payload(doc: &Document) -> Result<&Document, StorageError> {
    doc.get_document(ROW).map_err(engine)
}

/// A native asynchronous MongoDB source with a mandatory filter.
pub struct ScopedAsyncMongoCollection<T: MongoEntity> {
    inner: AsyncMongoCollection<T>,
    mandatory_scope: Plan<T>,
}

impl<T: MongoEntity> Clone for ScopedAsyncMongoCollection<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            mandatory_scope: self.mandatory_scope.clone(),
        }
    }
}

impl<T: MongoEntity> ScopedAsyncMongoCollection<T> {
    /// Checks the row against the sealed filter before inserting it.
    pub async fn insert_checked(&self, row: &T) -> Result<(), StorageError> {
        MongoArtifact::validator(&self.mandatory_scope)?;
        super::check_row_scope(&self.mandatory_scope, row, 0)?;
        let doc = super::to_document(row)?;
        self.inner.coll.insert_one(doc).await.map(|_| ()).map_err(engine)
    }

    /// Requests a cursor batch size while retaining the scope.
    pub fn with_batch_size(mut self, size: NonZeroU32) -> Self {
        self.inner = self.inner.with_batch_size(size);
        self
    }

    /// Requests an exact total for each watched execution while retaining the scope.
    pub fn with_exact_output_total(mut self) -> Self {
        self.inner = self.inner.with_exact_output_total();
        self
    }
}

type MongoSummary<'a, V> = Pin<Box<dyn Future<Output = Result<(u64, V), StorageError>> + Send + 'a>>;
type MongoWatch<'a> = Pin<Box<dyn Future<Output = Result<Progress, StorageError>> + Send + 'a>>;
type MongoPager<'a, T, O> =
    AsyncPager<OpenRows<'a, MongoRows<T, O>, StorageError>, MongoRows<T, O>>;

macro_rules! mongo_watch_source {
    ($handle:ident, |$this:ident| $collection:expr, $scope:expr) => {
        impl<T: MongoEntity> LinqSource for &$handle<T> {
            type Entity = T;
        }

        impl<'a, T: MongoEntity> AsyncExecutor for &'a $handle<T> {
            type Error = StorageError;
            type FetchFuture<Out: FromRow> = TryMapFuture<
                BoxFuture<'a, Result<(std::sync::Arc<MongoArtifact>, Vec<Document>), StorageError>>,
                fn((std::sync::Arc<MongoArtifact>, Vec<Document>)) -> Result<Vec<Out>, StorageError>,
            >;

            fn fetch_async<Out: FromRow>(
                self,
                plan: LogicalPlan<T>,
                fetch: Fetch,
            ) -> Self::FetchFuture<Out> {
                let fut: BoxFuture<'a, Result<(std::sync::Arc<MongoArtifact>, Vec<Document>), StorageError>> =
                    Box::pin(async move {
                        let $this = self;
                        let scope = $scope;
                        let (tpl, params) = lower_to_physical(scope, &plan, fetch.into());
                        let (art, _) = compile_cached_mongo(&tpl).map_err(StorageError::unsupported)?;
                        let docs = $collection.run_docs(&art, &params, scope.is_some()).await?;
                        Ok((art, docs))
                    });
                TryMapFuture::new(fut, |(art, docs)| {
                    docs.iter().map(|doc| decode_out::<T, Out>(&art, doc)).collect()
                })
            }
        }

        impl<'a, T: MongoEntity> Terminals for &'a $handle<T> {
            type Count = BoxFuture<'a, Result<usize, StorageError>>;
            type Exists = BoxFuture<'a, Result<bool, StorageError>>;

            fn run_count(self, plan: LogicalPlan<T>) -> Self::Count {
                Box::pin(async move {
                    let $this = self;
                    $collection.counted_async($scope, &plan).await
                })
            }

            fn run_exists(self, plan: LogicalPlan<T>) -> Self::Exists {
                Box::pin(async move {
                    let $this = self;
                    $collection.exists_async($scope, &plan).await
                })
            }
        }

        impl<'a, T: MongoEntity> linqr::cardinality::CardinalitySource for &'a $handle<T> {
            type Decision = BoxFuture<'a, Result<bool, StorageError>>;

            fn run_cardinality(
                self,
                plan: LogicalPlan<T>,
                question: linqr::cardinality::Cardinality,
            ) -> Self::Decision {
                Box::pin(async move {
                    let $this = self;
                    $collection.cardinality_async($scope, &plan, question).await
                })
            }
        }

        impl<'a, T: MongoEntity> SumSource for &'a $handle<T> {
            type SumResult<V: SumTotal> = BoxFuture<'a, Result<V, StorageError>>;

            fn run_sum<V: SumTotal>(self, plan: LogicalPlan<T>, expr: ExprId) -> Self::SumResult<V> {
                Box::pin(async move {
                    let $this = self;
                    let total = super::sum_output_kind::<V>()?;
                    let scope = $scope;
                    let (tpl, params) = lower_to_physical(scope, &plan, TerminalDemand::Sum { expr, total });
                    let (artifact, _) = compile_cached_mongo(&tpl).map_err(StorageError::unsupported)?;
                    let value = super::sum::async_sum(
                        &$collection.coll,
                        &artifact,
                        &params,
                        scope.is_some(),
                    )
                    .await?;
                    if value.kind() != V::ZERO.to_scalar().kind() {
                        return Err(StorageError::unsupported("sum output type"));
                    }
                    V::try_from_scalar(value).map_err(StorageError::engine)
                })
            }
        }

        impl<'a, T: MongoEntity> SummarySource for &'a $handle<T> {
            type SummaryResult<V: SumTotal> = MongoSummary<'a, V>;

            fn run_summary<V: SumTotal>(self, plan: LogicalPlan<T>, expr: ExprId) -> Self::SummaryResult<V> {
                Box::pin(async move {
                    let $this = self;
                    let total = super::sum_output_kind::<V>()?;
                    let scope = $scope;
                    let (tpl, params) = lower_to_physical(scope, &plan, TerminalDemand::Summary { expr, total });
                    let (artifact, _) = compile_cached_mongo(&tpl).map_err(StorageError::unsupported)?;
                    let (count, value) = super::sum::async_summary(
                        &$collection.coll, &artifact, &params, scope.is_some(),
                    ).await?;
                    let val = V::try_from_scalar(value).map_err(StorageError::engine)?;
                    Ok((count, val))
                })
            }
        }

        impl<T: MongoEntity, Out: FromRow, M> PagingSource<Out, M> for &$handle<T> {
            type Pager<'a>
                = MongoPager<'a, T, Out>
            where
                Self: 'a,
                M: 'a;

            fn open_pager<'a>(self, plan: Plan<T, Out, M>) -> Self::Pager<'a>
            where
                Self: 'a,
                Out: 'a,
                M: 'a,
            {
                let $this = self;
                AsyncPager::new(Box::pin(
                    async move { $collection.open($scope, &plan).await },
                ))
            }
        }

        impl<T: MongoEntity, Out: FromRow, M> WatchSource<Out, M> for &$handle<T> {
            type Item = Out;
            type Error = StorageError;
            type Run<'a>
                = MongoWatch<'a>
            where
                Self: 'a,
                M: 'a;

            fn run_watch<'a>(
                self,
                plan: Plan<T, Out, M>,
                watcher: Watcher<'a, Out>,
            ) -> Self::Run<'a>
            where
                Self: 'a,
                Out: 'a,
                M: 'a,
            {
                Box::pin(async move {
                    let $this = self;
                    $collection.run($scope, &plan, watcher).await
                })
            }
        }
    };
}

mongo_watch_source!(AsyncMongoCollection, |c| c, None);
mongo_watch_source!(
    ScopedAsyncMongoCollection,
    |c| c.inner,
    Some(&c.mandatory_scope)
);
