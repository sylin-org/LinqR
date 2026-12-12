//! A MongoDB provider for `linqr`, built on the `linqr-document` topology ring crate.
//!
//! `MongoCompiler` delegates value-free `PhysicalTemplate` lowering to
//! [`linqr_document::DocumentCompiler`] (sharing its [`ArtifactCache<DocPipeline>`]), refuses
//! byte-string ordering that MongoDB's length-first binary comparator cannot preserve, and binds
//! parameter and relation holes to BSON documents (`mongodb::bson`, including native
//! `Bson::Decimal128`) at execution time.
//!
//! [`MongoCollection`] and [`MongoDatabase`] execute synchronously via the driver's sync client on
//! a scoped helper thread; [`AsyncMongoCollection`] and [`AsyncMongoDatabase`] execute over the
//! driver's native asynchronous client, supporting watched cursors and pagers.

mod inspect;
mod join;
mod watch;

pub use join::{
    AsyncMongoDatabase, AsyncMongoJoin, AsyncMongoJoined, AsyncMongoRelated, MongoDatabase,
    MongoJoin, MongoJoined, MongoRelated,
};
pub use linqr_document::{escape_regex_prefix, DocPipeline, DocShapeRefusal, DocVal, SORT_FIELD_PREFIX};
pub use watch::{AsyncMongoCollection, MongoPager, MongoRows, MongoWatch, ScopedAsyncMongoCollection};

use linqr::cardinality::{Cardinality, CardinalitySource};
use linqr::group::AggregateSource;
use linqr::query::IntoFilter;
use linqr::{Decimal, LinqSource, Plan, Queryable};
use linqr_document::{
    compile_cached_counted_document, compile_cached_document, compile_filter_matcher,
    NON_FINITE_TAG, OVERFLOW_TAG, ZERO_DIVISOR_TAG,
};
use linqr_storage::*;
use mongodb::bson::{self, Bson, Document};
use mongodb::error::ErrorKind;
use std::marker::PhantomData;
use std::sync::Arc;

/// Why this adapter declines a query or a value. Travels inside [`StorageError`] as its source:
/// `error.reason::<MongoRefusal>()`.
#[derive(Clone, Debug, PartialEq, Eq)]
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
    /// An incoming row failed its handle's mandatory filter.
    ScopeViolation { row_index: usize },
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
                write!(f, "value {param_index} has a NUL character where the server takes a C string")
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
            MongoRefusal::ScopeViolation { row_index } => {
                write!(f, "row {row_index} is outside the mandatory scope")
            }
            MongoRefusal::MissingParameter { param_index } => {
                write!(f, "missing pipeline parameter {param_index}")
            }
            MongoRefusal::MissingRelation { slot } => {
                write!(f, "missing foreign collection name for relation slot {slot}")
            }
        }
    }
}
impl std::error::Error for MongoRefusal {}

fn map_doc_refusal(err: DocShapeRefusal) -> MongoRefusal {
    match err {
        DocShapeRefusal::Operator(what) => MongoRefusal::Operator(what),
        DocShapeRefusal::UnsupportedJoinKey(_) => MongoRefusal::Operator("MongoDB join key type"),
    }
}

fn check_mongo_pipeline(mut pipe: Arc<DocPipeline>) -> Result<MongoArtifact, MongoRefusal> {
    fn check_arithmetic(value: &DocVal, needs_product: &mut bool) -> Result<(), MongoRefusal> {
        match value {
            DocVal::ExactDecimalDiv(_) => {
                return Err(MongoRefusal::Operator("exact Decimal division"))
            }
            DocVal::ExactDecimalMul(operands) => {
                *needs_product = true;
                operands
                    .iter()
                    .try_for_each(|value| check_arithmetic(value, needs_product))?;
            }
            DocVal::Doc(fields) => fields
                .iter()
                .try_for_each(|(_, value)| check_arithmetic(value, needs_product))?,
            DocVal::Arr(items) => items
                .iter()
                .try_for_each(|value| check_arithmetic(value, needs_product))?,
            _ => {}
        }
        Ok(())
    }

    fn lower_product(value: DocVal) -> DocVal {
        match value {
            DocVal::ExactDecimalMul(operands) => {
                let [left, right] = *operands;
                linqr_document::lower_decimal128_product(lower_product(left), lower_product(right))
            }
            DocVal::Doc(fields) => DocVal::Doc(
                fields
                    .into_iter()
                    .map(|(k, v)| (k, lower_product(v)))
                    .collect(),
            ),
            DocVal::Arr(items) => DocVal::Arr(items.into_iter().map(lower_product).collect()),
            other => other,
        }
    }

    if let Some(op) = pipe.bytes_order_op {
        return Err(MongoRefusal::Operator(op));
    }
    let mut needs_product = false;
    for stage in &pipe.stages {
        check_arithmetic(stage, &mut needs_product)?;
    }
    if needs_product {
        let stages = &mut Arc::make_mut(&mut pipe).stages;
        *stages = std::mem::take(stages)
            .into_iter()
            .map(lower_product)
            .collect();
    }
    Ok(MongoArtifact { inner: pipe })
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
        Scalar::I64(n) => Bson::Int64(*n),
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
            return Err(StorageError::value(MongoRefusal::NonFiniteFloat))
        }
        Scalar::F64(v) => Bson::Double(if v.0 == 0.0 { 0.0 } else { v.0 }),
        Scalar::Timestamp(micros) if micros % 1_000 != 0 => {
            return Err(StorageError::value(MongoRefusal::TimestampPrecision {
                micros: *micros,
            }))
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
        Scalar::List(items) => {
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
        DocVal::ExactDecimalDiv(_) => {
            return Err(StorageError::unsupported(MongoRefusal::Operator(
                "exact Decimal division",
            )));
        }
        DocVal::ExactDecimalMul(_) => {
            return Err(StorageError::unsupported(MongoRefusal::Operator(
                "untranslated exact Decimal multiplication",
            )));
        }
        DocVal::Str(s) => Bson::String(s.clone()),
        DocVal::Doc(pairs) => {
            let mut doc = Document::new();
            for (k, v) in pairs {
                doc.insert(k.clone(), bind_doc_val(v, params, relations)?);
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

    pub fn doc_pipeline_arc(&self) -> &Arc<DocPipeline> {
        &self.inner
    }

    pub fn projected(&self) -> Option<usize> {
        self.inner.projected()
    }

    pub fn outputs(&self) -> &[ValueType] {
        &self.inner.outputs
    }

    pub fn empty_defaults(&self) -> Option<&[Scalar]> {
        self.inner.empty_defaults()
    }

    /// Binds a single-collection aggregation pipeline for execution on a caller-owned MongoDB
    /// collection.
    pub fn bind(&self, params: &[Scalar]) -> Result<Vec<Document>, StorageError> {
        let empty: [&str; 0] = [];
        self.bind_with_relations(params, &empty)
    }

    /// Binds a single- or multi-collection aggregation pipeline, substituting `relations[slot]`
    /// for each `$lookup.from` [`RelationSlot`].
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
    pub fn validator<T: MongoEntity>(plan: &LogicalPlan<T>) -> Result<Document, StorageError> {
        plan.validate()?;
        if !plan.is_filter_only() {
            return Err(StorageError::unsupported(MongoRefusal::FilterPlanRequired));
        }
        let demand = TerminalDemand::Rows(ProjectionShape::AllEntityColumns);
        let (template, params) = lower_to_physical(None, plan, demand)?;
        let Some(filter) = template.blocks[0].filter else {
            return Ok(Document::new());
        };
        if expression_is_fallible(&template.nodes, filter) {
            return Err(StorageError::unsupported(MongoRefusal::Operator(
                "checked arithmetic in a row validator or scope",
            )));
        }
        let (matcher, bytes_order_op) = compile_filter_matcher(&template, filter)
            .map_err(|e| StorageError::unsupported(map_doc_refusal(e)))?;
        if bytes_order_op.is_some() {
            return Err(StorageError::unsupported(MongoRefusal::Operator(
                "byte-string ordering in a row validator or scope",
            )));
        }
        let empty: [&str; 0] = [];
        bind_doc_stage(&matcher, &params, &empty)
    }
}

// ============================================================================
// Compiler & shared `linqr-document` cache
// ============================================================================

static MONGO_CACHE: ArtifactCache<MongoArtifact> = ArtifactCache::new();
static COUNTED_MONGO_CACHE: ArtifactCache<MongoArtifact> = ArtifactCache::new();

/// Cache activity for ordinary MongoDB artifacts.
pub fn mongo_cache_stats() -> ArtifactCacheStats {
    MONGO_CACHE.stats()
}

/// Cache activity for MongoDB artifacts that attach exact output totals.
pub fn counted_mongo_cache_stats() -> ArtifactCacheStats {
    COUNTED_MONGO_CACHE.stats()
}

pub struct MongoCompiler;

impl PlanCompiler for MongoCompiler {
    type Artifact = MongoArtifact;
    type Refusal = MongoRefusal;

    fn compile(tpl: &PhysicalTemplate) -> Result<MongoArtifact, MongoRefusal> {
        let (pipe, _) = compile_cached_document(tpl).map_err(map_doc_refusal)?;
        check_mongo_pipeline(pipe)
    }
}

struct CountedMongoCompiler;

impl PlanCompiler for CountedMongoCompiler {
    type Artifact = MongoArtifact;
    type Refusal = MongoRefusal;

    fn compile(tpl: &PhysicalTemplate) -> Result<MongoArtifact, MongoRefusal> {
        let (pipe, _) = compile_cached_counted_document(tpl).map_err(map_doc_refusal)?;
        check_mongo_pipeline(pipe)
    }
}

/// Returns the compiled pipeline (collaborating with `linqr-document`'s `ArtifactCache`) and
/// whether it was a cache hit in `MongoCompiler`'s cache.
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
    artifact: Arc<MongoArtifact>,
    pipeline: Vec<Document>,
    cache_hit: bool,
}

fn prepare_pipeline(
    template: &PhysicalTemplate,
    params: &[Scalar],
    relations: &[String],
) -> Result<PreparedPipeline, StorageError> {
    let (artifact, cache_hit) = compile_cached_mongo(template).map_err(StorageError::unsupported)?;
    let pipeline = artifact.bind_with_relations(params, relations)?;
    Ok(PreparedPipeline { artifact, pipeline, cache_hit })
}

// ============================================================================
// Error mapping, BSON encoding / decoding, and sync collection handles
// ============================================================================

/// Every `Queryable` entity is a MongoDB entity: the document shape comes from the schema.
pub trait MongoEntity: Queryable {}
impl<T: Queryable> MongoEntity for T {}

pub(crate) fn engine(e: impl std::fmt::Display) -> StorageError {
    StorageError::engine(e.to_string())
}

pub(crate) fn mongo_error(error: mongodb::error::Error) -> StorageError {
    if let ErrorKind::Command(command) = error.kind.as_ref() {
        if command.code == 241 {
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
    }
    StorageError::engine(error)
}

/// The driver's synchronous API must not run on an async runtime's thread.
pub(crate) fn off_runtime<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    std::thread::scope(|s| s.spawn(f).join())
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

pub(crate) fn decode(ty: ValueType, v: Option<&Bson>) -> Result<Scalar, StorageError> {
    const MICROS_PER_DAY: i64 = 86_400_000_000;
    Ok(match (ty.kind, scalar_of(v)?) {
        (_, Scalar::Null) => Scalar::Null,
        (ValueKind::Bool, Scalar::Bool(v)) => Scalar::Bool(v),
        (ValueKind::I64, Scalar::I64(v)) => Scalar::I64(v),
        (ValueKind::U64, Scalar::I64(v)) if v >= 0 => Scalar::U64(v as u64),
        (ValueKind::U64, Scalar::Str(s)) => s.parse::<u64>().map(Scalar::U64).map_err(engine)?,
        (ValueKind::Str, Scalar::Str(v)) => Scalar::Str(v),
        (ValueKind::Bytes, Scalar::Bytes(v)) => Scalar::Bytes(v),
        (ValueKind::F64, Scalar::F64(v)) => Scalar::F64(v),
        (ValueKind::Timestamp, Scalar::Timestamp(v)) => Scalar::Timestamp(v),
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
                )))
            }
        },
        (kind, raw) => {
            return Err(engine(format!(
                "a stored {:?} is not a value of type {kind:?}",
                raw.kind()
            )))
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

/// The entity as a BSON document: one value per column at its schema path, so a nested struct is a
/// sub-document and an enum is its variant name. `None` is written as an explicit null.
pub fn to_document<T: MongoEntity>(row: &T) -> Result<Document, StorageError> {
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
    for (col, value) in T::schema().columns.iter().zip(row.leaf_scalars()) {
        put(&mut doc, &col.path, bind_scalar(&value)?);
    }
    Ok(doc)
}

/// Hydrates an entity from a BSON document, column by column. A missing field reads as null.
pub fn from_document<T: MongoEntity>(doc: &Document) -> Result<T, StorageError> {
    T::try_from_row(&mut document_values::<T>(doc)?.into_iter()).map_err(StorageError::engine)
}

pub(crate) fn document_values<T: MongoEntity>(doc: &Document) -> Result<Vec<Scalar>, StorageError> {
    let mut values = Vec::with_capacity(T::LEAVES);
    for col in &T::schema().columns {
        let (last, parents) = col.path.split_last().expect("a column has a path");
        let mut cur = Some(doc);
        for seg in parents {
            cur = cur.and_then(|d| d.get_document(seg).ok());
        }
        values.push(decode(col.value_type(), cur.and_then(|d| d.get(last)))?);
    }
    Ok(values)
}

fn decode_columns(art: &MongoArtifact, doc: &Document) -> Result<Vec<Scalar>, StorageError> {
    art.doc_pipeline()
        .columns()
        .map(|(key, ty)| decode(ty, doc.get(key)))
        .collect()
}

pub(crate) fn decode_out<T: MongoEntity, Out: FromRow>(
    art: &MongoArtifact,
    doc: &Document,
) -> Result<Out, StorageError> {
    match art.projected() {
        Some(_) => decode_row(decode_columns(art, doc)?),
        None if std::any::TypeId::of::<T>() == std::any::TypeId::of::<Out>() => {
            Out::try_from_row(&mut document_values::<T>(doc)?.into_iter())
                .map_err(StorageError::engine)
        }
        None => Out::from_entity(&from_document::<T>(doc)?)
            .ok_or_else(|| engine("the requested type cannot read this entity")),
    }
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

pub(crate) fn decode_aggregate_docs(
    art: &MongoArtifact,
    docs: &[Document],
) -> Result<Vec<Scalar>, StorageError> {
    match docs.first() {
        Some(doc) => decode_columns(art, doc),
        None => art
            .empty_defaults()
            .map(|s| s.to_vec())
            .ok_or_else(|| engine("expected an aggregate artifact")),
    }
}

/// Synchronous queryable handle to one entity's MongoDB collection:
/// `tickets.query(|t| ..).to_vec()?`, `tickets.query(|t| ..).count()?`.
pub struct MongoCollection<T> {
    pub(crate) coll: mongodb::sync::Collection<Document>,
    pub(crate) db: Option<mongodb::sync::Database>,
    pub(crate) _entity: PhantomData<fn() -> T>,
    pub(crate) join_group: Arc<()>,
    pub(crate) simple_collation: bool,
}

impl<T> Clone for MongoCollection<T> {
    fn clone(&self) -> Self {
        Self {
            coll: self.coll.clone(),
            db: self.db.clone(),
            _entity: PhantomData,
            join_group: self.join_group.clone(),
            simple_collation: self.simple_collation,
        }
    }
}

impl<T: MongoEntity> MongoCollection<T> {
    pub fn new(coll: mongodb::sync::Collection<Document>) -> Self {
        Self {
            coll,
            db: None,
            _entity: PhantomData,
            join_group: Arc::new(()),
            simple_collation: false,
        }
    }

    /// Connects to `uri` and opens `collection` in `database`. Safe to call inside an async
    /// runtime, unlike the driver's own synchronous constructor.
    pub fn connect(uri: &str, database: &str, collection: &str) -> Result<Self, StorageError> {
        off_runtime(|| {
            let client = mongodb::sync::Client::with_uri_str(uri).map_err(engine)?;
            let db = client.database(database);
            let coll = db.collection(collection);
            Ok(Self {
                coll,
                db: Some(db),
                _entity: PhantomData,
                join_group: Arc::new(()),
                simple_collation: false,
            })
        })
    }

    pub fn collection(&self) -> &mongodb::sync::Collection<Document> {
        &self.coll
    }

    /// Appends `rows`, numbering `_id` from the collection's current size so that source order
    /// (ascending `_id`) is insertion order.
    pub fn insert_ordered(&self, rows: &[T]) -> Result<(), StorageError> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut docs = Vec::with_capacity(rows.len());
        for row in rows {
            docs.push(to_document(row)?);
        }
        off_runtime(|| {
            let base = self
                .coll
                .count_documents(Document::new())
                .run()
                .map_err(engine)? as i64;
            for (i, doc) in docs.iter_mut().enumerate() {
                doc.insert("_id", base + i as i64);
            }
            self.coll.insert_many(docs).run().map(|_| ()).map_err(engine)
        })
    }

    /// A handle that can only see documents matching `f`. The scope is held privately, kept apart
    /// from the caller's stages, and becomes the pipeline's first `$match`.
    pub fn scoped<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(&self, f: F) -> ScopedMongoCollection<T> {
        self.seal_scope(Plan::new().query(f))
    }

    /// Seals a saved filter ahead of all caller-supplied query stages.
    pub fn scoped_plan(&self, scope: &Plan<T>) -> Result<ScopedMongoCollection<T>, StorageError> {
        MongoArtifact::validator(scope)?;
        Ok(self.seal_scope(scope.clone()))
    }

    /// Seals a typed [`linqr::Filter`] ahead of all caller-supplied query stages.
    pub fn scoped_filter(
        &self,
        filter: &linqr::Filter<T>,
    ) -> Result<ScopedMongoCollection<T>, StorageError> {
        let scope = filter.clone().into_plan();
        MongoArtifact::validator(&scope)?;
        Ok(self.seal_scope(scope))
    }

    fn seal_scope(&self, mandatory_scope: Plan<T>) -> ScopedMongoCollection<T> {
        let mut inner = self.clone();
        inner.simple_collation = true;
        ScopedMongoCollection {
            inner,
            mandatory_scope,
        }
    }

    pub(crate) fn run_pipeline(
        &self,
        pipeline: Vec<Document>,
        force_simple_collation: bool,
    ) -> Result<Vec<Document>, StorageError> {
        let use_simple = self.simple_collation || force_simple_collation;
        off_runtime(|| {
            let mut aggregate = self.coll.aggregate(pipeline);
            if use_simple {
                aggregate = aggregate.collation(simple_collation());
            }
            let cursor = aggregate.run().map_err(mongo_error)?;
            cursor.map(|doc| doc.map_err(mongo_error)).collect()
        })
    }

    fn run(&self, art: &MongoArtifact, params: &[Scalar]) -> Result<Vec<Document>, StorageError> {
        self.run_pipeline(art.bind(params)?, false)
    }

    /// Runs a row-returning pipeline and hydrates entities.
    pub fn exec_rows(&self, art: &MongoArtifact, params: &[Scalar]) -> Result<Vec<T>, StorageError> {
        self.run(art, params)?.iter().map(from_document).collect()
    }

    /// Entity rows (read through the schema) or projected rows (decoded value by value).
    pub fn exec_out<Out: FromRow>(
        &self,
        art: &MongoArtifact,
        params: &[Scalar],
    ) -> Result<Vec<Out>, StorageError> {
        self.run(art, params)?
            .iter()
            .map(|doc| decode_out::<T, Out>(art, doc))
            .collect()
    }

    pub fn exec_count(
        &self,
        art: &MongoArtifact,
        params: &[Scalar],
    ) -> Result<usize, StorageError> {
        decode_count_docs(&self.run(art, params)?)
    }

    pub fn exec_exists(
        &self,
        art: &MongoArtifact,
        params: &[Scalar],
    ) -> Result<bool, StorageError> {
        Ok(!self.run(art, params)?.is_empty())
    }

    pub fn exec_projected(
        &self,
        art: &MongoArtifact,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let docs = self.run(art, params)?;
        decode_projected_docs::<T>(art, &docs)
    }

    pub fn exec_multi_projected<S: AsRef<str>>(
        &self,
        art: &MongoArtifact,
        params: &[Scalar],
        relations: &[S],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let pipeline = art.bind_with_relations(params, relations)?;
        let docs = self.run_pipeline(pipeline, true)?;
        decode_projected_docs::<T>(art, &docs)
    }

    pub fn exec_aggregate(
        &self,
        art: &MongoArtifact,
        params: &[Scalar],
    ) -> Result<Vec<Scalar>, StorageError> {
        let docs = self.run(art, params)?;
        decode_aggregate_docs(art, &docs)
    }

    fn run_query(
        &self,
        scope: Option<&Plan<T>>,
        plan: &LogicalPlan<T>,
        demand: TerminalDemand,
    ) -> Result<(Arc<MongoArtifact>, Vec<Document>), StorageError> {
        let (tpl, params) = lower_to_physical(scope, plan, demand)?;
        let PreparedPipeline { artifact: art, pipeline, .. } = prepare_pipeline(&tpl, &params, &[])?;
        let docs = self.run_pipeline(pipeline, false)?;
        Ok((art, docs))
    }

    fn cardinality(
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
        let docs = self.run_pipeline(pipeline, false)?;
        Ok(question.finish(decode_count_docs(&docs)?))
    }
}

pub(crate) fn decode_projected_docs<T: MongoEntity>(
    art: &MongoArtifact,
    docs: &[Document],
) -> Result<Vec<Vec<Scalar>>, StorageError> {
    match art.projected() {
        Some(_) => docs.iter().map(|doc| decode_columns(art, doc)).collect(),
        None => docs.iter().map(document_values::<T>).collect(),
    }
}

/// Document-scoped capability handle. `mandatory_scope` is private: a query built on this handle
/// cannot read, replace, or widen it.
pub struct ScopedMongoCollection<T: Queryable> {
    pub(crate) inner: MongoCollection<T>,
    pub(crate) mandatory_scope: Plan<T>,
}

impl<T: Queryable> Clone for ScopedMongoCollection<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            mandatory_scope: self.mandatory_scope.clone(),
        }
    }
}

impl<T: MongoEntity> ScopedMongoCollection<T> {
    /// Checks the row against the sealed filter before inserting it.
    pub fn insert_checked(&self, row: &T) -> Result<(), StorageError> {
        self.insert_ordered_checked(std::slice::from_ref(row))
    }

    /// Checks every row against the sealed filter before starting an ordered batch insert.
    pub fn insert_ordered_checked(&self, rows: &[T]) -> Result<(), StorageError> {
        MongoArtifact::validator(&self.mandatory_scope)?;
        for (index, row) in rows.iter().enumerate() {
            check_row_scope(&self.mandatory_scope, row, index)?;
        }
        self.inner.insert_ordered(rows)
    }
}

pub(crate) fn check_row_scope<T: MongoEntity>(
    scope: &Plan<T>,
    row: &T,
    row_index: usize,
) -> Result<(), StorageError> {
    scope.validate()?;
    let arena = scope.arena();
    for stage in scope.stages() {
        let LogicalStage::Filter(expr) = stage else {
            return Err(StorageError::unsupported(MongoRefusal::FilterPlanRequired));
        };
        if eval_expr(&arena.nodes, &arena.params, *expr, row)? != Scalar::Bool(true) {
            return Err(StorageError::value(MongoRefusal::ScopeViolation { row_index }));
        }
    }
    Ok(())
}

macro_rules! mongo_source {
    ($handle:ident, |$this:ident| $coll:expr, $scope:expr) => {
        impl<T: MongoEntity> LinqSource for &$handle<T> {
            type Entity = T;
        }

        impl<T: MongoEntity> Executor for &$handle<T> {
            type Error = StorageError;
            fn fetch<Out: FromRow>(
                &self,
                plan: &LogicalPlan<T>,
                fetch: Fetch,
            ) -> Result<Vec<Out>, StorageError> {
                let $this = *self;
                let (art, docs) = $coll.run_query($scope, plan, fetch.into())?;
                docs.iter()
                    .map(|doc| decode_out::<T, Out>(&art, doc))
                    .collect()
            }
            fn count(&self, plan: &LogicalPlan<T>) -> Result<usize, StorageError> {
                let $this = *self;
                let (_, docs) = $coll.run_query($scope, plan, TerminalDemand::Count)?;
                decode_count_docs(&docs)
            }
            fn exists(&self, plan: &LogicalPlan<T>) -> Result<bool, StorageError> {
                let $this = *self;
                let (_, docs) = $coll.run_query($scope, plan, TerminalDemand::Exists)?;
                Ok(!docs.is_empty())
            }
        }

        impl<T: MongoEntity> AggregateSource for &$handle<T> {
            type AggregateResult<Out: FromRow> = Result<Out, StorageError>;

            fn run_aggregate<Out: FromRow>(
                self,
                plan: LogicalPlan<T>,
                ops: Vec<AggregateOp>,
            ) -> Result<Out, StorageError> {
                let $this = self;
                let (art, docs) = $coll.run_query($scope, &plan, TerminalDemand::Aggregate(ops))?;
                let scalars = decode_aggregate_docs(&art, &docs)?;
                Out::try_from_row(&mut scalars.into_iter()).map_err(StorageError::engine)
            }
        }

        impl<T: MongoEntity> CardinalitySource for &$handle<T> {
            type Decision = Result<bool, StorageError>;

            fn run_cardinality(
                self,
                plan: LogicalPlan<T>,
                question: Cardinality,
            ) -> Self::Decision {
                let $this = self;
                $coll.cardinality($scope, &plan, question)
            }
        }

        impl<T: MongoEntity> Terminals for &$handle<T> {
            type Count = Result<usize, StorageError>;
            type Exists = Result<bool, StorageError>;
            fn run_count(self, plan: LogicalPlan<T>) -> Self::Count {
                Executor::count(&self, &plan)
            }
            fn run_exists(self, plan: LogicalPlan<T>) -> Self::Exists {
                Executor::exists(&self, &plan)
            }
        }
    };
}
mongo_source!(MongoCollection, |c| c, None);
mongo_source!(ScopedMongoCollection, |c| c.inner, Some(&c.mandatory_scope));

// ============================================================================
// Locating a server for the live test suites
// ============================================================================

/// How the workspace's live suites find a MongoDB server.
pub mod live {
    use std::net::{SocketAddr, TcpStream};
    use std::time::Duration;

    pub const URI_ENV: &str = "LINQR_TEST_MONGODB_URI";
    pub const LOCAL_URI: &str = "mongodb://127.0.0.1:27017";

    /// `LINQR_TEST_MONGODB_URI` when set; otherwise the local default if something accepts a TCP
    /// connection on `127.0.0.1:27017` within 150 ms; otherwise `None`.
    pub fn discover_uri() -> Option<String> {
        if let Ok(uri) = std::env::var(URI_ENV) {
            if !uri.trim().is_empty() {
                return Some(uri);
            }
        }
        let local = SocketAddr::from(([127, 0, 0, 1], 27017));
        TcpStream::connect_timeout(&local, Duration::from_millis(150))
            .ok()
            .map(|_| LOCAL_URI.to_owned())
    }

    /// A scratch database for one test process. Collections are dropped by the tests that make
    /// them; a database with no collections no longer exists on the server.
    pub fn scratch_database(uri: &str) -> Result<mongodb::sync::Database, String> {
        crate::off_runtime(|| {
            let client = mongodb::sync::Client::with_uri_str(uri).map_err(|e| e.to_string())?;
            let db = client.database(&format!("linqr_test_{}", std::process::id()));
            db.run_command(mongodb::bson::doc! { "ping": 1 })
                .run()
                .map_err(|e| e.to_string())?;
            Ok(db)
        })
    }

    /// One private collection per independent test input. Sequential cases can replace
    /// their rows without repeatedly creating and dropping the collection and its index.
    pub struct Fixture {
        db: crate::MongoDatabase,
        name: String,
    }

    impl Fixture {
        pub fn new(db: &crate::MongoDatabase) -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            Self {
                db: db.clone(),
                name: format!("c{}", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)),
            }
        }

        /// Finish reading the previous case before loading the next, including during shrinking.
        pub fn load<T: crate::MongoEntity>(
            &self,
            rows: &[T],
        ) -> Result<crate::MongoCollection<T>, crate::StorageError> {
            let coll = self.db.collection(&self.name);
            crate::off_runtime(|| coll.collection().delete_many(mongodb::bson::doc! {}).run())
                .map_err(crate::engine)?;
            coll.insert_ordered(rows)?;
            Ok(coll)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let coll = self.db.database().collection::<mongodb::bson::Document>(&self.name);
            let _ = crate::off_runtime(|| coll.drop().run());
        }
    }

    /// Typed collection and the fixture that keeps it alive for a single dataset.
    pub struct Scratch<T: crate::MongoEntity>(pub crate::MongoCollection<T>, pub Fixture);

    impl<T: crate::MongoEntity> Scratch<T> {
        pub fn seeded(
            db: &mongodb::sync::Database,
            rows: &[T],
        ) -> Result<Self, crate::StorageError> {
            let fixture = Fixture::new(&crate::MongoDatabase::new(db.clone()));
            Ok(Self(fixture.load(rows)?, fixture))
        }
    }

    /// The scratch database of this process, connected once. Prints a notice and returns `None`
    /// when no server is reachable; panics when one is reachable but unusable.
    pub fn database() -> Option<&'static mongodb::sync::Database> {
        static DB: std::sync::OnceLock<Option<mongodb::sync::Database>> =
            std::sync::OnceLock::new();
        DB.get_or_init(|| {
            let Some(uri) = discover_uri() else {
                eprintln!("SKIPPED: no MongoDB at {LOCAL_URI} and {URI_ENV} is not set");
                return None;
            };
            Some(
                scratch_database(&uri)
                    .unwrap_or_else(|why| panic!("MongoDB at {uri} is unusable: {why}")),
            )
        })
        .as_ref()
    }
}
