//! Evaluate LinqR queries over JSON documents in the current process.
//!
//! [`JsonDoc::new`] opens an in-memory [`JsonDocDb`] (`Db<'static, JsonDocDriver>`)
//! backed by [`linqr_store`]'s universal query, join, permit, cursor, and monitor shell.
//! [`JsonDocCompiler`] shares [`linqr_store::doc::DocumentCompiler`] and its cache with
//! the MongoDB adapter. JsonDoc executes the compiled [`DocPipeline`] over
//! collections of `serde_json::Value` trees.
//!
//! Nested structs become nested objects. An enum uses its variant name.
//! Bytes use `{"$bytes": "<hex>"}` and decimals use `{"$decimal": "<norm>"}`.
//!
//! # Example
//!
//! ```
//! use linqr::prelude::*;
//! use linqr_jsondoc::JsonDoc;
//!
//! #[derive(Queryable)]
//! struct Ticket {
//!     id: i64,
//!     open: bool,
//!     points: i64,
//! }
//!
//! fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let db = JsonDoc::new();
//!     db.insert(&[
//!         Ticket { id: 41, open: true, points: 3 },
//!         Ticket { id: 42, open: false, points: 21 },
//!         Ticket { id: 43, open: true, points: 13 },
//!     ])?;
//!
//!     let tickets = db.collection::<Ticket>();
//!     let biggest_open = tickets
//!         .query(|t| t.open)
//!         .order_by(|t| t.points.desc())
//!         .take(1)
//!         .select(|t| t.id)
//!         .run()?;
//!
//!     assert_eq!(biggest_open, [43]);
//!     Ok(())
//! }
//! ```

// The crate README compiles and runs with the documentation tests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

mod eval;

pub use linqr_store::doc::{
    collection_name, compile_cached_document, document_cache_stats as jsondoc_cache_stats,
    DocPipeline, DocShapeRefusal, DocVal, DocumentCompiler, DocumentResult,
};
pub use linqr_store::{
    Collection, Db, DriverBase, ExecutionPlan, PhysicalRequest, PlanStep, StepKind,
    StorageError, SyncDriver,
};

use linqr::{Decimal, Queryable, RunFacts, SyncCursor};
use linqr_store::{enum_value, PhysicalTemplate, PlanCompiler, Real, Scalar, Schema, ValueKind, ValueType};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

/// Why this adapter declines a query or a value. Travels inside a [`StorageError`] as its
/// source: `error.reason::<JsonDocRefusal>()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JsonDocRefusal {
    /// JSON has no NaN and no infinity.
    NonFiniteFloat,
    /// The shared document pipeline compiler declined the template shape.
    Shape(DocShapeRefusal),
    /// Attempted to join or semi-join collections from different `JsonDoc` instances.
    DifferentDatabase,
}

impl std::fmt::Display for JsonDocRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JsonDocRefusal::NonFiniteFloat => f.write_str("JSON has no NaN and no infinity"),
            JsonDocRefusal::Shape(e) => write!(f, "{e}"),
            JsonDocRefusal::DifferentDatabase => {
                f.write_str("joining JsonDoc handles from different database instances; use .seam() to execute across database boundaries")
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

/// Value-free compiled JSON document pipeline artifact (backed by [`DocPipeline`]).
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
    compile_cached_document(tpl).map_err(JsonDocRefusal::Shape)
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
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub(crate) fn from_hex(hex: &str) -> Result<Vec<u8>, StorageError> {
    if hex.len() % 2 != 0 {
        return Err(StorageError::engine("odd-length hex byte string"));
    }
    // Read as bytes: a stored string can hold any character, and a `str` slice that splits
    // one panics.
    let digit = |byte: u8| char::from(byte).to_digit(16).map(|d| d as u8);
    hex.as_bytes()
        .chunks_exact(2)
        .map(|pair| Some(digit(pair[0])? << 4 | digit(pair[1])?))
        .collect::<Option<Vec<u8>>>()
        .ok_or_else(|| StorageError::engine("invalid hex byte string"))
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
        Scalar::F64(v) => json!(if v.0 == 0.0 { 0.0 } else { v.0 }),
        Scalar::Timestamp(micros) => json!(micros),
        Scalar::Date(days) => json!(days),
        Scalar::Uuid(v) => json!(linqr::Uuid::from_u128(*v).to_string()),
        Scalar::Decimal(d) => json!({ DECIMAL_KEY: d.to_string() }),
        Scalar::Vector(v) => Value::Array(
            v.iter()
                .map(|&c| json!(if c == 0.0 { 0.0f32 } else { c }))
                .collect(),
        ),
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
            .or(n
                .as_f64()
                .map(|v| Scalar::F64(Real(if v == 0.0 { 0.0 } else { v }))))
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
    if let ValueKind::Vector(dim) = ty.kind {
        return match raw {
            Value::Null => Ok(Scalar::Null),
            Value::Array(items) => {
                if items.len() != usize::from(dim) {
                    return Err(StorageError::engine(format!(
                        "expected vector of length {dim}, got {}",
                        items.len()
                    )));
                }
                let mut coords = Vec::with_capacity(items.len());
                for item in items {
                    let f = item
                        .as_f64()
                        .ok_or_else(|| StorageError::engine("vector element must be a number"))?;
                    let f32_val = f as f32;
                    if !f.is_finite() || !f32_val.is_finite() {
                        return Err(StorageError::value(JsonDocRefusal::NonFiniteFloat));
                    }
                    coords.push(if f32_val == 0.0 { 0.0 } else { f32_val });
                }
                Ok(Scalar::Vector(linqr::VectorData::from_slice(&coords)))
            }
            other => Err(StorageError::engine(format!(
                "a stored {other} is not a value of type Vector({dim})"
            ))),
        };
    }
    Ok(match (ty.kind, unbind(raw)?) {
        (_, Scalar::Null) => Scalar::Null,
        (ValueKind::Bool, Scalar::Bool(v)) => Scalar::Bool(v),
        (ValueKind::I64, Scalar::I64(v)) => Scalar::I64(v),
        (ValueKind::U64, Scalar::I64(v)) if v >= 0 => Scalar::U64(v as u64),
        (ValueKind::U64, Scalar::U64(v)) => Scalar::U64(v),
        (ValueKind::U64, Scalar::Decimal(d)) if d.scale() == 0 => {
            Scalar::U64(u64::try_from(d.mantissa()).map_err(StorageError::engine)?)
        }
        (ValueKind::Str, Scalar::Str(v)) => Scalar::Str(v),
        (ValueKind::Bytes, Scalar::Bytes(v)) => Scalar::Bytes(v),
        (ValueKind::F64, Scalar::F64(v)) => linqr_store::canonical_finite_f64(v.0)
            .map(Scalar::F64)
            .ok_or_else(|| StorageError::value(JsonDocRefusal::NonFiniteFloat))?,
        (ValueKind::F64, Scalar::I64(v)) => linqr_store::exact_int_to_f64(v)?,
        (ValueKind::F64, Scalar::U64(v)) => linqr_store::exact_int_to_f64(v)?,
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

fn document_from_scalars(schema: &Schema, scalars: impl IntoIterator<Item = Scalar>) -> Value {
    let mut doc = Value::Object(Default::default());
    for (col, value) in schema.columns.iter().zip(scalars) {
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

/// The entity as a document tree: one value per column at its schema path, so a nested struct is
/// a nested object and an enum is its variant name.
pub fn to_document<T: Queryable>(row: &T) -> Value {
    document_from_scalars(T::schema(), row.leaf_scalars())
}

/// The entity read back from a document, column by column. A missing field reads as null.
pub fn from_document<T: Queryable>(doc: &Value) -> Result<T, StorageError> {
    let values = document_values_for_schema(T::schema(), doc)?;
    T::try_from_row(&mut values.into_iter()).map_err(StorageError::engine)
}

fn document_values_for_schema(schema: &Schema, doc: &Value) -> Result<Vec<Scalar>, StorageError> {
    let mut values = Vec::with_capacity(schema.columns.len());
    for col in &schema.columns {
        let v = col
            .path
            .iter()
            .try_fold(doc, |cur, seg| cur.get(seg))
            .unwrap_or(&Value::Null);
        values.push(decode(col.value_type(), v.clone())?);
    }
    Ok(values)
}

fn encode_seed<T: Queryable>(seed: &[T]) -> Result<Vec<Value>, StorageError> {
    let mut out = Vec::with_capacity(seed.len());
    for row in seed {
        let leaves = row.try_leaf_scalars().map_err(StorageError::value)?;
        if leaves.iter().any(Scalar::non_finite) {
            return Err(StorageError::value(JsonDocRefusal::NonFiniteFloat));
        }
        out.push(document_from_scalars(T::schema(), leaves));
    }
    Ok(out)
}

// ============================================================================
// Entrypoint, `JsonDocDriver`, and `SyncDriver` implementation
// ============================================================================

/// Universal [`Db`] handle backed by an in-memory JSON document store.
pub type JsonDocDb = Db<'static, JsonDocDriver>;

/// Entrypoint for in-memory JSON document databases.
pub struct JsonDoc;

impl JsonDoc {
    /// Creates an empty in-memory JSON document database.
    #[allow(clippy::new_ret_no_self)]
    pub fn new() -> Db<'static, JsonDocDriver> {
        Db::new(JsonDocDriver::new())
    }
}

/// Synchronous [`linqr_store`] driver storing named collections of `serde_json::Value` documents.
#[derive(Clone, Default)]
pub struct JsonDocDriver {
    collections: Arc<Mutex<HashMap<String, Arc<Vec<Value>>>>>,
}

impl std::fmt::Debug for JsonDocDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.collections.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len();
        f.debug_struct("JsonDocDriver")
            .field("collections", &count)
            .finish()
    }
}

impl JsonDocDriver {
    /// Creates an empty JSON document driver.
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends `rows` into `T`'s default collection ([`collection_name`]).
    pub fn insert<T: Queryable>(&self, rows: &[T]) -> Result<(), StorageError> {
        self.insert_named(&collection_name(T::schema()), rows)
    }

    /// Appends `rows` into the named collection `name`.
    pub fn insert_named<T: Queryable>(&self, name: &str, rows: &[T]) -> Result<(), StorageError> {
        let docs = encode_seed(rows)?;
        let mut map = self.collections.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = map
            .entry(name.to_owned())
            .or_insert_with(|| Arc::new(Vec::new()));
        Arc::make_mut(entry).extend(docs);
        Ok(())
    }

    /// Appends ready-made JSON documents to the named collection, as another writer would
    /// have stored them. A document is not checked against an entity. A comparison on a
    /// field it lacks, or on an enum name the entity does not declare, is false, and reading
    /// such a field into a row is an error. A value that is not a stored form, such as a
    /// `$bytes` string that is not hex, is an error for every query over the collection.
    pub fn insert_documents(&self, name: &str, docs: impl IntoIterator<Item = Value>) {
        let mut map = self.collections.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = map
            .entry(name.to_owned())
            .or_insert_with(|| Arc::new(Vec::new()));
        Arc::make_mut(entry).extend(docs);
    }

    /// Replaces `T`'s default collection with `rows`.
    pub fn replace<T: Queryable>(&self, rows: &[T]) -> Result<(), StorageError> {
        self.replace_named(&collection_name(T::schema()), rows)
    }

    /// Replaces the named collection `name` with `rows`.
    pub fn replace_named<T: Queryable>(&self, name: &str, rows: &[T]) -> Result<(), StorageError> {
        let docs = Arc::new(encode_seed(rows)?);
        self.collections.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(name.to_owned(), docs);
        Ok(())
    }

    /// Removes all documents from `T`'s default collection.
    pub fn clear<T: Queryable>(&self) {
        self.clear_named(&collection_name(T::schema()));
    }

    /// Removes all documents from the named collection `name`.
    pub fn clear_named(&self, name: &str) {
        self.collections
            .lock()
            .unwrap()
            .insert(name.to_owned(), Arc::new(Vec::new()));
    }

    /// Returns a snapshot of the raw JSON documents stored in `name`.
    pub fn docs(&self, name: &str) -> Vec<Value> {
        self.collections
            .lock()
            .unwrap()
            .get(name)
            .map(|docs| (**docs).clone())
            .unwrap_or_default()
    }

    fn snapshot_relations(&self, names: &[String]) -> Vec<Arc<Vec<Value>>> {
        let map = self.collections.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let empty = Arc::new(Vec::new());
        names
            .iter()
            .map(|name| map.get(name).cloned().unwrap_or_else(|| Arc::clone(&empty)))
            .collect()
    }
}

/// Pull cursor yielding decoded [`Scalar`] rows from a compiled [`DocPipeline`].
pub struct JsonDocCursor {
    rows: std::vec::IntoIter<Vec<Scalar>>,
    total: Option<u64>,
}

impl SyncCursor for JsonDocCursor {
    type Item = Vec<Scalar>;
    type Error = StorageError;

    fn output_total(&self) -> Option<u64> {
        self.total
    }

    fn next_item(&mut self) -> Result<Option<Self::Item>, Self::Error> {
        Ok(self.rows.next())
    }
}

impl DriverBase for JsonDocDriver {
    type Family = linqr::SyncAdapter;
    type Explanation = Result<ExecutionPlan, StorageError>;

    fn default_relation_name(&self, schema: &'static Schema) -> String {
        collection_name(schema)
    }

    fn same_database(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.collections, &other.collections)
    }

    fn cross_database_error() -> StorageError {
        StorageError::unsupported(JsonDocRefusal::DifferentDatabase)
    }

    fn explain_request(&self, req: PhysicalRequest<'_>, description: String) -> Self::Explanation {
        let (art, cache_hit) =
            compile_cached_jsondoc(&req.template).map_err(StorageError::unsupported)?;
        // A step is the stage's name. Its fields and operators stay out of the report, as
        // they do for a database, so a handle does not print the shape of its mandatory scope.
        let steps = art
            .stages
            .iter()
            .map(|stage| match stage {
                DocVal::Doc(pairs) if pairs.len() == 1 => {
                    let kind = if pairs[0].0 == "$sort" { StepKind::Sort } else { StepKind::Other };
                    PlanStep::new(pairs[0].0.to_string(), kind)
                }
                _ => PlanStep::new("stage", StepKind::Other),
            })
            .collect();
        Ok(ExecutionPlan {
            engine: "jsondoc",
            logical: description,
            cache_hit,
            steps,
        })
    }

    fn explain_error(error: StorageError) -> Self::Explanation {
        Err(error)
    }
}

impl SyncDriver for JsonDocDriver {
    type Cursor<'a> = JsonDocCursor;

    fn query_rows_sync(&self, req: PhysicalRequest<'_>) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let (art, _) = compile_cached_jsondoc(&req.template).map_err(StorageError::unsupported)?;
        let owned = self.snapshot_relations(req.relations);
        let slices: Vec<&[Value]> = owned.iter().map(|v| v.as_slice()).collect();
        match run_pipeline_multi(&art, &slices, &req.params)? {
            DocOutput::Docs(docs) => docs
                .iter()
                .map(|d| document_values_for_schema(req.template.schema, d))
                .collect(),
            DocOutput::Rows(rows) => rows
                .into_iter()
                .map(|r| {
                    r.into_iter()
                        .zip(&art.outputs)
                        .map(|(v, ty)| decode(*ty, v))
                        .collect()
                })
                .collect(),
            DocOutput::Aggregate(vals) => {
                let row: Vec<Scalar> = vals
                    .into_iter()
                    .zip(&art.outputs)
                    .map(|(v, ty)| decode(*ty, v))
                    .collect::<Result<_, _>>()?;
                Ok(vec![row])
            }
            DocOutput::Count(_) | DocOutput::Exists(_) => Err(StorageError::engine(
                "expected a row-returning or aggregate pipeline",
            )),
        }
    }

    fn query_count_sync(&self, req: PhysicalRequest<'_>) -> Result<usize, StorageError> {
        let (art, _) = compile_cached_jsondoc(&req.template).map_err(StorageError::unsupported)?;
        let owned = self.snapshot_relations(req.relations);
        let slices: Vec<&[Value]> = owned.iter().map(|v| v.as_slice()).collect();
        match run_pipeline_multi(&art, &slices, &req.params)? {
            DocOutput::Count(n) => Ok(n),
            _ => Err(StorageError::engine("expected a count pipeline")),
        }
    }

    fn query_exists_sync(&self, req: PhysicalRequest<'_>) -> Result<bool, StorageError> {
        let (art, _) = compile_cached_jsondoc(&req.template).map_err(StorageError::unsupported)?;
        let owned = self.snapshot_relations(req.relations);
        let slices: Vec<&[Value]> = owned.iter().map(|v| v.as_slice()).collect();
        match run_pipeline_multi(&art, &slices, &req.params)? {
            DocOutput::Exists(b) => Ok(b),
            _ => Err(StorageError::engine("expected an exists pipeline")),
        }
    }

    fn open_cursor_sync<'a>(
        self,
        req: PhysicalRequest<'_>,
    ) -> Result<(RunFacts, Self::Cursor<'a>), StorageError>
    where
        Self: 'a,
    {
        let exact = req.exact_output_total;
        let rows = self.query_rows_sync(req)?;
        let total = exact.then_some(rows.len() as u64);
        let facts = match total {
            Some(n) => RunFacts::unknown().with_output_total(n),
            None => RunFacts::unknown(),
        };
        Ok((
            facts,
            JsonDocCursor {
                rows: rows.into_iter(),
                total,
            },
        ))
    }
}
