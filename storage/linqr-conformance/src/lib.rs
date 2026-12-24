//! Check that a database adapter preserves LinqR query semantics.
//!
//! [`certify`] runs capability cases against a driver and checks that the suite
//! detects deliberate faults. The same cases work across relational and document
//! adapters.
//!
//! - Each capability yields `Verified`, `Unsupported` or `Failed`. The mandatory
//!   baseline rules out a driver that refuses every query.
//! - `TotalOrder` requires an exact sequence. `UnorderedBag` and `PartialOrder`
//!   use multiset equality, including duplicate counts.
//! - Mutant drivers refuse all requests or change a specific behavior of the
//!   driver under test. A passing suite must detect the corresponding fault.

pub use linqr_fixture as fixture;

use fixture::{
    EmbeddingDoc, Event, LedgerLine, LedgerOrder, Measurement, Priority, Product, Reading, Tier,
    WorkItem, WorkMeta,
};
use linqr_store::*;
use linqr::{q, Under};
use linqr::{Date, Decimal, LinqSource, Timestamp, Uuid, Vector};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Mutex, OnceLock};

// A single scenario runs on both timing families. Only the calls into the
// provider differ. In particular, do not reseed between drop and the next read.
macro_rules! store_contract {
    ($source:expr $(, $wait:ident)?) => {{
        let source = $source;
        let plan = Product::plan().order_by(|p| p.id).skip(1).take(3);
        let expected = (plan.on(&source).all()$(.$wait)?)?;
        if expected.len() != 3 {
            return Err(StorageError::engine("cursor fixture returned the wrong window"));
        }
        {
            let mut abandoned = plan.on(&source).rows();
            if abandoned.next()$(.$wait)?.map_err(StorageError::engine)?.as_ref() != expected.as_slice().first() {
                return Err(StorageError::engine("cursor first item disagrees with all()"));
            }
        }
        for exact in [false, true] {
            let query = plan.on(&source);
            let mut rows = if exact { query.with_total().rows() } else { query.rows() };
            let mut actual = Vec::new();
            while let Some(row) = rows.next()$(.$wait)?.map_err(StorageError::engine)? {
                actual.push(row);
            }
            if actual != expected {
                return Err(StorageError::engine("cursor items or order disagree with all() after drop"));
            }
            if (exact || rows.total().is_some()) && rows.total() != Some(expected.len() as u64) {
                return Err(StorageError::engine("cursor total disagrees with the output window"));
            }
        }
        let private = Product::rule(|p| p.tenant_id == PRIVATE_TENANT);
        let scoped = (&source).under(&private);
        let report = (scoped.query(|p| p.available).explain()$(.$wait)?)?;
        Ok(Some(report))
    }};
}

const PRIVATE_TENANT: u64 = 812_375_409;

mod async_fixture;
pub use async_fixture::{certify_async, AsyncStoreFixture};

#[cfg(feature = "proptest")]
mod arbitrary;
#[cfg(feature = "proptest")]
pub use arbitrary::{GeneratedRow, arbitrary_row};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CapabilityTag {
    BasicFilter,
    /// Membership consumes one bound list, including empty lists and nullable values.
    InSet,
    NullableTwoValuedEq,
    TotalOrderSort,
    WindowTakeOffset,
    /// Evaluate checked output only on rows selected by the window.
    CheckedProjection,
    MultiBlockStageBarrier,
    WindowedCount,
    WindowedExists,
    BoundedCount,
    Utf8ByteLen,
    UnicodeCharCount,
    NulInText,
    /// Sorting by an enum follows its declaration order, independent of discriminants and stored names.
    EnumDeclarationOrderSort,
    /// `<` / `>=` on an enum follows its declaration order.
    EnumOrderedComparison,
    /// Filtering and sorting on a field of a nested `1:1` value struct.
    NestedValuePath,
    /// `i8`..`i32` and `u8`..`u32` columns: every value of the type is stored, compared, sorted
    /// and read back, including the type's limits.
    IntegerWidths,
    /// `char` columns: equality, and a sort in code point order.
    CharColumn,
    /// Byte-string columns: equality, with NUL bytes and the empty string kept as they are.
    BytesEquality,
    /// Sorting by a byte string is byte-wise, a prefix before a longer string.
    BytesOrder,
    /// `f64` and `f32` columns compare and sort by numeric value, with `-0.0` equal to `0.0`.
    FloatOrder,
    /// NaN and the infinities are refused, in the data and as a bound value.
    NonFiniteFloatGuard,
    /// Instants compare and sort chronologically, before and after 1970.
    TimestampOrder,
    /// An instant finer than a millisecond is stored and read back exactly.
    SubMillisecondTimestamps,
    /// Calendar days compare and sort chronologically.
    DateOrder,
    /// UUIDs have equality and sort as their bytes.
    UuidColumn,
    CheckedSum,
    CountAndCheckedSum,
    /// Whole-query `min`, `max` (including declaration-order enums), `avg`, and multi-measure `summarize`.
    WholeQueryExtremesAndAvg,
    /// Server-side `group_by` with single, nullable, enum, and composite keys, measures, and post-group `HAVING` / `ORDER BY` / windows.
    GroupByAggregate,
    /// Substring `.contains(..)` over empty, ASCII, multi-byte UTF-8, and nullable text columns.
    StringContains,
    /// Whole-text wildcard matching with optional component boundaries.
    TextPattern,
    /// Server-side `.distinct()` over single, nullable, enum, and projected composite rows, followed by sort and window stages.
    DistinctStage,
    /// Exact `Decimal` storage, comparison, ordering, checked `+`/`-`/`*` arithmetic, `sum`, `min`, `max`, `avg`, and `group_by` keys.
    DecimalColumnAndArith,
    /// Exact `Decimal` division with distinct zero, inexact quotient, and overflow errors.
    ExactDecimalDivision,
    /// Server-side `.with(..)` and `.without(..)` semi-join relationship filters (including scoped and windowed inputs).
    SemiJoinWithWithout,
    /// Server-side multi-relation equijoin `.join(..).select(..)` composed into `group_by`, `HAVING`, `ORDER BY`, and checked `Decimal`/`i64` sums.
    InnerJoinProjectAndGroup,
    /// Suffix `.ends_with(..)` over empty, ASCII, multi-byte UTF-8, wildcard-like chars, and nullable text columns.
    StringEndsWith,
    /// Case-folding `.to_lowercase()` / `.to_uppercase()` and case-insensitive `.icontains` / `.istarts_with` / `.iends_with` / `.ieq`.
    CaseFold,
    /// Checked `u64` and `f64` arithmetic (`+`, `-`, `*`, `/`) with underflow, overflow, division-by-zero, and non-finite refusals.
    UnsignedAndFloatArith,
    /// Ordering on `Option<T>` (`None` first in `Asc`, last in `Desc`) and stateless `seek_after` keyset pagination.
    OptionOrder,
    /// Multi-column equijoin (`a.k1 == b.k1 && a.k2 == b.k2`) and `left_join` preserving unmatched left rows with `None` right columns.
    CompositeAndLeftJoin,
    /// Fixed-dimension `Vector<N>` storage, equality, and exact `l2_distance`, `cosine_distance`, and `inner_product` with pre-filtering.
    VectorDistance,
}

impl CapabilityTag {
    pub const ALL: &'static [CapabilityTag] = &[
        CapabilityTag::BasicFilter,
        CapabilityTag::InSet,
        CapabilityTag::NullableTwoValuedEq,
        CapabilityTag::TotalOrderSort,
        CapabilityTag::WindowTakeOffset,
        CapabilityTag::CheckedProjection,
        CapabilityTag::MultiBlockStageBarrier,
        CapabilityTag::WindowedCount,
        CapabilityTag::WindowedExists,
        CapabilityTag::BoundedCount,
        CapabilityTag::Utf8ByteLen,
        CapabilityTag::UnicodeCharCount,
        CapabilityTag::NulInText,
        CapabilityTag::EnumDeclarationOrderSort,
        CapabilityTag::EnumOrderedComparison,
        CapabilityTag::NestedValuePath,
        CapabilityTag::IntegerWidths,
        CapabilityTag::CharColumn,
        CapabilityTag::BytesEquality,
        CapabilityTag::BytesOrder,
        CapabilityTag::FloatOrder,
        CapabilityTag::NonFiniteFloatGuard,
        CapabilityTag::TimestampOrder,
        CapabilityTag::SubMillisecondTimestamps,
        CapabilityTag::DateOrder,
        CapabilityTag::UuidColumn,
        CapabilityTag::CheckedSum,
        CapabilityTag::CountAndCheckedSum,
        CapabilityTag::WholeQueryExtremesAndAvg,
        CapabilityTag::GroupByAggregate,
        CapabilityTag::StringContains,
        CapabilityTag::TextPattern,
        CapabilityTag::DistinctStage,
        CapabilityTag::DecimalColumnAndArith,
        CapabilityTag::ExactDecimalDivision,
        CapabilityTag::SemiJoinWithWithout,
        CapabilityTag::InnerJoinProjectAndGroup,
        CapabilityTag::StringEndsWith,
        CapabilityTag::CaseFold,
        CapabilityTag::UnsignedAndFloatArith,
        CapabilityTag::OptionOrder,
        CapabilityTag::CompositeAndLeftJoin,
        CapabilityTag::VectorDistance,
    ];
}

pub const MANDATORY_BASELINE_CAPABILITIES: &[CapabilityTag] = &[
    CapabilityTag::BasicFilter,
    CapabilityTag::NullableTwoValuedEq,
    CapabilityTag::TotalOrderSort,
    CapabilityTag::WindowTakeOffset,
    CapabilityTag::WindowedCount,
    CapabilityTag::WindowedExists,
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TckOutcome {
    Verified(CapabilityTag),
    Unsupported(CapabilityTag),
    Failed {
        case_name: &'static str,
        capability: CapabilityTag,
        reason: String,
    },
}

#[derive(Clone, Debug)]
pub struct TckReport {
    pub driver_name: &'static str,
    pub outcomes: Vec<TckOutcome>,
    pub verified_capabilities: BTreeSet<CapabilityTag>,
    pub missing_mandatory: Vec<CapabilityTag>,
}

impl TckReport {
    pub fn is_compliant(&self) -> bool {
        let has_failures = self.outcomes.iter().any(|o| matches!(o, TckOutcome::Failed { .. }));
        !has_failures && self.missing_mandatory.is_empty()
    }
    pub fn failed(&self, cap: CapabilityTag) -> bool {
        self.outcomes.iter().any(|o| matches!(o, TckOutcome::Failed { capability, .. } if *capability == cap))
    }
}

/// An entity the kit can seed any driver with. Rows are compared by their column values, so the
/// entity needs no `Eq` or `Ord`; `Debug` is for reports.
pub trait TckEntity: Queryable + Send + std::fmt::Debug {}
impl<T: Queryable + Send + std::fmt::Debug> TckEntity for T {}

/// Abstract driver under test by `linqr-conformance`.
pub trait ConformanceTarget {
    const NAME: &'static str;
    /// Signed-only stores must report an out-of-range value, never truncate it.
    const SIGNED_STORAGE: bool = false;
    /// Store fixtures check cursor behavior and return a scoped explanation.
    /// A physical evaluator without a dataset has no public cursor or explain API.
    fn store_contract(&self) -> Result<Option<ExecutionPlan>, StorageError> {
        Ok(None)
    }

    /// Label to use in the report for this driver instance.
    fn name(&self) -> &'static str {
        Self::NAME
    }
    fn execute_rows<T: TckEntity>(&self, seed: &[T], plan: &Plan<T>) -> Result<Vec<T>, StorageError> {
        let (tpl, params) = lower_to_physical(None, plan, Fetch::All).unwrap();
        self.execute_template_rows(seed, &tpl, &params)
    }

    /// Executes deliberately altered physical inputs that cannot be represented by a plan.
    fn execute_template_rows<T: TckEntity>(
        &self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar],
    ) -> Result<Vec<T>, StorageError> {
        decode_rows(self.execute_projected(seed, tpl, params)?)
    }
    fn execute_count<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<usize, StorageError>;
    fn execute_exists<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<bool, StorageError>;
    fn execute_aggregate<T: TckEntity>(&self, _: &[T], _: &PhysicalTemplate, _: &[Scalar]) -> Result<Vec<Scalar>, StorageError> {
        Err(StorageError::unsupported("whole-query aggregate"))
    }
    fn execute_projected<T: TckEntity>(&self, _: &[T], _: &PhysicalTemplate, _: &[Scalar]) -> Result<Vec<Vec<Scalar>>, StorageError> {
        Err(StorageError::unsupported("projected or grouped rows"))
    }
    /// Executes a multi-relation template (`.with(..)`, `.without(..)`, or `.join(..)`) over two
    /// seeded relations. `RelationSlot(0)` resolves to `left_seed` (`L`), and any
    /// `RelationSlot(slot)` with `slot >= 1` resolves to `right_seed` (`R`).
    fn execute_multi_projected<L: TckEntity, R: TckEntity>(
        &self,
        _left_seed: &[L],
        _right_seed: &[R],
        _tpl: &PhysicalTemplate,
        _params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        Err(StorageError::unsupported("multi-relation query"))
    }
}

/// A reusable pair of fixtures on the same synchronous store. Replace the
/// contents of the requested slot and return its mapped dataset. Distinct
/// slots must stay independent even when both sides use the same schema.
pub trait StoreFixture {
    const NAME: &'static str;
    /// Signed-only stores must report an out-of-range value, never truncate it.
    const SIGNED_STORAGE: bool = false;
    fn seed<T: TckEntity>(
        &self,
        slot: usize,
        rows: &[T],
    ) -> Result<Dataset<'_, impl SyncDriver<Explanation = Result<ExecutionPlan, StorageError>>, T>, StorageError>;
}

fn request<'a>(tpl: &PhysicalTemplate, params: &[Scalar], relations: &'a [String]) -> PhysicalRequest<'a> {
    PhysicalRequest {
        template: tpl.clone(),
        params: params.to_vec(),
        relations,
        exact_output_total: false,
    }
}

impl<F: StoreFixture> ConformanceTarget for F {
    const NAME: &'static str = F::NAME;
    const SIGNED_STORAGE: bool = F::SIGNED_STORAGE;

    fn store_contract(&self) -> Result<Option<ExecutionPlan>, StorageError> {
        let rows = tck_seed_dataset();
        store_contract!(self.seed(0, &rows)?)
    }

    fn execute_rows<T: TckEntity>(&self, seed: &[T], plan: &Plan<T>) -> Result<Vec<T>, StorageError> {
        let source = self.seed(0, seed)?;
        plan.on(&source).all()
    }

    fn execute_count<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<usize, StorageError> {
        let source = self.seed(0, seed)?;
        source.driver().query_count_sync(request(tpl, params, &[source.name().to_owned()]))
    }

    fn execute_exists<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<bool, StorageError> {
        let source = self.seed(0, seed)?;
        source.driver().query_exists_sync(request(tpl, params, &[source.name().to_owned()]))
    }

    fn execute_aggregate<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<Scalar>, StorageError> {
        let mut rows = self.execute_projected(seed, tpl, params)?;
        if rows.len() != 1 {
            return Err(StorageError::engine("expected one aggregate row"));
        }
        Ok(rows.pop().unwrap())
    }

    fn execute_projected<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let source = self.seed(0, seed)?;
        source.driver().query_rows_sync(request(tpl, params, &[source.name().to_owned()]))
    }

    fn execute_multi_projected<L: TckEntity, R: TckEntity>(
        &self, left_seed: &[L], right_seed: &[R], tpl: &PhysicalTemplate, params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let left = self.seed(0, left_seed)?;
        let mut names = vec![left.name().to_owned()];
        if tpl.relation_slots() > 1 {
            let right = self.seed(1, right_seed)?;
            names.resize(tpl.relation_slots(), right.name().to_owned());
        }
        left.driver().query_rows_sync(request(tpl, params, &names))
    }
}

// --- Mutant 1: `RejectAllDriver` rejects everything (exercises the mandatory baseline) ---
#[derive(Clone)]
pub struct RejectAllDriver;

impl ConformanceTarget for RejectAllDriver {
    const NAME: &'static str = "Mutant::RejectAllDriver";

    fn execute_rows<T: TckEntity>(&self, _: &[T], _: &Plan<T>) -> Result<Vec<T>, StorageError> {
        Err(StorageError::unsupported("this mutant refuses everything"))
    }
    fn execute_count<T: TckEntity>(&self, _: &[T], _: &PhysicalTemplate, _: &[Scalar]) -> Result<usize, StorageError> {
        Err(StorageError::unsupported("this mutant refuses everything"))
    }
    fn execute_exists<T: TckEntity>(&self, _: &[T], _: &PhysicalTemplate, _: &[Scalar]) -> Result<bool, StorageError> {
        Err(StorageError::unsupported("this mutant refuses everything"))
    }
}

type Sabotage = fn(&mut PhysicalTemplate);
/// Alters one value on its way into the driver, as an adapter that changes what it stores or binds.
type Corruption = fn(&mut Scalar);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum CallKind {
    Rows,
    Count,
    Exists,
    Aggregate,
    Projected,
    MultiProjected,
}

#[derive(PartialEq, Eq, Hash)]
struct CallKey {
    kind: CallKind,
    tpl: PhysicalTemplate,
    left_seed: Vec<Vec<Scalar>>,
    right_seed: Vec<Vec<Scalar>>,
    params: Vec<Scalar>,
}

impl CallKey {
    fn single<T: TckEntity>(kind: CallKind, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Self {
        Self {
            kind,
            tpl: tpl.clone(),
            left_seed: seed.iter().map(|r| r.leaf_scalars()).collect(),
            right_seed: Vec::new(),
            params: params.to_vec(),
        }
    }

    fn multi<L: TckEntity, R: TckEntity>(
        left_seed: &[L],
        right_seed: &[R],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Self {
        Self {
            kind: CallKind::MultiProjected,
            tpl: tpl.clone(),
            left_seed: left_seed.iter().map(|r| r.leaf_scalars()).collect(),
            right_seed: right_seed.iter().map(|r| r.leaf_scalars()).collect(),
            params: params.to_vec(),
        }
    }
}

#[derive(Clone)]
enum RecordedError {
    Unsupported(String),
    Value(String),
    Eval(EvalError),
    Engine(String),
}

impl RecordedError {
    fn from_storage(err: &StorageError) -> Self {
        match err {
            StorageError::Unsupported(r) => Self::Unsupported(r.to_string()),
            StorageError::Value(r) => Self::Value(r.to_string()),
            StorageError::Eval(e) => Self::Eval(e.clone()),
            StorageError::Engine(r) => Self::Engine(r.to_string()),
        }
    }

    fn to_storage(&self) -> StorageError {
        match self {
            Self::Unsupported(msg) => StorageError::unsupported(msg.clone()),
            Self::Value(msg) => StorageError::value(msg.clone()),
            Self::Eval(e) => StorageError::Eval(e.clone()),
            Self::Engine(msg) => StorageError::engine(msg.clone()),
        }
    }
}

#[derive(Clone)]
enum RecordedResult {
    Rows(Result<Vec<Vec<Scalar>>, RecordedError>),
    Count(Result<usize, RecordedError>),
    Exists(Result<bool, RecordedError>),
    Aggregate(Result<Vec<Scalar>, RecordedError>),
    Projected(Result<Vec<Vec<Scalar>>, RecordedError>),
    MultiProjected(Result<Vec<Vec<Scalar>>, RecordedError>),
}

type HonestCache = HashMap<CallKey, RecordedResult>;

/// Wraps the honest driver during `certify` to record exact per-query outcomes so
/// mutants that leave a template and its inputs unchanged do not re-run the same
/// database query 27 times.
struct RecordingDriver<'a, D> {
    driver: &'a D,
    cache: RefCell<HonestCache>,
}

impl<'a, D> RecordingDriver<'a, D> {
    fn new(driver: &'a D) -> Self {
        Self { driver, cache: RefCell::new(HashMap::new()) }
    }

    fn into_cache(self) -> HonestCache {
        self.cache.into_inner()
    }
}

impl<D: ConformanceTarget> ConformanceTarget for RecordingDriver<'_, D> {
    const NAME: &'static str = D::NAME;
    const SIGNED_STORAGE: bool = D::SIGNED_STORAGE;

    fn name(&self) -> &'static str {
        self.driver.name()
    }

    fn execute_rows<T: TckEntity>(&self, seed: &[T], plan: &Plan<T>) -> Result<Vec<T>, StorageError> {
        let res = self.driver.execute_rows(seed, plan);
        let (tpl, params) = lower_to_physical(None, plan, Fetch::All).unwrap();
        let rec = match &res {
            Ok(rows) => Ok(rows.iter().map(|r| r.leaf_scalars()).collect()),
            Err(e) => Err(RecordedError::from_storage(e)),
        };
        self.cache.borrow_mut().insert(CallKey::single(CallKind::Rows, seed, &tpl, &params), RecordedResult::Rows(rec));
        res
    }

    fn execute_count<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<usize, StorageError> {
        let res = self.driver.execute_count(seed, tpl, params);
        let rec = res.as_ref().copied().map_err(RecordedError::from_storage);
        self.cache.borrow_mut().insert(CallKey::single(CallKind::Count, seed, tpl, params), RecordedResult::Count(rec));
        res
    }

    fn execute_exists<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<bool, StorageError> {
        let res = self.driver.execute_exists(seed, tpl, params);
        let rec = res.as_ref().copied().map_err(RecordedError::from_storage);
        self.cache.borrow_mut().insert(CallKey::single(CallKind::Exists, seed, tpl, params), RecordedResult::Exists(rec));
        res
    }

    fn execute_aggregate<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<Scalar>, StorageError> {
        let res = self.driver.execute_aggregate(seed, tpl, params);
        let rec = res.as_ref().cloned().map_err(RecordedError::from_storage);
        self.cache.borrow_mut().insert(CallKey::single(CallKind::Aggregate, seed, tpl, params), RecordedResult::Aggregate(rec));
        res
    }

    fn execute_projected<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let res = self.driver.execute_projected(seed, tpl, params);
        let rec = res.as_ref().cloned().map_err(RecordedError::from_storage);
        self.cache.borrow_mut().insert(CallKey::single(CallKind::Projected, seed, tpl, params), RecordedResult::Projected(rec));
        res
    }

    fn execute_multi_projected<L: TckEntity, R: TckEntity>(
        &self,
        left_seed: &[L],
        right_seed: &[R],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let res = self.driver.execute_multi_projected(left_seed, right_seed, tpl, params);
        let rec = res.as_ref().cloned().map_err(RecordedError::from_storage);
        self.cache.borrow_mut().insert(CallKey::multi(left_seed, right_seed, tpl, params), RecordedResult::MultiProjected(rec));
        res
    }
}

/// Reuses the same instantiated test suite for every sabotage of a given driver.
struct Mutated<'a, D> {
    driver: &'a D,
    honest: &'a HonestCache,
    name: &'static str,
    sabotage: Sabotage,
    corruption: Option<Corruption>,
}

impl<D> Mutated<'_, D> {
    fn mutate(&self, template: &PhysicalTemplate) -> PhysicalTemplate {
        let mut template = template.clone();
        (self.sabotage)(&mut template);
        template
    }

    /// The rows and bound values the driver receives, or `None` when this mutant leaves them alone.
    /// A row keeps its values when none changes or when the change leaves a column's domain.
    fn corrupt<T: TckEntity>(&self, seed: &[T], params: &[Scalar]) -> Option<(Vec<T>, Vec<Scalar>)> {
        let corruption = self.corruption?;
        let alter = |mut value: Scalar| {
            corruption(&mut value);
            value
        };
        let mut changed = false;
        let rows = seed
            .iter()
            .map(|row| {
                let stored = row.leaf_scalars();
                let altered: Vec<Scalar> = stored.iter().cloned().map(alter).collect();
                if altered == stored {
                    return row.duplicate();
                }
                match T::try_from_row(&mut altered.into_iter()) {
                    Ok(corrupted_row) => {
                        changed = true;
                        corrupted_row
                    }
                    Err(_) => row.duplicate(),
                }
            })
            .collect();
        let altered_params: Vec<Scalar> = params.iter().cloned().map(alter).collect();
        if altered_params != params {
            changed = true;
        }
        changed.then_some((rows, altered_params))
    }
}

/// An engine that keeps text as a C string stores it up to the first NUL.
fn truncate_text_at_nul(value: &mut Scalar) {
    if let Scalar::Str(text) = value {
        if let Some(end) = text.find('\0') {
            text.truncate(end);
        }
    }
}

/// Stores or binds zero in place of NaN and the infinities.
fn coerce_non_finite_floats(value: &mut Scalar) {
    if let Scalar::F64(float) = value {
        if !float.0.is_finite() {
            float.0 = 0.0;
        }
    }
}

/// Measures text in the other unit: bytes for `chars().count()`, scalar values for `len()`.
fn swap_length_units(t: &mut PhysicalTemplate) {
    for node in &mut t.nodes {
        node.op = match node.op {
            ExprNode::ByteLen(x) => ExprNode::CharCount(x),
            ExprNode::CharCount(x) => ExprNode::ByteLen(x),
            _ => continue,
        };
    }
}

impl<D: ConformanceTarget> ConformanceTarget for Mutated<'_, D> {
    const NAME: &'static str = "Mutant";
    const SIGNED_STORAGE: bool = D::SIGNED_STORAGE;

    fn name(&self) -> &'static str {
        self.name
    }

    fn execute_rows<T: TckEntity>(&self, seed: &[T], plan: &Plan<T>) -> Result<Vec<T>, StorageError> {
        let (tpl, params) = lower_to_physical(None, plan, Fetch::All).unwrap();
        let mutated = self.mutate(&tpl);
        // Only sabotaged inputs need physical dispatch. Honest observations
        // come from the public typed terminal, including native row decoders.
        if let Some((seed, params)) = self.corrupt(seed, &params) {
            return self.driver.execute_template_rows(&seed, &mutated, &params);
        }
        if mutated == tpl {
            let key = CallKey::single(CallKind::Rows, seed, &tpl, &params);
            if let Some(RecordedResult::Rows(rec)) = self.honest.get(&key) {
                return match rec {
                    Ok(rows) => decode_rows(rows.clone()),
                    Err(e) => Err(e.to_storage()),
                };
            }
            return self.driver.execute_rows(seed, plan);
        }
        self.driver.execute_template_rows(seed, &mutated, &params)
    }

    fn execute_count<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<usize, StorageError> {
        let mutated = self.mutate(tpl);
        match self.corrupt(seed, params) {
            Some((seed, params)) => self.driver.execute_count(&seed, &mutated, &params),
            None => {
                if mutated == *tpl {
                    if let Some(RecordedResult::Count(rec)) = self.honest.get(&CallKey::single(CallKind::Count, seed, tpl, params)) {
                        return rec.as_ref().copied().map_err(RecordedError::to_storage);
                    }
                }
                self.driver.execute_count(seed, &mutated, params)
            }
        }
    }

    fn execute_exists<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<bool, StorageError> {
        let mutated = self.mutate(tpl);
        match self.corrupt(seed, params) {
            Some((seed, params)) => self.driver.execute_exists(&seed, &mutated, &params),
            None => {
                if mutated == *tpl {
                    if let Some(RecordedResult::Exists(rec)) = self.honest.get(&CallKey::single(CallKind::Exists, seed, tpl, params)) {
                        return rec.as_ref().copied().map_err(RecordedError::to_storage);
                    }
                }
                self.driver.execute_exists(seed, &mutated, params)
            }
        }
    }

    fn execute_aggregate<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<Scalar>, StorageError> {
        let mutated = self.mutate(tpl);
        match self.corrupt(seed, params) {
            Some((seed, params)) => self.driver.execute_aggregate(&seed, &mutated, &params),
            None => {
                if mutated == *tpl {
                    if let Some(RecordedResult::Aggregate(rec)) = self.honest.get(&CallKey::single(CallKind::Aggregate, seed, tpl, params)) {
                        return rec.as_ref().cloned().map_err(RecordedError::to_storage);
                    }
                }
                self.driver.execute_aggregate(seed, &mutated, params)
            }
        }
    }

    fn execute_projected<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let mutated = self.mutate(tpl);
        match self.corrupt(seed, params) {
            Some((seed, params)) => self.driver.execute_projected(&seed, &mutated, &params),
            None => {
                if mutated == *tpl {
                    if let Some(RecordedResult::Projected(rec)) = self.honest.get(&CallKey::single(CallKind::Projected, seed, tpl, params)) {
                        return rec.as_ref().cloned().map_err(RecordedError::to_storage);
                    }
                }
                self.driver.execute_projected(seed, &mutated, params)
            }
        }
    }

    fn execute_multi_projected<L: TckEntity, R: TckEntity>(
        &self,
        left_seed: &[L],
        right_seed: &[R],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let mutated = self.mutate(tpl);
        match (self.corrupt(left_seed, params), self.corrupt(right_seed, &[])) {
            (Some((left, params)), Some((right, _))) => {
                self.driver.execute_multi_projected(&left, &right, &mutated, &params)
            }
            (Some((left, params)), None) => {
                self.driver.execute_multi_projected(&left, right_seed, &mutated, &params)
            }
            (None, Some((right, _))) => {
                self.driver.execute_multi_projected(left_seed, &right, &mutated, params)
            }
            (None, None) => {
                if mutated == *tpl {
                    if let Some(RecordedResult::MultiProjected(rec)) = self.honest.get(&CallKey::multi(left_seed, right_seed, tpl, params)) {
                        return rec.as_ref().cloned().map_err(RecordedError::to_storage);
                    }
                }
                self.driver.execute_multi_projected(left_seed, right_seed, &mutated, params)
            }
        }
    }
}

/// Silently ignores every filter, both before and after grouping.
fn drop_filters(t: &mut PhysicalTemplate) {
    for seg in &mut t.groups {
        for b in &mut seg.blocks {
            b.filter = None;
        }
    }
    for b in &mut t.blocks {
        b.filter = None;
    }
}

/// Silently ignores post-group (`HAVING`) filters while preserving pre-group `WHERE` filters.
fn drop_having(t: &mut PhysicalTemplate) {
    if !t.groups.is_empty() {
        for b in &mut t.blocks {
            b.filter = None;
        }
    }
}

/// Ignores membership predicates over ordinary columns.
fn ignore_membership(t: &mut PhysicalTemplate) {
    for i in 0..t.nodes.len() {
        if let ExprNode::InSet(operand, _) = t.nodes[i].op {
            if !matches!(t.nodes[operand.0 as usize].ty.kind, linqr::ir::ValueKind::Enum(_)) {
                t.nodes[i].op = ExprNode::ConstBool(true);
            }
        }
    }
}

/// Reverses each sort key.
fn reverse_sort(t: &mut PhysicalTemplate) {
    for seg in &mut t.groups {
        for b in &mut seg.blocks {
            if let PhysicalOrdering::By(keys) = &mut b.ordering {
                for k in keys {
                    k.dir = if k.dir == SortDir::Asc { SortDir::Desc } else { SortDir::Asc };
                }
            }
        }
    }
    for b in &mut t.blocks {
        if let PhysicalOrdering::By(keys) = &mut b.ordering {
            for k in keys {
                k.dir = if k.dir == SortDir::Asc { SortDir::Desc } else { SortDir::Asc };
            }
        }
    }
}

/// Honors `Take` while silently dropping the `skip` of an `Offset`.
fn ignore_offset(t: &mut PhysicalTemplate) {
    for seg in &mut t.groups {
        for b in &mut seg.blocks {
            if let PhysicalWindow::Offset { take, .. } = b.window {
                b.window = take.map_or(PhysicalWindow::Unbounded, PhysicalWindow::Take);
            }
        }
    }
    for b in &mut t.blocks {
        if let PhysicalWindow::Offset { take, .. } = b.window {
            b.window = take.map_or(PhysicalWindow::Unbounded, PhysicalWindow::Take);
        }
    }
}

/// Drops windows before the final block of a count.
fn drop_earlier_count_windows(t: &mut PhysicalTemplate) {
    if matches!(t.demand, TerminalDemand::Count) {
        if let Some((_, preceding)) = t.blocks.split_last_mut() {
            for block in preceding {
                block.window = PhysicalWindow::Unbounded;
            }
        }
    }
}

/// Interns sorted variant tables so repeated mutant runs allocate each unique
/// sorted enum slice at most once per process instead of leaking on every call.
fn intern_sorted_variants(variants: &[&'static str]) -> &'static [&'static str] {
    static CACHE: OnceLock<Mutex<HashMap<Vec<&'static str>, &'static [&'static str]>>> =
        OnceLock::new();
    let mut sorted = variants.to_vec();
    sorted.sort_unstable();
    let mut map = CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(&interned) = map.get(&sorted) {
        return interned;
    }
    let leaked: &'static [&'static str] = Box::leak(sorted.clone().into_boxed_slice());
    map.insert(sorted, leaked);
    leaked
}

/// Orders enums by their stored name. It hands the wrapped driver a
/// schema whose variant tables are sorted alphabetically, which is exactly what a provider
/// does when it sorts the text column (or the JSON string) directly.
fn sort_enums_lexically(t: &mut PhysicalTemplate) {
    // Node types carry the variant tables drivers rank by; sorting them by name is what a
    // provider does when it orders the stored text directly.
    for node in &mut t.nodes {
        if let ValueKind::Enum(meta) = node.ty.kind {
            node.ty.kind = ValueKind::Enum(EnumMeta {
                variants: intern_sorted_variants(meta.variants),
            });
        }
    }
}

/// Replaces substring `.contains(..)` predicates with `true`.
fn ignore_contains(t: &mut PhysicalTemplate) {
    for node in &mut t.nodes {
        if matches!(node.op, ExprNode::Contains(_, _)) {
            node.op = ExprNode::ConstBool(true);
        }
    }
}

/// Drops unwindowed, unsorted `.distinct()` stages into duplicate-preserving projections or counts.
fn drop_distinct(t: &mut PhysicalTemplate) {
    if t.groups.len() == 1
        && t.groups[0].group.distinct
        && t.blocks.iter().all(|b| {
            b.filter.is_none()
                && matches!(b.ordering, PhysicalOrdering::Unordered)
                && b.window == PhysicalWindow::Unbounded
        })
    {
        match t.demand {
            TerminalDemand::Rows(_) => {
                t.demand = TerminalDemand::Rows(ProjectionShape::Exprs(
                    t.groups[0].group.keys.clone(),
                ));
                t.blocks = std::mem::take(&mut t.groups[0].blocks);
                t.groups.clear();
            }
            TerminalDemand::Count | TerminalDemand::Exists => {
                t.blocks = std::mem::take(&mut t.groups[0].blocks);
                t.groups.clear();
            }
            _ => {}
        }
    }
}

/// Inverts `.with(..)` (`EXISTS`) <-> `.without(..)` (`NOT EXISTS`) semi-join predicates.
fn invert_semi_joins(t: &mut PhysicalTemplate) {
    fn flip_blocks(blocks: &mut [QueryBlock]) {
        for b in blocks {
            for sj in &mut b.semi_joins {
                sj.presence = !sj.presence;
                for seg in &mut sj.right.groups {
                    flip_blocks(&mut seg.blocks);
                }
                flip_blocks(&mut sj.right.blocks);
            }
        }
    }
    for seg in &mut t.groups {
        flip_blocks(&mut seg.blocks);
    }
    flip_blocks(&mut t.blocks);
}

/// Silently drops post-step join predicates and right-input filters on inner joins.
fn drop_join_filters(t: &mut PhysicalTemplate) {
    if let Some(join) = &mut t.join {
        for step in &mut join.steps {
            step.filters.clear();
            for seg in &mut step.right.groups {
                for b in &mut seg.blocks {
                    b.filter = None;
                }
            }
            for b in &mut step.right.blocks {
                b.filter = None;
            }
        }
    }
}

/// Silently drops the filters of a join's left input and of every semi-join's right input.
fn drop_input_filters(t: &mut PhysicalTemplate) {
    fn clear(input: &mut PhysicalSubquery) {
        let grouped = input.groups.iter_mut().flat_map(|seg| &mut seg.blocks);
        for block in grouped.chain(&mut input.blocks) {
            block.filter = None;
        }
    }
    fn clear_right_inputs(blocks: &mut [QueryBlock]) {
        for sj in blocks.iter_mut().flat_map(|block| &mut block.semi_joins) {
            clear(&mut sj.right);
        }
    }
    if let Some(join) = &mut t.join {
        clear(&mut join.base);
    }
    for seg in &mut t.groups {
        clear_right_inputs(&mut seg.blocks);
    }
    clear_right_inputs(&mut t.blocks);
}

enum Grafted {
    Node(ExprNode),
    Existing(ExprId),
}

/// Copies the expression `id` of `from` to the end of `to`, rewriting each field and group
/// slot with `leaf`. `None` when the expression holds a node this helper does not copy.
fn graft(
    from: &[TypedNode],
    id: ExprId,
    to: &mut Vec<TypedNode>,
    leaf: &dyn Fn(&ExprNode) -> Option<Grafted>,
) -> Option<ExprId> {
    let source = &from[usize::from(id.0)];
    let mut copy = |child: &ExprId| graft(from, *child, to, leaf);
    let op = match &source.op {
        node @ (ExprNode::Field(_) | ExprNode::GroupSlot { .. }) => match leaf(node)? {
            Grafted::Existing(id) => return Some(id),
            Grafted::Node(node) => node,
        },
        node @ (ExprNode::Param(_) | ExprNode::ConstBool(_)) => node.clone(),
        ExprNode::Not(x) => ExprNode::Not(copy(x)?),
        ExprNode::IsNull(x) => ExprNode::IsNull(copy(x)?),
        ExprNode::IsNotNull(x) => ExprNode::IsNotNull(copy(x)?),
        ExprNode::And(items) => ExprNode::And(items.iter().map(&mut copy).collect::<Option<_>>()?),
        ExprNode::Or(items) => ExprNode::Or(items.iter().map(&mut copy).collect::<Option<_>>()?),
        ExprNode::Cmp(op, a, b) => ExprNode::Cmp(*op, copy(a)?, copy(b)?),
        ExprNode::Arith(op, a, b) => ExprNode::Arith(*op, copy(a)?, copy(b)?),
        ExprNode::EqNullable(a, b) => ExprNode::EqNullable(copy(a)?, copy(b)?),
        ExprNode::NeNullable(a, b) => ExprNode::NeNullable(copy(a)?, copy(b)?),
        _ => return None,
    };
    to.push(TypedNode { op, ..source.clone() });
    Some(ExprId(u16::try_from(to.len() - 1).ok()?))
}

/// `first && rest..`, tested in that order.
fn conjunction(
    nodes: &mut Vec<TypedNode>,
    first: ExprId,
    rest: impl IntoIterator<Item = ExprId>,
) -> ExprId {
    let mut node = nodes[usize::from(first.0)].clone();
    node.op = ExprNode::And(std::iter::once(first).chain(rest).collect());
    nodes.push(node);
    ExprId((nodes.len() - 1) as u16)
}

/// Tests a filter over group keys below the grouping and ahead of the filter that chose the
/// grouped rows, as a planner does when it merges the two levels and orders them by cost.
fn sink_group_key_filter(t: &mut PhysicalTemplate) {
    let [seg] = &mut t.groups[..] else { return };
    let [input] = &mut seg.blocks[..] else { return };
    let (Some(below), Some(above)) = (input.filter, t.blocks[0].filter) else { return };
    if !expression_is_fallible(&t.nodes, above) {
        return;
    }
    let group = &seg.group;
    let key = |node: &ExprNode| match node {
        ExprNode::GroupSlot { generation, slot, .. } if *generation == group.generation => {
            match group.slots.get(usize::from(*slot))? {
                GroupSlot::Key(key) => Some(Grafted::Existing(group.keys[*key])),
                GroupSlot::Aggregate(_) => None,
            }
        }
        _ => None,
    };
    let source = t.nodes.clone();
    let Some(sunk) = graft(&source, above, &mut t.nodes, &key) else { return };
    input.filter = Some(conjunction(&mut t.nodes, sunk, [below]));
}

/// Tests each inner-join input's own filter after the filter that reads the join, as a
/// planner does when it merges an input into the join and orders the predicates by cost.
fn defer_join_input_filters(t: &mut PhysicalTemplate) {
    let PhysicalTemplate { nodes: root, join: Some(join), groups, blocks, .. } = t else { return };
    if join.steps.iter().any(|step| !matches!(step.kind, PhysicalJoinKind::Inner)) {
        return;
    }
    let reader = &mut groups.first_mut().map_or(blocks, |seg| &mut seg.blocks)[0];
    let Some(above) = reader.filter.filter(|&filter| expression_is_fallible(root, filter)) else {
        return;
    };
    let rights = join.steps.iter_mut().map(|step| (&mut step.right, step.left_width));
    let mut deferred = Vec::new();
    for (input, offset) in std::iter::once((&mut join.base, 0)).chain(rights) {
        let PhysicalSubquery { nodes, groups, blocks, .. } = input;
        let ([], [block]) = (&groups[..], &mut blocks[..]) else { continue };
        let plain = block.semi_joins.is_empty()
            && block.window == PhysicalWindow::Unbounded
            && matches!(block.ordering, PhysicalOrdering::Unordered);
        let Some(filter) = block.filter.filter(|_| plain) else { continue };
        let shifted = |node: &ExprNode| match node {
            ExprNode::Field(field) => Some(Grafted::Node(ExprNode::Field(FieldId(field.0 + offset)))),
            _ => None,
        };
        if let Some(moved) = graft(nodes, filter, root, &shifted) {
            block.filter = None;
            deferred.push(moved);
        }
    }
    if !deferred.is_empty() {
        reader.filter = Some(conjunction(root, above, deferred));
    }
}

/// Swaps suffix `.ends_with(..)` into prefix `.starts_with(..)`.
fn swap_ends_with_to_starts_with(t: &mut PhysicalTemplate) {
    for node in &mut t.nodes {
        if let ExprNode::EndsWith(expr, pid) = node.op {
            node.op = ExprNode::StartsWith(expr, pid);
        }
    }
}

/// Replaces `Lower(x)` and `Upper(x)` with `x`, dropping case folding.
fn drop_case_fold(t: &mut PhysicalTemplate) {
    for i in 0..t.nodes.len() {
        match t.nodes[i].op {
            ExprNode::Lower(x) | ExprNode::Upper(x) => {
                t.nodes[i] = t.nodes[x.0 as usize].clone();
            }
            _ => {}
        }
    }
}

/// Swaps `ArithOp::Add` <-> `ArithOp::Sub` on `U64` and `F64` arithmetic nodes.
fn swap_u64_f64_add_sub(t: &mut PhysicalTemplate) {
    for node in &mut t.nodes {
        if matches!(node.ty.kind, ValueKind::U64 | ValueKind::F64) {
            match &mut node.op {
                ExprNode::Arith(op @ ArithOp::Add, _, _) => *op = ArithOp::Sub,
                ExprNode::Arith(op @ ArithOp::Sub, _, _) => *op = ArithOp::Add,
                _ => {}
            }
        }
    }
}

/// Flips `SortDir::Asc` <-> `SortDir::Desc` on nullable sort keys.
fn flip_nullable_sort_dir(t: &mut PhysicalTemplate) {
    for seg in &mut t.groups {
        for b in &mut seg.blocks {
            if let PhysicalOrdering::By(keys) = &mut b.ordering {
                for k in keys {
                    if t.nodes[k.expr.0 as usize].ty.nullable {
                        k.dir = if k.dir == SortDir::Asc {
                            SortDir::Desc
                        } else {
                            SortDir::Asc
                        };
                    }
                }
            }
        }
    }
    for b in &mut t.blocks {
        if let PhysicalOrdering::By(keys) = &mut b.ordering {
            for k in keys {
                if t.nodes[k.expr.0 as usize].ty.nullable {
                    k.dir = if k.dir == SortDir::Asc {
                        SortDir::Desc
                    } else {
                        SortDir::Asc
                    };
                }
            }
        }
    }
}

/// Turns `PhysicalJoinKind::Left` into `PhysicalJoinKind::Inner`.
fn left_join_to_inner(t: &mut PhysicalTemplate) {
    if let Some(join) = &mut t.join {
        for step in &mut join.steps {
            if step.kind == PhysicalJoinKind::Left {
                step.kind = PhysicalJoinKind::Inner;
            }
        }
    }
}

/// Drops the second equijoin key from composite join steps.
fn drop_second_join_key(t: &mut PhysicalTemplate) {
    if let Some(join) = &mut t.join {
        for step in &mut join.steps {
            if step.key_pairs.len() > 1 {
                step.key_pairs.truncate(1);
            }
        }
    }
}


mod source;
mod mutants;
use source::*;
pub use mutants::*;

// ============================================================================
// Bag vs. sequence comparison and the suite runner
// ============================================================================

pub fn rows_match_by_order_state<T: Ord>(expected: &[T], actual: &[T], state: OrderState) -> bool {
    match state {
        OrderState::TotalOrder => expected == actual,
        OrderState::UnorderedBag | OrderState::PartialOrder => {
            if expected.len() != actual.len() {
                return false;
            }
            let mut multiset_a: BTreeMap<&T, usize> = BTreeMap::new();
            let mut multiset_b: BTreeMap<&T, usize> = BTreeMap::new();
            for r in expected { *multiset_a.entry(r).or_default() += 1; }
            for r in actual { *multiset_b.entry(r).or_default() += 1; }
            multiset_a == multiset_b
        }
    }
}

/// Nested entity seed. Priorities are chosen so declaration order and name order disagree on
/// every adjacent pair, and two rows tie on priority.
fn tck_work_items() -> Vec<WorkItem> {
    let item = |id, title: &str, done, points, updated_at, priority, reviewer: Option<&str>| WorkItem {
        id,
        title: title.into(),
        done,
        points,
        meta: WorkMeta { updated_at, priority, reviewer: reviewer.map(str::to_owned) },
    };
    vec![
        item(1, "rotate keys", false, 5, 100, Priority::Medium, None),
        item(2, "fix login", false, 8, 300, Priority::Critical, Some("ana")),
        item(3, "update docs", true, 1, 200, Priority::Low, None),
        item(4, "patch cache", false, 3, 150, Priority::High, Some("bo")),
        item(5, "audit logs", true, 13, 250, Priority::Critical, None),
        item(6, "tidy board", false, 2, 50, Priority::Low, Some("ana")),
    ]
}

fn tck_readings() -> Vec<Reading> {
    #[allow(clippy::too_many_arguments)]
    let reading = |id, tiny, small, medium, byte, word, hits, offset, grade, mark, digest: &[u8], extra: Option<&[u8]>| Reading {
        id,
        tiny,
        small,
        medium,
        byte,
        word,
        hits,
        offset,
        grade,
        mark,
        digest: digest.to_vec(),
        extra: extra.map(<[u8]>::to_vec),
    };
    vec![
        reading(1, i8::MIN, i16::MIN, i32::MIN, 0, 0, 0, None, 'B', None, b"", None),
        reading(2, i8::MAX, i16::MAX, i32::MAX, u8::MAX, u16::MAX, u32::MAX, Some(i32::MIN), 'a', Some('x'), b"\x00", Some(b"")),
        reading(3, -1, -300, 70_000, 200, 40_000, 3_000_000_000, Some(-5), '\u{e9}', Some('\u{1F600}'), b"\x00\xff", Some(b"\x01")),
        reading(4, 0, 0, 0, 1, 256, 65_536, Some(0), 'B', Some('x'), b"\xff", None),
        reading(5, 7, 1_000, -70_000, 128, 65_534, 1, Some(i32::MAX), '\u{1F600}', None, b"\x00\xff\x00", Some(b"\x00")),
        reading(6, -128, 255, 1_000, 255, 1, 4_294_967_294, None, 'Z', Some('\u{e9}'), b"ab", Some(b"ab")),
    ]
}

fn tck_measurements() -> Vec<Measurement> {
    let m = |id, ratio, level, drift| Measurement { id, ratio, level, drift };
    vec![
        m(1, -2.5, 1.5, None),
        m(2, -0.0, 0.1, Some(2.5)),
        m(3, 0.0, -3.25, Some(-1e300)),
        m(4, 1e-300, f32::MAX, Some(0.0)),
        m(5, 0.1, 0.1, None),
        m(6, 1e300, f32::MIN_POSITIVE, Some(2.5)),
        m(7, 3.0, 1.5, Some(f64::MAX)),
    ]
}

fn tck_events() -> Vec<Event> {
    let ms = |millis| Timestamp::from_millis(millis).expect("in range");
    let day = |y, m, d| Date::from_ymd(y, m, d).expect("a real day");
    let event = |id, at, day, token: u128, ended: Option<Timestamp>, parent: Option<u128>| Event {
        id,
        at,
        day,
        token: Uuid::from_u128(token),
        ended,
        parent: parent.map(Uuid::from_u128),
    };
    vec![
        event(1, ms(0), day(1970, 1, 1), 0, None, None),
        event(2, ms(-86_400_001), day(1969, 12, 30), u128::MAX, Some(ms(-1)), Some(0)),
        event(3, ms(1_700_000_000_123), day(2023, 11, 14), 0x0000_0000_0000_0000_ff00_0000_0000_0000, Some(ms(1_700_000_000_124)), None),
        event(4, ms(1_700_000_000_123), day(2024, 2, 29), 0xff00_0000_0000_0000_0000_0000_0000_0000, None, Some(u128::MAX)),
        event(5, ms(253_402_300_799_999), day(9999, 12, 31), 0x0123_4567_89ab_cdef_0123_4567_89ab_cdef, Some(ms(0)), Some(1)),
        event(6, ms(-62_135_596_800_000), day(1, 1, 1), 1, Some(ms(-62_135_596_800_000)), None),
    ]
}

fn dec(s: &str) -> Decimal {
    s.parse().expect("valid TCK Decimal literal")
}

/// Orders covering negative/zero/positive decimals, trailing-zero equivalence (`"0.080"` == `"0.08"`),
/// high scales up to 18, and nullable `Option<Decimal>` credits.
fn tck_decimal_orders() -> Vec<LedgerOrder> {
    let order = |id, tenant_id, region: &str, customer: &str, tier, tax_rate: &str, credit: Option<&str>| {
        LedgerOrder {
            id,
            tenant_id,
            region: region.into(),
            customer: customer.into(),
            tier,
            tax_rate: dec(tax_rate),
            credit: credit.map(dec),
        }
    };
    vec![
        order(1, 7, "NA", "Acme", Tier::Vip, "0.08", None),
        order(2, 7, "NA", "Beta", Tier::Standard, "0.080", Some("5.00")),
        order(3, 7, "EU", "Cara", Tier::Vip, "0.123456789012345678", Some("-2.25")),
        order(4, 7, "APAC", "Delta", Tier::Clearance, "0", Some("0.00")),
        order(5, 7, "EU", "Echo", Tier::Standard, "-0.05", Some("12.50")),
        order(6, 7, "NA", "Foxtrot", Tier::Clearance, "0.000125", None),
    ]
}

/// Lines covering lexical-vs-numeric order (`"-10.5"`, `"-2.25"`, `"-1.5"`, `"0"`, `"1.05"`, `"2.0"`, `"10.0"`),
/// trailing-zero normalization (`"12.50"` == `"12.5"`), exact base-10 addition (`0.1 + 0.2 == 0.3`),
/// and scales `0..=18`.
fn tck_decimal_lines() -> Vec<LedgerLine> {
    let line = |id, order_id, line_no, sku: &str, qty: &str, unit_price: &str, rebate: Option<&str>| {
        LedgerLine {
            id,
            order_id,
            line_no,
            sku: sku.into(),
            qty: dec(qty),
            unit_price: dec(unit_price),
            rebate: rebate.map(dec),
        }
    };
    vec![
        line(1, 1, 1, "ADJ-NEG10", "1", "-10.5", None),
        line(2, 1, 2, "ADJ-NEG2", "2", "-2.25", Some("0.50")),
        line(3, 1, 3, "ADJ-NEG1", "1", "-1.5", None),
        line(4, 2, 1, "FREE-0", "3", "0.00", Some("0")),
        line(5, 2, 2, "EXACT-01", "10", "0.1", Some("0.2")),
        line(6, 3, 1, "ITEM-105", "3", "1.05", Some("0.15")),
        line(7, 3, 2, "ITEM-2", "4", "2.0", None),
        line(8, 4, 1, "ITEM-10", "2.00", "10.0", Some("2.5")),
        line(9, 5, 1, "ITEM-125", "1.00", "12.50", Some("0.25")),
        line(10, 6, 1, "PREC-18", "2", "0.123456789012345678", Some("0.000000005")),
    ]
}

fn tck_join_orders() -> Vec<LedgerOrder> {
    let order = |id, tenant_id, region: &str, customer: &str, tier, tax_rate: &str, credit: Option<&str>| {
        LedgerOrder {
            id,
            tenant_id,
            region: region.into(),
            customer: customer.into(),
            tier,
            tax_rate: dec(tax_rate),
            credit: credit.map(dec),
        }
    };
    vec![
        order(1, 7, "NA", "Acme", Tier::Vip, "0.08", None),
        order(2, 7, "NA", "Beta", Tier::Standard, "0.08", Some("5.00")),
        order(3, 7, "EU", "Cara", Tier::Vip, "0.20", None),
        order(4, 7, "NA", "Delta", Tier::Clearance, "0.05", Some("10.00")),
        order(5, 9, "EU", "OtherTenant", Tier::Vip, "0.20", None),
        order(6, 7, "APAC", "Echo", Tier::Standard, "0.10", None),
    ]
}

fn tck_join_lines() -> Vec<LedgerLine> {
    let line = |id, order_id, line_no, sku: &str, qty: &str, unit_price: &str, rebate: Option<&str>| {
        LedgerLine {
            id,
            order_id,
            line_no,
            sku: sku.into(),
            qty: dec(qty),
            unit_price: dec(unit_price),
            rebate: rebate.map(dec),
        }
    };
    vec![
        line(10, 1, 1, "GPU-1", "2", "199.95", None),
        line(11, 1, 2, "NIC-1", "1", "50.10", Some("5.00")),
        line(12, 3, 1, "GPU-1", "3", "100.00", None),
        line(13, 4, 1, "SSD-1", "4", "25.00", None),
        line(14, 4, 3, "RAM-1", "2", "75.50", Some("10.00")),
        line(15, 5, 1, "GPU-1", "10", "199.95", None),
        line(16, 5, 2, "NIC-1", "5", "50.10", None),
        line(17, 999, 1, "ORPHAN", "1", "999.00", None),
        line(18, 6, 1, "CPU-1", "1", "300.00", None),
        line(19, 6, 2, "CPU-2", "2", "150.00", Some("1.00")),
        line(20, 3, 0, "PRE-0", "1", "50.00", None),
    ]
}

fn check_projected<D: ConformanceTarget, T: TckEntity>(
    driver: &D,
    outcomes: &mut Vec<TckOutcome>,
    seed: &[T],
    case_name: &'static str,
    cap: CapabilityTag,
    plan: &LogicalPlan<T>,
    order_state: OrderState,
) {
    let expected = eval_unfused_projected(None, plan, seed).expect("reference projected query succeeded");
    let (tpl, params) = lower_to_physical(
        None,
        plan,
        Fetch::All,
    ).unwrap();
    assert_eq!(
        eval_fused_projected(&tpl, &params, seed).expect("fused projected query succeeded"),
        expected,
    );
    outcomes.push(match driver.execute_projected(seed, &tpl, &params) {
        Ok(actual) if rows_match_by_order_state(&expected, &actual, order_state) => {
            TckOutcome::Verified(cap)
        }
        Err(e) if e.is_refusal() => TckOutcome::Unsupported(cap),
        other => TckOutcome::Failed {
            case_name,
            capability: cap,
            reason: format!(
                "order_state={order_state:?}, expected {expected:?}, got {other:?}"
            ),
        },
    });
}

fn check_projected_error<D: ConformanceTarget, T: TckEntity>(
    driver: &D,
    outcomes: &mut Vec<TckOutcome>,
    seed: &[T],
    case_name: &'static str,
    capability: CapabilityTag,
    plan: &LogicalPlan<T>,
    expected: EvalError,
) {
    let (tpl, params) = lower_to_physical(
        None,
        plan,
        Fetch::All,
    ).unwrap();
    assert_eq!(eval_unfused_projected(None, plan, seed), Err(expected.clone()));
    assert_eq!(eval_fused_projected(&tpl, &params, seed), Err(expected.clone()));
    outcomes.push(match driver.execute_projected(seed, &tpl, &params) {
        Err(StorageError::Eval(actual)) if actual == expected => TckOutcome::Verified(capability),
        Err(err) if err.is_refusal() => TckOutcome::Unsupported(capability),
        other => TckOutcome::Failed {
            case_name,
            capability,
            reason: format!("expected {expected:?}, got {other:?}"),
        },
    });
}

#[allow(clippy::too_many_arguments)]
fn check_multi_projected<D: ConformanceTarget, L: TckEntity, R: TckEntity>(
    driver: &D,
    outcomes: &mut Vec<TckOutcome>,
    left_seed: &[L],
    right_seed: &[R],
    case_name: &'static str,
    cap: CapabilityTag,
    tpl: &PhysicalTemplate,
    params: &[Scalar],
    slot_count: usize,
    order_state: OrderState,
    mem_expected: Option<&[Vec<Scalar>]>,
) {
    assert_eq!(slot_count, tpl.relation_slots());
    let mut relations_vec = Vec::with_capacity(slot_count);
    relations_vec.push(relation_rows(left_seed));
    for _ in 1..slot_count {
        relations_vec.push(relation_rows(right_seed));
    }
    let expected = eval_fused_multi_projected(tpl, params, &relations_vec)
        .expect("fused multi-relation reference oracle succeeded");
    if let Some(mem) = mem_expected {
        assert!(
            rows_match_by_order_state(mem, &expected, order_state),
            "case {case_name}: fused multi-relation oracle {expected:?} disagreed with in-memory oracle {mem:?}"
        );
    }
    outcomes.push(
        match driver.execute_multi_projected(left_seed, right_seed, tpl, params) {
            Ok(actual) if rows_match_by_order_state(&expected, &actual, order_state) => {
                TckOutcome::Verified(cap)
            }
            Err(e) if e.is_refusal() => TckOutcome::Unsupported(cap),
            other => TckOutcome::Failed {
                case_name,
                capability: cap,
                reason: format!(
                    "order_state={order_state:?}, expected {expected:?}, got {other:?}"
                ),
            },
        },
    );
}

fn key_ids<T: TckEntity>(rows: &[T]) -> Vec<Scalar> {
    match T::KEY {
        [k] => rows.iter().map(|r| r.field_scalar(*k)).collect(),
        _ => Vec::new(),
    }
}

/// One row-returning check against Oracle A (`eval_unfused_rows`).
fn check_rows<D: ConformanceTarget, T: TckEntity>(
    driver: &D,
    outcomes: &mut Vec<TckOutcome>,
    seed: &[T],
    case_name: &'static str,
    cap: CapabilityTag,
    plan: Plan<T>,
) {
    let expected = eval_unfused_rows(None, &plan, seed).expect("reference oracle succeeded");
    let order_state = plan.order_state(OrderState::UnorderedBag);
    outcomes.push(match driver.execute_rows(seed, &plan) {
        Ok(actual) if rows_match_by_order_state(&relation_rows(&expected), &relation_rows(&actual), order_state) => TckOutcome::Verified(cap),
        Ok(actual) => TckOutcome::Failed {
            case_name,
            capability: cap,
            reason: format!(
                "order_state={order_state:?}, expected IDs {:?}, got IDs {:?}",
                key_ids(&expected),
                key_ids(&actual)
            ),
        },
        Err(e) if e.is_refusal() => TckOutcome::Unsupported(cap),
        Err(other) => TckOutcome::Failed {
            case_name,
            capability: cap,
            reason: format!("unexpected engine error: {other:?}"),
        },
    });
}

fn check_bounded_count<D: ConformanceTarget>(
    driver: &D,
    seed: &[Product],
    case_name: &'static str,
    scope: Option<&Plan<Product>>,
    plan: &Plan<Product>,
    bound: usize,
) -> TckOutcome {
    let expected = eval_unfused_rows(scope, plan, seed).unwrap().len().min(bound);
    let question = plan.at_least(bound);
    let (template, params) = lower_to_physical(scope.map(|v| &**v), question.plan(), Fetch::All).unwrap();
    match driver.execute_count(seed, &template, &params) {
        Ok(actual) if actual == expected => TckOutcome::Verified(CapabilityTag::BoundedCount),
        Err(e) if e.is_refusal() => TckOutcome::Unsupported(CapabilityTag::BoundedCount),
        other => TckOutcome::Failed {
            case_name,
            capability: CapabilityTag::BoundedCount,
            reason: format!("expected bounded count {expected}, got {other:?}"),
        },
    }
}

fn tck_seed_dataset() -> Vec<Product> {
    vec![
        Product {
            id: 1, tenant_id: 42, name: "RTX 3060 Ti".into(), category: "GPU".into(),
            available: true, featured: false, adult_only: false,
            tier: Tier::Vip, price: 400, discount: None, tag: None,
        },
        Product {
            id: 2, tenant_id: 42, name: "Café 🦀".into(), category: "GPU".into(), // UTF-8: 10 bytes, 6 chars
            available: true, featured: true, adult_only: false,
            tier: Tier::Vip, price: 950, discount: Some(100), tag: Some("FLAGSHIP".into()),
        },
        Product {
            id: 3, tenant_id: 42, name: "Internal Board".into(), category: "GPU".into(),
            available: true, featured: false, adult_only: false,
            tier: Tier::Standard, price: 400, discount: Some(0), tag: Some("INTERNAL".into()),
        },
        Product {
            id: 4, tenant_id: 42, name: "RTX 3050".into(), category: "GPU".into(),
            available: true, featured: false, adult_only: false,
            tier: Tier::Clearance, price: 300, discount: Some(10), tag: None,
        },
        Product {
            id: 5, tenant_id: 42, name: "Archived Node".into(), category: "Node".into(),
            available: false, featured: false, adult_only: false,
            tier: Tier::Clearance, price: 80, discount: None, tag: None,
        },
    ]
}

pub fn run_conformance_suite<D: ConformanceTarget>(driver: &D) -> TckReport {
    let seed = tck_seed_dataset();
    let work = tck_work_items();
    let mut outcomes: Vec<TckOutcome> = Vec::new();

    let sum = WorkItem::plan().query(|w| !w.done).order_by(|w| w.id).skip(1).sum(|w| w.points);
    let (tpl, params) = lower_to_physical(None, sum.plan(), Fetch::All).unwrap();
    let want: i64 = work.iter().filter(|w| !w.done).skip(1).map(|w| w.points).sum();
    outcomes.push(match driver.execute_aggregate(&work, &tpl, &params) {
        Ok(vals) if vals == [Scalar::I64(want)] => TckOutcome::Verified(CapabilityTag::CheckedSum),
        Err(e) if e.is_refusal() => TckOutcome::Unsupported(CapabilityTag::CheckedSum),
        other => TckOutcome::Failed {
            case_name: "sum_filtered_window",
            capability: CapabilityTag::CheckedSum,
            reason: format!("expected [I64({want})], got {other:?}"),
        },
    });

    let mut extremes = work[..3].to_vec();
    for (row, points) in extremes.iter_mut().zip([i64::MAX, 1, -1]) {
        row.points = points;
    }
    for (case_name, selection) in [
        (
            "sum_associative_cancellation_asc",
            WorkItem::plan().order_by(|w| w.id).select(|w| w.points),
        ),
        (
            "sum_associative_cancellation_desc",
            WorkItem::plan().order_by(|w| w.id.desc()).select(|w| w.points),
        ),
    ] {
        let sum = selection.sum(|points| *points);
        let (tpl, params) = lower_to_physical(None, sum.plan(), Fetch::All).unwrap();
        let want = eval_fused_aggregate(&tpl, &params, &extremes).expect("associative i128 sum fits in i64");
        assert_eq!(want, vec![Scalar::I64(i64::MAX)]);
        outcomes.push(match driver.execute_aggregate(&extremes, &tpl, &params) {
            Ok(vals) if vals == want => TckOutcome::Verified(CapabilityTag::CheckedSum),
            Err(e) if e.is_refusal() => TckOutcome::Unsupported(CapabilityTag::CheckedSum),
            other => TckOutcome::Failed {
                case_name,
                capability: CapabilityTag::CheckedSum,
                reason: format!("expected associative sum [I64({})], got {other:?}", i64::MAX),
            },
        });
    }

    let overflow_pair = extremes[..2].to_vec();
    let selection = WorkItem::plan().order_by(|w| w.id).select(|w| w.points);
    let sum = selection.sum(|points| *points);
    let (tpl, params) = lower_to_physical(None, sum.plan(), Fetch::All).unwrap();
    outcomes.push(match driver.execute_aggregate(&overflow_pair, &tpl, &params) {
        Err(StorageError::Eval(EvalError::ArithmeticOverflow)) => {
            TckOutcome::Verified(CapabilityTag::CheckedSum)
        }
        Err(e) if e.is_refusal() => TckOutcome::Unsupported(CapabilityTag::CheckedSum),
        other => TckOutcome::Failed {
            case_name: "sum_final_total_overflow",
            capability: CapabilityTag::CheckedSum,
            reason: format!("expected overflow for final total outside i64 range, got {other:?}"),
        },
    });

    let selection = WorkItem::plan()
        .query(|w| !w.done)
        .order_by(|w| w.id)
        .skip(1)
        .take(2)
        .select(|w| w.points);
    let summary = selection.summarize(|g| (g.count(), g.sum(|points| *points)));
    let (tpl, params) = lower_to_physical(None, summary.plan(), Fetch::All).unwrap();
    let want = eval_fused_aggregate(&tpl, &params, &work).expect("valid summary fixture");
    outcomes.push(match driver.execute_aggregate(&work, &tpl, &params) {
        Ok(result) if result == want => TckOutcome::Verified(CapabilityTag::CountAndCheckedSum),
        Err(e) if e.is_refusal() => TckOutcome::Unsupported(CapabilityTag::CountAndCheckedSum),
        other => TckOutcome::Failed {
            case_name: "summary_filtered_window",
            capability: CapabilityTag::CountAndCheckedSum,
            reason: format!("expected {want:?}, got {other:?}"),
        },
    });

    let summary_sel = WorkItem::plan().order_by(|w| w.id).select(|w| w.points);
    let summary = summary_sel.summarize(|g| (g.count(), g.sum(|points| *points)));
    let (tpl, params) = lower_to_physical(None, summary.plan(), Fetch::All).unwrap();
    let want = eval_fused_aggregate(&tpl, &params, &extremes).expect("valid associative summary");
    assert_eq!(want, vec![Scalar::U64(3), Scalar::I64(i64::MAX)]);
    outcomes.push(match driver.execute_aggregate(&extremes, &tpl, &params) {
        Ok(result) if result == want => TckOutcome::Verified(CapabilityTag::CountAndCheckedSum),
        Err(e) if e.is_refusal() => TckOutcome::Unsupported(CapabilityTag::CountAndCheckedSum),
        other => TckOutcome::Failed {
            case_name: "summary_associative_cancellation",
            capability: CapabilityTag::CountAndCheckedSum,
            reason: format!("expected {want:?}, got {other:?}"),
        },
    });
    outcomes.push(match driver.execute_aggregate(&overflow_pair, &tpl, &params) {
        Err(StorageError::Eval(EvalError::ArithmeticOverflow)) => {
            TckOutcome::Verified(CapabilityTag::CountAndCheckedSum)
        }
        Err(e) if e.is_refusal() => TckOutcome::Unsupported(CapabilityTag::CountAndCheckedSum),
        other => TckOutcome::Failed {
            case_name: "summary_final_total_overflow",
            capability: CapabilityTag::CountAndCheckedSum,
            reason: format!("expected overflow for final total outside i64 range, got {other:?}"),
        },
    });

    // WholeQueryExtremesAndAvg: `min`, `max` (including declaration-order enums & empty/null populations),
    // `avg`, and multi-measure `summarize`.
    {
        let check_agg = |outcomes: &mut Vec<TckOutcome>,
                         case_name: &'static str,
                         data: &[WorkItem],
                         plan: &LogicalPlan<WorkItem>| {
            let expected =
                eval_unfused_aggregate(None, plan, data).expect("reference aggregate succeeded");
            let (tpl, params) = lower_to_physical(None, plan, Fetch::All).unwrap();
            assert_eq!(
                eval_fused_aggregate(&tpl, &params, data).expect("fused aggregate succeeded"),
                expected,
            );
            outcomes.push(match driver.execute_aggregate(data, &tpl, &params) {
                Ok(actual) if actual == expected => {
                    TckOutcome::Verified(CapabilityTag::WholeQueryExtremesAndAvg)
                }
                Err(e) if e.is_refusal() => {
                    TckOutcome::Unsupported(CapabilityTag::WholeQueryExtremesAndAvg)
                }
                other => TckOutcome::Failed {
                    case_name,
                    capability: CapabilityTag::WholeQueryExtremesAndAvg,
                    reason: format!("expected {expected:?}, got {other:?}"),
                },
            });
        };

        let mut cancellation = work[..3].to_vec();
        for (item, points) in cancellation.iter_mut().zip([1_i64 << 54, 1, -(1_i64 << 54)]) {
            item.points = points;
        }
        let pair = WorkItem::plan().order_by(|w| w.id).select(|w| (w.points, w.points + 0));
        let means = pair.summarize(|g| (g.avg(|w| w.0), g.avg(|w| w.1)));
        check_agg(&mut outcomes, "equivalent_integer_means", &cancellation, means.plan());

        // A mean is finite even when neither the naive total nor the raw
        // difference in a running update is representable.
        let values = [(1, f64::MAX), (2, f64::MAX), (3, -f64::MAX)]
            .map(|(id, ratio)| Measurement { id, ratio, level: 0.0, drift: None });
        let plan = Measurement::plan().order_by(|m| m.id).select(|m| m.ratio);
        let mean = plan.summarize(|g| g.avg(|v| *v));
        let (tpl, params) = lower_to_physical(None, mean.plan(), Fetch::All).unwrap();
        let target = f64::MAX / 3.0;
        let capability = CapabilityTag::WholeQueryExtremesAndAvg;
        outcomes.push(match driver.execute_aggregate(&values, &tpl, &params) {
            Ok(row) if matches!(&row[..], [Scalar::F64(Real(x))]
                if x.to_bits().abs_diff(target.to_bits()) <= 1) => TckOutcome::Verified(capability),
            Err(e) if e.is_refusal() => TckOutcome::Unsupported(capability),
            other => TckOutcome::Failed {
                case_name: "finite_mean_overflowing_total",
                capability, reason: format!("expected {target:e} within one ULP, got {other:?}"),
            },
        });

        // 1. Multi-measure filtered extremes & exact power-of-two average (`5 + 8 + 3 + 2 = 18`, count 4, avg 4.5),
        //    plus declaration-order enum `Min`/`Max` (`Low` and `Critical`; lexical order would yield `Critical` and `Medium`).
        let open_proj = WorkItem::plan()
            .query(|w| !w.done)
            .select(|w| (w.points, w.meta.priority, w.meta.reviewer));
        let open = open_proj.summarize(|g| (
            g.count(), (g.min(|w| w.0), g.max(|w| w.0), g.avg(|w| w.0)),
            (g.min(|w| w.1), g.max(|w| w.1)), (g.min(|w| w.2), g.max(|w| w.2)),
        ));
        check_agg(&mut outcomes, "whole_query_open_extremes_enum_and_avg", &work, open.plan());

        // 2. Empty population (`count = 0`, `min/max/avg = Null`).
        let empty_proj = WorkItem::plan()
            .query(|w| w.id > 9_999)
            .select(|w| (w.points, w.meta.priority));
        let empty = empty_proj.summarize(|g| (
            g.count(), g.min(|w| w.0), g.max(|w| w.0), g.avg(|w| w.0), g.min(|w| w.1),
        ));
        check_agg(&mut outcomes, "whole_query_empty_extremes_and_avg", &work, empty.plan());

        // 3. Non-empty population where the nullable measure is all-null (`count = 3`, `min/max = Null`).
        let all_null_rev = WorkItem::plan().query(|w| w.meta.reviewer.is_none())
            .summarize(|g| (g.count(), g.min(|w| w.meta.reviewer), g.max(|w| w.meta.reviewer)));
        check_agg(&mut outcomes, "whole_query_all_null_measure_extremes", &work, all_null_rev.plan());
    }

    // GroupByAggregate: single, nullable, enum, and composite keys + measures + post-group HAVING, ORDER BY, windows, Count & Exists.
    {
        let check_grouped = |outcomes: &mut Vec<TckOutcome>,
                             case_name: &'static str,
                             data: &[WorkItem],
                             plan: &LogicalPlan<WorkItem>,
                             order_state: OrderState| {
            let expected =
                eval_unfused_projected(None, plan, data).expect("reference grouped query succeeded");
            let (tpl, params) = lower_to_physical(
                None,
                plan,
                Fetch::All,
            ).unwrap();
            assert_eq!(
                eval_fused_projected(&tpl, &params, data).expect("fused grouped query succeeded"),
                expected,
            );
            outcomes.push(match driver.execute_projected(data, &tpl, &params) {
                Ok(actual) if rows_match_by_order_state(&expected, &actual, order_state) => {
                    TckOutcome::Verified(CapabilityTag::GroupByAggregate)
                }
                Err(e) if e.is_refusal() => {
                    TckOutcome::Unsupported(CapabilityTag::GroupByAggregate)
                }
                other => TckOutcome::Failed {
                    case_name,
                    capability: CapabilityTag::GroupByAggregate,
                    reason: format!("expected {expected:?}, got {other:?}"),
                },
            });
        };

        // 1. Group by `done` with `count`, `min`, `max`, `avg`, and declaration-order enum extremes,
        //    followed by post-group `HAVING` (`count >= 3`) and total-order `ORDER BY`.
        let by_done = WorkItem::plan()
            .group_by(|w| w.done)
            .select(|g| {
                (
                    g.key,
                    g.count(),
                    g.min(|w| w.points),
                    g.max(|w| w.points),
                    g.avg(|w| w.points),
                    (g.min(|w| w.meta.priority), g.max(|w| w.meta.priority)),
                )
            })
            .query(|r| r.1 >= 3)
            .order_by(|r| r.0);
        check_grouped(
            &mut outcomes,
            "group_by_bool_having_and_enum_extremes",
            &work,
            &by_done,
            by_done.order_state(OrderState::UnorderedBag),
        );

        // 2. Group by nullable `Option<String>` (`None` forms its own group) + `sum` + post-group sort + skip/take window.
        let by_reviewer = WorkItem::plan()
            .query(|w| w.points >= 2)
            .group_by(|w| w.meta.reviewer)
            .select(|g| (g.key, g.count(), g.sum(|w| w.points), g.max(|w| w.points)))
            .order_by(|r| ((r.1, SortDir::Desc), r.0))
            .skip(1)
            .take(2);
        check_grouped(
            &mut outcomes,
            "group_by_nullable_reviewer_windowed",
            &work,
            &by_reviewer,
            by_reviewer.order_state(OrderState::UnorderedBag),
        );

        // 3. Associative per-group integer sum (`[i64::MAX, 1, -1]` cancels in `i128` to `i64::MAX`)
        //    and checked overflow when the final group sum exceeds `i64::MAX` (`[i64::MAX, 1]`).
        let mut group_extremes = work[..3].to_vec();
        for (row, points) in group_extremes.iter_mut().zip([i64::MAX, 1, -1]) {
            row.done = false;
            row.points = points;
        }
        let cancel_group = WorkItem::plan()
            .order_by(|w| w.id)
            .group_by(|w| w.done)
            .select(|g| (g.key, g.sum(|w| w.points)));
        check_grouped(
            &mut outcomes,
            "group_by_associative_sum_cancellation",
            &group_extremes,
            &cancel_group,
            OrderState::UnorderedBag,
        );

        let group_overflow_rows = group_extremes[..2].to_vec();
        assert_eq!(
            eval_unfused_projected(None, &cancel_group, &group_overflow_rows),
            Err(EvalError::ArithmeticOverflow),
        );
        let (ov_tpl, ov_params) = lower_to_physical(
            None,
            &cancel_group,
            Fetch::All,
        ).unwrap();
        assert_eq!(
            eval_fused_projected(&ov_tpl, &ov_params, &group_overflow_rows),
            Err(EvalError::ArithmeticOverflow),
        );
        outcomes.push(match driver.execute_projected(&group_overflow_rows, &ov_tpl, &ov_params) {
            Err(StorageError::Eval(EvalError::ArithmeticOverflow)) => {
                TckOutcome::Verified(CapabilityTag::GroupByAggregate)
            }
            Err(e) if e.is_refusal() => TckOutcome::Unsupported(CapabilityTag::GroupByAggregate),
            other => TckOutcome::Failed {
                case_name: "group_by_checked_sum_overflow",
                capability: CapabilityTag::GroupByAggregate,
                reason: format!("expected per-group checked overflow, got {other:?}"),
            },
        });

        // 4. Group by composite key `(done, priority)` + post-group `Count` and `Exists`.
        let by_composite = WorkItem::plan()
            .group_by(|w| (w.done, w.meta.priority))
            .select(|g| (g.key, g.count()))
            .query(q!(|r| r.0.0 || r.1 >= 1));
        check_grouped(
            &mut outcomes,
            "group_by_composite_key",
            &work,
            &by_composite,
            by_composite.order_state(OrderState::UnorderedBag),
        );
        let expected_group_cnt = eval_unfused_projected(None, &by_composite, &work).unwrap().len();
        let (cnt_tpl, cnt_params) = lower_to_physical(None, by_composite.count().plan(), Fetch::All).unwrap();
        outcomes.push(match driver.execute_count(&work, &cnt_tpl, &cnt_params) {
            Ok(c) if c == expected_group_cnt => TckOutcome::Verified(CapabilityTag::GroupByAggregate),
            Err(e) if e.is_refusal() => TckOutcome::Unsupported(CapabilityTag::GroupByAggregate),
            other => TckOutcome::Failed {
                case_name: "group_by_post_group_count",
                capability: CapabilityTag::GroupByAggregate,
                reason: format!("expected count {expected_group_cnt}, got {other:?}"),
            },
        });
    }

    // Final output is evaluated after ordering and limiting. An engine that projects
    // while building its sort sees the discarded overflow on the first input row.
    let mut candidates = work[..2].to_vec();
    candidates[0].points = i64::MAX;
    candidates[1].points = -1;
    let selected = WorkItem::plan().order_by(|w| (w.points, w.id)).take(1)
        .select(|w| w.points + 1);
    check_projected(driver, &mut outcomes, &candidates, "checked_output_after_take",
        CapabilityTag::CheckedProjection, &selected, OrderState::TotalOrder);

    // A terminal may suppress the row, never an error produced by the group or key.
    let mut pair = work[..2].to_vec();
    pair.sort_by_key(|r| r.id);
    pair[0].points = 2;
    pair[1].points = 0;
    // A cursor may return the answer before it encounters a later invalid row.
    // Reverse the established order to put the same failure inside the prefix.
    let capability = CapabilityTag::MultiBlockStageBarrier;
    for (name, plan, expected) in [
        ("decisive_prefix", WorkItem::plan().order_by(|w| w.id), Ok(true)),
        ("failure_in_prefix", WorkItem::plan().order_by(|w| w.id.desc()), Err(EvalError::DivisionByZero)),
    ] {
        let plan = plan.query(|w| 10 / w.points > 0);
        let (tpl, params) = lower_to_physical(None, plan.exists().plan(), Fetch::All).unwrap();
        outcomes.push(match driver.execute_exists(&pair, &tpl, &params) {
            Ok(v) if expected == Ok(v) => TckOutcome::Verified(capability),
            Err(StorageError::Eval(e)) if expected.as_ref().err() == Some(&e) => TckOutcome::Verified(capability),
            Err(e) if e.is_refusal() => TckOutcome::Unsupported(capability),
            other => TckOutcome::Failed {
                case_name: name, capability, reason: format!("expected {expected:?}, got {other:?}"),
            },
        });
    }
    let grouped = WorkItem::plan().group_by(|w| w.id)
        .select(|g| (g.key, g.sum(|w| (w.points + 10) / w.points)))
        .order_by(|g| g.0.desc()).take(1);
    let distinct = WorkItem::plan().order_by(|w| w.id)
        .select(|w| (w.points + 10) / w.points).distinct().take(1);
    let ranked = WorkItem::plan().order_by(|w| (w.points + 10) / w.points)
        .order_by(|w| w.id).select(|w| w.id);
    for (capability, plan) in [
        (CapabilityTag::MultiBlockStageBarrier, &*ranked),
        (CapabilityTag::GroupByAggregate, &*grouped),
        (CapabilityTag::DistinctStage, &*distinct),
    ] {
        check_projected_error(driver, &mut outcomes, &pair, "checked_stage_rows",
            capability, plan, EvalError::DivisionByZero);
        for limit in [None, Some(1)] {
            let (tpl, params) = lower_to_physical(None, &plan.clone().counting(limit), Fetch::All).unwrap();
            let (case_name, result) = if tpl.demand == TerminalDemand::Exists {
                ("checked_stage_exists", driver.execute_exists(&pair, &tpl, &params).map(usize::from))
            } else {
                ("checked_stage_count", driver.execute_count(&pair, &tpl, &params))
            };
            outcomes.push(match result {
                Err(StorageError::Eval(EvalError::DivisionByZero)) => TckOutcome::Verified(capability),
                Err(e) if e.is_refusal() => TckOutcome::Unsupported(capability),
                other => TckOutcome::Failed {
                    case_name, capability, reason: format!("expected division by zero, got {other:?}"),
                },
            });
        }
    }

    // A filter chooses the rows a later expression can see, and the row it hides here fails
    // the later one. The filter is four comparisons and the later predicate one division: an
    // engine that moves a predicate over a group key below the grouping, and orders what it
    // finds there by cost, divides first.
    let seen = WorkItem::plan()
        .query(|w| w.points == 1 || w.points == 2 || w.points == 3 || w.points == 4);
    let grouped = seen.clone().group_by(|w| w.points).select(|g| (g.key, g.count()))
        .query(|g| 10 / g.0 > 0);
    let distinct = seen.select(|w| w.points).distinct().query(|points| 10 / *points > 0);
    for (capability, plan) in [
        (CapabilityTag::GroupByAggregate, &*grouped),
        (CapabilityTag::DistinctStage, &*distinct),
    ] {
        check_projected(driver, &mut outcomes, &pair, "filter_over_group_key_stays_above_the_grouping",
            capability, plan, OrderState::UnorderedBag);
    }

    // 1. BasicFilter (UnorderedBag multiset comparison)
    check_rows(driver, &mut outcomes, &seed,
        "basic_filter_available_price",
        CapabilityTag::BasicFilter,
        Product::plan().query(|p| p.available && p.price >= 400),
    );

    for (case, ids) in [
        ("membership_empty", vec![]),
        ("membership_three_values", vec![1, 3, 3]),
        ("membership_two_hundred_values", (100..299).chain([2]).collect()),
    ] {
        check_rows(driver, &mut outcomes, &seed, case, CapabilityTag::InSet,
            Product::plan().query(q!(|p| p.id.is_in(&ids))),
        );
    }
    check_rows(driver, &mut outcomes, &seed, "membership_matches_null", CapabilityTag::InSet,
        Product::plan().query(|p| p.discount.is_in([None, Some(10)])),
    );
    // The seed includes null discounts. Negation with no null list element must include them.
    check_rows(driver, &mut outcomes, &seed, "membership_negation_matches_null", CapabilityTag::InSet,
        Product::plan().query(q!(|p| !p.discount.is_in([Some(100)]))),
    );
    let mut escaped_seed = seed.clone();
    let escaped = "line\n\t\"\\é".to_owned();
    escaped_seed[0].name = escaped.clone();
    check_rows(driver, &mut outcomes, &escaped_seed, "membership_escaped_text", CapabilityTag::InSet,
        Product::plan().query(q!(|p| p.name.is_in(std::slice::from_ref(&escaped)))),
    );

    // 2. NullableTwoValuedEq (`None != Some("INTERNAL")` -> `true`)
    check_rows(driver, &mut outcomes, &seed,
        "nullable_2vl_ne_some",
        CapabilityTag::NullableTwoValuedEq,
        Product::plan().query(|p| p.available && p.tag != Some("INTERNAL")),
    );

    // 3. TotalOrderSort (`price DESC, id ASC`: the tie on price=400 is broken deterministically)
    check_rows(driver, &mut outcomes, &seed,
        "total_order_sort_with_tie_breaker",
        CapabilityTag::TotalOrderSort,
        Product::plan()
            .query(|p| p.available)
            .order_by(|p| ((p.price, SortDir::Desc), p.id)),
    );

    // 4. WindowTakeOffset (`order_by(id).skip(1).take(2)`)
    check_rows(driver, &mut outcomes, &seed,
        "window_skip_take_on_total_order",
        CapabilityTag::WindowTakeOffset,
        Product::plan().query(|p| p.available).order_by(|p| p.id).skip(1).take(2),
    );

    // 5. MultiBlockStageBarrier (`order_by(id).take(2).query(|p| p.featured)` != `query(featured).take(2)`)
    check_rows(driver, &mut outcomes, &seed,
        "stage_barrier_take_then_filter",
        CapabilityTag::MultiBlockStageBarrier,
        Product::plan().order_by(|p| p.id).take(2).query(|p| p.featured),
    );

    // 6. WindowedCount (`query(available).order_by(id).skip(3).take(2)` -> count must be 1; ignoring the offset gives 2)
    {
        let plan = Product::plan().query(|p| p.available).order_by(|p| p.id).skip(3).take(2);
        let expected_cnt = eval_unfused_rows(None, &plan, &seed).unwrap().len();
        let (tpl, params) = lower_to_physical(None, plan.count().plan(), Fetch::All).unwrap();
        match driver.execute_count(&seed, &tpl, &params) {
            Ok(actual_cnt) if actual_cnt == expected_cnt => {
                outcomes.push(TckOutcome::Verified(CapabilityTag::WindowedCount));
            }
            Ok(actual_cnt) => outcomes.push(TckOutcome::Failed {
                case_name: "windowed_count_respects_skip_take",
                capability: CapabilityTag::WindowedCount,
                reason: format!("expected count {expected_cnt}, got {actual_cnt}"),
            }),
            Err(e) if e.is_refusal() => {
                outcomes.push(TckOutcome::Unsupported(CapabilityTag::WindowedCount));
            }
            Err(e) => outcomes.push(TckOutcome::Failed {
                case_name: "windowed_count_respects_skip_take",
                capability: CapabilityTag::WindowedCount,
                reason: format!("{e:?}"),
            }),
        }
    }

    // 7. WindowedExists (`query(available).order_by(id).skip(10)` -> exists must be false)
    {
        let plan = Product::plan().query(|p| p.available).order_by(|p| p.id).skip(10);
        let expected_exists = !eval_unfused_rows(None, &plan, &seed).unwrap().is_empty();
        let (tpl, params) = lower_to_physical(None, plan.exists().plan(), Fetch::All).unwrap();
        match driver.execute_exists(&seed, &tpl, &params) {
            Ok(actual) if actual == expected_exists => {
                outcomes.push(TckOutcome::Verified(CapabilityTag::WindowedExists));
            }
            Ok(actual) => outcomes.push(TckOutcome::Failed {
                case_name: "windowed_exists_respects_offset",
                capability: CapabilityTag::WindowedExists,
                reason: format!("expected exists={expected_exists}, got {actual}"),
            }),
            Err(e) if e.is_refusal() => {
                outcomes.push(TckOutcome::Unsupported(CapabilityTag::WindowedExists));
            }
            Err(e) => outcomes.push(TckOutcome::Failed {
                case_name: "windowed_exists_respects_offset",
                capability: CapabilityTag::WindowedExists,
                reason: format!("{e:?}"),
            }),
        }
    }

    let scope = Product::plan().query(|p| p.id >= 2u64 && p.id <= 3u64);
    let plan = Product::plan()
        .order_by(|p| p.id)
        .take(1)
        .query(|p| p.featured || p.id == 3u64);
    outcomes.push(check_bounded_count(
        driver, &seed, "bounded_count_respects_scope_and_preceding_window", Some(&scope), &plan, 2,
    ));
    let plan = Product::plan().order_by(|p| p.id).take(5).query(|p| p.id >= 3u64);
    outcomes.push(check_bounded_count(
        driver, &seed, "bounded_count_caps_final_qualified_rows", None, &plan, 2,
    ));

    // 8. Utf8ByteLen (`"Café 🦀".len() == 10` UTF-8 bytes)
    check_rows(driver, &mut outcomes, &seed,
        "utf8_byte_len_exact",
        CapabilityTag::Utf8ByteLen,
        Product::plan().query(|p| p.name.len() == 10usize),
    );

    // 9. UnicodeCharCount (`"Café 🦀".chars().count() == 6` Unicode scalar values)
    check_rows(driver, &mut outcomes, &seed,
        "unicode_char_count_exact",
        CapabilityTag::UnicodeCharCount,
        Product::plan().query(|p| p.name.chars().count() == 6usize),
    );

    let mut text = work[..2].to_vec();
    text[0].title = "\t\u{00a0}é☃\u{2003}".into();
    text[1].title = "\u{0085}\n".into();
    let lengths = WorkItem::plan().order_by(|w| w.id)
        .select(|w| (w.title.trim(), w.title.trim().len(), w.title.trim().chars().count()));
    check_projected(driver, &mut outcomes, &text, "trimmed_lengths",
        CapabilityTag::UnicodeCharCount, &lengths, lengths.order_state(OrderState::UnorderedBag));

    // 10. NulInText (`"a\0b"` must either match length 3 or return an honest refusal, never 1)
    {
        let mut nul_seed = seed.clone();
        nul_seed[0].name = "a\0b".to_owned();
        let plan = Product::plan().query(|p| p.name.chars().count() == 3usize);
        let expected = eval_unfused_rows(None, &plan, &nul_seed).unwrap();
        match driver.execute_rows(&nul_seed, &plan) {
            Ok(actual) => {
                if rows_match_by_order_state(&relation_rows(&expected), &relation_rows(&actual), OrderState::UnorderedBag) {
                    outcomes.push(TckOutcome::Verified(CapabilityTag::NulInText));
                } else {
                    outcomes.push(TckOutcome::Failed {
                        case_name: "embedded_nul_char_count",
                        capability: CapabilityTag::NulInText,
                        reason: "driver silently truncated string at embedded NUL byte!".into(),
                    });
                }
            }
            Err(e) if e.is_refusal() => {
                // An honest domain rejection or refusal counts: the driver guards the NUL explicitly,
                // so NulInText is recorded as verified.
                outcomes.push(TckOutcome::Verified(CapabilityTag::NulInText));
            }
            Err(other) => outcomes.push(TckOutcome::Failed {
                case_name: "embedded_nul_char_count",
                capability: CapabilityTag::NulInText,
                reason: format!("unexpected error: {other:?}"),
            }),
        }
    }

    // 11. EnumDeclarationOrderSort: `Low < Medium < High < Critical`, with `id` as
    //     tie-breaker so the expected sequence is exact. A provider that sorts the stored names
    //     returns Critical, High, Low, Medium.
    check_rows(driver, &mut outcomes, &work,
        "enum_sort_follows_declaration_order",
        CapabilityTag::EnumDeclarationOrderSort,
        WorkItem::plan().order_by(|w| (w.meta.priority, w.id)),
    );
    check_rows(driver, &mut outcomes, &work,
        "enum_sort_descending_then_window",
        CapabilityTag::EnumDeclarationOrderSort,
        WorkItem::plan().order_by(|w| ((w.meta.priority, SortDir::Desc), w.id)).take(3),
    );

    // 12. EnumOrderedComparison: `priority >= High` keeps High and Critical only.
    check_rows(driver, &mut outcomes, &work,
        "enum_ordered_comparison",
        CapabilityTag::EnumOrderedComparison,
        WorkItem::plan().query(q!(|w| w.meta.priority >= Priority::High)).order_by(|w| w.id),
    );

    // 13. NestedValuePath: filter and sort on fields of the nested value struct.
    check_rows(driver, &mut outcomes, &work,
        "nested_path_filter_and_sort",
        CapabilityTag::NestedValuePath,
        WorkItem::plan()
            .query(|w| !w.done && w.meta.updated_at >= 100 && w.meta.reviewer.is_none())
            .order_by(|w| ((w.meta.updated_at, SortDir::Desc), w.id)),
    );
    check_rows(driver, &mut outcomes, &work,
        "nested_path_nullable_eq",
        CapabilityTag::NestedValuePath,
        WorkItem::plan().query(|w| w.meta.reviewer == Some("ana") || w.meta.priority == Priority::Low),
    );

    // 14. IntegerWidths: the limits of each width survive the round trip and compare as numbers.
    // Values on both sides of the signed boundary must remain distinct.
    for value in [(i64::MAX as u64) + 1, u64::MAX] {
        let mut wide = seed[..3].to_vec();
        wide[0].tenant_id = value;
        wide[2].tenant_id = i64::MAX as u64;
        let plan = Product::plan().query(|p| p.tenant_id == value);
        let cap = CapabilityTag::IntegerWidths;
        outcomes.push(match driver.execute_rows(&wide, &plan) {
            Ok(rows) if !D::SIGNED_STORAGE && rows == wide[..1] => TckOutcome::Verified(cap),
            Err(StorageError::Value(_)) if D::SIGNED_STORAGE => TckOutcome::Verified(cap),
            actual => TckOutcome::Failed {
                case_name: "unsigned_above_i64_max",
                capability: cap,
                reason: format!("filter {value}, signed storage {}: got {actual:?}", D::SIGNED_STORAGE),
            },
        });
    }
    let readings = tck_readings();
    check_rows(driver, &mut outcomes, &readings,
        "integer_widths_signed_filter_and_sort",
        CapabilityTag::IntegerWidths,
        Reading::plan().query(|r| r.tiny < 0 && r.medium >= 1000).order_by(|r| ((r.small, SortDir::Desc), r.id)),
    );
    check_rows(driver, &mut outcomes, &readings,
        "integer_widths_unsigned_limits",
        CapabilityTag::IntegerWidths,
        Reading::plan().query(|r| r.word == 65535 || r.byte > 200 || r.hits >= 3_000_000_000).order_by(|r| ((r.hits, SortDir::Desc), r.id)),
    );
    check_rows(driver, &mut outcomes, &readings,
        "integer_widths_nullable_and_explicit",
        CapabilityTag::IntegerWidths,
        Reading::plan().query(q!(|r| r.offset == Some(-5) || r.offset.is_none() || r.small <= i16::MIN)).order_by(|r| ((r.tiny, SortDir::Asc), r.id)),
    );

    // 15. CharColumn: equality on one character, and code point order beyond ASCII.
    check_rows(driver, &mut outcomes, &readings,
        "char_equality",
        CapabilityTag::CharColumn,
        Reading::plan().query(|r| r.grade == 'B' || r.mark == Some('\u{e9}') || r.grade == '\u{1F600}'),
    );
    check_rows(driver, &mut outcomes, &readings,
        "char_code_point_sort",
        CapabilityTag::CharColumn,
        Reading::plan().query(|r| r.id >= 1).order_by(|r| ((r.grade, SortDir::Desc), r.id)),
    );

    // 16. BytesEquality: NUL bytes and the empty string are values, and distinct from null.
    check_rows(driver, &mut outcomes, &readings,
        "bytes_equality_with_nul",
        CapabilityTag::BytesEquality,
        Reading::plan().query(|r| r.digest == b"\x00\xff" || r.digest == b""),
    );
    check_rows(driver, &mut outcomes, &readings,
        "bytes_nullable_and_explicit",
        CapabilityTag::BytesEquality,
        Reading::plan().query(q!(|r| r.extra.is_none() || r.digest == b"ab")),
    );

    // 17. BytesOrder: byte-wise, so a prefix sorts before every longer string that starts with it.
    check_rows(driver, &mut outcomes, &readings,
        "bytes_bytewise_sort",
        CapabilityTag::BytesOrder,
        Reading::plan().query(|r| r.id >= 1).order_by(|r| ((r.digest, SortDir::Desc), r.id)),
    );

    // 18. FloatOrder: numeric comparison and order across magnitudes, both widths, and both zeros.
    let measurements = tck_measurements();
    check_rows(driver, &mut outcomes, &measurements,
        "float_filter_and_sort",
        CapabilityTag::FloatOrder,
        Measurement::plan().query(|m| m.ratio > 0.0 && m.level <= 1.5).order_by(|m| ((m.ratio, SortDir::Desc), m.id)),
    );
    check_rows(driver, &mut outcomes, &measurements,
        "float_negative_zero_equals_zero",
        CapabilityTag::FloatOrder,
        Measurement::plan().query(|m| m.ratio == 0.0 || m.level == 0.1f32).order_by(|m| ((m.level, SortDir::Asc), m.id)),
    );
    check_rows(driver, &mut outcomes, &measurements,
        "float_nullable_and_explicit",
        CapabilityTag::FloatOrder,
        Measurement::plan().query(q!(|m| m.drift == Some(2.5) || m.drift.is_none() || m.ratio < -1.0)).order_by(|m| ((m.drift, SortDir::Desc), m.id)),
    );
    check_rows(driver, &mut outcomes, &measurements,
        "float_sort_by_ratio",
        CapabilityTag::FloatOrder,
        Measurement::plan().query(|m| m.id >= 1).order_by(|m| ((m.ratio, SortDir::Asc), (m.id, SortDir::Desc))),
    );

    // 19. NonFiniteFloatGuard: a driver must refuse NaN and infinity, never store or compare them.
    {
        let refused = |case_name: &'static str, seed: &[Measurement], plan: Plan<Measurement>| {
            assert_eq!(eval_unfused_rows(None, &plan, seed).err(), Some(EvalError::NonFiniteFloat), "the reference refuses {case_name}");
            match driver.execute_rows(seed, &plan) {
                Err(StorageError::Value(_)) => TckOutcome::Verified(CapabilityTag::NonFiniteFloatGuard),
                Err(e) if e.is_refusal() => TckOutcome::Unsupported(CapabilityTag::NonFiniteFloatGuard),
                Ok(_) => TckOutcome::Failed {
                    case_name,
                    capability: CapabilityTag::NonFiniteFloatGuard,
                    reason: "the driver accepted a float that is not finite".into(),
                },
                Err(other) => TckOutcome::Failed {
                    case_name,
                    capability: CapabilityTag::NonFiniteFloatGuard,
                    reason: format!("unexpected engine error: {other:?}"),
                },
            }
        };
        let mut with_nan = tck_measurements();
        with_nan[2].ratio = f64::NAN;
        let mut with_infinity = tck_measurements();
        with_infinity[4].drift = Some(f64::NEG_INFINITY);
        let (nan, clean) = (f64::NAN, tck_measurements());
        outcomes.push(refused("nan_in_the_data", &with_nan, Measurement::plan().query(|m| m.ratio >= 0.0)));
        outcomes.push(refused("infinity_in_the_data", &with_infinity, Measurement::plan().query(|m| m.drift.is_some()).order_by(|m| (m.drift, m.id))));
        outcomes.push(refused("nan_as_a_bound_value", &clean, Measurement::plan().query(|m| m.ratio > nan)));
    }

    // 20. TimestampOrder: chronological across the epoch, to the millisecond.
    let events = tck_events();
    let (pivot, epoch) = (Timestamp::from_millis(1_700_000_000_123).expect("in range"), Timestamp::EPOCH);
    check_rows(driver, &mut outcomes, &events,
        "timestamp_filter_and_sort",
        CapabilityTag::TimestampOrder,
        Event::plan().query(|e| e.at < epoch || e.at >= pivot).order_by(|e| ((e.at, SortDir::Desc), e.id)),
    );
    check_rows(driver, &mut outcomes, &events,
        "timestamp_nullable_and_explicit",
        CapabilityTag::TimestampOrder,
        Event::plan().query(q!(|e| e.ended == Some(epoch) || e.ended.is_none() || e.at == pivot)).order_by(|e| ((e.ended, SortDir::Asc), e.id)),
    );

    // 21. SubMillisecondTimestamps: microseconds are kept. An engine that cannot keep them refuses.
    {
        let mut fine = tck_events();
        fine[0].at = Timestamp::from_micros(1);
        fine[2].at = Timestamp::from_micros(1_700_000_000_123_456);
        fine[3].ended = Some(Timestamp::from_micros(-1));
        let cut = Timestamp::from_micros(1_700_000_000_123_455);
        check_rows(driver, &mut outcomes, &fine,
            "timestamp_microseconds_survive",
            CapabilityTag::SubMillisecondTimestamps,
            Event::plan().query(|e| e.at > cut || e.at == Timestamp::from_micros(1)).order_by(|e| ((e.at, SortDir::Asc), e.id)),
        );
    }

    // 22. DateOrder: days compare as days, across leap days and year boundaries.
    let (leap, first) = (Date::from_ymd(2024, 2, 29).expect("a leap day"), Date::from_ymd(1970, 1, 1).expect("the epoch"));
    check_rows(driver, &mut outcomes, &events,
        "date_filter_and_sort",
        CapabilityTag::DateOrder,
        Event::plan().query(|e| e.day <= first || e.day == leap).order_by(|e| ((e.day, SortDir::Desc), e.id)),
    );
    check_rows(driver, &mut outcomes, &events,
        "date_explicit_sort",
        CapabilityTag::DateOrder,
        Event::plan().query(q!(|e| e.day > first)).order_by(q!(|e| (e.day, e.id))),
    );

    // 23. UuidColumn: equality, and byte order (the high byte decides, not the low one).
    let (nil, max) = (Uuid::NIL, Uuid::from_u128(u128::MAX));
    check_rows(driver, &mut outcomes, &events,
        "uuid_equality",
        CapabilityTag::UuidColumn,
        Event::plan().query(|e| e.token == nil || e.parent == Some(max) || e.token == max),
    );
    check_rows(driver, &mut outcomes, &events,
        "uuid_byte_order_sort",
        CapabilityTag::UuidColumn,
        Event::plan().query(q!(|e| e.token >= nil)).order_by(|e| ((e.token, SortDir::Desc), e.id)),
    );

    let mut labels = seed.clone();
    labels[0].name = "blue/red".to_owned();
    labels[1].name = "red".to_owned();
    check_rows(driver, &mut outcomes, &labels, "pattern_single_component",
        CapabilityTag::TextPattern,
        Product::plan().query(|p| p.name.matches_pattern("*red", Some('/'))));
    check_rows(driver, &mut outcomes, &labels, "pattern_component_sequence",
        CapabilityTag::TextPattern,
        Product::plan().query(q!(|p| p.name.matches_pattern("**/r?d", Some('/')))));

    // 24. StringContains: `.contains(..)` in unadorned closures and `q!` over empty, ASCII,
    //     multi-byte UTF-8, non-matching, and nullable `Option<String>` columns.
    check_rows(driver, &mut outcomes, &seed,
        "string_contains_empty_unadorned",
        CapabilityTag::StringContains,
        Product::plan().query(|p| p.name.contains("")).order_by(|p| p.id),
    );
    check_rows(driver, &mut outcomes, &seed,
        "string_contains_empty_explicit",
        CapabilityTag::StringContains,
        Product::plan().query(q!(|p| p.name.contains(""))).order_by(|p| p.id),
    );
    check_rows(driver, &mut outcomes, &seed,
        "string_contains_ascii_unadorned",
        CapabilityTag::StringContains,
        Product::plan().query(|p| p.name.contains("30")).order_by(|p| p.id),
    );
    check_rows(driver, &mut outcomes, &seed,
        "string_contains_ascii_explicit",
        CapabilityTag::StringContains,
        Product::plan().query(q!(|p| p.name.contains("Board"))).order_by(|p| p.id),
    );
    check_rows(driver, &mut outcomes, &seed,
        "string_contains_utf8_multibyte_unadorned",
        CapabilityTag::StringContains,
        Product::plan().query(|p| p.name.contains("é")),
    );
    check_rows(driver, &mut outcomes, &seed,
        "string_contains_utf8_emoji_explicit",
        CapabilityTag::StringContains,
        Product::plan().query(q!(|p| p.name.contains("🦀"))),
    );
    check_rows(driver, &mut outcomes, &seed,
        "string_contains_no_match_unadorned",
        CapabilityTag::StringContains,
        Product::plan().query(|p| p.name.contains("ZZZ_NO_MATCH")),
    );
    check_rows(driver, &mut outcomes, &seed,
        "string_contains_no_match_explicit",
        CapabilityTag::StringContains,
        Product::plan().query(q!(|p| p.name.contains("ZZZ_NO_MATCH"))),
    );
    check_rows(driver, &mut outcomes, &seed,
        "string_contains_nullable_is_some_and",
        CapabilityTag::StringContains,
        Product::plan().query(|p| p.tag.is_some_and(|t| t.contains("SHIP"))),
    );
    check_rows(driver, &mut outcomes, &seed,
        "string_contains_nullable_is_some_and_empty",
        CapabilityTag::StringContains,
        Product::plan().query(|p| p.tag.is_some_and(|t| t.contains(""))).order_by(|p| p.id),
    );
    check_rows(driver, &mut outcomes, &seed,
        "string_contains_nullable_unwrap_or_explicit",
        CapabilityTag::StringContains,
        Product::plan().query(q!(|p| p.tag.unwrap_or("").contains("TERN"))),
    );
    check_rows(driver, &mut outcomes, &seed,
        "string_contains_nullable_unwrap_or_empty_explicit",
        CapabilityTag::StringContains,
        Product::plan().query(q!(|p| p.tag.unwrap_or("").contains(""))).order_by(|p| p.id),
    );

    // 25. DistinctStage: whole entity rows, single projected column, nullable column (collapsing
    //     multiple `None`s into ONE `None`), enum column, composite tuple projection + sort +
    //     skip/take window, and `.distinct().count()`.
    {
        // Whole-entity `.distinct()` over duplicate keyless `WorkMeta` rows (`5 -> 3` rows) and keyed `Product` rows.
        let meta_dups = vec![
            WorkMeta { updated_at: 100, priority: Priority::Low, reviewer: None },
            WorkMeta { updated_at: 100, priority: Priority::Low, reviewer: None },
            WorkMeta { updated_at: 200, priority: Priority::High, reviewer: Some("ana".into()) },
            WorkMeta { updated_at: 200, priority: Priority::High, reviewer: Some("ana".into()) },
            WorkMeta { updated_at: 300, priority: Priority::Medium, reviewer: Some("bo".into()) },
        ];
        let whole_meta_distinct = WorkMeta::plan().distinct();
        check_projected(
            driver,
            &mut outcomes,
            &meta_dups,
            "distinct_whole_entity_rows_collapse_duplicates",
            CapabilityTag::DistinctStage,
            &whole_meta_distinct,
            whole_meta_distinct.order_state(OrderState::UnorderedBag),
        );
        let whole_product_distinct = Product::plan()
            .query(|p| p.available)
            .distinct()
            .order_by(|p| p.id);
        check_projected(
            driver,
            &mut outcomes,
            &seed,
            "distinct_whole_keyed_entity_ordered",
            CapabilityTag::DistinctStage,
            &whole_product_distinct,
            whole_product_distinct.order_state(OrderState::UnorderedBag),
        );

        // Unwindowed single projected column with duplicates (`5 -> 2` rows) in both frontends.
        let cat_distinct = Product::plan().select(|p| p.category.clone()).distinct();
        check_projected(
            driver,
            &mut outcomes,
            &seed,
            "distinct_single_column_unwindowed",
            CapabilityTag::DistinctStage,
            &cat_distinct,
            cat_distinct.order_state(OrderState::UnorderedBag),
        );
        let cat_distinct_q = Product::plan().select(q!(|p| p.category)).distinct();
        check_projected(
            driver,
            &mut outcomes,
            &seed,
            "distinct_single_column_explicit",
            CapabilityTag::DistinctStage,
            &cat_distinct_q,
            cat_distinct_q.order_state(OrderState::UnorderedBag),
        );

        // Nullable column: multiple `None`s (rows 1, 4, 5) MUST collapse into ONE `None`.
        let tag_distinct = Product::plan().select(|p| p.tag.clone()).distinct();
        let tag_expected = eval_unfused_projected(None, &tag_distinct, &seed).unwrap();
        assert_eq!(
            tag_expected.iter().filter(|r| r.as_slice() == [Scalar::Null]).count(),
            1,
            "reference oracle collapses multiple None tags into one None"
        );
        check_projected(
            driver,
            &mut outcomes,
            &seed,
            "distinct_nullable_collapses_nones",
            CapabilityTag::DistinctStage,
            &tag_distinct,
            tag_distinct.order_state(OrderState::UnorderedBag),
        );
        let tag_distinct_sorted = Product::plan()
            .select(|p| p.tag.clone())
            .distinct()
            .order_by(|t| *t);
        check_projected(
            driver,
            &mut outcomes,
            &seed,
            "distinct_nullable_sorted",
            CapabilityTag::DistinctStage,
            &tag_distinct_sorted,
            tag_distinct_sorted.order_state(OrderState::UnorderedBag),
        );

        // Enum column: `.select(|p| p.tier).distinct().order_by(|t| *t)`.
        let tier_distinct = Product::plan()
            .select(|p| p.tier)
            .distinct()
            .order_by(|t| *t);
        check_projected(
            driver,
            &mut outcomes,
            &seed,
            "distinct_enum_ordered",
            CapabilityTag::DistinctStage,
            &tier_distinct,
            tier_distinct.order_state(OrderState::UnorderedBag),
        );
        let tier_distinct_q = Product::plan()
            .select(q!(|p| p.tier))
            .distinct()
            .order_by(|t| (*t, SortDir::Desc));
        check_projected(
            driver,
            &mut outcomes,
            &seed,
            "distinct_enum_ordered_explicit",
            CapabilityTag::DistinctStage,
            &tier_distinct_q,
            tier_distinct_q.order_state(OrderState::UnorderedBag),
        );

        // Composite tuple projection followed by `.order_by(..)` and `.skip(..).take(..)`.
        let tuple_distinct = Product::plan()
            .select(|p| (p.category.clone(), p.tier))
            .distinct()
            .order_by(q!(|r| (r.0, r.1)))
            .skip(1)
            .take(2);
        check_projected(
            driver,
            &mut outcomes,
            &seed,
            "distinct_composite_tuple_sorted_windowed",
            CapabilityTag::DistinctStage,
            &tuple_distinct,
            tuple_distinct.order_state(OrderState::UnorderedBag),
        );

        // `.distinct().count()` on non-null and nullable projections (`None` counts as one distinct row).
        for (case_name, dist_plan) in [
            ("distinct_count_single_column", &*cat_distinct),
            ("distinct_count_nullable_column", &*tag_distinct),
        ] {
            let expected_cnt = eval_unfused_projected(None, dist_plan, &seed).unwrap().len();
            let (cnt_tpl, cnt_params) = lower_to_physical(None, &dist_plan.clone().counting(None), Fetch::All).unwrap();
            assert_eq!(eval_fused_count(&cnt_tpl, &cnt_params, &seed).unwrap(), expected_cnt);
            outcomes.push(match driver.execute_count(&seed, &cnt_tpl, &cnt_params) {
                Ok(c) if c == expected_cnt => TckOutcome::Verified(CapabilityTag::DistinctStage),
                Err(e) if e.is_refusal() => TckOutcome::Unsupported(CapabilityTag::DistinctStage),
                other => TckOutcome::Failed {
                    case_name,
                    capability: CapabilityTag::DistinctStage,
                    reason: format!("expected distinct count {expected_cnt}, got {other:?}"),
                },
            });
        }
    }

    // 26. DecimalColumnAndArith: exact `Decimal` storage, round-trip, trailing-zero equivalence,
    //     numeric-vs-lexical ordering, nullable 2VL equality, checked `+`/`-`/`*` arithmetic &
    //     overflow, whole-query `sum`/`min`/`max`/`avg`, and `group_by` on a `Decimal` key.
    {
        let dec_orders = tck_decimal_orders();
        let dec_lines = tck_decimal_lines();
        assert_eq!(dec("12.50"), dec("12.5"));

        // Round-trip `execute_rows` & `ORDER BY` asc/desc across negative, zero, scale 0..=18,
        // and values where lexical string order disagrees with numeric order.
        check_rows(
            driver,
            &mut outcomes,
            &dec_orders,
            "decimal_orders_round_trip_and_sort_asc",
            CapabilityTag::DecimalColumnAndArith,
            LedgerOrder::plan().order_by(|o| (o.tax_rate, o.id)),
        );
        check_rows(
            driver,
            &mut outcomes,
            &dec_lines,
            "decimal_lines_round_trip_and_sort_asc",
            CapabilityTag::DecimalColumnAndArith,
            LedgerLine::plan().order_by(|l| (l.unit_price, l.id)),
        );
        check_rows(
            driver,
            &mut outcomes,
            &dec_lines,
            "decimal_lines_sort_desc_explicit",
            CapabilityTag::DecimalColumnAndArith,
            LedgerLine::plan().order_by(q!(|l| ((l.unit_price, SortDir::Desc), l.id))),
        );

        // Equality (including trailing-zero equivalence `"12.5"` == `"12.50"`) & ordered comparisons (`<`, `>=`).
        let d_12_5 = dec("12.5");
        let d_2 = dec("2.0");
        let d_neg2 = dec("-2.0");
        check_rows(
            driver,
            &mut outcomes,
            &dec_lines,
            "decimal_trailing_zero_equality",
            CapabilityTag::DecimalColumnAndArith,
            LedgerLine::plan().query(move |l| l.unit_price == d_12_5),
        );
        check_rows(
            driver,
            &mut outcomes,
            &dec_lines,
            "decimal_ordered_ge_numeric_vs_lexical",
            CapabilityTag::DecimalColumnAndArith,
            LedgerLine::plan()
                .query(move |l| l.unit_price >= d_2)
                .order_by(|l| (l.unit_price, l.id)),
        );
        check_rows(
            driver,
            &mut outcomes,
            &dec_lines,
            "decimal_ordered_lt_negative_explicit",
            CapabilityTag::DecimalColumnAndArith,
            LedgerLine::plan()
                .query(q!(|l| l.unit_price < d_neg2))
                .order_by(|l| (l.unit_price, l.id)),
        );

        // Nullable `Option<Decimal>` two-valued equality (`None != Some(5.0)` is `true`).
        let c5 = Some(dec("5.0"));
        check_rows(
            driver,
            &mut outcomes,
            &dec_orders,
            "decimal_nullable_2vl_ne_some",
            CapabilityTag::DecimalColumnAndArith,
            LedgerOrder::plan()
                .query(move |o| o.credit != c5)
                .order_by(|o| o.id),
        );
        check_rows(
            driver,
            &mut outcomes,
            &dec_orders,
            "decimal_nullable_eq_none_and_some_explicit",
            CapabilityTag::DecimalColumnAndArith,
            LedgerOrder::plan()
                .query(q!(|o| o.credit.is_none() || o.credit == Some(d_12_5)))
                .order_by(|o| o.id),
        );

        // Checked `+`, `-`, `*` arithmetic in filters (`0.1 + 0.2 == 0.3`, `12.50 - 0.25 == 12.25`) and projections.
        let d_03 = dec("0.3");
        let d_12_25 = dec("12.25");
        let d_10 = dec("10.0");
        check_rows(
            driver,
            &mut outcomes,
            &dec_lines,
            "decimal_exact_base10_add_sub_filter",
            CapabilityTag::DecimalColumnAndArith,
            LedgerLine::plan()
                .query(move |l| {
                    l.unit_price + l.rebate.unwrap_or(Decimal::ZERO) == d_03
                        || l.unit_price - l.rebate.unwrap_or(Decimal::ZERO) == d_12_25
                })
                .order_by(|l| l.id),
        );
        let arith_proj = LedgerLine::plan()
            .query(q!(|l| l.qty * l.unit_price - l.rebate.unwrap_or(Decimal::ZERO) >= d_10))
            .order_by(|l| l.id)
            .select(|l| {
                (
                    l.id,
                    l.qty * l.unit_price,
                    l.unit_price + l.rebate.unwrap_or(Decimal::ZERO),
                    l.qty * l.unit_price - l.rebate.unwrap_or(Decimal::ZERO),
                )
            });
        check_projected(
            driver,
            &mut outcomes,
            &dec_lines,
            "decimal_checked_arith_filter_and_projection",
            CapabilityTag::DecimalColumnAndArith,
            &arith_proj,
            arith_proj.order_state(OrderState::UnorderedBag),
        );
        let arith_proj_q = LedgerLine::plan()
            .query(|l| l.id <= 9)
            .order_by(|l| l.id)
            .select(q!(|l| (l.id, l.unit_price * l.qty + l.rebate.unwrap_or(Decimal::ZERO))));
        check_projected(
            driver,
            &mut outcomes,
            &dec_lines,
            "decimal_checked_arith_projection_explicit",
            CapabilityTag::DecimalColumnAndArith,
            &arith_proj_q,
            arith_proj_q.order_state(OrderState::UnorderedBag),
        );

        // Checked arithmetic overflow: multiplying `Decimal::MAX_MANTISSA` (`2^96 - 1`) by `2`,
        // and checked `Sum` overflow before cancellation.
        let max_dec = Decimal::try_new(Decimal::MAX_MANTISSA, 0).expect("valid max Decimal");
        let overflow_lines = vec![LedgerLine {
            id: 1,
            order_id: 1,
            line_no: 1,
            sku: "OVF".into(),
            qty: Decimal::from(2),
            unit_price: max_dec,
            rebate: None,
        }];
        let tiny = Decimal::new(1, Decimal::MAX_SCALE);
        for (case_name, plan) in [
            (
                "decimal_mul_overflow",
                LedgerLine::plan().select(|l| l.unit_price * l.qty),
            ),
            (
                "decimal_addition_cannot_round_away_left_operand",
                LedgerLine::plan().select(q!(|l| tiny + l.unit_price)),
            ),
            (
                "decimal_subtraction_cannot_round_away_right_operand",
                LedgerLine::plan().select(q!(|l| l.unit_price - tiny)),
            ),
        ] {
            check_projected_error(
                driver,
                &mut outcomes,
                &overflow_lines,
                case_name,
                CapabilityTag::DecimalColumnAndArith,
                &plan,
                EvalError::ArithmeticOverflow,
            );
        }

        let precise_product = LedgerLine {
            id: 1,
            order_id: 1,
            line_no: 1,
            sku: "EXACT".into(),
            // A 36-digit coefficient that normalizes to the integer 10000001.
            unit_price: dec("37252902984619140625e-28"),
            qty: dec("2684354828435456"),
            rebate: None,
        };
        let almost_one = dec("1.0000000000000000000000000001");
        let rounded_product = LedgerLine {
            unit_price: almost_one,
            qty: almost_one,
            ..precise_product.clone()
        };
        let product = LedgerLine::plan().select(q!(|l| l.unit_price * l.qty));
        check_projected(
            driver, &mut outcomes, &[precise_product], "decimal_product_normalizes_exactly",
            CapabilityTag::DecimalColumnAndArith, &product, OrderState::UnorderedBag,
        );
        check_projected_error(
            driver, &mut outcomes, &[rounded_product], "decimal_product_detects_rounded_digits",
            CapabilityTag::DecimalColumnAndArith, &product, EvalError::ArithmeticOverflow,
        );

        let sum_ovf_lines = vec![
            LedgerLine {
                id: 1,
                order_id: 1,
                line_no: 1,
                sku: "A".into(),
                qty: Decimal::ONE,
                unit_price: max_dec,
                rebate: None,
            },
            LedgerLine {
                id: 2,
                order_id: 1,
                line_no: 2,
                sku: "B".into(),
                qty: Decimal::ONE,
                unit_price: Decimal::ONE,
                rebate: None,
            },
            LedgerLine {
                id: 3,
                order_id: 1,
                line_no: 3,
                sku: "C".into(),
                qty: Decimal::ONE,
                unit_price: -Decimal::ONE,
                rebate: None,
            },
        ];
        let sum_ovf_plan = LedgerLine::plan()
            .order_by(|l| l.id)
            .select(|l| l.unit_price);
        let sum = sum_ovf_plan.sum(|price| *price);
        assert_eq!(
            eval_unfused_aggregate(None, sum.plan(), &sum_ovf_lines),
            Err(EvalError::ArithmeticOverflow),
        );
        let (sum_ovf_tpl, sum_ovf_params) =
            lower_to_physical(None, sum.plan(), Fetch::All).unwrap();
        outcomes.push(
            match driver.execute_aggregate(&sum_ovf_lines, &sum_ovf_tpl, &sum_ovf_params) {
                Err(StorageError::Eval(EvalError::ArithmeticOverflow)) => {
                    TckOutcome::Verified(CapabilityTag::DecimalColumnAndArith)
                }
                Err(e) if e.is_refusal() => {
                    TckOutcome::Unsupported(CapabilityTag::DecimalColumnAndArith)
                }
                other => TckOutcome::Failed {
                    case_name: "decimal_sum_overflow_before_cancellation",
                    capability: CapabilityTag::DecimalColumnAndArith,
                    reason: format!("expected checked Decimal sum overflow, got {other:?}"),
                },
            },
        );

        // Whole-query aggregates through `Executor::exec_aggregate` (`Count`, `Sum`, `Min`, `Max`, `Avg` via `TerminalDemand::Aggregate`).
        // Rows `{2, 4, 7, 9}` have `unit_price` in `[-2.25, 0, 2.0, 12.5]` (sum = `12.25`, count = `4`,
        // avg = `3.0625`, an exact binary fraction `49 / 16` with zero IEEE-754 rounding drift).
        let dyadic_sel = LedgerLine::plan()
            .query(|l| l.id == 2 || l.id == 4 || l.id == 7 || l.id == 9)
            .order_by(|l| l.id)
            .select(|l| (l.unit_price, l.rebate));
        let summary = dyadic_sel.summarize(|g| (
            g.count(), g.sum(|v| v.0), (g.min(|v| v.0), g.max(|v| v.0), g.avg(|v| v.0)),
            (g.min(|v| v.1), g.max(|v| v.1)),
        ));
        let expected_dec_agg = eval_unfused_aggregate(None, summary.plan(), &dec_lines)
            .expect("reference Decimal aggregate succeeded");
        let (dec_agg_tpl, dec_agg_params) =
            lower_to_physical(None, summary.plan(), Fetch::All).unwrap();
        assert_eq!(
            eval_fused_aggregate(&dec_agg_tpl, &dec_agg_params, &dec_lines).unwrap(),
            expected_dec_agg,
        );
        outcomes.push(
            match driver.execute_aggregate(&dec_lines, &dec_agg_tpl, &dec_agg_params) {
                Ok(actual) if actual == expected_dec_agg => {
                    TckOutcome::Verified(CapabilityTag::DecimalColumnAndArith)
                }
                Err(e) if e.is_refusal() => {
                    TckOutcome::Unsupported(CapabilityTag::DecimalColumnAndArith)
                }
                other => TckOutcome::Failed {
                    case_name: "decimal_whole_query_sum_min_max_avg",
                    capability: CapabilityTag::DecimalColumnAndArith,
                    reason: format!("expected {expected_dec_agg:?}, got {other:?}"),
                },
            },
        );

        let empty_dec_sel = LedgerLine::plan()
            .query(|l| l.id > 9_999)
            .select(|l| l.unit_price);
        let empty = empty_dec_sel.summarize(|g| (
            g.count(), g.sum(|v| *v), g.min(|v| *v), g.max(|v| *v), g.avg(|v| *v),
        ));
        let expected_empty_dec = eval_unfused_aggregate(None, empty.plan(), &dec_lines).unwrap();
        let (empty_dec_tpl, empty_dec_params) =
            lower_to_physical(None, empty.plan(), Fetch::All).unwrap();
        outcomes.push(
            match driver.execute_aggregate(&dec_lines, &empty_dec_tpl, &empty_dec_params) {
                Ok(actual) if actual == expected_empty_dec => {
                    TckOutcome::Verified(CapabilityTag::DecimalColumnAndArith)
                }
                Err(e) if e.is_refusal() => {
                    TckOutcome::Unsupported(CapabilityTag::DecimalColumnAndArith)
                }
                other => TckOutcome::Failed {
                    case_name: "decimal_whole_query_empty_aggregates",
                    capability: CapabilityTag::DecimalColumnAndArith,
                    reason: format!("expected {expected_empty_dec:?}, got {other:?}"),
                },
            },
        );

        // `group_by` on a `Decimal` key (`0.08` and `0.080` collapse into one group) and summing a `Decimal` measure.
        let by_tax = LedgerOrder::plan()
            .group_by(|o| o.tax_rate)
            .select(|g| {
                (
                    g.key,
                    g.count(),
                    g.sum(|o| o.credit.unwrap_or(Decimal::ZERO)),
                )
            })
            .order_by(|r| r.0);
        check_projected(
            driver,
            &mut outcomes,
            &dec_orders,
            "decimal_group_by_key_and_sum_measure",
            CapabilityTag::DecimalColumnAndArith,
            &by_tax,
            by_tax.order_state(OrderState::UnorderedBag),
        );

        let by_line_price = LedgerLine::plan()
            .query(|l| l.id <= 9)
            .group_by(|l| l.qty)
            .select(|g| (g.key, g.count(), g.sum(|l| l.qty * l.unit_price)))
            .order_by(|r| r.0);
        check_projected(
            driver,
            &mut outcomes,
            &dec_lines,
            "decimal_group_by_qty_and_sum_product",
            CapabilityTag::DecimalColumnAndArith,
            &by_line_price,
            by_line_price.order_state(OrderState::UnorderedBag),
        );
    }

    // ExactDecimalDivision: the same checked quotient in predicates and projections.
    {
        let capability = CapabilityTag::ExactDecimalDivision;
        let line = |id, numerator, denominator| LedgerLine {
            id,
            order_id: 1,
            line_no: 1,
            sku: "DIV".into(),
            qty: dec(denominator),
            unit_price: dec(numerator),
            rebate: None,
        };
        let rows = [
            line(1, "21", "14"),
            line(2, "-6", "0.5"),
            line(3, "2e-28", "2"),
            line(4, "1", "3"),
        ];
        let safe = LedgerLine::plan().query(|l| l.id < 4).order_by(|l| l.id);
        let plan = safe.select(|l| (l.id, l.unit_price / l.qty));
        check_projected(
            driver, &mut outcomes, &rows, "decimal_division_projects_exact_values", capability,
            &plan, OrderState::TotalOrder,
        );
        let zero = Decimal::ZERO;
        check_rows(
            driver, &mut outcomes, &rows[..3], "decimal_division_filters_exact_values", capability,
            LedgerLine::plan().query(q!(|l| l.unit_price / l.qty > zero)).order_by(|l| l.id),
        );

        let plan = LedgerLine::plan().select(q!(|l| l.unit_price / l.qty));
        for (row, expected, case_name) in [
            (line(1, "0", "0"), EvalError::DivisionByZero, "decimal_division_zero"),
            (line(1, "1", "3"), EvalError::InexactDivision, "decimal_division_repeats"),
            (line(1, "1e-28", "2"), EvalError::InexactDivision, "decimal_division_exceeds_scale"),
            (line(1, "79228162514264337593543950335", "2"), EvalError::ArithmeticOverflow, "decimal_division_overflows_coefficient"),
        ] {
            check_projected_error(
                driver, &mut outcomes, &[row], case_name, capability, &plan, expected,
            );
        }
    }

    // 27. SemiJoinWithWithout: `.with(..)` and `.without(..)` lowered via `StorageRelation<()>` +
    //     `lower_relation_to_physical` and compared against `eval_fused_multi_projected` and
    //     in-memory execution.
    {
        use linqr::prelude::{ScopeExt, With};

        let orders_seed = tck_join_orders();
        let lines_seed = tck_join_lines();

        let run_semi = |outcomes: &mut Vec<TckOutcome>,
                        case_name: &'static str,
                        rel_src: TckRelated<LedgerOrder>,
                        trailing_plan: Plan<LedgerOrder>,
                        order_state: OrderState,
                        mem_rows: Vec<&LedgerOrder>| {
            let (tpl, params, rels) = lower_relation_to_physical(
                &rel_src.0,
                &trailing_plan,
                Fetch::All,
            )
            .expect("valid semi-join lowering");
            let mem_scalars: Vec<Vec<Scalar>> =
                mem_rows.into_iter().map(Queryable::leaf_scalars).collect();
            check_multi_projected(
                driver,
                outcomes,
                &orders_seed,
                &lines_seed,
                case_name,
                CapabilityTag::SemiJoinWithWithout,
                &tpl,
                &params,
                rels.len(),
                order_state,
                Some(&mem_scalars),
            );
        };

        // 1. Basic `.with(..)` (unordered bag and total order; verifies non-duplication on 1-to-many matches).
        {
            let q = TckTable::<LedgerOrder>::new()
                .with(TckTable::<LedgerLine>::new().on(|o, l| o.id == l.order_id));
            let (src, plan) = q.into_parts();
            let mem: Vec<&LedgerOrder> = (&orders_seed)
                .with((&lines_seed).on(|o, l| o.id == l.order_id))
                .all()
                .expect("valid conformance fixture");
            run_semi(
                &mut outcomes,
                "semi_join_basic_with_unordered",
                src,
                plan,
                OrderState::UnorderedBag,
                mem,
            );
        }
        {
            let q = TckTable::<LedgerOrder>::new()
                .with(TckTable::<LedgerLine>::new().on(|o, l| o.id == l.order_id))
                .order_by(|o| o.id);
            let (src, plan) = q.into_parts();
            let mem: Vec<&LedgerOrder> = (&orders_seed)
                .with((&lines_seed).on(|o, l| o.id == l.order_id))
                .order_by(|o| o.id)
                .all()
                .expect("valid conformance fixture");
            run_semi(
                &mut outcomes,
                "semi_join_basic_with_ordered",
                src,
                plan,
                OrderState::TotalOrder,
                mem,
            );
        }

        // A qualified membership test returns a left row once per qualifying key.
        {
            let q = TckTable::<LedgerOrder>::new()
                .with(linqr::Rel::<LedgerOrder, LedgerLine>::new(|o, l| o.id == l.order_id)
                    .on(TckTable::<LedgerLine>::new()).at_least(2))
                .order_by(|o| o.id);
            let (src, plan) = q.into_parts();
            let mut expected: Vec<_> = orders_seed.iter().filter(|o|
                lines_seed.iter().filter(|l| l.order_id == o.id).count() >= 2
            ).collect();
            expected.sort_by_key(|o| o.id);
            run_semi(&mut outcomes, "semi_join_qualified_by_count", src, plan,
                     OrderState::TotalOrder, expected);
        }

        // 2. Basic `.without(..)`.
        {
            let q = TckTable::<LedgerOrder>::new()
                .without(TckTable::<LedgerLine>::new().on(|o, l| o.id == l.order_id))
                .order_by(|o| o.id);
            let (src, plan) = q.into_parts();
            let mem: Vec<&LedgerOrder> = (&orders_seed)
                .without((&lines_seed).on(|o, l| o.id == l.order_id))
                .order_by(|o| o.id)
                .all()
                .expect("valid conformance fixture");
            run_semi(
                &mut outcomes,
                "semi_join_basic_without",
                src,
                plan,
                OrderState::TotalOrder,
                mem,
            );
        }

        // 3. Filtered right subquery (`lines.query(|l| l.line_no >= 2)` and `q!`).
        {
            let q = TckTable::<LedgerOrder>::new()
                .with(
                    TckTable::<LedgerLine>::new()
                        .query(|l| l.line_no >= 2)
                        .on(|o, l| o.id == l.order_id),
                )
                .order_by(|o| o.id);
            let (src, plan) = q.into_parts();
            let mem: Vec<&LedgerOrder> = (&orders_seed)
                .with(
                    (&lines_seed)
                        .query(|l| l.line_no >= 2)
                        .on(|o, l| o.id == l.order_id),
                )
                .order_by(|o| o.id)
                .all()
                .expect("valid conformance fixture");
            run_semi(
                &mut outcomes,
                "semi_join_with_filtered_right",
                src,
                plan,
                OrderState::TotalOrder,
                mem,
            );
        }
        {
            let q = TckTable::<LedgerOrder>::new()
                .without(
                    TckTable::<LedgerLine>::new()
                        .query(q!(|l| l.line_no >= 2))
                        .on(|o, l| o.id == l.order_id),
                )
                .order_by(|o| o.id);
            let (src, plan) = q.into_parts();
            let mem: Vec<&LedgerOrder> = (&orders_seed)
                .without(
                    (&lines_seed)
                        .query(q!(|l| l.line_no >= 2))
                        .on(|o, l| o.id == l.order_id),
                )
                .order_by(|o| o.id)
                .all()
                .expect("valid conformance fixture");
            run_semi(
                &mut outcomes,
                "semi_join_without_filtered_right_explicit",
                src,
                plan,
                OrderState::TotalOrder,
                mem,
            );
        }

        // 4. Sealed mandatory scopes on BOTH left (`tenant_id == 7`) and right (`rebate.is_none()`).
        {
            let left_scoped =
                TckTable::<LedgerOrder>::scoped(LedgerOrder::plan().query(|o| o.tenant_id == 7));
            let right_scoped =
                TckTable::<LedgerLine>::scoped(LedgerLine::plan().query(|l| l.rebate.is_none()));
            let q = left_scoped
                .clone()
                .with(
                    right_scoped.clone()
                        .query(|l| l.line_no >= 2)
                        .on(|o, l| o.id == l.order_id),
                )
                .order_by(|o| o.id);
            let (src, plan) = q.into_parts();
            let mem_left = (&orders_seed).scoped(|o| o.tenant_id == 7);
            let mem_right = (&lines_seed).scoped(|l| l.rebate.is_none());
            let mem: Vec<&LedgerOrder> = mem_left
                .with(mem_right.query(|l| l.line_no >= 2).on(|o, l| o.id == l.order_id))
                .order_by(|o| o.id)
                .all()
                .expect("valid conformance fixture");
            assert!(
                mem.is_empty(),
                "every tenant-7 line with line_no >= 2 has a rebate and must be sealed out by right scope"
            );
            run_semi(
                &mut outcomes,
                "semi_join_sealed_scopes_left_and_right_excludes_rebated_lines",
                src,
                plan,
                OrderState::TotalOrder,
                mem,
            );

            let q2 = left_scoped
                .with(
                    right_scoped
                        .query(|l| l.line_no >= 1)
                        .on(|o, l| o.id == l.order_id),
                )
                .order_by(|o| o.id);
            let (src2, plan2) = q2.into_parts();
            let mem_left2 = (&orders_seed).scoped(|o| o.tenant_id == 7);
            let mem_right2 = (&lines_seed).scoped(|l| l.rebate.is_none());
            let mem2: Vec<&LedgerOrder> = mem_left2
                .with(mem_right2.query(|l| l.line_no >= 1).on(|o, l| o.id == l.order_id))
                .order_by(|o| o.id)
                .all()
                .expect("valid conformance fixture");
            run_semi(
                &mut outcomes,
                "semi_join_sealed_scopes_left_and_right_matches_tenant_7_only",
                src2,
                plan2,
                OrderState::TotalOrder,
                mem2,
            );
        }

        // 5. Window barrier ahead of semi-join (`orders.order_by(|o| o.id).take(2).with(..)`).
        {
            let q = TckTable::<LedgerOrder>::new()
                .order_by(|o| o.id)
                .take(2)
                .with(TckTable::<LedgerLine>::new().on(|o, l| o.id == l.order_id));
            let (src, plan) = q.into_parts();
            let mem: Vec<&LedgerOrder> = (&orders_seed)
                .order_by(|o| o.id)
                .take(2)
                .with((&lines_seed).on(|o, l| o.id == l.order_id))
                .all()
                .expect("valid conformance fixture");
            assert_eq!(mem.len(), 1, "take(2) keeps [1, 2], then .with keeps [1]");
            run_semi(
                &mut outcomes,
                "semi_join_after_take_window_barrier",
                src,
                plan,
                OrderState::TotalOrder,
                mem,
            );
        }

        // 6. Chained `.with(..).without(..)` (`RelationSlot(0)` = orders, `RelationSlot(1..=2)` = lines).
        {
            let q = TckTable::<LedgerOrder>::new()
                .with(
                    TckTable::<LedgerLine>::new()
                        .query(|l| l.line_no == 1)
                        .on(|o, l| o.id == l.order_id),
                )
                .without(
                    TckTable::<LedgerLine>::new()
                        .query(|l| l.line_no >= 2)
                        .on(|o, l| o.id == l.order_id),
                )
                .order_by(|o| o.id);
            let (src, plan) = q.into_parts();
            let mem: Vec<&LedgerOrder> = (&orders_seed)
                .with(
                    (&lines_seed)
                        .query(|l| l.line_no == 1)
                        .on(|o, l| o.id == l.order_id),
                )
                .without(
                    (&lines_seed)
                        .query(|l| l.line_no >= 2)
                        .on(|o, l| o.id == l.order_id),
                )
                .order_by(|o| o.id)
                .all()
                .expect("valid conformance fixture");
            assert_eq!(mem.len(), 1);
            assert_eq!(mem[0].id, 3);
            run_semi(
                &mut outcomes,
                "semi_join_chained_with_then_without",
                src,
                plan,
                OrderState::TotalOrder,
                mem,
            );
        }
    }

    // 28. InnerJoinProjectAndGroup: multi-relation equijoin `.join(..)` + post-join `.query(..)` +
    //     `.select(..)` + `group_by` + `HAVING` + `ORDER BY`, including sealed mandatory scope on `orders_tbl`.
    {
        use linqr::prelude::ScopeExt;

        let orders_seed = tck_join_orders();
        let lines_seed = tck_join_lines();

        // 1. 1-to-many equijoin with post-join `.query(|o, l| ..)` and `.select(|o, l| (o.customer, l.sku, l.unit_price * l.qty))`
        //    followed by `.order_by(..)`, verifying multiplicity and exact `Decimal` product.
        {
            let two = Decimal::from(2);
            let q1 = TckTable::<LedgerOrder>::new()
                .join(TckTable::<LedgerLine>::new().on(|o, l| o.id == l.order_id))
                .query(move |o, l| o.tenant_id == 7 && l.qty >= two)
                .select(|o, l| (o.customer.clone(), l.sku.clone(), l.unit_price * l.qty))
                .order_by(|r| (r.0.clone(), r.1.clone(), r.2));
            let (src1, plan1) = q1.into_parts();
            let (tpl1, params1, rels1) = lower_join_to_physical(src1.tree(), &plan1, Fetch::All)
                .expect("valid inner join projection lowering");
            let mem1: Vec<(String, String, Decimal)> = (&orders_seed)
                .join((&lines_seed).on(|o, l| o.id == l.order_id))
                .query(move |o, l| o.tenant_id == 7 && l.qty >= two)
                .select(|o, l| (o.customer.clone(), l.sku.clone(), l.unit_price * l.qty))
                .order_by(|r| (r.0.clone(), r.1.clone(), r.2))
                .all()
                .expect("valid conformance fixture");
            let mem1_scalars: Vec<Vec<Scalar>> =
                mem1.iter().map(Queryable::leaf_scalars).collect();
            check_multi_projected(
                driver,
                &mut outcomes,
                &orders_seed,
                &lines_seed,
                "join_1_to_many_filter_project_and_sort",
                CapabilityTag::InnerJoinProjectAndGroup,
                &tpl1,
                &params1,
                rels1.len(),
                OrderState::TotalOrder,
                Some(&mem1_scalars),
            );
        }

        // 2. Joined rollup: sealed mandatory scope on `orders_tbl` (`tenant_id == 7`) ->
        //    `join(lines.query(line_no >= 1))` -> `select` -> `group_by` -> `HAVING (count >= 2)` -> `ORDER BY`.
        {
            let scoped_orders =
                TckTable::<LedgerOrder>::scoped(LedgerOrder::plan().query(|o| o.tenant_id == 7));
            let q2 = scoped_orders
                .join(
                    TckTable::<LedgerLine>::new()
                        .query(|l| l.line_no >= 1)
                        .on(|o, l| o.id == l.order_id),
                )
                .select(|o, l| (o.region.clone(), l.unit_price * l.qty))
                .group_by(|r| r.0.clone())
                .select(|g| (g.key, g.count(), g.sum(|r| r.1)))
                .query(|g| g.1 >= 2)
                .order_by(|g| g.0.clone());
            let (src2, plan2) = q2.into_parts();
            let order_state2 = plan2.order_state(OrderState::UnorderedBag);
            assert_eq!(order_state2, OrderState::TotalOrder);
            let (tpl2, params2, rels2) = lower_join_to_physical(src2.tree(), &plan2, Fetch::All)
                .expect("valid joined rollup lowering");
            let mem_orders = (&orders_seed).scoped(|o| o.tenant_id == 7);
            let mem2: Vec<(String, u64, Decimal)> = mem_orders
                .join(
                    (&lines_seed)
                        .query(|l| l.line_no >= 1)
                        .on(|o, l| o.id == l.order_id),
                )
                .select(|o, l| (o.region.clone(), l.unit_price * l.qty))
                .group_by(|r| r.0.clone())
                .select(|g| (g.key, g.count(), g.sum(|r| r.1)))
                .query(|g| g.1 >= 2)
                .order_by(|g| g.0.clone())
                .all()
                .expect("valid conformance fixture");
            assert_eq!(
                mem2,
                vec![
                    ("APAC".to_owned(), 2, dec("600")),
                    ("NA".to_owned(), 4, dec("701")),
                ]
            );
            let mem2_scalars: Vec<Vec<Scalar>> =
                mem2.iter().map(Queryable::leaf_scalars).collect();
            check_multi_projected(
                driver,
                &mut outcomes,
                &orders_seed,
                &lines_seed,
                "join_scoped_rollup_group_by_having_and_order_by",
                CapabilityTag::InnerJoinProjectAndGroup,
                &tpl2,
                &params2,
                rels2.len(),
                order_state2,
                Some(&mem2_scalars),
            );
        }

        // 3. Sealed scopes on both inputs, then a filter over the join that fails on a line the
        //    right scope hides (`line_no == 0`). That scope is four comparisons and the filter is
        //    one division: an engine that merges an input into the join and orders the
        //    predicates by cost divides first.
        {
            assert!(lines_seed.iter().any(|l| l.line_no == 0 && l.order_id == 3));
            let scoped_orders =
                TckTable::<LedgerOrder>::scoped(LedgerOrder::plan().query(|o| o.tenant_id == 7));
            let scoped_lines = TckTable::<LedgerLine>::scoped(LedgerLine::plan().query(|l| {
                l.line_no == 1 || l.line_no == 2 || l.line_no == 3 || l.line_no == 4
            }));
            let q3 = scoped_orders
                .join(scoped_lines.on(|o, l| o.id == l.order_id))
                .query(|_, l| 12 / l.line_no >= 4)
                .select(|o, l| (o.id, l.id))
                .order_by(|r| r.1);
            let (src3, plan3) = q3.into_parts();
            let (tpl3, params3, rels3) = lower_join_to_physical(src3.tree(), &plan3, Fetch::All)
                .expect("valid scoped join lowering");
            let mem_orders = (&orders_seed).scoped(|o| o.tenant_id == 7);
            let mem_lines = (&lines_seed)
                .scoped(|l| l.line_no == 1 || l.line_no == 2 || l.line_no == 3 || l.line_no == 4);
            let mem3: Vec<(u64, u64)> = mem_orders
                .join(mem_lines.on(|o, l| o.id == l.order_id))
                .query(|_, l| 12 / l.line_no >= 4)
                .select(|o, l| (o.id, l.id))
                .order_by(|r| r.1)
                .all()
                .expect("the scope hides the line the filter fails on");
            assert_eq!(mem3.len(), 7);
            let mem3_scalars: Vec<Vec<Scalar>> =
                mem3.iter().map(Queryable::leaf_scalars).collect();
            check_multi_projected(
                driver,
                &mut outcomes,
                &orders_seed,
                &lines_seed,
                "join_filter_stays_behind_the_scopes_of_its_inputs",
                CapabilityTag::InnerJoinProjectAndGroup,
                &tpl3,
                &params3,
                rels3.len(),
                OrderState::TotalOrder,
                Some(&mem3_scalars),
            );
        }
    }

    // 29. StringEndsWith: `.ends_with(..)` over empty suffix, ASCII, multi-byte UTF-8,
    //     case-sensitive non-matches, wildcard-like chars (`%`, `_`, `.`, `$`), and nullable text.
    {
        let mut suffix_seed = seed.clone();
        suffix_seed[2].name = "item_100%.v1$".into();
        suffix_seed[3].name = "itemX100Y.v1Z".into();

        check_rows(driver, &mut outcomes, &suffix_seed,
            "string_ends_with_empty_unadorned",
            CapabilityTag::StringEndsWith,
            Product::plan().query(|p| p.name.ends_with("")).order_by(|p| p.id),
        );
        check_rows(driver, &mut outcomes, &suffix_seed,
            "string_ends_with_empty_explicit",
            CapabilityTag::StringEndsWith,
            Product::plan().query(q!(|p| p.name.ends_with(""))).order_by(|p| p.id),
        );
        check_rows(driver, &mut outcomes, &suffix_seed,
            "string_ends_with_ascii_unadorned",
            CapabilityTag::StringEndsWith,
            Product::plan().query(|p| p.name.ends_with("3060 Ti")),
        );
        check_rows(driver, &mut outcomes, &suffix_seed,
            "string_ends_with_ascii_explicit",
            CapabilityTag::StringEndsWith,
            Product::plan().query(q!(|p| p.name.ends_with("Node"))),
        );
        check_rows(driver, &mut outcomes, &suffix_seed,
            "string_ends_with_utf8_multibyte_unadorned",
            CapabilityTag::StringEndsWith,
            Product::plan().query(|p| p.name.ends_with("é 🦀")),
        );
        check_rows(driver, &mut outcomes, &suffix_seed,
            "string_ends_with_utf8_emoji_explicit",
            CapabilityTag::StringEndsWith,
            Product::plan().query(q!(|p| p.name.ends_with("🦀"))),
        );
        check_rows(driver, &mut outcomes, &suffix_seed,
            "string_ends_with_case_sensitive_non_match",
            CapabilityTag::StringEndsWith,
            Product::plan().query(|p| p.name.ends_with("ti")),
        );
        check_rows(driver, &mut outcomes, &suffix_seed,
            "string_ends_with_wildcard_chars_unadorned",
            CapabilityTag::StringEndsWith,
            Product::plan().query(|p| p.name.ends_with("_100%.v1$")),
        );
        check_rows(driver, &mut outcomes, &suffix_seed,
            "string_ends_with_wildcard_chars_explicit",
            CapabilityTag::StringEndsWith,
            Product::plan().query(q!(|p| p.name.ends_with("%.v1$"))),
        );
        check_rows(driver, &mut outcomes, &suffix_seed,
            "string_ends_with_nullable_is_some_and",
            CapabilityTag::StringEndsWith,
            Product::plan().query(|p| p.tag.is_some_and(|t| t.ends_with("SHIP"))),
        );
        check_rows(driver, &mut outcomes, &suffix_seed,
            "string_ends_with_nullable_unwrap_or_explicit",
            CapabilityTag::StringEndsWith,
            Product::plan().query(q!(|p| p.tag.unwrap_or("").ends_with("NAL"))),
        );
        check_rows(driver, &mut outcomes, &suffix_seed,
            "string_ends_with_nullable_is_some_and_empty",
            CapabilityTag::StringEndsWith,
            Product::plan().query(|p| p.tag.is_some_and(|t| t.ends_with(""))).order_by(|p| p.id),
        );
    }

    // 30. CaseFold: `.to_lowercase()`, `.to_uppercase()`, `.icontains`, `.istarts_with`,
    //     `.iends_with`, and `.ieq` in filters and projections across both frontends.
    {
        let mut fold_seed = seed.clone();
        fold_seed[0].name = "AlphaBeta".into();
        fold_seed[2].name = "GAMMA".into();
        fold_seed[3].name = "delta_END".into();

        check_rows(driver, &mut outcomes, &fold_seed,
            "case_fold_to_lowercase_eq_unadorned",
            CapabilityTag::CaseFold,
            Product::plan().query(|p| p.name.to_lowercase() == "alphabeta"),
        );
        check_rows(driver, &mut outcomes, &fold_seed,
            "case_fold_to_uppercase_eq_explicit",
            CapabilityTag::CaseFold,
            Product::plan().query(q!(|p| p.name.to_uppercase() == "DELTA_END")),
        );
        let fold_proj = Product::plan()
            .order_by(|p| p.id)
            .select(|p| (p.id, p.name.to_lowercase(), p.name.to_uppercase()));
        check_projected(driver, &mut outcomes, &fold_seed,
            "case_fold_project_lower_upper_unadorned",
            CapabilityTag::CaseFold,
            &fold_proj,
            OrderState::TotalOrder,
        );
        let fold_proj_q = Product::plan()
            .order_by(|p| p.id)
            .select(q!(|p| (p.id, p.name.to_lowercase(), p.name.to_uppercase())));
        check_projected(driver, &mut outcomes, &fold_seed,
            "case_fold_project_lower_upper_explicit",
            CapabilityTag::CaseFold,
            &fold_proj_q,
            OrderState::TotalOrder,
        );
        check_rows(driver, &mut outcomes, &fold_seed,
            "case_fold_icontains_unadorned",
            CapabilityTag::CaseFold,
            Product::plan().query(|p| p.name.icontains("PHAB")),
        );
        check_rows(driver, &mut outcomes, &fold_seed,
            "case_fold_icontains_explicit",
            CapabilityTag::CaseFold,
            Product::plan().query(q!(|p| p.name.icontains("CAFÉ"))),
        );
        check_rows(driver, &mut outcomes, &fold_seed,
            "case_fold_istarts_with_unadorned",
            CapabilityTag::CaseFold,
            Product::plan().query(|p| p.name.istarts_with("alpha")),
        );
        check_rows(driver, &mut outcomes, &fold_seed,
            "case_fold_istarts_with_explicit",
            CapabilityTag::CaseFold,
            Product::plan().query(q!(|p| p.name.istarts_with("gamma"))),
        );
        check_rows(driver, &mut outcomes, &fold_seed,
            "case_fold_iends_with_unadorned",
            CapabilityTag::CaseFold,
            Product::plan().query(|p| p.name.iends_with("beta")),
        );
        check_rows(driver, &mut outcomes, &fold_seed,
            "case_fold_iends_with_explicit",
            CapabilityTag::CaseFold,
            Product::plan().query(q!(|p| p.name.iends_with("_end"))),
        );
        check_rows(driver, &mut outcomes, &fold_seed,
            "case_fold_ieq_unadorned",
            CapabilityTag::CaseFold,
            Product::plan().query(|p| p.name.ieq("gamma")),
        );
        check_rows(driver, &mut outcomes, &fold_seed,
            "case_fold_ieq_explicit",
            CapabilityTag::CaseFold,
            Product::plan().query(q!(|p| p.name.ieq("ALPHABETA"))),
        );
        check_rows(driver, &mut outcomes, &fold_seed,
            "case_fold_nullable_ieq_is_some_and",
            CapabilityTag::CaseFold,
            Product::plan().query(|p| p.tag.is_some_and(|t| t.ieq("flagship"))),
        );
        check_rows(driver, &mut outcomes, &fold_seed,
            "case_fold_nullable_icontains_unwrap_or_explicit",
            CapabilityTag::CaseFold,
            Product::plan().query(q!(|p| p.tag.unwrap_or("").icontains("tern"))),
        );
    }

    // 31. UnsignedAndFloatArith: checked `u64` and `f64` arithmetic in filters and projections,
    //     including underflow, overflow, division by zero, and non-finite result refusals.
    {
        let cap = CapabilityTag::UnsignedAndFloatArith;
        check_rows(driver, &mut outcomes, &seed,
            "u64_arith_filter_unadorned",
            cap,
            Product::plan().query(|p| p.id + 10u64 == 12u64 || p.tenant_id - 40u64 == 2u64 && p.id * 2u64 / 2u64 == 4u64).order_by(|p| p.id),
        );
        check_rows(driver, &mut outcomes, &seed,
            "u64_arith_filter_explicit",
            cap,
            Product::plan().query(q!(|p| p.id * 3u64 / 3u64 == 3u64 || p.id + 100u64 == 101u64)).order_by(|p| p.id),
        );
        let u64_proj = Product::plan()
            .order_by(|p| p.id)
            .select(|p| (p.id, p.id + 5u64, p.tenant_id - 2u64, p.id * 3u64, p.tenant_id / 2u64));
        check_projected(driver, &mut outcomes, &seed,
            "u64_arith_projection_unadorned",
            cap,
            &u64_proj,
            OrderState::TotalOrder,
        );
        let u64_proj_q = Product::plan()
            .order_by(|p| p.id)
            .select(q!(|p| (p.id, p.id + 5u64, p.tenant_id - 2u64, p.id * 3u64, p.tenant_id / 2u64)));
        check_projected(driver, &mut outcomes, &seed,
            "u64_arith_projection_explicit",
            cap,
            &u64_proj_q,
            OrderState::TotalOrder,
        );

        let mut u64_edge_row = seed[0].clone();
        u64_edge_row.id = i64::MAX as u64;
        u64_edge_row.tenant_id = 0;
        let u64_edge = [u64_edge_row];
        for (case_name, plan, expected) in [
            ("u64_add_overflow", Product::plan().select(|p| p.id + p.id + 2u64), EvalError::ArithmeticOverflow),
            ("u64_mul_overflow", Product::plan().select(q!(|p| p.id * 3u64)), EvalError::ArithmeticOverflow),
            ("u64_sub_underflow", Product::plan().select(|p| p.tenant_id - 1u64), EvalError::ArithmeticOverflow),
            ("u64_div_zero", Product::plan().select(q!(|p| p.id / p.tenant_id)), EvalError::DivisionByZero),
            ("u64_filter_underflow", Product::plan().query(|p| p.tenant_id - 1u64 == 0u64).select(|p| p.id), EvalError::ArithmeticOverflow),
            ("u64_filter_div_zero", Product::plan().query(q!(|p| p.id / p.tenant_id > 0u64)).select(|p| p.id), EvalError::DivisionByZero),
        ] {
            check_projected_error(driver, &mut outcomes, &u64_edge, case_name, cap, &plan, expected);
        }

        let m_clean = [
            Measurement { id: 1, ratio: 2.0, level: 1.5, drift: Some(1.0) },
            Measurement { id: 2, ratio: -1.5, level: 0.5, drift: None },
            Measurement { id: 3, ratio: 4.5, level: 2.0, drift: Some(0.25) },
        ];
        check_rows(driver, &mut outcomes, &m_clean,
            "f64_arith_filter_unadorned",
            cap,
            Measurement::plan().query(|m| m.ratio + 1.5 > 2.0 && m.ratio - 0.5 < 5.0).order_by(|m| m.id),
        );
        check_rows(driver, &mut outcomes, &m_clean,
            "f64_arith_filter_explicit",
            cap,
            Measurement::plan().query(q!(|m| m.ratio * 2.0 / 2.0 >= 2.0)).order_by(|m| m.id),
        );
        let f64_proj = Measurement::plan()
            .order_by(|m| m.id)
            .select(|m| (m.id, m.ratio + 1.5, m.ratio - 0.5, m.ratio * 2.0, m.ratio / 2.0));
        check_projected(driver, &mut outcomes, &m_clean,
            "f64_arith_projection_unadorned",
            cap,
            &f64_proj,
            OrderState::TotalOrder,
        );
        let f64_proj_q = Measurement::plan()
            .order_by(|m| m.id)
            .select(q!(|m| (m.id, m.ratio + 1.5, m.ratio - 0.5, m.ratio * 2.0, m.ratio / 2.0)));
        check_projected(driver, &mut outcomes, &m_clean,
            "f64_arith_projection_explicit",
            cap,
            &f64_proj_q,
            OrderState::TotalOrder,
        );

        let f64_edge = [Measurement { id: 1, ratio: f64::MAX, level: 1.0, drift: Some(0.0) }];
        for (case_name, plan, expected) in [
            ("f64_add_non_finite", Measurement::plan().select(|m| m.ratio + f64::MAX), EvalError::ArithmeticOverflow),
            ("f64_sub_non_finite", Measurement::plan().select(q!(|m| m.ratio - (-f64::MAX))), EvalError::ArithmeticOverflow),
            ("f64_mul_non_finite", Measurement::plan().select(|m| m.ratio * 2.0), EvalError::ArithmeticOverflow),
            ("f64_div_non_finite", Measurement::plan().select(q!(|m| m.ratio / 1e-308)), EvalError::ArithmeticOverflow),
            ("f64_div_zero", Measurement::plan().select(|m| m.ratio / 0.0), EvalError::DivisionByZero),
            ("f64_filter_div_zero", Measurement::plan().query(q!(|m| m.ratio / m.drift.unwrap_or(1.0) > 0.0)).select(|m| m.ratio), EvalError::DivisionByZero),
            ("f64_filter_non_finite", Measurement::plan().query(|m| m.ratio + f64::MAX > 0.0).select(|m| m.ratio), EvalError::ArithmeticOverflow),
        ] {
            check_projected_error(driver, &mut outcomes, &f64_edge, case_name, cap, &plan, expected);
        }
    }

    // 32. OptionOrder: `Option<T>` ordering (`None` first in `Asc`, last in `Desc`) and
    //     stateless `seek_after` keyset pagination over `PreparedSeek`.
    {
        let cap = CapabilityTag::OptionOrder;
        check_rows(driver, &mut outcomes, &readings,
            "option_order_i32_asc_unadorned",
            cap,
            Reading::plan().order_by(|r| (r.offset, r.id)),
        );
        check_rows(driver, &mut outcomes, &readings,
            "option_order_i32_desc_explicit",
            cap,
            Reading::plan().order_by(q!(|r| ((r.offset, SortDir::Desc), r.id))),
        );
        check_rows(driver, &mut outcomes, &seed,
            "option_order_string_asc_unadorned",
            cap,
            Product::plan().order_by(|p| (p.tag, p.id)),
        );
        check_rows(driver, &mut outcomes, &seed,
            "option_order_string_desc_explicit",
            cap,
            Product::plan().order_by(q!(|p| ((p.tag, SortDir::Desc), p.id))),
        );
        check_rows(driver, &mut outcomes, &events,
            "option_order_timestamp_desc_unadorned",
            cap,
            Event::plan().order_by(|e| ((e.ended, SortDir::Desc), e.id)),
        );

        fn check_seek<D: ConformanceTarget, T: TckEntity, Out: FromRow + PartialEq + std::fmt::Debug, M>(
            driver: &D,
            outcomes: &mut Vec<TckOutcome>,
            seed: &[T],
            case_name: &'static str,
            plan: Plan<T, Out, M>,
            page_size: usize,
        ) {
            let mut cursor: Option<linqr::Cursor> = None;
            loop {
                let mem_page = plan.on(seed)
                    .seek_after(cursor.as_ref(), page_size)
                    .expect("reference seek_after succeeded");
                let prepared = plan
                    .prepare_seek(cursor.as_ref(), page_size)
                    .expect("valid seek plan");
                let (tpl, params) = lower_to_physical(
                    None,
                    prepared.logical_plan(),
                    Fetch::All,
                )
                .unwrap();
                let fused_rows = eval_fused_projected(&tpl, &params, seed)
                    .expect("fused seek reference succeeded");
                assert_eq!(prepared.finish_rows(fused_rows).unwrap(), mem_page);
                match driver.execute_projected(seed, &tpl, &params) {
                    Ok(raw_rows) => match prepared.finish_rows(raw_rows) {
                        Ok(actual_page) if actual_page == mem_page => {
                            outcomes.push(TckOutcome::Verified(CapabilityTag::OptionOrder));
                            if !actual_page.has_more {
                                break;
                            }
                            cursor = actual_page.next_cursor;
                        }
                        Ok(actual_page) => {
                            outcomes.push(TckOutcome::Failed {
                                case_name,
                                capability: CapabilityTag::OptionOrder,
                                reason: format!(
                                    "seek page mismatch: expected {mem_page:?}, got {actual_page:?}"
                                ),
                            });
                            break;
                        }
                        Err(err) => {
                            outcomes.push(TckOutcome::Failed {
                                case_name,
                                capability: CapabilityTag::OptionOrder,
                                reason: format!("seek finish_rows failed: {err:?}"),
                            });
                            break;
                        }
                    },
                    Err(e) if e.is_refusal() => {
                        outcomes.push(TckOutcome::Unsupported(CapabilityTag::OptionOrder));
                        break;
                    }
                    Err(other) => {
                        outcomes.push(TckOutcome::Failed {
                            case_name,
                            capability: CapabilityTag::OptionOrder,
                            reason: format!("unexpected seek error: {other:?}"),
                        });
                        break;
                    }
                }
            }
        }

        check_seek(
            driver,
            &mut outcomes,
            &readings,
            "seek_after_nullable_i32_asc_whole_row",
            Reading::plan().order_by(|r| (r.offset, r.id)),
            2,
        );
        check_seek(
            driver,
            &mut outcomes,
            &readings,
            "seek_after_nullable_i32_desc_whole_row_explicit",
            Reading::plan().order_by(q!(|r| ((r.offset, SortDir::Desc), r.id))),
            2,
        );
        check_seek(
            driver,
            &mut outcomes,
            &seed,
            "seek_after_nullable_i64_asc_projected",
            Product::plan()
                .select(|p| (p.id, p.discount, p.tag.clone()))
                .order_by(|r| (r.1, r.0)),
            2,
        );
        check_seek(
            driver,
            &mut outcomes,
            &seed,
            "seek_after_nullable_string_desc_projected_explicit",
            Product::plan()
                .select(q!(|p| (p.id, p.discount, p.tag)))
                .order_by(q!(|r| ((r.2, SortDir::Desc), r.0))),
            2,
        );
    }

    // 33. CompositeAndLeftJoin: multi-column equijoin (`a.k1 == b.k1 && a.k2 == b.k2`) and
    //     `left_join` preserving unmatched left rows with `None` right columns.
    {
        use linqr::prelude::{Join, LeftJoin, On, ScopeExt};

        let comp_orders = vec![
            LedgerOrder {
                id: 1, tenant_id: 7, region: "NA".into(), customer: "GPU-1".into(),
                tier: Tier::Vip, tax_rate: dec("0.08"), credit: None,
            },
            LedgerOrder {
                id: 2, tenant_id: 7, region: "NA".into(), customer: "NIC-1".into(),
                tier: Tier::Standard, tax_rate: dec("0.08"), credit: Some(dec("5.00")),
            },
            LedgerOrder {
                id: 3, tenant_id: 9, region: "EU".into(), customer: "OTHER".into(),
                tier: Tier::Vip, tax_rate: dec("0.20"), credit: None,
            },
        ];
        let comp_lines = vec![
            LedgerLine {
                id: 10, order_id: 1, line_no: 1, sku: "GPU-1".into(),
                qty: dec("2"), unit_price: dec("199.95"), rebate: None,
            },
            LedgerLine {
                id: 11, order_id: 1, line_no: 2, sku: "NIC-1".into(),
                qty: dec("1"), unit_price: dec("50.10"), rebate: None,
            },
            LedgerLine {
                id: 12, order_id: 3, line_no: 1, sku: "GPU-1".into(),
                qty: dec("10"), unit_price: dec("199.95"), rebate: None,
            },
        ];

        // 1. Composite inner join (both unadorned and `q!`).
        {
            let q = TckTable::<LedgerOrder>::new()
                .join(TckTable::<LedgerLine>::new().on(|o, l| {
                    o.id == l.order_id && o.customer == l.sku
                }))
                .select(|o, l| (o.id, l.id, l.sku.clone()))
                .order_by(|r| r.0);
            let (src, plan) = q.into_parts();
            let (tpl, params, rels) = lower_join_to_physical(src.tree(), &plan, Fetch::All)
                .expect("valid composite inner join lowering");
            let mem: Vec<(u64, u64, String)> = (&comp_orders)
                .join(comp_lines.on(|o, l| o.id == l.order_id && o.customer == l.sku))
                .select(|o, l| (o.id, l.id, l.sku.clone()))
                .order_by(|r| r.0)
                .all()
                .expect("valid conformance fixture");
            assert_eq!(mem, vec![(1, 10, "GPU-1".to_owned())]);
            let mem_scalars: Vec<Vec<Scalar>> =
                mem.iter().map(Queryable::leaf_scalars).collect();
            check_multi_projected(
                driver,
                &mut outcomes,
                &comp_orders,
                &comp_lines,
                "composite_join_two_keys_unadorned",
                CapabilityTag::CompositeAndLeftJoin,
                &tpl,
                &params,
                rels.len(),
                OrderState::TotalOrder,
                Some(&mem_scalars),
            );
        }

        // 2. Composite `left_join` preserving unmatched left rows with `None` (unadorned and `q!`).
        {
            let q = TckTable::<LedgerOrder>::new()
                .left_join(TckTable::<LedgerLine>::new().on(|o, l| {
                    o.id == l.order_id && o.customer == l.sku
                }))
                .select(|o, l| (o.id, l.id, l.sku.clone()))
                .order_by(|r| r.0);
            let (src, plan) = q.into_parts();
            let (tpl, params, rels) = lower_join_to_physical(src.tree(), &plan, Fetch::All)
                .expect("valid composite left join lowering");
            let mem: Vec<(u64, Option<u64>, Option<String>)> = (&comp_orders)
                .left_join(comp_lines.on(|o, l| o.id == l.order_id && o.customer == l.sku))
                .select(|o, l| (o.id, l.id, l.sku.clone()))
                .order_by(|r| r.0)
                .all()
                .expect("valid conformance fixture");
            assert_eq!(
                mem,
                vec![
                    (1, Some(10), Some("GPU-1".to_owned())),
                    (2, None, None),
                    (3, None, None),
                ]
            );
            let mem_scalars: Vec<Vec<Scalar>> =
                mem.iter().map(Queryable::leaf_scalars).collect();
            check_multi_projected(
                driver,
                &mut outcomes,
                &comp_orders,
                &comp_lines,
                "composite_left_join_unmatched_none_unadorned",
                CapabilityTag::CompositeAndLeftJoin,
                &tpl,
                &params,
                rels.len(),
                OrderState::TotalOrder,
                Some(&mem_scalars),
            );
        }
        {
            let q = TckTable::<LedgerOrder>::new()
                .left_join(
                    TckTable::<LedgerLine>::new().on(q!(|o, l| o.id == l.order_id && o.customer == l.sku)),
                )
                .select(q!(|o, l| (o.id, l.id, l.sku)))
                .order_by(|r| r.0);
            let (src, plan) = q.into_parts();
            let (tpl, params, rels) = lower_join_to_physical(src.tree(), &plan, Fetch::All)
                .expect("valid composite left join explicit lowering");
            let mem: Vec<(u64, Option<u64>, Option<String>)> = (&comp_orders)
                .left_join(comp_lines.on(q!(|o, l| o.id == l.order_id && o.customer == l.sku)))
                .select(q!(|o, l| (o.id, l.id, l.sku)))
                .order_by(|r| r.0)
                .all()
                .expect("valid conformance fixture");
            let mem_scalars: Vec<Vec<Scalar>> =
                mem.iter().map(Queryable::leaf_scalars).collect();
            check_multi_projected(
                driver,
                &mut outcomes,
                &comp_orders,
                &comp_lines,
                "composite_left_join_unmatched_none_explicit",
                CapabilityTag::CompositeAndLeftJoin,
                &tpl,
                &params,
                rels.len(),
                OrderState::TotalOrder,
                Some(&mem_scalars),
            );
        }

        // 3. Scoped `left_join` with filtered right input (`line_no >= 2` drops line 10, leaving order 1 unmatched).
        {
            let scoped_orders =
                TckTable::<LedgerOrder>::scoped(LedgerOrder::plan().query(|o| o.tenant_id == 7));
            let q = scoped_orders
                .left_join(
                    TckTable::<LedgerLine>::new().query(|l| l.line_no >= 2).on(|o, l| o.id == l.order_id && o.customer == l.sku),
                )
                .select(|o, l| (o.id, l.id))
                .order_by(|r| r.0);
            let (src, plan) = q.into_parts();
            let (tpl, params, rels) = lower_join_to_physical(src.tree(), &plan, Fetch::All)
                .expect("valid scoped filtered left join lowering");
            let mem_orders = (&comp_orders).scoped(|o| o.tenant_id == 7);
            let mem: Vec<(u64, Option<u64>)> = mem_orders
                .left_join(
                    (&comp_lines).query(|l| l.line_no >= 2).on(|o, l| o.id == l.order_id && o.customer == l.sku),
                )
                .select(|o, l| (o.id, l.id))
                .order_by(|r| r.0)
                .all()
                .expect("valid conformance fixture");
            assert_eq!(mem, vec![(1, None), (2, None)]);
            let mem_scalars: Vec<Vec<Scalar>> =
                mem.iter().map(Queryable::leaf_scalars).collect();
            check_multi_projected(
                driver,
                &mut outcomes,
                &comp_orders,
                &comp_lines,
                "composite_left_join_scoped_and_filtered_right",
                CapabilityTag::CompositeAndLeftJoin,
                &tpl,
                &params,
                rels.len(),
                OrderState::TotalOrder,
                Some(&mem_scalars),
            );
        }
    }

    // 32. VectorDistance: fixed-dimension `Vector<3>` storage, equality, exact `l2_distance`,
    //     `cosine_distance`, `inner_product`, optional vectors, zero-norm refusal, and pre-filtering.
    {
        let docs = vec![
            EmbeddingDoc {
                id: 1,
                tenant_id: 7,
                embedding: Vector::new([1.0, 0.0, 0.0]),
                backup: Some(Vector::new([0.0, 1.0, 0.0])),
            },
            EmbeddingDoc {
                id: 2,
                tenant_id: 7,
                embedding: Vector::new([0.0, 1.0, 0.0]),
                backup: None,
            },
            EmbeddingDoc {
                id: 3,
                tenant_id: 7,
                embedding: Vector::new([3.0, 4.0, 0.0]),
                backup: Some(Vector::new([1.0, 0.0, 0.0])),
            },
            EmbeddingDoc {
                id: 4,
                tenant_id: 9,
                embedding: Vector::new([0.0, 0.0, 0.0]),
                backup: None,
            },
        ];
        let target = Vector::new([1.0, 0.0, 0.0]);

        check_rows(
            driver,
            &mut outcomes,
            &docs,
            "vector_round_trip_and_equality",
            CapabilityTag::VectorDistance,
            EmbeddingDoc::plan()
                .query(|d| d.embedding == target)
                .order_by(|d| d.id),
        );
        check_rows(
            driver,
            &mut outcomes,
            &docs,
            "vector_equality_explicit_frontend",
            CapabilityTag::VectorDistance,
            EmbeddingDoc::plan()
                .query(q!(|d| d.embedding == target))
                .order_by(|d| d.id),
        );

        let l2_closure = EmbeddingDoc::plan()
            .query(|d| d.tenant_id == 7)
            .order_by(|d| d.embedding.l2_distance(&target))
            .take(2)
            .select(|d| (d.id, d.embedding.l2_distance(&target)));
        check_projected(
            driver,
            &mut outcomes,
            &docs,
            "vector_l2_prefiltered_top_k",
            CapabilityTag::VectorDistance,
            &l2_closure,
            OrderState::TotalOrder,
        );
        let l2_q = EmbeddingDoc::plan()
            .query(q!(|d| d.tenant_id == 7))
            .order_by(q!(|d| d.embedding.l2_distance(&target)))
            .take(2)
            .select(q!(|d| (d.id, d.embedding.l2_distance(&target))));
        check_projected(
            driver,
            &mut outcomes,
            &docs,
            "vector_l2_prefiltered_top_k_explicit",
            CapabilityTag::VectorDistance,
            &l2_q,
            OrderState::TotalOrder,
        );

        let cosine_prefiltered = EmbeddingDoc::plan()
            .query(|d| d.tenant_id == 7)
            .order_by(|d| d.embedding.cosine_distance(&target))
            .select(|d| (d.id, d.embedding.cosine_distance(&target)));
        check_projected(
            driver,
            &mut outcomes,
            &docs,
            "vector_cosine_prefiltered_skips_zero_norm",
            CapabilityTag::VectorDistance,
            &cosine_prefiltered,
            OrderState::TotalOrder,
        );

        let inner_desc = EmbeddingDoc::plan()
            .query(|d| d.tenant_id == 7)
            .order_by(|d| d.embedding.inner_product(&target).desc())
            .select(|d| (d.id, d.embedding.inner_product(&target)));
        check_projected(
            driver,
            &mut outcomes,
            &docs,
            "vector_inner_product_desc",
            CapabilityTag::VectorDistance,
            &inner_desc,
            OrderState::TotalOrder,
        );

        let opt_l2 = EmbeddingDoc::plan()
            .query(|d| d.tenant_id == 7)
            .order_by(|d| d.id)
            .select(|d| (d.id, d.backup.l2_distance(&target)));
        check_projected(
            driver,
            &mut outcomes,
            &docs,
            "vector_optional_l2_distance",
            CapabilityTag::VectorDistance,
            &opt_l2,
            OrderState::TotalOrder,
        );

        let zero_norm = EmbeddingDoc::plan()
            .select(|d| d.embedding.cosine_distance(&target));
        check_projected_error(
            driver,
            &mut outcomes,
            &docs,
            "vector_cosine_zero_norm_refusal",
            CapabilityTag::VectorDistance,
            &zero_norm,
            EvalError::NonFiniteFloat,
        );
    }

    // Compute the verified capability matrix and check the mandatory baseline.
    let mut cap_states: BTreeMap<CapabilityTag, bool> = BTreeMap::new();
    for o in outcomes.iter() {
        match o {
            TckOutcome::Verified(c) => {
                cap_states.entry(*c).or_insert(true);
            }
            TckOutcome::Unsupported(c) | TckOutcome::Failed { capability: c, .. } => {
                cap_states.insert(*c, false);
            }
        }
    }

    let verified_capabilities: BTreeSet<CapabilityTag> = cap_states
        .into_iter()
        .filter_map(|(k, ok)| if ok { Some(k) } else { None })
        .collect();

    let missing_mandatory: Vec<CapabilityTag> = MANDATORY_BASELINE_CAPABILITIES
        .iter()
        .copied()
        .filter(|req| !verified_capabilities.contains(req))
        .collect();

    TckReport {
        driver_name: driver.name(),
        outcomes,
        verified_capabilities,
        missing_mandatory,
    }
}

