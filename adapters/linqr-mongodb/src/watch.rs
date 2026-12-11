use super::{
    arr, compile_cached_mongo, d, decode_out, engine, lit, Cx, MongoArtifact, MongoCompiler,
    MongoEntity, MongoRefusal, Tpl,
};
use linqr::paging::{AsyncPager, AsyncRows, OpenRows, PagingSource};
use linqr::query::IntoFilter;
use linqr::watch::{Progress, RunFacts, WatchSource, Watcher};
use linqr::{LinqSource, Plan};
use linqr_storage::{
    lower_to_physical, ArtifactCache, FromRow, LogicalPlan, PhysicalTemplate, PlanCompiler,
    ProjectionShape, SortSpec, StorageError, TerminalDemand,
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
        let aggregate = self.coll.aggregate(artifact.bind(&params)?);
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

type MongoWatch<'a> = Pin<Box<dyn Future<Output = Result<Progress, StorageError>> + Send + 'a>>;
type MongoPager<'a, T, O> =
    AsyncPager<OpenRows<'a, MongoRows<T, O>, StorageError>, MongoRows<T, O>>;

macro_rules! mongo_watch_source {
    ($handle:ident, |$this:ident| $collection:expr, $scope:expr) => {
        impl<T: MongoEntity> LinqSource for &$handle<T> {
            type Entity = T;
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
