//! An in-process JSON document-tree provider for `linqr`.
//!
//! Documents are `serde_json::Value` trees (a nested `1:1` struct is a nested object, an enum is
//! its variant name, bytes are `{"$bytes": "<hex>"}`, and decimals are `{"$decimal": "<norm>"}`).
//! `JsonDocCompiler` delegates structural lowering to [`linqr_document::DocumentCompiler`] and
//! shares its value-free [`ArtifactCache<DocPipeline>`]; an independent JSON pipeline interpreter
//! in [`eval`] executes the compiled [`DocPipeline`] directly over JSON document collections.

mod eval;

pub use linqr_document::{DocPipeline, DocShapeRefusal, DocVal, DocumentCompiler, DocumentResult};

use linqr::cardinality::{Cardinality, CardinalitySource};
use linqr::group::SumTotal;
use linqr::query::IntoFilter;
use linqr::{Decimal, LinqSource, Plan, Queryable};
use linqr_storage::*;

pub use linqr_document::document_cache_stats as jsondoc_cache_stats;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::{ready, Ready};
use std::marker::PhantomData;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

/// Why this adapter declines a query or a value. One travels inside a [`StorageError`] as its
/// source: `error.reason::<JsonDocRefusal>()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JsonDocRefusal {
    /// JSON has no NaN and no infinity.
    NonFiniteFloat,
    /// The shared document pipeline compiler declined the template shape.
    Shape(DocShapeRefusal),
    /// Attempted to join or semi-join collections from different `JsonDocDatabase` instances.
    DifferentDatabase,
    /// The requested collection name does not exist in this `JsonDocDatabase`.
    UnknownCollection(String),
}

impl std::fmt::Display for JsonDocRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JsonDocRefusal::NonFiniteFloat => f.write_str("JSON has no NaN and no infinity"),
            JsonDocRefusal::Shape(e) => write!(f, "{e}"),
            JsonDocRefusal::DifferentDatabase => {
                f.write_str("joining JsonDoc handles from different database instances")
            }
            JsonDocRefusal::UnknownCollection(name) => {
                write!(f, "collection `{name}` does not exist in this JsonDocDatabase")
            }
        }
    }
}
impl std::error::Error for JsonDocRefusal {}

impl From<DocShapeRefusal> for JsonDocRefusal {
    fn from(err: DocShapeRefusal) -> Self {
        JsonDocRefusal::Shape(err)
    }
}

/// Value-free compiled JSON document pipeline artifact (backed by [`linqr_document::DocPipeline`]).
pub type JsonDocArtifact = DocPipeline;

/// Renders a value-free [`DocPipeline`] as inspection JSON (`{"$param": n}`, `{"$relation": slot}`).
pub trait DocPipelineJson {
    fn to_json(&self) -> Value;
}

impl DocPipelineJson for DocPipeline {
    fn to_json(&self) -> Value {
        Value::Array(self.stages.iter().map(eval::doc_val_to_json).collect())
    }
}

pub struct JsonDocCompiler;

impl PlanCompiler for JsonDocCompiler {
    type Artifact = DocPipeline;
    type Refusal = JsonDocRefusal;

    fn compile(tpl: &PhysicalTemplate) -> Result<DocPipeline, JsonDocRefusal> {
        DocumentCompiler::compile(tpl).map_err(JsonDocRefusal::Shape)
    }
}

/// Returns the compiled document pipeline and whether it was a cache hit.
pub fn compile_cached_jsondoc(
    tpl: &PhysicalTemplate,
) -> Result<(Arc<DocPipeline>, bool), JsonDocRefusal> {
    linqr_document::compile_cached_document(tpl).map_err(JsonDocRefusal::Shape)
}

// ============================================================================
// JSON value encoding / decoding
// ============================================================================

/// JSON has no byte string. One is stored as `{"$bytes": "<lowercase hex>"}`.
pub(crate) const BYTES_KEY: &str = "$bytes";
/// JSON has no exact base-10 fixed-point type. One is stored as `{"$decimal": "<normalized>"}`.
pub(crate) const DECIMAL_KEY: &str = "$decimal";

pub(crate) fn bytes_hex(v: &Value) -> Option<&str> {
    v.as_object()
        .filter(|o| o.len() == 1)?
        .get(BYTES_KEY)?
        .as_str()
}

pub(crate) fn decimal_str(v: &Value) -> Option<&str> {
    v.as_object()
        .filter(|o| o.len() == 1)?
        .get(DECIMAL_KEY)?
        .as_str()
}

pub(crate) fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn from_hex(hex: &str) -> Result<Vec<u8>, StorageError> {
    if hex.len() % 2 != 0 {
        return Err(StorageError::engine("odd-length hex byte string"));
    }
    (0..hex.len() / 2)
        .map(|i| {
            u8::from_str_radix(&hex[2 * i..2 * i + 2], 16)
                .map_err(|_| StorageError::engine("invalid hex byte string"))
        })
        .collect()
}

fn bind(p: &Scalar) -> Value {
    match p {
        Scalar::Null => Value::Null,
        Scalar::Bool(b) => json!(b),
        Scalar::I64(n) => json!(n),
        Scalar::U64(n) => json!(n),
        Scalar::Str(s) => json!(s),
        Scalar::Sym(v) => json!(v.name()),
        Scalar::Bytes(b) => json!({ BYTES_KEY: to_hex(b) }),
        Scalar::F64(v) => json!(v.0),
        Scalar::Timestamp(micros) => json!(micros),
        Scalar::Date(days) => json!(days),
        Scalar::Uuid(v) => json!(linqr::Uuid::from_u128(*v).to_string()),
        Scalar::Decimal(d) => json!({ DECIMAL_KEY: d.to_string() }),
        Scalar::List(items) => Value::Array(items.iter().map(bind).collect()),
        Scalar::Invalid(_) => unreachable!("invalid scalars are refused before JSON conversion"),
    }
}

fn unbind(v: Value) -> Result<Scalar, StorageError> {
    Ok(match v {
        Value::Null => Scalar::Null,
        Value::Bool(b) => Scalar::Bool(b),
        Value::String(s) => Scalar::Str(s),
        Value::Number(n) => n
            .as_i64()
            .map(Scalar::I64)
            .or(n.as_u64().map(Scalar::U64))
            .or(n.as_f64().map(|v| Scalar::F64(Real(v))))
            .ok_or_else(|| StorageError::engine("unrepresentable JSON number"))?,
        ref bytes if bytes_hex(bytes).is_some() => {
            Scalar::Bytes(from_hex(bytes_hex(bytes).expect("checked"))?)
        }
        ref dec if decimal_str(dec).is_some() => {
            let text = decimal_str(dec).expect("checked");
            let d = Decimal::from_str(text)
                .map_err(|e| StorageError::engine(format!("invalid decimal `{text}`: {e}")))?;
            Scalar::Decimal(d)
        }
        other => {
            return Err(StorageError::engine(format!(
                "a projected value is never {other}"
            )));
        }
    })
}

/// Decodes a JSON value into the requested [`ValueType`].
fn decode(ty: ValueType, raw: Value) -> Result<Scalar, StorageError> {
    Ok(match (ty.kind, unbind(raw)?) {
        (_, Scalar::Null) => Scalar::Null,
        (ValueKind::Bool, Scalar::Bool(v)) => Scalar::Bool(v),
        (ValueKind::I64, Scalar::I64(v)) => Scalar::I64(v),
        (ValueKind::U64, Scalar::I64(v)) if v >= 0 => Scalar::U64(v as u64),
        (ValueKind::U64, Scalar::U64(v)) => Scalar::U64(v),
        (ValueKind::U64, Scalar::Str(s)) => s
            .parse::<u64>()
            .map(Scalar::U64)
            .map_err(|e| StorageError::engine(e.to_string()))?,
        (ValueKind::Str, Scalar::Str(v)) => Scalar::Str(v),
        (ValueKind::Bytes, Scalar::Bytes(v)) => Scalar::Bytes(v),
        (ValueKind::F64, Scalar::F64(v)) => Scalar::F64(v),
        (ValueKind::F64, Scalar::I64(v)) => Scalar::F64(Real(v as f64)),
        (ValueKind::F64, Scalar::U64(v)) => Scalar::F64(Real(v as f64)),
        (ValueKind::Timestamp, Scalar::I64(v)) => Scalar::Timestamp(v),
        (ValueKind::Date, Scalar::I64(v)) if i32::try_from(v).is_ok() => Scalar::Date(v as i32),
        (ValueKind::Uuid, Scalar::Str(text)) => match linqr::Uuid::parse_str(&text) {
            Some(uuid) => Scalar::Uuid(uuid.as_u128()),
            None => return Err(StorageError::engine(format!("`{text}` is not a UUID"))),
        },
        (ValueKind::Decimal, Scalar::Decimal(d)) => Scalar::Decimal(d),
        (ValueKind::Decimal, Scalar::I64(n)) => Scalar::Decimal(Decimal::from_i64(n)),
        (ValueKind::Decimal, Scalar::U64(n)) => Scalar::Decimal(
            Decimal::try_new(i128::from(n), 0)
                .ok_or_else(|| StorageError::engine("u64 out of Decimal range"))?,
        ),
        (ValueKind::Enum(meta), Scalar::Str(name)) => match enum_value(meta, &name) {
            Some(value) => value,
            None => {
                return Err(StorageError::engine(format!(
                    "`{name}` is not a variant of the stored enum"
                )));
            }
        },
        (kind, raw) => {
            return Err(StorageError::engine(format!(
                "a stored {:?} is not a value of type {kind:?}",
                raw.kind()
            )));
        }
    })
}

pub enum DocOutput {
    /// Whole documents (no projection stage).
    Docs(Vec<Value>),
    /// One list of projected values per document.
    Rows(Vec<Vec<Value>>),
    /// One list of aggregate values across the whole pipeline.
    Aggregate(Vec<Value>),
    Count(usize),
    Exists(bool),
}

pub fn run_pipeline(
    art: &DocPipeline,
    docs: &[Value],
    params: &[Scalar],
) -> Result<DocOutput, StorageError> {
    run_pipeline_multi(art, &[docs], params)
}

pub fn run_pipeline_multi(
    art: &DocPipeline,
    relations: &[&[Value]],
    params: &[Scalar],
) -> Result<DocOutput, StorageError> {
    let out_docs = eval::exec_pipeline_docs(art, relations, params)?;
    let values = |doc: &Value| {
        art.columns()
            .map(|(key, _)| doc.get(key).cloned().unwrap_or(Value::Null))
            .collect()
    };
    Ok(match &art.result {
        DocumentResult::Count => {
            let count = match out_docs.first() {
                None => 0,
                Some(doc) => doc
                    .get("n")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| StorageError::engine("expected a nonnegative document count"))?,
            };
            DocOutput::Count(count)
        }
        DocumentResult::Exists => DocOutput::Exists(!out_docs.is_empty()),
        DocumentResult::Aggregate(defaults) => DocOutput::Aggregate(match out_docs.first() {
            Some(doc) => values(doc),
            None => defaults.iter().map(bind).collect(),
        }),
        DocumentResult::Projected => DocOutput::Rows(out_docs.iter().map(values).collect()),
        DocumentResult::Documents => DocOutput::Docs(out_docs),
    })
}

// ============================================================================
// Entity encoding, store, and multi-collection database
// ============================================================================

/// Every `Queryable` entity is a document entity: the document shape comes from the schema.
pub trait DocEntity: Queryable {}
impl<T: Queryable> DocEntity for T {}

/// The entity as a document tree: one value per column at its schema path, so a nested struct is
/// a nested object and an enum is its variant name.
pub fn to_document<T: Queryable>(row: &T) -> Value {
    let mut doc = Value::Object(Default::default());
    for (col, value) in T::schema().columns.iter().zip(row.leaf_scalars()) {
        let (last, parents) = col.path.split_last().expect("a column has a path");
        let mut cur = &mut doc;
        for seg in parents {
            cur = cur
                .as_object_mut()
                .expect("an object")
                .entry(*seg)
                .or_insert_with(|| Value::Object(Default::default()));
        }
        cur.as_object_mut()
            .expect("an object")
            .insert((*last).to_owned(), bind(&value));
    }
    doc
}

/// The entity read back from a document, column by column. A missing field reads as null.
pub fn from_document<T: Queryable>(doc: &Value) -> Result<T, StorageError> {
    let values = document_values::<T>(doc)?;
    T::try_from_row(&mut values.into_iter()).map_err(StorageError::engine)
}

fn document_values<T: Queryable>(doc: &Value) -> Result<Vec<Scalar>, StorageError> {
    let mut values = Vec::with_capacity(T::LEAVES);
    for col in &T::schema().columns {
        let v = col
            .path
            .iter()
            .try_fold(doc, |cur, seg| cur.get(seg))
            .unwrap_or(&Value::Null);
        values.push(decode(col.value_type(), v.clone())?);
    }
    Ok(values)
}

fn encode_seed<T: DocEntity>(seed: &[T]) -> Result<Vec<Value>, StorageError> {
    for row in seed {
        let leaves = row.try_leaf_scalars().map_err(StorageError::value)?;
        if leaves.iter().any(Scalar::non_finite) {
            return Err(StorageError::value(JsonDocRefusal::NonFiniteFloat));
        }
    }
    Ok(seed.iter().map(to_document).collect())
}

/// Multi-collection in-memory JSON document database for native `.with`/`.without` and `.join`.
#[derive(Clone, Default)]
pub struct JsonDocDatabase {
    join_group: Arc<()>,
    collections: Arc<Mutex<HashMap<String, Arc<Vec<Value>>>>>,
}

impl JsonDocDatabase {
    pub fn new() -> Self {
        Self {
            join_group: Arc::new(()),
            collections: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Inserts `seed` as a named collection and returns a typed handle bound to this database.
    pub fn insert<T: DocEntity>(
        &self,
        name: &str,
        seed: &[T],
    ) -> Result<JsonDocStore<T>, StorageError> {
        let docs = Arc::new(encode_seed(seed)?);
        self.collections
            .lock()
            .unwrap()
            .insert(name.to_owned(), docs.clone());
        Ok(JsonDocStore {
            docs,
            join_group: Some(self.join_group.clone()),
            _entity: PhantomData,
        })
    }

    /// Opens a previously inserted named collection from this database.
    pub fn collection<T: DocEntity>(&self, name: &str) -> Result<JsonDocStore<T>, StorageError> {
        let docs = self
            .collections
            .lock()
            .unwrap()
            .get(name)
            .cloned()
            .ok_or_else(|| {
                StorageError::unsupported(JsonDocRefusal::UnknownCollection(name.to_owned()))
            })?;
        Ok(JsonDocStore {
            docs,
            join_group: Some(self.join_group.clone()),
            _entity: PhantomData,
        })
    }
}

/// A collection of JSON documents for one entity type.
pub struct JsonDocStore<T> {
    docs: Arc<Vec<Value>>,
    join_group: Option<Arc<()>>,
    _entity: PhantomData<fn() -> T>,
}

impl<T> Clone for JsonDocStore<T> {
    fn clone(&self) -> Self {
        Self {
            docs: self.docs.clone(),
            join_group: self.join_group.clone(),
            _entity: PhantomData,
        }
    }
}

impl<T: DocEntity> JsonDocStore<T> {
    /// One document per row, shaped by the entity's schema.
    pub fn new(seed: &[T]) -> Result<Self, StorageError> {
        Ok(Self {
            docs: Arc::new(encode_seed(seed)?),
            join_group: None,
            _entity: PhantomData,
        })
    }

    pub fn docs(&self) -> &[Value] {
        &self.docs
    }

    /// A synchronous handle that can only see documents matching `f`.
    pub fn scoped<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(&self, f: F) -> ScopedJsonDocStore<T> {
        ScopedJsonDocStore {
            store: self.clone(),
            mandatory_scope: Plan::new().query(f),
        }
    }

    /// Seals a typed [`linqr::Filter`] ahead of all caller-supplied query stages.
    pub fn scoped_filter(&self, filter: &linqr::Filter<T>) -> ScopedJsonDocStore<T> {
        ScopedJsonDocStore {
            store: self.clone(),
            mandatory_scope: filter.clone().into_plan(),
        }
    }

    pub fn exec_rows(&self, art: &DocPipeline, params: &[Scalar]) -> Result<Vec<T>, StorageError> {
        match run_pipeline(art, &self.docs, params)? {
            DocOutput::Docs(docs) => docs.iter().map(from_document).collect(),
            _ => Err(StorageError::engine("expected a document-returning pipeline")),
        }
    }

    pub fn exec_out<Out: FromRow>(
        &self,
        art: &DocPipeline,
        params: &[Scalar],
    ) -> Result<Vec<Out>, StorageError> {
        decode_output_rows::<T, Out>(art, run_pipeline(art, &self.docs, params)?)
    }

    pub fn exec_count(&self, art: &DocPipeline, params: &[Scalar]) -> Result<usize, StorageError> {
        match run_pipeline(art, &self.docs, params)? {
            DocOutput::Count(n) => Ok(n),
            _ => Err(StorageError::engine("expected a count pipeline")),
        }
    }

    pub fn exec_exists(&self, art: &DocPipeline, params: &[Scalar]) -> Result<bool, StorageError> {
        match run_pipeline(art, &self.docs, params)? {
            DocOutput::Exists(b) => Ok(b),
            _ => Err(StorageError::engine("expected an exists pipeline")),
        }
    }

    pub fn exec_projected(
        &self,
        art: &DocPipeline,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        exec_multi_projected::<T>(art, &[self.docs.as_slice()], params)
    }

    pub fn exec_aggregate(
        &self,
        art: &DocPipeline,
        params: &[Scalar],
    ) -> Result<Vec<Scalar>, StorageError> {
        exec_multi_aggregate(art, &[self.docs.as_slice()], params)
    }

    fn rows<Out: FromRow>(
        &self,
        scope: Option<&Plan<T>>,
        plan: &LogicalPlan<T>,
        demand: TerminalDemand,
    ) -> Result<Vec<Out>, StorageError> {
        let (tpl, params) = lower_to_physical(scope, plan, demand)?;
        let (art, _) = compile_cached_jsondoc(&tpl).map_err(StorageError::unsupported)?;
        self.exec_out(&art, &params)
    }

    fn counted(&self, scope: Option<&Plan<T>>, plan: &LogicalPlan<T>) -> Result<usize, StorageError> {
        let (tpl, params) = lower_to_physical(scope, plan, TerminalDemand::Count)?;
        let (art, _) = compile_cached_jsondoc(&tpl).map_err(StorageError::unsupported)?;
        self.exec_count(&art, &params)
    }

    fn any(&self, scope: Option<&Plan<T>>, plan: &LogicalPlan<T>) -> Result<bool, StorageError> {
        let (tpl, params) = lower_to_physical(scope, plan, TerminalDemand::Exists)?;
        let (art, _) = compile_cached_jsondoc(&tpl).map_err(StorageError::unsupported)?;
        self.exec_exists(&art, &params)
    }

    fn cardinality(
        &self,
        scope: Option<&Plan<T>>,
        plan: &LogicalPlan<T>,
        question: Cardinality,
    ) -> Result<bool, StorageError> {
        let bound = question.bound();
        let selected = if i64::try_from(bound).is_ok() {
            let (tpl, params) = lower_bounded_count(scope, plan, bound)?;
            if let Some(answer) = question.decisive(0) {
                return Ok(answer);
            }
            let (art, _) = compile_cached_jsondoc(&tpl).map_err(StorageError::unsupported)?;
            self.exec_count(&art, &params)?
        } else {
            self.counted(scope, plan)?
        };
        Ok(question.finish(selected))
    }

    fn aggregated<Out: FromRow>(
        &self,
        scope: Option<&Plan<T>>,
        plan: &LogicalPlan<T>,
        ops: Vec<AggregateOp>,
    ) -> Result<Out, StorageError> {
        let (tpl, params) = lower_to_physical(scope, plan, TerminalDemand::Aggregate(ops))?;
        let (art, _) = compile_cached_jsondoc(&tpl).map_err(StorageError::unsupported)?;
        let scalars = self.exec_aggregate(&art, &params)?;
        Out::try_from_row(&mut scalars.into_iter()).map_err(StorageError::engine)
    }
}

/// Executes a multi-relation [`DocPipeline`] over `relations` and decodes scalar rows (for TCK and multi-relation tests).
pub fn exec_multi_projected<T: Queryable>(
    art: &DocPipeline,
    relations: &[&[Value]],
    params: &[Scalar],
) -> Result<Vec<Vec<Scalar>>, StorageError> {
    match run_pipeline_multi(art, relations, params)? {
        DocOutput::Rows(rows) => rows
            .into_iter()
            .map(|r| {
                r.into_iter()
                    .zip(&art.outputs)
                    .map(|(v, ty)| decode(*ty, v))
                    .collect()
            })
            .collect(),
        DocOutput::Docs(docs) => docs.iter().map(document_values::<T>).collect(),
        _ => Err(StorageError::engine("expected a row-returning pipeline")),
    }
}

fn exec_multi_aggregate(
    art: &DocPipeline,
    relations: &[&[Value]],
    params: &[Scalar],
) -> Result<Vec<Scalar>, StorageError> {
    decode_aggregate_output(art, run_pipeline_multi(art, relations, params)?)
}

fn decode_aggregate_output(
    art: &DocPipeline,
    output: DocOutput,
) -> Result<Vec<Scalar>, StorageError> {
    match output {
        DocOutput::Aggregate(vals) => vals
            .into_iter()
            .zip(&art.outputs)
            .map(|(v, ty)| decode(*ty, v))
            .collect(),
        _ => Err(StorageError::engine("expected an aggregate pipeline")),
    }
}

fn decode_output_rows<T: Queryable, Out: FromRow>(
    art: &DocPipeline,
    output: DocOutput,
) -> Result<Vec<Out>, StorageError> {
    match output {
        DocOutput::Rows(rows) => rows
            .into_iter()
            .map(|r| {
                let row: Vec<Scalar> = r
                    .into_iter()
                    .zip(&art.outputs)
                    .map(|(v, ty)| decode(*ty, v))
                    .collect::<Result<_, _>>()?;
                Out::try_from_row(&mut row.into_iter()).map_err(StorageError::engine)
            })
            .collect(),
        DocOutput::Docs(docs) => docs
            .iter()
            .map(|d| {
                if std::any::TypeId::of::<T>() == std::any::TypeId::of::<Out>() {
                    Out::try_from_row(&mut document_values::<T>(d)?.into_iter())
                        .map_err(StorageError::engine)
                } else {
                    let row: T = from_document(d)?;
                    Out::from_entity(&row)
                        .ok_or_else(|| StorageError::engine("the requested type cannot read this entity"))
                }
            })
            .collect(),
        _ => Err(StorageError::engine("expected a row-returning pipeline")),
    }
}

/// Synchronous document-scoped capability handle. `mandatory_scope` is private.
pub struct ScopedJsonDocStore<T: Queryable> {
    store: JsonDocStore<T>,
    mandatory_scope: Plan<T>,
}

impl<T: Queryable> Clone for ScopedJsonDocStore<T> {
    fn clone(&self) -> Self {
        Self {
            store: self.store.clone(),
            mandatory_scope: self.mandatory_scope.clone(),
        }
    }
}

// ============================================================================
// Multi-relation joins & semi-joins (via Ring 1 `StorageRelation`)
// ============================================================================

#[derive(Clone)]
struct JsonDocRelMeta {
    docs: Arc<Vec<Value>>,
    join_group: Option<Arc<()>>,
}

#[doc(hidden)]
#[derive(Clone)]
pub struct JsonDocJoin(StorageRelation<JsonDocRelMeta>);

fn same_group(first: &JsonDocRelMeta, other: &JsonDocRelMeta) -> bool {
    match (&first.join_group, &other.join_group) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

fn different_database() -> StorageError {
    StorageError::unsupported(JsonDocRefusal::DifferentDatabase)
}

impl<T: DocEntity> JoinSource for &JsonDocStore<T> {
    type Backend = JsonDocJoin;
    fn join_leaf(self, plan: LogicalPlan<T>) -> JsonDocJoin {
        let meta = JsonDocRelMeta {
            docs: self.docs.clone(),
            join_group: self.join_group.clone(),
        };
        JsonDocJoin(StorageRelation::from_table::<T>(meta, None).with_plan(&plan))
    }
}

impl<T: DocEntity> JoinSource for &ScopedJsonDocStore<T> {
    type Backend = JsonDocJoin;
    fn join_leaf(self, plan: LogicalPlan<T>) -> JsonDocJoin {
        let meta = JsonDocRelMeta {
            docs: self.store.docs.clone(),
            join_group: self.store.join_group.clone(),
        };
        JsonDocJoin(
            StorageRelation::from_table::<T>(meta, Some(&self.mandatory_scope)).with_plan(&plan),
        )
    }
}

impl<T: DocEntity> JoinStart for &JsonDocStore<T> {}
impl<T: DocEntity> JoinStart for &ScopedJsonDocStore<T> {}

/// An executable input with a typed row shape.
#[doc(hidden)]
pub struct JsonDocSource<T, I> {
    input: I,
    entity: PhantomData<fn() -> T>,
}

impl<T, I: Clone> Clone for JsonDocSource<T, I> {
    fn clone(&self) -> Self {
        Self {
            input: self.input.clone(),
            entity: PhantomData,
        }
    }
}

impl<T: Queryable, I> LinqSource for JsonDocSource<T, I> {
    type Entity = T;
}

#[doc(hidden)]
pub type JsonDocRelated<T> = JsonDocSource<T, JsonDocJoin>;

/// Joined multi-collection query source over a [`JsonDocDatabase`].
pub type JsonDocJoined<T> = JsonDocSource<T, JoinTree<JsonDocJoin>>;

impl<S: JoinSource<Backend = Self>> RelationshipBackend<S> for JsonDocJoin {
    type Filtered = JsonDocRelated<S::Entity>;

    fn related(
        left: S,
        plan: LogicalPlan<S::Entity>,
        right: Self,
        on: Result<JoinExpression, EvalError>,
        presence: bool,
    ) -> Self::Filtered {
        let left_rel = left.join_leaf(plan).0;
        JsonDocRelated {
            input: JsonDocJoin(left_rel.with_semi_join(right.0, on, presence)),
            entity: PhantomData,
        }
    }
}

impl<T: DocEntity> JoinSource for JsonDocRelated<T> {
    type Backend = JsonDocJoin;
    fn join_leaf(self, plan: LogicalPlan<T>) -> JsonDocJoin {
        JsonDocJoin(self.input.0.with_plan(&plan))
    }
}

impl<T: DocEntity> JoinStart for JsonDocRelated<T> {}

impl<T: Queryable> JsonDocJoined<T> {
    pub fn new(tree: JoinTree<JsonDocJoin>) -> Self {
        Self {
            input: tree,
            entity: PhantomData,
        }
    }
}

impl<Shape: Queryable> linqr::join::JoinedTreeSource for JsonDocJoined<Shape> {
    type Backend = JsonDocJoin;

    fn join_tree(&self) -> Option<&JoinTree<Self::Backend>> {
        Some(&self.input)
    }
}

impl JoinBackend for JsonDocJoin {
    type Sum<V: SumTotal> = Result<V, StorageError>;
    type Source<Shape: Queryable> = JsonDocJoined<Shape>;

    fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape> {
        JsonDocJoined::new(tree)
    }

    fn sum<Shape: Queryable, V: SumTotal>(
        tree: JoinTree<Self>,
        measure: Result<(LogicalPlan<Shape>, ExprId), EvalError>,
    ) -> Self::Sum<V> {
        let (plan, expr) = measure?;
        Self::into_source(tree).run_expr_sum(plan, expr)
    }
}

type DocumentQuery = (PhysicalTemplate, Vec<Scalar>, Vec<JsonDocRelMeta>);

trait DocumentInput {
    fn lower<T: Queryable>(
        &self,
        plan: &LogicalPlan<T>,
        demand: TerminalDemand,
    ) -> Result<DocumentQuery, StorageError>;
}

impl DocumentInput for JsonDocJoin {
    fn lower<T: Queryable>(
        &self,
        plan: &LogicalPlan<T>,
        demand: TerminalDemand,
    ) -> Result<DocumentQuery, StorageError> {
        Ok(lower_relation_to_physical(&self.0, plan, demand)?)
    }
}

impl DocumentInput for JoinTree<JsonDocJoin> {
    fn lower<T: Queryable>(
        &self,
        plan: &LogicalPlan<T>,
        demand: TerminalDemand,
    ) -> Result<DocumentQuery, StorageError> {
        let (_, template, params, relations) = lower_bound_join(
            self,
            plan,
            demand,
            |leaf| &leaf.0,
            |a, b| same_group(a.0.meta(), b.0.meta()),
            different_database,
        )?;
        Ok((template, params, relations))
    }
}

// Every terminal observes the same relation order, including nested semi-joins.
fn run_documents(
    (template, params, rels): DocumentQuery,
) -> Result<(Arc<DocPipeline>, DocOutput), StorageError> {
    if let Some((first, rest)) = rels.split_first() {
        if !rest.iter().all(|other| same_group(first, other)) {
            return Err(different_database());
        }
    }
    let (art, _) = compile_cached_jsondoc(&template).map_err(StorageError::unsupported)?;
    let slices: Vec<_> = rels.iter().map(|r| r.docs.as_slice()).collect();
    let output = run_pipeline_multi(&art, &slices, &params)?;
    Ok((art, output))
}

fn count_documents(query: DocumentQuery) -> Result<usize, StorageError> {
    match run_documents(query)?.1 {
        DocOutput::Count(n) => Ok(n),
        _ => Err(StorageError::engine("expected a count pipeline")),
    }
}

impl<T: Queryable, I: DocumentInput> Executor for JsonDocSource<T, I> {
    type Error = StorageError;

    fn fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<T>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, StorageError> {
        let (art, output) = run_documents(self.input.lower(plan, fetch.into())?)?;
        decode_output_rows::<T, Out>(&art, output)
    }
    fn count(&self, plan: &LogicalPlan<T>) -> Result<usize, StorageError> {
        count_documents(self.input.lower(plan, TerminalDemand::Count)?)
    }
    fn exists(&self, plan: &LogicalPlan<T>) -> Result<bool, StorageError> {
        match run_documents(self.input.lower(plan, TerminalDemand::Exists)?)?.1 {
            DocOutput::Exists(b) => Ok(b),
            _ => Err(StorageError::engine("expected an exists pipeline")),
        }
    }
}

impl<T: Queryable, I: DocumentInput> Terminals for JsonDocSource<T, I> {
    type Count = Result<usize, StorageError>;
    type Exists = Result<bool, StorageError>;

    fn run_count(self, plan: LogicalPlan<T>) -> Self::Count {
        Executor::count(&self, &plan)
    }
    fn run_exists(self, plan: LogicalPlan<T>) -> Self::Exists {
        Executor::exists(&self, &plan)
    }
}

impl<T: Queryable, I: DocumentInput> CardinalitySource for JsonDocSource<T, I> {
    type Decision = Result<bool, StorageError>;
    fn run_cardinality(self, plan: LogicalPlan<T>, question: Cardinality) -> Self::Decision {
        let mut query = self.input.lower(&plan, TerminalDemand::Count)?;
        if let Some(answer) = question.decisive(0) {
            return Ok(answer);
        }
        if i64::try_from(question.bound()).is_ok() {
            bound_template_window(&mut query.0, &mut query.1, question.bound())?;
        }
        Ok(question.finish(count_documents(query)?))
    }
}

impl<T: Queryable, I: DocumentInput> AggregateSource for JsonDocSource<T, I> {
    type AggregateResult<Out: FromRow> = Result<Out, StorageError>;
    fn run_aggregate<Out: FromRow>(
        self,
        plan: LogicalPlan<T>,
        ops: Vec<AggregateOp>,
    ) -> Self::AggregateResult<Out> {
        let (art, output) =
            run_documents(self.input.lower(&plan, TerminalDemand::Aggregate(ops))?)?;
        let scalars = decode_aggregate_output(&art, output)?;
        Out::try_from_row(&mut scalars.into_iter()).map_err(StorageError::engine)
    }
}

// ============================================================================
// Sync & Async handle trait implementations
// ============================================================================

/// An async handle to a document collection: `db.query(|p| ..).await?`.
pub struct AsyncJsonDocDb<T> {
    store: Arc<JsonDocStore<T>>,
}
impl<T> Clone for AsyncJsonDocDb<T> {
    fn clone(&self) -> Self {
        Self {
            store: self.store.clone(),
        }
    }
}

impl<T: DocEntity> AsyncJsonDocDb<T> {
    pub fn new(store: Arc<JsonDocStore<T>>) -> Self {
        Self { store }
    }

    pub fn scoped<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(&self, f: F) -> ScopedJsonDocDb<T> {
        ScopedJsonDocDb {
            store: self.store.clone(),
            mandatory_scope: Plan::new().query(f),
        }
    }

    pub fn scoped_filter(&self, filter: &linqr::Filter<T>) -> ScopedJsonDocDb<T> {
        ScopedJsonDocDb {
            store: self.store.clone(),
            mandatory_scope: filter.clone().into_plan(),
        }
    }
}

/// Async document-scoped capability handle. `mandatory_scope` is private.
pub struct ScopedJsonDocDb<T: Queryable> {
    store: Arc<JsonDocStore<T>>,
    mandatory_scope: Plan<T>,
}
impl<T: Queryable> Clone for ScopedJsonDocDb<T> {
    fn clone(&self) -> Self {
        Self {
            store: self.store.clone(),
            mandatory_scope: self.mandatory_scope.clone(),
        }
    }
}

macro_rules! sync_doc_source {
    ($handle:ident, |$this:ident| $store:expr, $scope:expr) => {
        impl<T: DocEntity> LinqSource for &$handle<T> {
            type Entity = T;
        }
        impl<T: DocEntity> Executor for &$handle<T> {
            type Error = StorageError;
            fn fetch<Out: FromRow>(
                &self,
                plan: &LogicalPlan<T>,
                fetch: Fetch,
            ) -> Result<Vec<Out>, StorageError> {
                let $this = *self;
                $store.rows($scope, plan, fetch.into())
            }
            fn count(&self, plan: &LogicalPlan<T>) -> Result<usize, StorageError> {
                let $this = *self;
                $store.counted($scope, plan)
            }
            fn exists(&self, plan: &LogicalPlan<T>) -> Result<bool, StorageError> {
                let $this = *self;
                $store.any($scope, plan)
            }
        }
        impl<T: DocEntity> Terminals for &$handle<T> {
            type Count = Result<usize, StorageError>;
            type Exists = Result<bool, StorageError>;
            fn run_count(self, plan: LogicalPlan<T>) -> Self::Count {
                Executor::count(&self, &plan)
            }
            fn run_exists(self, plan: LogicalPlan<T>) -> Self::Exists {
                Executor::exists(&self, &plan)
            }
        }
        impl<T: DocEntity> CardinalitySource for &$handle<T> {
            type Decision = Result<bool, StorageError>;
            fn run_cardinality(self, plan: LogicalPlan<T>, question: Cardinality) -> Self::Decision {
                let $this = self;
                $store.cardinality($scope, &plan, question)
            }
        }
        impl<T: DocEntity> AggregateSource for &$handle<T> {
            type AggregateResult<Out: FromRow> = Result<Out, StorageError>;
            fn run_aggregate<Out: FromRow>(
                self,
                plan: LogicalPlan<T>,
                ops: Vec<AggregateOp>,
            ) -> Self::AggregateResult<Out> {
                let $this = self;
                $store.aggregated($scope, &plan, ops)
            }
        }
    };
}

sync_doc_source!(JsonDocStore, |s| s, None);
sync_doc_source!(ScopedJsonDocStore, |s| s.store, Some(&s.mandatory_scope));

macro_rules! async_doc_source {
    ($handle:ident, |$this:ident| $scope:expr) => {
        impl<T: DocEntity> LinqSource for &$handle<T> {
            type Entity = T;
        }
        impl<T: DocEntity> Executor for &$handle<T> {
            type Error = StorageError;
            fn fetch<Out: FromRow>(
                &self,
                plan: &LogicalPlan<T>,
                fetch: Fetch,
            ) -> Result<Vec<Out>, StorageError> {
                let $this = *self;
                $this.store.rows($scope, plan, fetch.into())
            }
            fn count(&self, plan: &LogicalPlan<T>) -> Result<usize, StorageError> {
                let $this = *self;
                $this.store.counted($scope, plan)
            }
            fn exists(&self, plan: &LogicalPlan<T>) -> Result<bool, StorageError> {
                let $this = *self;
                $this.store.any($scope, plan)
            }
        }
        impl<T: DocEntity> AsyncExecutor for &$handle<T> {
            type Error = StorageError;
            type FetchFuture<Out: FromRow> = SyncFetchFuture<Self, Out>;
            fn fetch_async<Out: FromRow>(
                self,
                plan: LogicalPlan<T>,
                fetch: Fetch,
            ) -> Self::FetchFuture<Out> {
                SyncFetchFuture::new(self, plan, fetch)
            }
        }
        impl<T: DocEntity> Terminals for &$handle<T> {
            type Count = Ready<Result<usize, StorageError>>;
            type Exists = Ready<Result<bool, StorageError>>;
            fn run_count(self, plan: LogicalPlan<T>) -> Self::Count {
                ready(Executor::count(&self, &plan))
            }
            fn run_exists(self, plan: LogicalPlan<T>) -> Self::Exists {
                ready(Executor::exists(&self, &plan))
            }
        }
        impl<T: DocEntity> CardinalitySource for &$handle<T> {
            type Decision = Ready<Result<bool, StorageError>>;
            fn run_cardinality(self, plan: LogicalPlan<T>, question: Cardinality) -> Self::Decision {
                let $this = self;
                ready($this.store.cardinality($scope, &plan, question))
            }
        }
        impl<T: DocEntity> AggregateSource for &$handle<T> {
            type AggregateResult<Out: FromRow> = Ready<Result<Out, StorageError>>;
            fn run_aggregate<Out: FromRow>(
                self,
                plan: LogicalPlan<T>,
                ops: Vec<AggregateOp>,
            ) -> Self::AggregateResult<Out> {
                let $this = self;
                ready($this.store.aggregated($scope, &plan, ops))
            }
        }
    };
}

async_doc_source!(AsyncJsonDocDb, |_db| None);
async_doc_source!(ScopedJsonDocDb, |db| Some(&db.mandatory_scope));
