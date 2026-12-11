use super::*;
use linqr::group::SumTotal;
use linqr::join::{
    JoinBackend, JoinExpression, JoinSource, JoinStart, JoinTree, RelationshipBackend,
};
use mongodb::bson::doc;

/// Opens collections that can participate in one native MongoDB join.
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

    pub fn collection<T: MongoEntity>(&self, name: &str) -> MongoCollection<T> {
        MongoCollection {
            coll: self.database.collection(name),
            _entity: PhantomData,
            join_group: self.join_group.clone(),
            simple_collation: false,
        }
    }
}

#[doc(hidden)]
pub struct MongoJoin {
    collection: mongodb::sync::Collection<Document>,
    group: Arc<()>,
    source: Box<dyn Fn() -> Result<Vec<Document>, StorageError> + Send>,
}

fn refusal(reason: &'static str) -> StorageError {
    StorageError::unsupported(MongoRefusal::Operator(reason))
}

fn join_source<T: MongoEntity>(
    handle: &MongoCollection<T>,
    scope: Option<&Plan<T>>,
    plan: LogicalPlan<T>,
) -> MongoJoin {
    let scope = scope.cloned();
    MongoJoin {
        collection: handle.coll.clone(),
        group: handle.join_group.clone(),
        source: Box::new(move || {
            let demand = TerminalDemand::Rows(ProjectionShape::AllEntityColumns);
            let (template, params) = lower_to_physical(scope.as_ref(), &plan, demand);
            if !template.groups.is_empty() {
                return Err(refusal("grouping within a joined MongoDB source"));
            }
            if template
                .blocks
                .iter()
                .any(|block| matches!(block.ordering, PhysicalOrdering::By(_)))
            {
                return Err(refusal("explicit ordering within a joined MongoDB source"));
            }
            if template
                .blocks
                .iter()
                .filter_map(|b| b.filter)
                .any(|f| expression_is_fallible(&template.nodes, f))
            {
                return Err(refusal("fallible filter within a joined MongoDB source"));
            }
            let cx = Cx {
                tpl: &template,
                fold: None,
            };
            let mut pipeline = Vec::new();
            cx.compile_block_slice(&template.blocks, &mut pipeline)
                .map_err(StorageError::unsupported)?;
            bind_stages(pipeline, &params)
        }),
    }
}

impl<T: MongoEntity> JoinSource for &MongoCollection<T> {
    type Backend = MongoJoin;
    fn join_leaf(self, plan: LogicalPlan<T>) -> MongoJoin {
        join_source(self, None, plan)
    }
}

impl<T: MongoEntity> JoinSource for &ScopedMongoCollection<T> {
    type Backend = MongoJoin;
    fn join_leaf(self, plan: LogicalPlan<T>) -> MongoJoin {
        join_source(&self.inner, Some(&self.mandatory_scope), plan)
    }
}

impl<T: MongoEntity> JoinStart for &MongoCollection<T> {}
impl<T: MongoEntity> JoinStart for &ScopedMongoCollection<T> {}

fn bind_stages(stages: Vec<Tpl>, params: &[Scalar]) -> Result<Vec<Document>, StorageError> {
    MongoArtifact {
        pipeline: stages,
        outputs: Vec::new(),
        projected: None,
        empty_defaults: None,
    }
    .bind(params)
}

fn expression_template(expr: &JoinExpression, total: ValueKind) -> PhysicalTemplate {
    PhysicalTemplate {
        schema: expr.schema,
        nodes: expr.arena.nodes.clone(),
        param_kinds: Vec::new(),
        groups: Vec::new(),
        blocks: Vec::new(),
        demand: TerminalDemand::Aggregate(vec![AggregateOp::Sum {
            expr: expr.root,
            total,
        }]),
    }
}

struct Pipeline {
    collection: mongodb::sync::Collection<Document>,
    group: Arc<()>,
    stages: Vec<Document>,
}

fn compile(tree: JoinTree<MongoJoin>) -> Result<Pipeline, StorageError> {
    match tree {
        JoinTree::Invalid(error) => Err(error.into()),
        JoinTree::Source(MongoJoin {
            collection,
            group,
            source,
        }) => Ok(Pipeline {
            collection,
            group,
            stages: source()?,
        }),
        JoinTree::Filter(input, filter) => {
            if filter.arena.is_fallible(filter.root) {
                return Err(refusal("fallible filter after a MongoDB join"));
            }
            let mut input = compile(*input)?;
            let template = expression_template(&filter, ValueKind::I64);
            let cx = Cx {
                tpl: &template,
                fold: None,
            };
            input.stages.extend(bind_stages(
                vec![d([("$match", cx.matcher(filter.root))])],
                &filter.arena.params,
            )?);
            Ok(input)
        }
        JoinTree::Inner {
            left,
            right,
            on,
            left_width,
        } => {
            let keys = on.equality_keys(left_width)?;
            let mut input = compile(*left)?;
            let lookup = lookup(&input.group, &right, &on, left_width, keys, false)?;

            // Wrap user documents before adding fields. Unwind immediately after lookup;
            // the server can coalesce these stages without building an intermediate array.
            input.stages.extend([
                doc! { "$replaceWith": { "left": "$$ROOT" } },
                lookup,
                doc! { "$unwind": "$right" },
                // Each pair has its own position, even when one left row has many matches.
                doc! { "$set": { "_id": { "left": "$left._id", "right": "$right._id" } } },
            ]);
            Ok(input)
        }
    }
}

fn lookup(
    group: &Arc<()>,
    right: &MongoJoin,
    on: &JoinExpression,
    left_width: usize,
    (left_key, right_key): (FieldId, FieldId),
    existence_only: bool,
) -> Result<Document, StorageError> {
    if !Arc::ptr_eq(group, &right.group) {
        return Err(refusal(
            "joining MongoDB handles from different database bindings",
        ));
    }
    let column = on.schema.col(left_key);
    if !matches!(
        column.ty,
        ColType::I64 | ColType::U64 | ColType::Text | ColType::Bool
    ) {
        return Err(refusal("MongoDB join key type"));
    }
    let left_path = column.path[1..].join(".");
    let right_path = on.schema.col(FieldId(right_key.0 + left_width as u16)).path[1..].join(".");
    let mut foreign = (right.source)()?;
    foreign.push(doc! { "$match": { "$expr": { "$and": [
        { "$ne": [ { "$ifNull": [ "$$key", Bson::Null ] }, Bson::Null ] },
        { "$eq": [ format!("${right_path}"), "$$key" ] }
    ] } } });
    if existence_only {
        foreign.extend([
            doc! { "$limit": 1 },
            doc! { "$project": { "_id": 0, "matched": { "$literal": true } } },
        ]);
    }
    Ok(doc! { "$lookup": {
        "from": right.collection.name(),
        "let": { "key": format!("$left.{left_path}") },
        "pipeline": foreign,
        "as": "right",
    } })
}

#[doc(hidden)]
pub struct MongoRelated<T> {
    left: MongoJoin,
    right: MongoJoin,
    on: Result<JoinExpression, EvalError>,
    presence: bool,
    entity: PhantomData<fn() -> T>,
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
        MongoRelated {
            left: left.join_leaf(plan),
            right,
            on,
            presence,
            entity: PhantomData,
        }
    }
}

impl<T: MongoEntity> MongoRelated<T> {
    fn execute<R>(
        &self,
        plan: &LogicalPlan<T>,
        demand: TerminalDemand,
        terminal: impl FnOnce(&MongoCollection<T>, &MongoArtifact, &[Scalar]) -> Result<R, StorageError>,
    ) -> Result<R, StorageError> {
        let on = self
            .on
            .as_ref()
            .map_err(|error| StorageError::from(error.clone()))?;
        let keys = on.equality_keys(T::LEAVES)?;
        let mut stages = (self.left.source)()?;
        stages.extend([
            doc! { "$replaceWith": { "left": "$$ROOT" } },
            lookup(&self.left.group, &self.right, on, T::LEAVES, keys, true)?,
            doc! { "$match": { "right.0": { "$exists": self.presence } } },
            doc! { "$replaceWith": "$left" },
        ]);
        let (template, params) = lower_to_physical(None, plan, demand);
        let (outer, _) = compile_cached_mongo(&template).map_err(StorageError::unsupported)?;
        let mut pipeline: Vec<_> = stages.into_iter().map(lit).collect();
        pipeline.extend(outer.pipeline.iter().cloned());
        let artifact = MongoArtifact {
            pipeline,
            outputs: outer.outputs.clone(),
            projected: outer.projected,
            empty_defaults: outer.empty_defaults.clone(),
        };
        let collection = MongoCollection {
            coll: self.left.collection.clone(),
            join_group: self.left.group.clone(),
            _entity: PhantomData,
            simple_collation: true,
        };
        terminal(&collection, &artifact, &params)
    }
}

impl<T: MongoEntity> LinqSource for MongoRelated<T> {
    type Entity = T;
}

impl<T: MongoEntity> Executor for MongoRelated<T> {
    type Error = StorageError;

    fn fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<T>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, StorageError> {
        self.execute(plan, fetch.into(), MongoCollection::exec_out)
    }

    fn count(&self, plan: &LogicalPlan<T>) -> Result<usize, StorageError> {
        self.execute(plan, TerminalDemand::Count, MongoCollection::exec_count)
    }

    fn exists(&self, plan: &LogicalPlan<T>) -> Result<bool, StorageError> {
        self.execute(plan, TerminalDemand::Exists, MongoCollection::exec_exists)
    }
}

impl<T: MongoEntity> linqr_storage::AsyncExecutor for MongoRelated<T> {
    type Error = StorageError;
    type FetchFuture<Out: FromRow> = linqr_storage::SyncFetchFuture<Self, Out>;

    fn fetch_async<Out: FromRow>(
        self,
        plan: LogicalPlan<T>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        linqr_storage::SyncFetchFuture::new(self, plan, fetch)
    }
}

impl<T: MongoEntity> Terminals for MongoRelated<T> {
    type Count = Ready<Result<usize, StorageError>>;
    type Exists = Ready<Result<bool, StorageError>>;

    fn run_count(self, plan: LogicalPlan<T>) -> Self::Count {
        ready(Executor::count(&self, &plan))
    }

    fn run_exists(self, plan: LogicalPlan<T>) -> Self::Exists {
        ready(Executor::exists(&self, &plan))
    }
}

impl JoinBackend for MongoJoin {
    type Error = StorageError;

    fn sum<V: SumTotal>(tree: JoinTree<Self>, measure: JoinExpression) -> Result<V, StorageError> {
        let total = match V::COL {
            ColType::I64 => ValueKind::I64,
            ColType::U64 => ValueKind::U64,
            ColType::F64 => ValueKind::F64,
            _ => return Err(refusal("sum output type")),
        };
        let mut input = compile(tree)?;
        let template = expression_template(&measure, total);
        let cx = Cx {
            tpl: &template,
            fold: None,
        };
        let mut stages = Vec::new();
        let op = AggregateOp::Sum {
            expr: measure.root,
            total,
        };
        cx.compile_aggregate_demand(&[op], &[], &mut stages)
            .map_err(StorageError::unsupported)?;
        input
            .stages
            .extend(bind_stages(stages, &measure.arena.params)?);
        let val = sum::read_single_aggregate(
            &input.collection,
            input.stages,
            ValueType::of(total, false),
            op.empty_scalar(),
            true,
        )?;
        V::try_from_scalar(val).map_err(StorageError::engine)
    }
}
