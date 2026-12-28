//! Execute LinqR queries on MongoDB via [`Mongo`] (`AsyncAdapter`) and `MongoSync` (feature `sync`) (`SyncAdapter`).
//!
//! `MongoCompiler` shares pipeline compilation and caching with [`linqr_store::doc::DocumentCompiler`],
//! binding parameters and foreign collection names to BSON (including native `Decimal128` values and
//! PCRE `\z`-anchored suffix regexes) while refusing byte-string ordering because MongoDB compares
//! binary lengths before byte values.
//!
//! # Example
//!
//! ```
//! use linqr::prelude::*;
//! use linqr_mongodb::Mongo;
//!
//! #[derive(Queryable)]
//! struct Ticket {
//!     id: i64,
//!     tenant_id: i64,
//!     open: bool,
//!     points: i64,
//! }
//!
//! async fn open_points(raw: &mongodb::Database) -> Result<i64, Box<dyn std::error::Error>> {
//!     let mongo = Mongo::db(raw);
//!     let tickets = mongo.collection_named::<Ticket>("tickets");
//!
//!     // The scope becomes the first `$match` of every pipeline this handle builds.
//!     let tenant = tickets.scoped(|t| t.tenant_id == 42);
//!     let points = tenant.query(|t| t.open).sum(|t| t.points).await?;
//!     Ok(points)
//! }
//! ```

#![cfg_attr(docsrs, feature(doc_cfg))]

// The crate README compiles with the documentation tests. Its example needs a server and is not run.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

mod driver;
mod inspect;

pub use driver::{AsyncCollection, Mongo, MongoCursor, MongoDriver};
#[cfg(feature = "sync")]
#[cfg_attr(docsrs, doc(cfg(feature = "sync")))]
pub use driver::{MongoSync, MongoSyncDriver, SyncCollection};
pub use linqr_store::doc::{
    DocPipeline, DocShapeRefusal, DocVal, SORT_FIELD_PREFIX, collection_name, escape_regex_prefix,
    escape_regex_suffix,
};
pub use linqr_store::{Collection, Dataset, Db, ExecutionPlan, PlanStep, StepKind, StorageError};

use linqr::{Decimal, Queryable};
use linqr_store::doc::{
    DocDialect, DocumentCompiler, INVALID_COLUMN_TAG, NON_FINITE_TAG, OVERFLOW_TAG,
    ZERO_DIVISOR_TAG, compile_filter_matcher_with_dialect,
};
use linqr_store::{
    ArtifactCache, ArtifactCacheStats, EvalError, Fetch, LogicalPlan, ParamId, PhysicalTemplate,
    PlanCompiler, Real, Scalar, Schema, ValueKind, ValueType, enum_value, expression_is_fallible,
    lower_to_physical,
};
use mongodb::bson::{self, Bson, Document};
use mongodb::error::ErrorKind;
use std::sync::Arc;

/// Why this adapter declines a query or a value. Travels inside [`StorageError`] as its source:
/// `error.reason::<MongoRefusal>()`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MongoRefusal {
    /// An operator this adapter does not translate or whose semantics MongoDB does not preserve.
    Operator(&'static str),
    /// A string parameter carrying `\0` where the server expects a C string (such as a BSON regex).
    EmbeddedNul { param_index: usize },
    /// BSON doubles permit `NaN` and `+-Inf`, which are not valid LinqR column values.
    NonFiniteFloat,
    /// BSON `DateTime` keeps milliseconds, refusing sub-millisecond instants rather than rounding.
    TimestampPrecision { micros: i64 },
    /// BSON integers are signed 64-bit (`i64`).
    UnsignedOverflow { value: u64 },
    /// Collection validators and mandatory scopes accept only row filters.
    FilterPlanRequired,
    /// A caller omitted a parameter required by a pipeline.
    MissingParameter { param_index: usize },
    /// A caller omitted a foreign collection name required by a multi-relation pipeline.
    MissingRelation { slot: usize },
}

impl std::fmt::Display for MongoRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MongoRefusal::Operator(what) => write!(f, "this adapter does not translate `{what}`"),
            MongoRefusal::EmbeddedNul { param_index } => {
                write!(
                    f,
                    "value {param_index} has a NUL character where the server takes a C string"
                )
            }
            MongoRefusal::NonFiniteFloat => {
                f.write_str("NaN and the infinities are not column values")
            }
            MongoRefusal::TimestampPrecision { micros } => write!(
                f,
                "{micros} microseconds is finer than a BSON date, which holds milliseconds"
            ),
            MongoRefusal::UnsignedOverflow { value } => {
                write!(f, "{value} does not fit BSON's signed 64-bit integer")
            }
            MongoRefusal::FilterPlanRequired => {
                f.write_str("a collection validator or scope requires a filter-only plan")
            }
            MongoRefusal::MissingParameter { param_index } => {
                write!(f, "missing pipeline parameter {param_index}")
            }
            MongoRefusal::MissingRelation { slot } => {
                write!(
                    f,
                    "missing foreign collection name for relation slot {slot}"
                )
            }
        }
    }
}
impl std::error::Error for MongoRefusal {}

fn map_doc_refusal(err: DocShapeRefusal) -> MongoRefusal {
    match err {
        DocShapeRefusal::Operator(what) => MongoRefusal::Operator(what),
        DocShapeRefusal::UnsupportedJoinKey(_) => MongoRefusal::Operator("MongoDB join key type"),
        _ => MongoRefusal::Operator("unsupported document query shape"),
    }
}

// ============================================================================
// Artifact: a cached `DocPipeline` bound to BSON at execution time
// ============================================================================

#[derive(Clone, Debug, PartialEq)]
pub struct MongoArtifact {
    inner: Arc<DocPipeline>,
}

pub(crate) fn bind_scalar(s: &Scalar) -> Result<Bson, StorageError> {
    Ok(match s {
        Scalar::Null => Bson::Null,
        Scalar::Bool(b) => Bson::Boolean(*b),
        Scalar::I64(n) | Scalar::Duration(n) => Bson::Int64(*n),
        Scalar::U64(u) => Bson::Int64(
            i64::try_from(*u)
                .map_err(|_| StorageError::value(MongoRefusal::UnsignedOverflow { value: *u }))?,
        ),
        Scalar::Str(s) => Bson::String(s.clone()),
        Scalar::Sym(v) => Bson::String(v.name().to_owned()),
        Scalar::Bytes(b) => Bson::Binary(bson::Binary {
            subtype: bson::spec::BinarySubtype::Generic,
            bytes: b.clone(),
        }),
        Scalar::F64(v) if !v.is_finite() => {
            return Err(StorageError::value(MongoRefusal::NonFiniteFloat));
        }
        Scalar::F64(v) => Bson::Double(if v.0 == 0.0 { 0.0 } else { v.0 }),
        Scalar::Timestamp(micros) if micros % 1_000 != 0 => {
            return Err(StorageError::value(MongoRefusal::TimestampPrecision {
                micros: *micros,
            }));
        }
        Scalar::Timestamp(micros) => Bson::DateTime(bson::DateTime::from_millis(micros / 1_000)),
        Scalar::Date(days) => {
            Bson::DateTime(bson::DateTime::from_millis(i64::from(*days) * 86_400_000))
        }
        Scalar::Uuid(v) => Bson::Binary(bson::Binary {
            subtype: bson::spec::BinarySubtype::Uuid,
            bytes: v.to_be_bytes().to_vec(),
        }),
        Scalar::Decimal(d) => {
            let d128 = d.to_string().parse::<bson::Decimal128>().map_err(engine)?;
            Bson::Decimal128(d128)
        }
        Scalar::Vector(_) => {
            return Err(StorageError::unsupported(MongoRefusal::Operator(
                "vector column",
            )));
        }
        Scalar::List(items) | Scalar::Array(items) => {
            Bson::Array(items.iter().map(bind_scalar).collect::<Result<_, _>>()?)
        }
        Scalar::Invalid(err) => return Err(StorageError::value(err.clone())),
    })
}

fn parameter(params: &[Scalar], id: ParamId) -> Result<&Scalar, StorageError> {
    let param_index = id.0 as usize;
    params
        .get(param_index)
        .ok_or_else(|| StorageError::value(MongoRefusal::MissingParameter { param_index }))
}

fn bind_doc_val<S: AsRef<str>>(
    val: &DocVal,
    params: &[Scalar],
    relations: &[S],
) -> Result<Bson, StorageError> {
    Ok(match val {
        DocVal::Null => Bson::Null,
        DocVal::Bool(b) => Bson::Boolean(*b),
        DocVal::I32(n) => Bson::Int32(*n),
        DocVal::I64(n) => Bson::Int64(*n),
        DocVal::F64(v) => Bson::Double(*v),
        DocVal::Str(s) => Bson::String(s.clone()),
        DocVal::Doc(pairs) => {
            let mut doc = Document::new();
            for (k, v) in pairs {
                doc.insert(k.as_ref().to_owned(), bind_doc_val(v, params, relations)?);
            }
            Bson::Document(doc)
        }
        DocVal::Arr(items) => Bson::Array(
            items
                .iter()
                .map(|i| bind_doc_val(i, params, relations))
                .collect::<Result<_, _>>()?,
        ),
        DocVal::Param(p) => bind_scalar(parameter(params, *p)?)?,
        DocVal::PrefixRegex(p) => {
            let Scalar::Str(raw) = parameter(params, *p)? else {
                return Err(StorageError::value("a prefix parameter must be a string"));
            };
            if raw.contains('\0') {
                return Err(StorageError::value(MongoRefusal::EmbeddedNul {
                    param_index: p.0 as usize,
                }));
            }
            Bson::RegularExpression(bson::Regex {
                pattern: escape_regex_prefix(raw),
                options: String::new(),
            })
        }
        DocVal::SuffixRegex(p) => {
            let Scalar::Str(raw) = parameter(params, *p)? else {
                return Err(StorageError::value("a suffix parameter must be a string"));
            };
            if raw.contains('\0') {
                return Err(StorageError::value(MongoRefusal::EmbeddedNul {
                    param_index: p.0 as usize,
                }));
            }
            Bson::RegularExpression(bson::Regex {
                pattern: escape_regex_suffix(raw),
                options: String::new(),
            })
        }
        DocVal::Relation(slot) => {
            let idx = usize::from(slot.0);
            let name = relations
                .get(idx)
                .ok_or_else(|| StorageError::value(MongoRefusal::MissingRelation { slot: idx }))?;
            Bson::String(name.as_ref().to_owned())
        }
    })
}

fn bind_doc_stage<S: AsRef<str>>(
    val: &DocVal,
    params: &[Scalar],
    relations: &[S],
) -> Result<Document, StorageError> {
    match bind_doc_val(val, params, relations)? {
        Bson::Document(doc) => Ok(doc),
        other => Err(StorageError::engine(format!(
            "expected a BSON stage document, got {other}"
        ))),
    }
}

impl MongoArtifact {
    pub fn doc_pipeline(&self) -> &DocPipeline {
        &self.inner
    }

    /// Binds a single-collection aggregation pipeline for execution on a caller-owned MongoDB
    /// collection.
    pub fn bind(&self, params: &[Scalar]) -> Result<Vec<Document>, StorageError> {
        let empty: [&str; 0] = [];
        self.bind_with_relations(params, &empty)
    }

    /// Binds a single- or multi-collection aggregation pipeline, substituting `relations[slot]`
    /// for each `$lookup.from` [`RelationSlot`](linqr_store::RelationSlot).
    pub fn bind_with_relations<S: AsRef<str>>(
        &self,
        params: &[Scalar],
        relations: &[S],
    ) -> Result<Vec<Document>, StorageError> {
        self.inner
            .stages
            .iter()
            .map(|stage| bind_doc_stage(stage, params, relations))
            .collect()
    }

    /// Binds a filter-only plan as the `validator` document in MongoDB collection options.
    pub fn validator<T: Queryable>(plan: &LogicalPlan<T>) -> Result<Document, StorageError> {
        plan.validate()?;
        if !plan.is_filter_only() {
            return Err(StorageError::unsupported(MongoRefusal::FilterPlanRequired));
        }
        let (template, params) = lower_to_physical(None, plan, Fetch::All)?;
        let Some(filter) = template.blocks[0].filter else {
            return Ok(Document::new());
        };
        if expression_is_fallible(&template.nodes, filter) {
            return Err(StorageError::unsupported(MongoRefusal::Operator(
                "checked arithmetic in a row validator or scope",
            )));
        }
        let (matcher, _) =
            compile_filter_matcher_with_dialect(&template, filter, DocDialect::MONGODB)
                .map_err(|e| StorageError::unsupported(map_doc_refusal(e)))?;
        let empty: [&str; 0] = [];
        bind_doc_stage(&matcher, &params, &empty)
    }
}

// ============================================================================
// Compiler & MongoDB-dialect `ArtifactCache`
// ============================================================================

static MONGO_CACHE: ArtifactCache<MongoArtifact> = ArtifactCache::new();
static COUNTED_MONGO_CACHE: ArtifactCache<MongoArtifact> = ArtifactCache::new();

pub fn mongo_cache_stats() -> ArtifactCacheStats {
    MONGO_CACHE.stats()
}

pub fn counted_mongo_cache_stats() -> ArtifactCacheStats {
    COUNTED_MONGO_CACHE.stats()
}

pub struct MongoCompiler;

impl PlanCompiler for MongoCompiler {
    type Artifact = MongoArtifact;
    type Refusal = MongoRefusal;

    fn compile(tpl: &PhysicalTemplate) -> Result<MongoArtifact, MongoRefusal> {
        let pipe = DocumentCompiler::compile_with_dialect(tpl, DocDialect::MONGODB, false)
            .map_err(map_doc_refusal)?;
        Ok(MongoArtifact {
            inner: Arc::new(pipe),
        })
    }
}

struct CountedMongoCompiler;

impl PlanCompiler for CountedMongoCompiler {
    type Artifact = MongoArtifact;
    type Refusal = MongoRefusal;

    fn compile(tpl: &PhysicalTemplate) -> Result<MongoArtifact, MongoRefusal> {
        let pipe = DocumentCompiler::compile_with_dialect(tpl, DocDialect::MONGODB, true)
            .map_err(map_doc_refusal)?;
        Ok(MongoArtifact {
            inner: Arc::new(pipe),
        })
    }
}

pub fn compile_cached_mongo(
    tpl: &PhysicalTemplate,
) -> Result<(Arc<MongoArtifact>, bool), MongoRefusal> {
    MONGO_CACHE.get_or_compile::<MongoCompiler>(tpl)
}

pub(crate) fn compile_cached_counted_mongo(
    tpl: &PhysicalTemplate,
) -> Result<(Arc<MongoArtifact>, bool), MongoRefusal> {
    COUNTED_MONGO_CACHE.get_or_compile::<CountedMongoCompiler>(tpl)
}

pub(crate) struct PreparedPipeline {
    pub(crate) artifact: Arc<MongoArtifact>,
    pub(crate) pipeline: Vec<Document>,
    pub(crate) cache_hit: bool,
}

pub(crate) fn prepare_pipeline(
    template: &PhysicalTemplate,
    params: &[Scalar],
    relations: &[String],
) -> Result<PreparedPipeline, StorageError> {
    let (artifact, cache_hit) =
        compile_cached_mongo(template).map_err(StorageError::unsupported)?;
    let pipeline = artifact.bind_with_relations(params, relations)?;
    Ok(PreparedPipeline {
        artifact,
        pipeline,
        cache_hit,
    })
}

// ============================================================================
// Error mapping and BSON encoding / decoding
// ============================================================================

pub(crate) fn engine(e: impl std::fmt::Display) -> StorageError {
    StorageError::engine(e.to_string())
}

pub(crate) fn mongo_error(error: mongodb::error::Error) -> StorageError {
    if let ErrorKind::Command(command) = error.kind.as_ref()
        && command.code == 241
    {
        if command.message.contains(INVALID_COLUMN_TAG) {
            return StorageError::engine("invalid stored column value in MongoDB document");
        }
        for (tag, cause) in [
            (OVERFLOW_TAG, EvalError::ArithmeticOverflow),
            (ZERO_DIVISOR_TAG, EvalError::DivisionByZero),
            (NON_FINITE_TAG, EvalError::NonFiniteFloat),
        ] {
            if command.message.contains(tag) {
                return cause.into();
            }
        }
    }
    StorageError::engine(error)
}

/// The driver's synchronous API must not run on an async runtime's thread.
/// Outside a Tokio runtime it runs directly on the caller's thread with zero overhead;
/// inside a Tokio runtime it offloads via a scoped thread.
#[cfg(feature = "sync")]
pub(crate) fn off_runtime<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    if tokio::runtime::Handle::try_current().is_err() {
        return f();
    }
    std::thread::scope(|s| s.spawn(f).join())
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// Offloads a `'static` synchronous MongoDB operation onto a persistent worker thread when
/// called from inside a Tokio runtime, avoiding per-query OS thread creation.
#[cfg(feature = "sync")]
pub(crate) fn off_runtime_static<R: Send + 'static>(
    f: impl FnOnce() -> Result<R, StorageError> + Send + 'static,
) -> Result<R, StorageError> {
    if tokio::runtime::Handle::try_current().is_err() {
        return f();
    }
    use std::sync::{OnceLock, mpsc};
    static WORKER: OnceLock<mpsc::Sender<Box<dyn FnOnce() + Send + 'static>>> = OnceLock::new();
    let tx = if let Some(tx) = WORKER.get() {
        tx
    } else {
        let (tx, rx) = mpsc::channel::<Box<dyn FnOnce() + Send + 'static>>();
        std::thread::Builder::new()
            .name("linqr-mongo-sync-worker".to_owned())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    job();
                }
            })
            .map_err(engine)?;
        // If a concurrent caller installed the worker first, dropping this
        // sender closes the extra receiver before it gets any jobs.
        WORKER.get_or_init(|| tx)
    };
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    tx.send(Box::new(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
            .unwrap_or_else(|_| Err(engine("MongoDB worker operation panicked")));
        let _ = reply_tx.send(result);
    }))
    .map_err(|_| engine("MongoDB worker disconnected"))?;
    reply_rx.recv().map_err(engine)?
}

pub(crate) fn decode(ty: ValueType, v: Option<&Bson>) -> Result<Scalar, StorageError> {
    if let ValueKind::Array(elem_kind) = ty.kind {
        return match v {
            None | Some(Bson::Null) => Ok(Scalar::Null),
            Some(Bson::Array(items)) => {
                let elem_ty = ValueType::of(elem_kind.to_value_kind(), false);
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(decode(elem_ty, Some(item))?);
                }
                Ok(Scalar::Array(out))
            }
            Some(other) => Err(engine(format!(
                "a stored {other} is not a value of type Array({elem_kind:?})"
            ))),
        };
    }
    const MICROS_PER_DAY: i64 = 86_400_000_000;
    Ok(match (ty.kind, scalar_of(v)?) {
        (_, Scalar::Null) => Scalar::Null,
        (ValueKind::Bool, Scalar::Bool(v)) => Scalar::Bool(v),
        (ValueKind::I64, Scalar::I64(v)) => Scalar::I64(v),
        (ValueKind::U64, Scalar::I64(v)) if v >= 0 => Scalar::U64(v as u64),
        (ValueKind::U64, Scalar::Decimal(d)) if d.scale() == 0 => {
            Scalar::U64(u64::try_from(d.mantissa()).map_err(StorageError::engine)?)
        }
        (ValueKind::Str, Scalar::Str(v)) => Scalar::Str(v),
        (ValueKind::Bytes, Scalar::Bytes(v)) => Scalar::Bytes(v),
        (ValueKind::F64, Scalar::F64(v)) => linqr_store::canonical_finite_f64(v.0)
            .map(Scalar::F64)
            .ok_or_else(|| StorageError::value(MongoRefusal::NonFiniteFloat))?,
        (ValueKind::F64, Scalar::I64(v)) => linqr_store::exact_int_to_f64(v)?,
        (ValueKind::Timestamp, Scalar::Timestamp(v)) => Scalar::Timestamp(v),
        (ValueKind::Duration, Scalar::I64(v)) => Scalar::Duration(v),
        (ValueKind::Date, Scalar::Timestamp(v))
            if v % MICROS_PER_DAY == 0 && i32::try_from(v / MICROS_PER_DAY).is_ok() =>
        {
            Scalar::Date((v / MICROS_PER_DAY) as i32)
        }
        (ValueKind::Uuid, Scalar::Bytes(v)) if v.len() == 16 => {
            Scalar::Uuid(u128::from_be_bytes(v.try_into().expect("16 bytes")))
        }
        (ValueKind::Decimal, Scalar::Decimal(d)) => Scalar::Decimal(d),
        (ValueKind::Decimal, Scalar::Str(s)) => s
            .parse::<Decimal>()
            .map(Scalar::Decimal)
            .map_err(StorageError::engine)?,
        (ValueKind::Enum(meta), Scalar::Str(name)) => match enum_value(meta, &name) {
            Some(value) => value,
            None => {
                return Err(engine(format!(
                    "`{name}` is not a variant of the stored enum"
                )));
            }
        },
        (kind, raw) => {
            return Err(engine(format!(
                "a stored {:?} is not a value of type {kind:?}",
                raw.kind()
            )));
        }
    })
}

fn scalar_of(v: Option<&Bson>) -> Result<Scalar, StorageError> {
    Ok(match v {
        None | Some(Bson::Null) | Some(Bson::Undefined) => Scalar::Null,
        Some(Bson::Boolean(b)) => Scalar::Bool(*b),
        Some(Bson::Int32(n)) => Scalar::I64(i64::from(*n)),
        Some(Bson::Int64(n)) => Scalar::I64(*n),
        Some(Bson::String(s)) => Scalar::Str(s.clone()),
        Some(Bson::DateTime(t)) => Scalar::Timestamp(
            t.timestamp_millis()
                .checked_mul(1_000)
                .ok_or_else(|| engine("a stored date is out of range"))?,
        ),
        Some(Bson::Binary(b)) => Scalar::Bytes(b.bytes.clone()),
        Some(Bson::Double(v)) => Scalar::F64(Real(if *v == 0.0 { 0.0 } else { *v })),
        Some(Bson::Decimal128(d128)) => d128
            .to_string()
            .parse::<Decimal>()
            .map(Scalar::Decimal)
            .map_err(StorageError::engine)?,
        Some(other) => return Err(engine(format!("a projected value is never {other}"))),
    })
}

/// Encodes an entity as a BSON document: one value per column at its schema path.
pub fn to_document<T: Queryable>(row: &T) -> Result<Document, StorageError> {
    fn put(doc: &mut Document, path: &[&'static str], value: Bson) {
        match path {
            [last] => {
                doc.insert(*last, value);
            }
            [head, rest @ ..] => {
                if !doc.contains_key(*head) {
                    doc.insert(*head, Document::new());
                }
                if let Some(Bson::Document(inner)) = doc.get_mut(*head) {
                    put(inner, rest, value);
                }
            }
            [] => {}
        }
    }
    let mut doc = Document::new();
    let values = row.try_leaf_scalars().map_err(StorageError::value)?;
    for (col, value) in T::schema().columns.iter().zip(values) {
        put(&mut doc, &col.path, bind_scalar(&value)?);
    }
    Ok(doc)
}

/// Hydrates an entity from a BSON document, column by column.
pub fn from_document<T: Queryable>(doc: &Document) -> Result<T, StorageError> {
    T::try_from_row(&mut document_values_by_schema(T::schema(), doc)?.into_iter())
        .map_err(StorageError::engine)
}

pub(crate) fn document_values_by_schema(
    schema: &'static Schema,
    doc: &Document,
) -> Result<Vec<Scalar>, StorageError> {
    let mut values = Vec::with_capacity(schema.columns.len());
    for col in &schema.columns {
        let (last, parents) = col.path.split_last().expect("a column has a path");
        let mut cur = Some(doc);
        for seg in parents {
            cur = cur.and_then(|d| d.get_document(seg).ok());
        }
        values.push(decode(col.value_type(), cur.and_then(|d| d.get(last)))?);
    }
    Ok(values)
}

pub(crate) fn simple_collation() -> mongodb::options::Collation {
    mongodb::options::Collation::builder()
        .locale("simple")
        .build()
}

pub(crate) fn decode_count_docs(docs: &[Document]) -> Result<usize, StorageError> {
    match docs.first().map(|doc| doc.get("n")) {
        None => Ok(0),
        Some(Some(Bson::Int32(n))) => usize::try_from(*n).map_err(engine),
        Some(Some(Bson::Int64(n))) => usize::try_from(*n).map_err(engine),
        Some(other) => Err(engine(format!("unexpected count result {other:?}"))),
    }
}

#[test]
fn vector_binding_reports_the_mongo_refusal() {
    let value = Scalar::Vector(linqr::VectorData(vec![1.0].into()));
    let err = bind_scalar(&value).unwrap_err();
    assert!(matches!(
        err.reason::<MongoRefusal>(),
        Some(MongoRefusal::Operator("vector column"))
    ));
}

#[cfg(feature = "sync")]
#[cfg(test)]
#[tokio::test]
async fn a_failed_worker_operation_returns_an_error_and_the_next_job_runs() {
    let failed = off_runtime_static::<()>(|| panic!("failed test job"));
    assert!(matches!(failed, Err(StorageError::Engine(_))));
    assert_eq!(off_runtime_static(|| Ok(42)).unwrap(), 42);
}
