//! Multi-collection MongoDB joins and relationship filters (`.with`, `.without`, `.join`), both
//! synchronous ([`MongoDatabase`]) and asynchronous ([`AsyncMongoDatabase`]), built on
//! `linqr-storage`'s [`StorageRelation`] and `linqr-document`'s cached [`DocPipeline`]s.

use super::*;
use linqr::cardinality::{Cardinality, CardinalitySource};
use linqr::group::{AggregateSource, SumTotal};
use linqr::join::{
    JoinBackend, JoinExpression, JoinSource, JoinStart, JoinTree, JoinedTreeSource,
    RelationshipBackend,
};
use linqr::paging::{AsyncPager, PagingSource};
use linqr::watch::{RunFacts, WatchSource, Watcher};
use std::num::NonZeroU32;

const CROSS_DB_MSG: &str = "joining MongoDB handles from different database bindings";

fn cross_db_refusal() -> StorageError {
    StorageError::unsupported(MongoRefusal::Operator(CROSS_DB_MSG))
}

// ============================================================================
// Synchronous `MongoDatabase`, `MongoJoin`, `MongoRelated<T>`, `MongoJoined<Shape>`
// ============================================================================

/// Opens synchronous MongoDB collections that can participate in native `$lookup` joins and
/// `.with(..)` / `.without(..)` semi-joins.
#[derive(Clone)]
pub struct MongoDatabase {
    database: mongodb::sync::Database,
    join_group: Arc<()>,
}

impl MongoDatabase {
    pub fn new(database: mongodb::sync::Database) -> Self {
        Self {
            database,
            join_group: Arc::new(()),
        }
    }

    pub fn connect(uri: &str, database: &str) -> Result<Self, StorageError> {
        off_runtime(|| {
            let client = mongodb::sync::Client::with_uri_str(uri).map_err(engine)?;
            Ok(Self::new(client.database(database)))
        })
    }

    pub fn database(&self) -> &mongodb::sync::Database {
        &self.database
    }

    pub fn collection<T: MongoEntity>(&self, name: &str) -> MongoCollection<T> {
        MongoCollection {
            coll: self.database.collection(name),
            db: Some(self.database.clone()),
            _entity: PhantomData,
            join_group: self.join_group.clone(),
            simple_collation: false,
        }
    }
}

#[doc(hidden)]
#[derive(Clone)]
pub struct MongoJoin {
    base_coll: mongodb::sync::Collection<Document>,
    group: Arc<()>,
    relation: StorageRelation<String>,
}

impl<T: MongoEntity> JoinSource for &MongoCollection<T> {
    type Backend = MongoJoin;
    fn join_leaf(self, plan: LogicalPlan<T>) -> MongoJoin {
        let rel =
            StorageRelation::from_table::<T>(self.coll.name().to_owned(), None).with_plan(&plan);
        MongoJoin {
            base_coll: self.coll.clone(),
            group: self.join_group.clone(),
            relation: rel,
        }
    }
}

impl<T: MongoEntity> JoinSource for &ScopedMongoCollection<T> {
    type Backend = MongoJoin;
    fn join_leaf(self, plan: LogicalPlan<T>) -> MongoJoin {
        let rel = StorageRelation::from_table::<T>(
            self.inner.coll.name().to_owned(),
            Some(&self.mandatory_scope),
        )
        .with_plan(&plan);
        MongoJoin {
            base_coll: self.inner.coll.clone(),
            group: self.inner.join_group.clone(),
            relation: rel,
        }
    }
}

impl<T: MongoEntity> JoinStart for &MongoCollection<T> {}
impl<T: MongoEntity> JoinStart for &ScopedMongoCollection<T> {}

fn run_sync_coll(
    coll: &mongodb::sync::Collection<Document>,
    pipeline: Vec<Document>,
) -> Result<Vec<Document>, StorageError> {
    off_runtime(|| {
        let cursor = coll
            .aggregate(pipeline)
            .collation(simple_collation())
            .run()
            .map_err(mongo_error)?;
        cursor.map(|d| d.map_err(mongo_error)).collect()
    })
}

fn lower_mongo_join<'a, T: Queryable, Leaf>(
    tree: &'a JoinTree<Leaf>,
    plan: &LogicalPlan<T>,
    demand: TerminalDemand,
    binding: fn(&Leaf) -> (&Arc<()>, &StorageRelation<String>),
) -> Result<(&'a Leaf, PhysicalTemplate, Vec<Scalar>, Vec<String>), StorageError> {
    lower_bound_join(
        tree,
        plan,
        demand,
        |leaf| binding(leaf).1,
        |a, b| Arc::ptr_eq(binding(a).0, binding(b).0),
        cross_db_refusal,
    )
}

/// Semi-join filtered synchronous MongoDB collection source (`.with` / `.without`).
pub struct MongoRelated<T> {
    base_coll: mongodb::sync::Collection<Document>,
    group: Arc<()>,
    cross_db: bool,
    relation: StorageRelation<String>,
    entity: PhantomData<fn() -> T>,
}

impl<T> Clone for MongoRelated<T> {
    fn clone(&self) -> Self {
        Self {
            base_coll: self.base_coll.clone(),
            group: self.group.clone(),
            cross_db: self.cross_db,
            relation: self.relation.clone(),
            entity: PhantomData,
        }
    }
}

impl<S: JoinSource<Backend = Self>> RelationshipBackend<S> for MongoJoin {
    type Filtered = MongoRelated<S::Entity>;

    fn related(
        left: S,
        plan: LogicalPlan<S::Entity>,
        right: Self,
        on: Result<JoinExpression, EvalError>,
        presence: bool,
    ) -> Self::Filtered {
        let left_leaf = left.join_leaf(plan);
        let cross_db = !Arc::ptr_eq(&left_leaf.group, &right.group);
        MongoRelated {
            base_coll: left_leaf.base_coll,
            group: left_leaf.group,
            cross_db,
            relation: left_leaf
                .relation
                .with_semi_join(right.relation, on, presence),
            entity: PhantomData,
        }
    }
}

impl<T: MongoEntity> MongoRelated<T> {
    fn run_docs(
        &self,
        plan: &LogicalPlan<T>,
        demand: TerminalDemand,
    ) -> Result<(Arc<MongoArtifact>, Vec<Document>), StorageError> {
        if self.cross_db {
            return Err(cross_db_refusal());
        }
        let (tpl, params, rels) = lower_relation_to_physical(&self.relation, plan, demand)?;
        let PreparedPipeline { artifact: art, pipeline, .. } = prepare_pipeline(&tpl, &params, &rels)?;
        let docs = run_sync_coll(&self.base_coll, pipeline)?;
        Ok((art, docs))
    }
}

impl<T: MongoEntity> LinqSource for MongoRelated<T> {
    type Entity = T;
}

impl<T: MongoEntity> JoinSource for MongoRelated<T> {
    type Backend = MongoJoin;
    fn join_leaf(self, plan: LogicalPlan<T>) -> MongoJoin {
        // Preserve cross-db mismatch by substituting a fresh `Arc::new(())` if already tainted.
        let group = if self.cross_db {
            Arc::new(())
        } else {
            self.group
        };
        MongoJoin {
            base_coll: self.base_coll,
            group,
            relation: self.relation.with_plan(&plan),
        }
    }
}

impl<T: MongoEntity> JoinStart for MongoRelated<T> {}

impl<T: MongoEntity> Executor for MongoRelated<T> {
    type Error = StorageError;

    fn fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<T>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, StorageError> {
        let (art, docs) = self.run_docs(plan, fetch.into())?;
        docs.iter()
            .map(|doc| decode_out::<T, Out>(&art, doc))
            .collect()
    }

    fn count(&self, plan: &LogicalPlan<T>) -> Result<usize, StorageError> {
        let (_, docs) = self.run_docs(plan, TerminalDemand::Count)?;
        decode_count_docs(&docs)
    }

    fn exists(&self, plan: &LogicalPlan<T>) -> Result<bool, StorageError> {
        let (_, docs) = self.run_docs(plan, TerminalDemand::Exists)?;
        Ok(!docs.is_empty())
    }
}

impl<T: MongoEntity> Terminals for MongoRelated<T> {
    type Count = Result<usize, StorageError>;
    type Exists = Result<bool, StorageError>;

    fn run_count(self, plan: LogicalPlan<T>) -> Self::Count {
        Executor::count(&self, &plan)
    }

    fn run_exists(self, plan: LogicalPlan<T>) -> Self::Exists {
        Executor::exists(&self, &plan)
    }
}

impl<T: MongoEntity> CardinalitySource for MongoRelated<T> {
    type Decision = Result<bool, StorageError>;

    fn run_cardinality(self, plan: LogicalPlan<T>, question: Cardinality) -> Self::Decision {
        if self.cross_db {
            return Err(cross_db_refusal());
        }
        let bound = question.bound();
        let selected = if i64::try_from(bound).is_ok() {
            let (tpl, params, rels) = lower_relation_bounded_count(&self.relation, &plan, bound)?;
            if let Some(answer) = question.decisive(0) {
                return Ok(answer);
            }
            let pipeline = prepare_pipeline(&tpl, &params, &rels)?.pipeline;
            let docs = run_sync_coll(&self.base_coll, pipeline)?;
            decode_count_docs(&docs)?
        } else {
            Executor::count(&self, &plan)?
        };
        Ok(question.finish(selected))
    }
}

impl<T: MongoEntity> AggregateSource for MongoRelated<T> {
    type AggregateResult<Out: FromRow> = Result<Out, StorageError>;

    fn run_aggregate<Out: FromRow>(
        self,
        plan: LogicalPlan<T>,
        ops: Vec<AggregateOp>,
    ) -> Self::AggregateResult<Out> {
        let (art, docs) = self.run_docs(&plan, TerminalDemand::Aggregate(ops))?;
        let scalars = decode_aggregate_docs(&art, &docs)?;
        Out::try_from_row(&mut scalars.into_iter()).map_err(StorageError::engine)
    }
}

/// Joined multi-collection synchronous MongoDB source produced by `.join(..).select(..)`.
pub struct MongoJoined<Shape: Queryable> {
    tree: JoinTree<MongoJoin>,
    _shape: PhantomData<fn() -> Shape>,
}

impl<Shape: Queryable> Clone for MongoJoined<Shape> {
    fn clone(&self) -> Self {
        Self {
            tree: self.tree.clone(),
            _shape: PhantomData,
        }
    }
}

impl<Shape: Queryable> MongoJoined<Shape> {
    pub fn new(tree: JoinTree<MongoJoin>) -> Self {
        Self {
            tree,
            _shape: PhantomData,
        }
    }

    fn run_docs(
        &self,
        plan: &LogicalPlan<Shape>,
        demand: TerminalDemand,
    ) -> Result<(Arc<MongoArtifact>, Vec<Document>), StorageError> {
        let (first, tpl, params, rels) = lower_mongo_join(&self.tree, plan, demand, |leaf| {
            (&leaf.group, &leaf.relation)
        })?;
        let PreparedPipeline { artifact: art, pipeline, .. } = prepare_pipeline(&tpl, &params, &rels)?;
        let docs = run_sync_coll(&first.base_coll, pipeline)?;
        Ok((art, docs))
    }
}

impl<Shape: Queryable> LinqSource for MongoJoined<Shape> {
    type Entity = Shape;
}

impl<Shape: Queryable> JoinedTreeSource for MongoJoined<Shape> {
    type Backend = MongoJoin;
    fn join_tree(&self) -> Option<&JoinTree<Self::Backend>> {
        Some(&self.tree)
    }
}

impl JoinBackend for MongoJoin {
    type Sum<V: SumTotal> = Result<V, StorageError>;
    type Source<Shape: Queryable> = MongoJoined<Shape>;

    fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape> {
        MongoJoined::new(tree)
    }

    fn sum<Shape: Queryable, V: SumTotal>(
        tree: JoinTree<Self>,
        measure: Result<(LogicalPlan<Shape>, ExprId), EvalError>,
    ) -> Self::Sum<V> {
        let (plan, expr) = measure?;
        Self::into_source(tree).run_expr_sum(plan, expr)
    }
}

impl<Shape: Queryable> Executor for MongoJoined<Shape> {
    type Error = StorageError;

    fn fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<Shape>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, StorageError> {
        let (art, docs) = self.run_docs(plan, fetch.into())?;
        docs.iter()
            .map(|doc| decode_out::<Shape, Out>(&art, doc))
            .collect()
    }

    fn count(&self, plan: &LogicalPlan<Shape>) -> Result<usize, StorageError> {
        let (_, docs) = self.run_docs(plan, TerminalDemand::Count)?;
        decode_count_docs(&docs)
    }

    fn exists(&self, plan: &LogicalPlan<Shape>) -> Result<bool, StorageError> {
        let (_, docs) = self.run_docs(plan, TerminalDemand::Exists)?;
        Ok(!docs.is_empty())
    }
}

impl<Shape: Queryable> Terminals for MongoJoined<Shape> {
    type Count = Result<usize, StorageError>;
    type Exists = Result<bool, StorageError>;

    fn run_count(self, plan: LogicalPlan<Shape>) -> Self::Count {
        Executor::count(&self, &plan)
    }

    fn run_exists(self, plan: LogicalPlan<Shape>) -> Self::Exists {
        Executor::exists(&self, &plan)
    }
}

impl<Shape: Queryable> CardinalitySource for MongoJoined<Shape> {
    type Decision = Result<bool, StorageError>;

    fn run_cardinality(self, plan: LogicalPlan<Shape>, question: Cardinality) -> Self::Decision {
        let bound = question.bound();
        let selected = if i64::try_from(bound).is_ok() {
            let (first, mut tpl, mut params, rels) =
                lower_mongo_join(&self.tree, &plan, TerminalDemand::Count, |leaf| {
                    (&leaf.group, &leaf.relation)
                })?;
            bound_template_window(&mut tpl, &mut params, bound)?;
            if let Some(answer) = question.decisive(0) {
                return Ok(answer);
            }
            let pipeline = prepare_pipeline(&tpl, &params, &rels)?.pipeline;
            let docs = run_sync_coll(&first.base_coll, pipeline)?;
            decode_count_docs(&docs)?
        } else {
            Executor::count(&self, &plan)?
        };
        Ok(question.finish(selected))
    }
}

impl<Shape: Queryable> AggregateSource for MongoJoined<Shape> {
    type AggregateResult<Out: FromRow> = Result<Out, StorageError>;

    fn run_aggregate<Out: FromRow>(
        self,
        plan: LogicalPlan<Shape>,
        ops: Vec<AggregateOp>,
    ) -> Self::AggregateResult<Out> {
        let (art, docs) = self.run_docs(&plan, TerminalDemand::Aggregate(ops))?;
        let scalars = decode_aggregate_docs(&art, &docs)?;
        Out::try_from_row(&mut scalars.into_iter()).map_err(StorageError::engine)
    }
}

// ============================================================================
// Asynchronous `AsyncMongoDatabase`, `AsyncMongoJoin`, `AsyncMongoRelated<T>`, `AsyncMongoJoined<Shape>`
// ============================================================================

/// Opens native asynchronous MongoDB collections that can participate in `$lookup` joins and
/// `.with(..)` / `.without(..)` semi-joins, including watched runs and pagers.
#[derive(Clone)]
pub struct AsyncMongoDatabase {
    database: mongodb::Database,
    join_group: Arc<()>,
}

impl AsyncMongoDatabase {
    pub fn new(database: mongodb::Database) -> Self {
        Self {
            database,
            join_group: Arc::new(()),
        }
    }

    pub async fn connect(uri: &str, database: &str) -> Result<Self, StorageError> {
        let client = mongodb::Client::with_uri_str(uri).await.map_err(engine)?;
        Ok(Self::new(client.database(database)))
    }

    pub fn database(&self) -> &mongodb::Database {
        &self.database
    }

    pub fn collection<T: MongoEntity>(&self, name: &str) -> AsyncMongoCollection<T> {
        AsyncMongoCollection {
            coll: self.database.collection(name),
            db: Some(self.database.clone()),
            join_group: self.join_group.clone(),
            entity: PhantomData,
            exact_output_total: false,
            batch_size: None,
        }
    }
}

#[doc(hidden)]
#[derive(Clone)]
pub struct AsyncMongoJoin {
    base_coll: mongodb::Collection<Document>,
    group: Arc<()>,
    relation: StorageRelation<String>,
    exact_output_total: bool,
    batch_size: Option<NonZeroU32>,
}

impl<T: MongoEntity> JoinSource for &AsyncMongoCollection<T> {
    type Backend = AsyncMongoJoin;
    fn join_leaf(self, plan: LogicalPlan<T>) -> AsyncMongoJoin {
        let rel =
            StorageRelation::from_table::<T>(self.coll.name().to_owned(), None).with_plan(&plan);
        AsyncMongoJoin {
            base_coll: self.coll.clone(),
            group: self.join_group.clone(),
            relation: rel,
            exact_output_total: self.exact_output_total,
            batch_size: self.batch_size,
        }
    }
}

impl<T: MongoEntity> JoinSource for &ScopedAsyncMongoCollection<T> {
    type Backend = AsyncMongoJoin;
    fn join_leaf(self, plan: LogicalPlan<T>) -> AsyncMongoJoin {
        let rel = StorageRelation::from_table::<T>(
            self.inner.coll.name().to_owned(),
            Some(&self.mandatory_scope),
        )
        .with_plan(&plan);
        AsyncMongoJoin {
            base_coll: self.inner.coll.clone(),
            group: self.inner.join_group.clone(),
            relation: rel,
            exact_output_total: self.inner.exact_output_total,
            batch_size: self.inner.batch_size,
        }
    }
}

impl<T: MongoEntity> JoinStart for &AsyncMongoCollection<T> {}
impl<T: MongoEntity> JoinStart for &ScopedAsyncMongoCollection<T> {}

async fn run_async_coll(
    coll: &mongodb::Collection<Document>,
    pipeline: Vec<Document>,
    batch_size: Option<NonZeroU32>,
) -> Result<Vec<Document>, StorageError> {
    let mut aggregate = coll.aggregate(pipeline).collation(simple_collation());
    if let Some(size) = batch_size {
        aggregate = aggregate.batch_size(size.get());
    }
    let mut cursor = aggregate.await.map_err(mongo_error)?;
    let mut docs = Vec::new();
    while cursor.advance().await.map_err(mongo_error)? {
        docs.push(cursor.deserialize_current().map_err(mongo_error)?);
    }
    Ok(docs)
}

/// Semi-join filtered asynchronous MongoDB collection source (`.with` / `.without`).
pub struct AsyncMongoRelated<T> {
    base_coll: mongodb::Collection<Document>,
    group: Arc<()>,
    cross_db: bool,
    relation: StorageRelation<String>,
    exact_output_total: bool,
    batch_size: Option<NonZeroU32>,
    entity: PhantomData<fn() -> T>,
}

impl<T> Clone for AsyncMongoRelated<T> {
    fn clone(&self) -> Self {
        Self {
            base_coll: self.base_coll.clone(),
            group: self.group.clone(),
            cross_db: self.cross_db,
            relation: self.relation.clone(),
            exact_output_total: self.exact_output_total,
            batch_size: self.batch_size,
            entity: PhantomData,
        }
    }
}

impl<T: MongoEntity> AsyncMongoRelated<T> {
    pub fn with_exact_output_total(mut self) -> Self {
        self.exact_output_total = true;
        self
    }

    pub fn with_batch_size(mut self, size: NonZeroU32) -> Self {
        self.batch_size = Some(size);
        self
    }

    async fn open_rows<Out: FromRow>(
        self,
        plan: &LogicalPlan<T>,
    ) -> Result<(RunFacts, MongoRows<T, Out>), StorageError> {
        if self.cross_db {
            return Err(cross_db_refusal());
        }
        let (tpl, params, rels) = lower_relation_to_physical(
            &self.relation,
            plan,
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        )?;
        AsyncMongoCollection::<T>::open_template::<T, Out>(
            &self.base_coll,
            &tpl,
            &params,
            &rels,
            true,
            self.exact_output_total,
            self.batch_size,
        )
        .await
    }

    fn prepare(&self, plan: &LogicalPlan<T>, demand: linqr_storage::Inspection)
        -> Result<(&AsyncMongoRelated<T>, PreparedPipeline), StorageError>
    {
        if self.cross_db {
            return Err(cross_db_refusal());
        }
        let (mut tpl, mut params, rels) = lower_relation_to_physical(&self.relation, plan, demand.demand)?;
        if let Some(n) = demand.bound { bound_template_window(&mut tpl, &mut params, n)?; }
        Ok((self, prepare_pipeline(&tpl, &params, &rels)?))
    }

    async fn run_docs(
        &self,
        plan: &LogicalPlan<T>,
        demand: TerminalDemand,
    ) -> Result<(Arc<MongoArtifact>, Vec<Document>), StorageError> {
        let (source, prepared) = self.prepare(plan, demand.into())?;
        let docs = run_async_coll(&source.base_coll, prepared.pipeline, source.batch_size).await?;
        Ok((prepared.artifact, docs))
    }
}

impl<S: JoinSource<Backend = Self>> RelationshipBackend<S> for AsyncMongoJoin {
    type Filtered = AsyncMongoRelated<S::Entity>;

    fn related(
        left: S,
        plan: LogicalPlan<S::Entity>,
        right: Self,
        on: Result<JoinExpression, EvalError>,
        presence: bool,
    ) -> Self::Filtered {
        let left_leaf = left.join_leaf(plan);
        let cross_db = !Arc::ptr_eq(&left_leaf.group, &right.group);
        AsyncMongoRelated {
            base_coll: left_leaf.base_coll,
            group: left_leaf.group,
            cross_db,
            relation: left_leaf
                .relation
                .with_semi_join(right.relation, on, presence),
            exact_output_total: left_leaf.exact_output_total,
            batch_size: left_leaf.batch_size,
            entity: PhantomData,
        }
    }
}

impl<T: MongoEntity> linqr::inspect::ExplainSource for AsyncMongoRelated<T> {
    type Explanation = ExplainFuture<'static>;

    type Demand = linqr_storage::Inspection;
    fn explain_plan(self, plan: LogicalPlan<T>, demand: Self::Demand, logical: String) -> Self::Explanation {
        Box::pin(async move {
            let (source, prepared) = self.prepare(&plan, demand)?;
            super::inspect::explain(&source.base_coll, prepared, true, logical).await
        })
    }
}

impl<T: MongoEntity> LinqSource for AsyncMongoRelated<T> {
    type Entity = T;
}

impl<T: MongoEntity> JoinSource for AsyncMongoRelated<T> {
    type Backend = AsyncMongoJoin;
    fn join_leaf(self, plan: LogicalPlan<T>) -> AsyncMongoJoin {
        let group = if self.cross_db {
            Arc::new(())
        } else {
            self.group
        };
        AsyncMongoJoin {
            base_coll: self.base_coll,
            group,
            relation: self.relation.with_plan(&plan),
            exact_output_total: self.exact_output_total,
            batch_size: self.batch_size,
        }
    }
}

impl<T: MongoEntity> JoinStart for AsyncMongoRelated<T> {}

impl<T: MongoEntity> AsyncExecutor for AsyncMongoRelated<T> {
    type Error = StorageError;
    type FetchFuture<Out: FromRow> = TryMapFuture<
        BoxFuture<'static, Result<(Arc<MongoArtifact>, Vec<Document>), StorageError>>,
        fn((Arc<MongoArtifact>, Vec<Document>)) -> Result<Vec<Out>, StorageError>,
    >;

    fn fetch_async<Out: FromRow>(
        self,
        plan: LogicalPlan<T>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        let fut: BoxFuture<'static, Result<(Arc<MongoArtifact>, Vec<Document>), StorageError>> =
            Box::pin(async move { self.run_docs(&plan, fetch.into()).await });
        TryMapFuture::new(fut, |(art, docs)| {
            docs.iter()
                .map(|doc| decode_out::<T, Out>(&art, doc))
                .collect()
        })
    }
}

impl<T: MongoEntity> Terminals for AsyncMongoRelated<T> {
    type Count = BoxFuture<'static, Result<usize, StorageError>>;
    type Exists = BoxFuture<'static, Result<bool, StorageError>>;

    fn run_count(self, plan: LogicalPlan<T>) -> Self::Count {
        Box::pin(async move {
            let (_, docs) = self.run_docs(&plan, TerminalDemand::Count).await?;
            decode_count_docs(&docs)
        })
    }

    fn run_exists(self, plan: LogicalPlan<T>) -> Self::Exists {
        Box::pin(async move {
            let (_, docs) = self.run_docs(&plan, TerminalDemand::Exists).await?;
            Ok(!docs.is_empty())
        })
    }
}

impl<T: MongoEntity> CardinalitySource for AsyncMongoRelated<T> {
    type Decision = BoxFuture<'static, Result<bool, StorageError>>;

    fn run_cardinality(self, plan: LogicalPlan<T>, question: Cardinality) -> Self::Decision {
        Box::pin(async move {
            if self.cross_db {
                return Err(cross_db_refusal());
            }
            let bound = question.bound();
            let (tpl, params, rels) = if i64::try_from(bound).is_ok() {
                lower_relation_bounded_count(&self.relation, &plan, bound)?
            } else {
                lower_relation_to_physical(&self.relation, &plan, TerminalDemand::Count)?
            };
            if let Some(answer) = question.decisive(0) {
                return Ok(answer);
            }
            let pipeline = prepare_pipeline(&tpl, &params, &rels)?.pipeline;
            let docs = run_async_coll(&self.base_coll, pipeline, self.batch_size).await?;
            Ok(question.finish(decode_count_docs(&docs)?))
        })
    }
}

impl<T: MongoEntity> AggregateSource for AsyncMongoRelated<T> {
    type AggregateResult<Out: FromRow> = TryMapFuture<
        BoxFuture<'static, Result<Vec<Scalar>, StorageError>>,
        fn(Vec<Scalar>) -> Result<Out, StorageError>,
    >;

    fn run_aggregate<Out: FromRow>(
        self,
        plan: LogicalPlan<T>,
        ops: Vec<AggregateOp>,
    ) -> Self::AggregateResult<Out> {
        let fut: BoxFuture<'static, Result<Vec<Scalar>, StorageError>> = Box::pin(async move {
            let (art, docs) = self.run_docs(&plan, TerminalDemand::Aggregate(ops)).await?;
            decode_aggregate_docs(&art, &docs)
        });
        TryMapFuture::new(fut, |scalars| {
            Out::try_from_row(&mut scalars.into_iter()).map_err(StorageError::engine)
        })
    }
}

impl<T: MongoEntity, Out: FromRow, M> PagingSource<Out, M> for AsyncMongoRelated<T> {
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
        AsyncPager::new(Box::pin(async move { self.open_rows(&plan).await }))
    }
}

impl<T: MongoEntity, Out: FromRow, M> WatchSource<Out, M> for AsyncMongoRelated<T> {
    type Item = Out;
    type Error = StorageError;
    type Run<'a>
        = MongoWatch<'a>
    where
        Self: 'a,
        M: 'a;

    fn run_watch<'a>(self, plan: Plan<T, Out, M>, watcher: Watcher<'a, Out>) -> Self::Run<'a>
    where
        Self: 'a,
        Out: 'a,
        M: 'a,
    {
        Box::pin(async move {
            let (facts, rows) = self.open_rows(&plan).await?;
            watcher.deliver_async(facts, rows).await
        })
    }
}

/// Joined multi-collection asynchronous MongoDB source produced by `.join(..).select(..)`.
pub struct AsyncMongoJoined<Shape: Queryable> {
    tree: JoinTree<AsyncMongoJoin>,
    _shape: PhantomData<fn() -> Shape>,
}

impl<Shape: Queryable> Clone for AsyncMongoJoined<Shape> {
    fn clone(&self) -> Self {
        Self {
            tree: self.tree.clone(),
            _shape: PhantomData,
        }
    }
}

impl<Shape: Queryable> AsyncMongoJoined<Shape> {
    pub fn new(tree: JoinTree<AsyncMongoJoin>) -> Self {
        Self {
            tree,
            _shape: PhantomData,
        }
    }

    async fn open_rows<Out: FromRow>(
        self,
        plan: &LogicalPlan<Shape>,
    ) -> Result<(RunFacts, MongoRows<Shape, Out>), StorageError> {
        let (first, tpl, params, rels) = lower_mongo_join(
            &self.tree,
            plan,
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
            |leaf| (&leaf.group, &leaf.relation),
        )?;
        AsyncMongoCollection::<Shape>::open_template::<Shape, Out>(
            &first.base_coll,
            &tpl,
            &params,
            &rels,
            true,
            first.exact_output_total,
            first.batch_size,
        )
        .await
    }

    fn prepare(&self, plan: &LogicalPlan<Shape>, demand: linqr_storage::Inspection)
        -> Result<(&AsyncMongoJoin, PreparedPipeline), StorageError>
    {
        let (first, mut tpl, mut params, rels) = lower_mongo_join(&self.tree, plan, demand.demand, |leaf| {
            (&leaf.group, &leaf.relation)
        })?;
        if let Some(n) = demand.bound { bound_template_window(&mut tpl, &mut params, n)?; }
        Ok((first, prepare_pipeline(&tpl, &params, &rels)?))
    }

    async fn run_docs(
        &self,
        plan: &LogicalPlan<Shape>,
        demand: TerminalDemand,
    ) -> Result<(Arc<MongoArtifact>, Vec<Document>), StorageError> {
        let (source, prepared) = self.prepare(plan, demand.into())?;
        let docs = run_async_coll(&source.base_coll, prepared.pipeline, source.batch_size).await?;
        Ok((prepared.artifact, docs))
    }
}

impl<Shape: Queryable> linqr::inspect::ExplainSource for AsyncMongoJoined<Shape> {
    type Explanation = ExplainFuture<'static>;

    type Demand = linqr_storage::Inspection;
    fn explain_plan(self, plan: LogicalPlan<Shape>, demand: Self::Demand, logical: String) -> Self::Explanation {
        Box::pin(async move {
            let (source, prepared) = self.prepare(&plan, demand)?;
            super::inspect::explain(&source.base_coll, prepared, true, logical).await
        })
    }
}

impl<Shape: Queryable> LinqSource for AsyncMongoJoined<Shape> {
    type Entity = Shape;
}

impl<Shape: Queryable> JoinedTreeSource for AsyncMongoJoined<Shape> {
    type Backend = AsyncMongoJoin;
    fn join_tree(&self) -> Option<&JoinTree<Self::Backend>> {
        Some(&self.tree)
    }
}

impl JoinBackend for AsyncMongoJoin {
    type Sum<V: SumTotal> = BoxFuture<'static, Result<V, StorageError>>;
    type Source<Shape: Queryable> = AsyncMongoJoined<Shape>;

    fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape> {
        AsyncMongoJoined::new(tree)
    }

    fn sum<Shape: Queryable, V: SumTotal>(
        tree: JoinTree<Self>,
        measure: Result<(LogicalPlan<Shape>, ExprId), EvalError>,
    ) -> Self::Sum<V> {
        Box::pin(async move {
            let (plan, expr) = measure?;
            Self::into_source(tree).run_expr_sum(plan, expr).await
        })
    }
}

impl<Shape: Queryable> AsyncExecutor for AsyncMongoJoined<Shape> {
    type Error = StorageError;
    type FetchFuture<Out: FromRow> = TryMapFuture<
        BoxFuture<'static, Result<(Arc<MongoArtifact>, Vec<Document>), StorageError>>,
        fn((Arc<MongoArtifact>, Vec<Document>)) -> Result<Vec<Out>, StorageError>,
    >;

    fn fetch_async<Out: FromRow>(
        self,
        plan: LogicalPlan<Shape>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        let fut: BoxFuture<'static, Result<(Arc<MongoArtifact>, Vec<Document>), StorageError>> =
            Box::pin(async move { self.run_docs(&plan, fetch.into()).await });
        TryMapFuture::new(fut, |(art, docs)| {
            docs.iter()
                .map(|doc| decode_out::<Shape, Out>(&art, doc))
                .collect()
        })
    }
}

impl<Shape: Queryable> Terminals for AsyncMongoJoined<Shape> {
    type Count = BoxFuture<'static, Result<usize, StorageError>>;
    type Exists = BoxFuture<'static, Result<bool, StorageError>>;

    fn run_count(self, plan: LogicalPlan<Shape>) -> Self::Count {
        Box::pin(async move {
            let (_, docs) = self.run_docs(&plan, TerminalDemand::Count).await?;
            decode_count_docs(&docs)
        })
    }

    fn run_exists(self, plan: LogicalPlan<Shape>) -> Self::Exists {
        Box::pin(async move {
            let (_, docs) = self.run_docs(&plan, TerminalDemand::Exists).await?;
            Ok(!docs.is_empty())
        })
    }
}

impl<Shape: Queryable> CardinalitySource for AsyncMongoJoined<Shape> {
    type Decision = BoxFuture<'static, Result<bool, StorageError>>;

    fn run_cardinality(self, plan: LogicalPlan<Shape>, question: Cardinality) -> Self::Decision {
        let tree = self.tree;
        Box::pin(async move {
            let bound = question.bound();
            let (first, mut tpl, mut params, rels) =
                lower_mongo_join(&tree, &plan, TerminalDemand::Count, |leaf| {
                    (&leaf.group, &leaf.relation)
                })?;
            if i64::try_from(bound).is_ok() {
                bound_template_window(&mut tpl, &mut params, bound)?;
            }
            if let Some(answer) = question.decisive(0) {
                return Ok(answer);
            }
            let pipeline = prepare_pipeline(&tpl, &params, &rels)?.pipeline;
            let docs = run_async_coll(&first.base_coll, pipeline, first.batch_size).await?;
            Ok(question.finish(decode_count_docs(&docs)?))
        })
    }
}

impl<Shape: Queryable> AggregateSource for AsyncMongoJoined<Shape> {
    type AggregateResult<Out: FromRow> = TryMapFuture<
        BoxFuture<'static, Result<Vec<Scalar>, StorageError>>,
        fn(Vec<Scalar>) -> Result<Out, StorageError>,
    >;

    fn run_aggregate<Out: FromRow>(
        self,
        plan: LogicalPlan<Shape>,
        ops: Vec<AggregateOp>,
    ) -> Self::AggregateResult<Out> {
        let fut: BoxFuture<'static, Result<Vec<Scalar>, StorageError>> = Box::pin(async move {
            let (art, docs) = self.run_docs(&plan, TerminalDemand::Aggregate(ops)).await?;
            decode_aggregate_docs(&art, &docs)
        });
        TryMapFuture::new(fut, |scalars| {
            Out::try_from_row(&mut scalars.into_iter()).map_err(StorageError::engine)
        })
    }
}

impl<Shape: Queryable, Out: FromRow, M> PagingSource<Out, M> for AsyncMongoJoined<Shape> {
    type Pager<'a>
        = MongoPager<'a, Shape, Out>
    where
        Self: 'a,
        M: 'a;

    fn open_pager<'a>(self, plan: Plan<Shape, Out, M>) -> Self::Pager<'a>
    where
        Self: 'a,
        Out: 'a,
        M: 'a,
    {
        AsyncPager::new(Box::pin(async move { self.open_rows(&plan).await }))
    }
}

impl<Shape: Queryable, Out: FromRow, M> WatchSource<Out, M> for AsyncMongoJoined<Shape> {
    type Item = Out;
    type Error = StorageError;
    type Run<'a>
        = MongoWatch<'a>
    where
        Self: 'a,
        M: 'a;

    fn run_watch<'a>(self, plan: Plan<Shape, Out, M>, watcher: Watcher<'a, Out>) -> Self::Run<'a>
    where
        Self: 'a,
        Out: 'a,
        M: 'a,
    {
        Box::pin(async move {
            let (facts, rows) = self.open_rows(&plan).await?;
            watcher.deliver_async(facts, rows).await
        })
    }
}
