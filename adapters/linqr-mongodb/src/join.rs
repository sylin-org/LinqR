use super::*;
use linqr::join::{JoinBackend, JoinExpression, JoinSource, JoinStart, JoinTree};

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
        }
    }
}

#[doc(hidden)]
pub struct MongoJoin {
    collection: mongodb::sync::Collection<Document>,
    group: Arc<()>,
    source: Box<dyn FnOnce() -> Result<Vec<Document>, StorageError> + Send>,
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
                fold_fields: None,
            };
            let mut pipeline = Vec::new();
            cx.compile_blocks(&mut pipeline)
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
    }
    .bind(params)
}

fn expression_template(expr: &JoinExpression, total: ValueKind) -> PhysicalTemplate {
    PhysicalTemplate {
        schema: expr.schema,
        nodes: expr.arena.nodes.clone(),
        param_kinds: Vec::new(),
        blocks: Vec::new(),
        demand: TerminalDemand::Sum {
            expr: expr.root,
            total,
        },
    }
}

struct Pipeline {
    collection: mongodb::sync::Collection<Document>,
    group: Arc<()>,
    stages: Vec<Document>,
}

fn compile(tree: JoinTree<MongoJoin>) -> Result<Pipeline, StorageError> {
    use mongodb::bson::doc;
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
                fold_fields: None,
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
            let (left_key, right_key) = on.equality_keys(left_width)?;
            let mut input = compile(*left)?;
            if !Arc::ptr_eq(&input.group, &right.group) {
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
            let right_path =
                on.schema.col(FieldId(right_key.0 + left_width as u16)).path[1..].join(".");
            let mut foreign = (right.source)()?;
            foreign.push(doc! { "$match": { "$expr": { "$and": [
                { "$ne": [ { "$ifNull": [ "$$key", Bson::Null ] }, Bson::Null ] },
                { "$eq": [ format!("${right_path}"), "$$key" ] }
            ] } } });

            // Wrap user documents before adding fields. Unwind immediately after lookup;
            // the server can coalesce these stages without building an intermediate array.
            input.stages.extend([
                doc! { "$replaceWith": { "left": "$$ROOT" } },
                doc! { "$lookup": {
                    "from": right.collection.name(),
                    "let": { "key": format!("$left.{left_path}") },
                    "pipeline": foreign,
                    "as": "right",
                } },
                doc! { "$unwind": "$right" },
                // Each pair has its own position, even when one left row has many matches.
                doc! { "$set": { "_id": { "left": "$left._id", "right": "$right._id" } } },
            ]);
            Ok(input)
        }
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
            fold_fields: None,
        };
        let mut stages = Vec::new();
        cx.sum_pipeline(measure.root, total, &[], &mut stages)
            .map_err(StorageError::unsupported)?;
        input
            .stages
            .extend(bind_stages(stages, &measure.arena.params)?);
        sum::read_sum(&input.collection, input.stages, total, true).map(V::from_scalar)
    }
}
