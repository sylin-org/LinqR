//! Native asynchronous MongoDB collection handles, watched cursor streams, and pagers.

use super::{
    PreparedPipeline, check_row_scope, compile_cached_counted_mongo, decode_aggregate_docs, decode_count_docs,
    decode_out, engine, mongo_error, prepare_pipeline, simple_collation, to_document, MongoArtifact,
    MongoEntity,
};
use linqr::cardinality::{Cardinality, CardinalitySource};
use linqr::group::AggregateSource;
use linqr::paging::{AsyncPager, AsyncRows, OpenRows, PagingSource};
use linqr::query::IntoFilter;
use linqr::watch::{Progress, RunFacts, WatchSource, Watcher};
use linqr::{LinqSource, Plan};
use linqr_document::{COUNTED_ROW_FIELD, COUNTED_TOTAL_FIELD};
use linqr_storage::{
    lower_bounded_count, lower_to_physical, AggregateOp, AsyncExecutor, BoxFuture, Fetch, FromRow,
    LogicalPlan, PhysicalTemplate, ProjectionShape, Scalar, StorageError, TerminalDemand, Terminals,
    TryMapFuture,
};
use mongodb::bson::{Bson, Document};
use std::future::Future;
use std::marker::PhantomData;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::Arc;

/// A reusable watched-query and async-execution source over a native asynchronous MongoDB collection.
pub struct AsyncMongoCollection<T> {
    pub(crate) coll: mongodb::Collection<Document>,
    pub(crate) db: Option<mongodb::Database>,
    pub(crate) join_group: Arc<()>,
    pub(crate) entity: PhantomData<fn() -> T>,
    pub(crate) exact_output_total: bool,
    pub(crate) batch_size: Option<NonZeroU32>,
}

impl<T> Clone for AsyncMongoCollection<T> {
    fn clone(&self) -> Self {
        Self {
            coll: self.coll.clone(),
            db: self.db.clone(),
            join_group: self.join_group.clone(),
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
            db: None,
            join_group: Arc::new(()),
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
        let db = client.database(database);
        let coll = db.collection(collection);
        Ok(Self {
            coll,
            db: Some(db),
            join_group: Arc::new(()),
            entity: PhantomData,
            exact_output_total: false,
            batch_size: None,
        })
    }

    pub fn collection(&self) -> &mongodb::Collection<Document> {
        &self.coll
    }

    /// Appends `rows`, numbering `_id` from the collection's current size so source order
    /// (ascending `_id`) matches insertion order.
    pub async fn insert_ordered(&self, rows: &[T]) -> Result<(), StorageError> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut docs = Vec::with_capacity(rows.len());
        for row in rows {
            docs.push(to_document(row)?);
        }
        let base = self
            .coll
            .count_documents(Document::new())
            .await
            .map_err(engine)? as i64;
        for (i, doc) in docs.iter_mut().enumerate() {
            doc.insert("_id", base + i as i64);
        }
        self.coll
            .insert_many(docs)
            .await
            .map(|_| ())
            .map_err(engine)
    }

    /// Requests a cursor batch size. It controls fetching and is reported separately from totals.
    pub fn with_batch_size(mut self, size: NonZeroU32) -> Self {
        self.batch_size = Some(size);
        self
    }

    /// Asks MongoDB 5.0 or later to count the result inside the aggregation via `$setWindowFields`.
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
    pub fn scoped_plan(
        &self,
        scope: &Plan<T>,
    ) -> Result<ScopedAsyncMongoCollection<T>, StorageError> {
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

    pub(crate) async fn run_pipeline_docs(
        &self,
        pipeline: Vec<Document>,
        use_simple_collation: bool,
    ) -> Result<Vec<Document>, StorageError> {
        let mut aggregate = self.coll.aggregate(pipeline);
        if use_simple_collation {
            aggregate = aggregate.collation(simple_collation());
        }
        if let Some(size) = self.batch_size {
            aggregate = aggregate.batch_size(size.get());
        }
        let mut cursor = aggregate.await.map_err(mongo_error)?;
        let mut docs = Vec::new();
        while cursor.advance().await.map_err(mongo_error)? {
            docs.push(cursor.deserialize_current().map_err(mongo_error)?);
        }
        Ok(docs)
    }

    async fn run_query(
        &self,
        scope: Option<&Plan<T>>,
        plan: &LogicalPlan<T>,
        demand: TerminalDemand,
    ) -> Result<(Arc<MongoArtifact>, Vec<Document>), StorageError> {
        let (tpl, params) = lower_to_physical(scope, plan, demand)?;
        let PreparedPipeline { artifact: art, pipeline, .. } = prepare_pipeline(&tpl, &params, &[])?;
        let docs = self.run_pipeline_docs(pipeline, scope.is_some()).await?;
        Ok((art, docs))
    }

    async fn cardinality_async(
        &self,
        scope: Option<&Plan<T>>,
        plan: &LogicalPlan<T>,
        question: Cardinality,
    ) -> Result<bool, StorageError> {
        let bound = question.bound();
        let (tpl, params) = if i64::try_from(bound).is_ok() {
            lower_bounded_count(scope, plan, bound)?
        } else {
            lower_to_physical(scope, plan, TerminalDemand::Count)?
        };
        if let Some(answer) = question.decisive(0) {
            return Ok(answer);
        }
        let pipeline = prepare_pipeline(&tpl, &params, &[])?.pipeline;
        let docs = self.run_pipeline_docs(pipeline, scope.is_some()).await?;
        Ok(question.finish(decode_count_docs(&docs)?))
    }

    pub(crate) async fn open_template<Entity: MongoEntity, Out>(
        coll: &mongodb::Collection<Document>,
        tpl: &PhysicalTemplate,
        params: &[Scalar],
        relations: &[String],
        use_simple_collation: bool,
        exact_output_total: bool,
        batch_size: Option<NonZeroU32>,
    ) -> Result<(RunFacts, MongoRows<Entity, Out>), StorageError> {
        let (artifact, pipeline) = if exact_output_total {
            let (artifact, _) =
                compile_cached_counted_mongo(tpl).map_err(StorageError::unsupported)?;
            let pipeline = artifact.bind_with_relations(params, relations)?;
            (artifact, pipeline)
        } else {
            let prepared = prepare_pipeline(tpl, params, relations)?;
            (prepared.artifact, prepared.pipeline)
        };
        let mut aggregate = coll.aggregate(pipeline);
        if use_simple_collation {
            aggregate = aggregate.collation(simple_collation());
        }
        let mut cursor = match batch_size {
            Some(size) => aggregate.batch_size(size.get()),
            None => aggregate,
        }
        .await
        .map_err(mongo_error)?;

        let with_batch = |facts: RunFacts| match batch_size {
            Some(size) => facts.with_batch_size(size.get()),
            None => facts,
        };
        let (facts, first, exhausted) = if exact_output_total {
            if cursor.advance().await.map_err(mongo_error)? {
                let doc = cursor.deserialize_current().map_err(mongo_error)?;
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
                counted: exact_output_total,
                row: PhantomData,
            },
        ))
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
        )?;
        Self::open_template::<T, Out>(
            &self.coll,
            &tpl,
            &params,
            &[],
            scope.is_some(),
            self.exact_output_total,
            self.batch_size,
        )
        .await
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
    artifact: Arc<MongoArtifact>,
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
            None if !self.exhausted && self.cursor.advance().await.map_err(mongo_error)? => {
                self.cursor.deserialize_current().map_err(mongo_error)?
            }
            None => return Ok(None),
        };
        let row = if self.counted { payload(&doc)? } else { &doc };
        decode_out::<T, Out>(&self.artifact, row).map(Some)
    }
}

fn output_total(doc: &Document) -> Result<u64, StorageError> {
    let count = match doc.get(COUNTED_TOTAL_FIELD) {
        Some(Bson::Int32(n)) => i64::from(*n),
        Some(Bson::Int64(n)) => *n,
        value => return Err(engine(format!("unexpected MongoDB cursor total {value:?}"))),
    };
    u64::try_from(count).map_err(engine)
}

fn payload(doc: &Document) -> Result<&Document, StorageError> {
    doc.get_document(COUNTED_ROW_FIELD).map_err(engine)
}

/// A native asynchronous MongoDB source with a mandatory filter.
pub struct ScopedAsyncMongoCollection<T: MongoEntity> {
    pub(crate) inner: AsyncMongoCollection<T>,
    pub(crate) mandatory_scope: Plan<T>,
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
        check_row_scope(&self.mandatory_scope, row, 0)?;
        let doc = to_document(row)?;
        self.inner
            .coll
            .insert_one(doc)
            .await
            .map(|_| ())
            .map_err(engine)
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

pub type MongoWatch<'a> = Pin<Box<dyn Future<Output = Result<Progress, StorageError>> + Send + 'a>>;
pub type MongoPager<'a, T, O> =
    AsyncPager<OpenRows<'a, MongoRows<T, O>, StorageError>, MongoRows<T, O>>;

macro_rules! mongo_watch_source {
    ($handle:ident, |$this:ident| $collection:expr, $scope:expr) => {
        impl<T: MongoEntity> LinqSource for &$handle<T> {
            type Entity = T;
        }

        impl<'a, T: MongoEntity> linqr::inspect::ExplainSource for &'a $handle<T> {
            type Explanation = linqr_storage::ExplainFuture<'a>;

            fn explain_plan(self, plan: LogicalPlan<T>, logical: String) -> Self::Explanation {
                Box::pin(async move {
                    let $this = self;
                    let scope: Option<&Plan<T>> = $scope;
                    let (tpl, params) = lower_to_physical(scope, &plan, Fetch::All.into())?;
                    let prepared = prepare_pipeline(&tpl, &params, &[])?;
                    super::inspect::explain(&$collection.coll, prepared, scope.is_some(), logical).await
                })
            }
        }

        impl<'a, T: MongoEntity> AsyncExecutor for &'a $handle<T> {
            type Error = StorageError;
            type FetchFuture<Out: FromRow> = TryMapFuture<
                BoxFuture<'a, Result<(Arc<MongoArtifact>, Vec<Document>), StorageError>>,
                fn((Arc<MongoArtifact>, Vec<Document>)) -> Result<Vec<Out>, StorageError>,
            >;

            fn fetch_async<Out: FromRow>(
                self,
                plan: LogicalPlan<T>,
                fetch: Fetch,
            ) -> Self::FetchFuture<Out> {
                let fut: BoxFuture<'a, Result<(Arc<MongoArtifact>, Vec<Document>), StorageError>> =
                    Box::pin(async move {
                        let $this = self;
                        $collection.run_query($scope, &plan, fetch.into()).await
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
                    let (_, docs) = $collection
                        .run_query($scope, &plan, TerminalDemand::Count)
                        .await?;
                    decode_count_docs(&docs)
                })
            }

            fn run_exists(self, plan: LogicalPlan<T>) -> Self::Exists {
                Box::pin(async move {
                    let $this = self;
                    let (_, docs) = $collection
                        .run_query($scope, &plan, TerminalDemand::Exists)
                        .await?;
                    Ok(!docs.is_empty())
                })
            }
        }

        impl<'a, T: MongoEntity> CardinalitySource for &'a $handle<T> {
            type Decision = BoxFuture<'a, Result<bool, StorageError>>;

            fn run_cardinality(
                self,
                plan: LogicalPlan<T>,
                question: Cardinality,
            ) -> Self::Decision {
                Box::pin(async move {
                    let $this = self;
                    $collection.cardinality_async($scope, &plan, question).await
                })
            }
        }

        impl<'a, T: MongoEntity> AggregateSource for &'a $handle<T> {
            type AggregateResult<Out: FromRow> = TryMapFuture<
                BoxFuture<'a, Result<Vec<Scalar>, StorageError>>,
                fn(Vec<Scalar>) -> Result<Out, StorageError>,
            >;

            fn run_aggregate<Out: FromRow>(
                self,
                plan: LogicalPlan<T>,
                ops: Vec<AggregateOp>,
            ) -> Self::AggregateResult<Out> {
                let fut: BoxFuture<'a, Result<Vec<Scalar>, StorageError>> = Box::pin(async move {
                    let $this = self;
                    let (art, docs) = $collection
                        .run_query($scope, &plan, TerminalDemand::Aggregate(ops))
                        .await?;
                    decode_aggregate_docs(&art, &docs)
                });
                TryMapFuture::new(fut, |scalars| {
                    Out::try_from_row(&mut scalars.into_iter()).map_err(StorageError::engine)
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
                AsyncPager::new(Box::pin(async move {
                    $collection.open($scope, &plan).await
                }))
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
