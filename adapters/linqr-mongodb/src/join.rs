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
use linqr::paging::{AsyncPager, AsyncRows, PagingSource};
use linqr::watch::{WatchSource, Watcher};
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

// Select the first collection for execution and verify that every leaf shares
// its database binding. The storage layer receives only backed relations.
fn extract_join_tree<Leaf>(
    tree: &JoinTree<Leaf>,
    binding: fn(&Leaf) -> (&Arc<()>, &StorageRelation<String>),
) -> Result<(&Leaf, JoinTree<StorageRelation<String>>), StorageError> {
    fn walk<'a, Leaf>(
        tree: &'a JoinTree<Leaf>,
        bind: &mut impl FnMut(&'a Leaf) -> Result<StorageRelation<String>, StorageError>,
    ) -> Result<JoinTree<StorageRelation<String>>, StorageError> {
        Ok(match tree {
            JoinTree::Invalid(err) => JoinTree::Invalid(err.clone()),
            JoinTree::Source(leaf) => JoinTree::Source(bind(leaf)?),
            JoinTree::Filter(inner, expr) => {
                JoinTree::Filter(Box::new(walk(inner, bind)?), expr.clone())
            }
            JoinTree::Inner {
                left,
                right,
                on,
                left_width,
            } => JoinTree::Inner {
                left: Box::new(walk(left, bind)?),
                right: bind(right)?,
                on: on.clone(),
                left_width: *left_width,
            },
        })
    }

    let mut first = None;
    let mapped = walk(tree, &mut |leaf| {
        let (group, relation) = binding(leaf);
        if let Some(first_leaf) = first {
            if !Arc::ptr_eq(binding(first_leaf).0, group) {
                return Err(cross_db_refusal());
            }
        } else {
            first = Some(leaf);
        }
        Ok(relation.clone())
    })?;
    if let Some(first) = first {
        return Ok((first, mapped));
    }
    match mapped {
        JoinTree::Invalid(err) => Err(err.into()),
        _ => Err(cross_db_refusal()),
    }
}

fn extract_sync_join_tree(
    tree: &JoinTree<MongoJoin>,
) -> Result<
    (
        mongodb::sync::Collection<Document>,
        JoinTree<StorageRelation<String>>,
    ),
    StorageError,
> {
    let (first, mapped) = extract_join_tree(tree, |leaf| (&leaf.group, &leaf.relation))?;
    Ok((first.base_coll.clone(), mapped))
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
        let (art, pipeline) = prepare_pipeline(&tpl, &params, &rels)?;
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
        if let Some(answer) = question.decisive(0) {
            return Ok(answer);
        }
        let bound = question.bound();
        let selected = if i64::try_from(bound).is_ok() {
            let (tpl, params, rels) = lower_relation_bounded_count(&self.relation, &plan, bound)?;
            let (_, pipeline) = prepare_pipeline(&tpl, &params, &rels)?;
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
        let (coll, mapped) = extract_sync_join_tree(&self.tree)?;
        let (tpl, params, rels) = lower_join_to_physical(&mapped, plan, demand)?;
        let (art, pipeline) = prepare_pipeline(&tpl, &params, &rels)?;
        let docs = run_sync_coll(&coll, pipeline)?;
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
    type Error = StorageError;
    type Source<Shape: Queryable> = MongoJoined<Shape>;

    fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape> {
        MongoJoined::new(tree)
    }

    fn sum<V: SumTotal>(tree: JoinTree<Self>, measure: JoinExpression) -> Result<V, StorageError> {
        let (coll, mapped) = extract_sync_join_tree(&tree)?;
        let (tpl, params, rels) = lower_join_sum_to_physical(&mapped, &measure, V::KIND)?;
        let (art, pipeline) = prepare_pipeline(&tpl, &params, &rels)?;
        let docs = run_sync_coll(&coll, pipeline)?;
        let mut scalars = decode_aggregate_docs(&art, &docs)?;
        let scalar = scalars
            .pop()
            .ok_or_else(|| engine("MongoDB join sum returned zero columns"))?;
        V::try_from_scalar(scalar).map_err(StorageError::engine)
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
        if let Some(answer) = question.decisive(0) {
            return Ok(answer);
        }
        let bound = question.bound();
        let selected = if i64::try_from(bound).is_ok() {
            let (coll, mapped) = extract_sync_join_tree(&self.tree)?;
            let (tpl, params, rels) = lower_join_bounded_count(&mapped, &plan, bound)?;
            let (_, pipeline) = prepare_pipeline(&tpl, &params, &rels)?;
            let docs = run_sync_coll(&coll, pipeline)?;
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

fn extract_async_join_tree(
    tree: &JoinTree<AsyncMongoJoin>,
) -> Result<
    (
        mongodb::Collection<Document>,
        bool,
        Option<NonZeroU32>,
        JoinTree<StorageRelation<String>>,
    ),
    StorageError,
> {
    let (first, mapped) = extract_join_tree(tree, |leaf| (&leaf.group, &leaf.relation))?;
    Ok((
        first.base_coll.clone(),
        first.exact_output_total,
        first.batch_size,
        mapped,
    ))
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

    async fn run_docs(
        &self,
        plan: &LogicalPlan<T>,
        demand: TerminalDemand,
    ) -> Result<(Arc<MongoArtifact>, Vec<Document>), StorageError> {
        if self.cross_db {
            return Err(cross_db_refusal());
        }
        let (tpl, params, rels) = lower_relation_to_physical(&self.relation, plan, demand)?;
        let (art, pipeline) = prepare_pipeline(&tpl, &params, &rels)?;
        let docs = run_async_coll(&self.base_coll, pipeline, self.batch_size).await?;
        Ok((art, docs))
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
            if let Some(answer) = question.decisive(0) {
                return Ok(answer);
            }
            let bound = question.bound();
            let (tpl, params, rels) = if i64::try_from(bound).is_ok() {
                lower_relation_bounded_count(&self.relation, &plan, bound)?
            } else {
                lower_relation_to_physical(&self.relation, &plan, TerminalDemand::Count)?
            };
            let (_, pipeline) = prepare_pipeline(&tpl, &params, &rels)?;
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
        AsyncPager::new(Box::pin(async move {
            if self.cross_db {
                return Err(cross_db_refusal());
            }
            let (tpl, params, rels) = lower_relation_to_physical(
                &self.relation,
                &plan,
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
        }))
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
            if self.cross_db {
                return Err(cross_db_refusal());
            }
            let (tpl, params, rels) = lower_relation_to_physical(
                &self.relation,
                &plan,
                TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
            )?;
            let (facts, mut rows) = AsyncMongoCollection::<T>::open_template::<T, Out>(
                &self.base_coll,
                &tpl,
                &params,
                &rels,
                true,
                self.exact_output_total,
                self.batch_size,
            )
            .await?;
            let mut observer = watcher.begin(facts);
            while let Some(row) = rows.next().await? {
                observer.emit(row);
            }
            Ok(observer.finish())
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

    async fn run_docs(
        &self,
        plan: &LogicalPlan<Shape>,
        demand: TerminalDemand,
    ) -> Result<(Arc<MongoArtifact>, Vec<Document>), StorageError> {
        let (coll, _, batch_size, mapped) = extract_async_join_tree(&self.tree)?;
        let (tpl, params, rels) = lower_join_to_physical(&mapped, plan, demand)?;
        let (art, pipeline) = prepare_pipeline(&tpl, &params, &rels)?;
        let docs = run_async_coll(&coll, pipeline, batch_size).await?;
        Ok((art, docs))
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
    type Error = StorageError;
    type Source<Shape: Queryable> = AsyncMongoJoined<Shape>;

    fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape> {
        AsyncMongoJoined::new(tree)
    }

    fn sum<V: SumTotal>(tree: JoinTree<Self>, measure: JoinExpression) -> Result<V, StorageError> {
        let (coll, _, batch_size, mapped) = extract_async_join_tree(&tree)?;
        let (tpl, params, rels) = lower_join_sum_to_physical(&mapped, &measure, V::KIND)?;
        let (art, pipeline) = prepare_pipeline(&tpl, &params, &rels)?;
        let fut = async move {
            let docs = run_async_coll(&coll, pipeline, batch_size).await?;
            let mut scalars = decode_aggregate_docs(&art, &docs)?;
            let scalar = scalars
                .pop()
                .ok_or_else(|| engine("MongoDB join sum returned zero columns"))?;
            V::try_from_scalar(scalar).map_err(StorageError::engine)
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => match handle.runtime_flavor() {
                tokio::runtime::RuntimeFlavor::MultiThread => {
                    tokio::task::block_in_place(|| handle.block_on(fut))
                }
                _ => Err(StorageError::unsupported(
                    MongoRefusal::SyncSumOnCurrentThreadRuntime,
                )),
            },
            Err(_) => {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(engine)?;
                rt.block_on(fut)
            }
        }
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
            if let Some(answer) = question.decisive(0) {
                return Ok(answer);
            }
            let bound = question.bound();
            let (coll, _, batch_size, mapped) = extract_async_join_tree(&tree)?;
            let (tpl, params, rels) = if i64::try_from(bound).is_ok() {
                lower_join_bounded_count(&mapped, &plan, bound)?
            } else {
                lower_join_to_physical(&mapped, &plan, TerminalDemand::Count)?
            };
            let (_, pipeline) = prepare_pipeline(&tpl, &params, &rels)?;
            let docs = run_async_coll(&coll, pipeline, batch_size).await?;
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
        let tree = self.tree;
        AsyncPager::new(Box::pin(async move {
            let (coll, exact_output_total, batch_size, mapped) = extract_async_join_tree(&tree)?;
            let (tpl, params, rels) = lower_join_to_physical(
                &mapped,
                &plan,
                TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
            )?;
            AsyncMongoCollection::<Shape>::open_template::<Shape, Out>(
                &coll,
                &tpl,
                &params,
                &rels,
                true,
                exact_output_total,
                batch_size,
            )
            .await
        }))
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
        let tree = self.tree;
        Box::pin(async move {
            let (coll, exact_output_total, batch_size, mapped) = extract_async_join_tree(&tree)?;
            let (tpl, params, rels) = lower_join_to_physical(
                &mapped,
                &plan,
                TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
            )?;
            let (facts, mut rows) = AsyncMongoCollection::<Shape>::open_template::<Shape, Out>(
                &coll,
                &tpl,
                &params,
                &rels,
                true,
                exact_output_total,
                batch_size,
            )
            .await?;
            let mut observer = watcher.begin(facts);
            while let Some(row) = rows.next().await? {
                observer.emit(row);
            }
            Ok(observer.finish())
        })
    }
}
