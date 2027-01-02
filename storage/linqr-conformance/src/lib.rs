//! Check that a database adapter preserves LinqR query semantics.
//!
//! [`certify`] runs capability cases against a driver and checks that the suite
//! detects deliberate faults. The same cases work across relational and document
//! adapters.
//!
//! - Each capability yields `Verified`, `Unsupported` or `Failed`. The mandatory
//!   baseline rules out a driver that refuses every query.
//! - `TotalOrder` requires an exact sequence. When partial sort keys are available,
//!   [`rows_match_partial_order`] allows permutations only inside a tie.
//! - Mutant drivers refuse all requests or change a specific behavior of the
//!   driver under test. A passing suite must detect the corresponding fault.

pub use linqr_fixture as fixture;

use fixture::{
    EmbeddingDoc, Event, LedgerLine, LedgerOrder, Measurement, Priority, Product, Reading,
    TaggedRecord, Tier, WorkItem, WorkMeta,
};
use linqr::{Date, Decimal, LinqSource, Timestamp, Uuid, Vector};
use linqr::{Under, q};
use linqr_store::*;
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
        let events = Mutex::new(Vec::new());
        let observe = || linqr::Monitor::new()
            .on_start(|_| events.lock().unwrap().push(("start", 0)))
            .on_cancel(|p| events.lock().unwrap().push(("cancel", p.yielded)))
            .on_error(|_, p| events.lock().unwrap().push(("fail", p.yielded)))
            .on_finish(|r| events.lock().unwrap().push(("finish", r.progress.yielded)));
        drop(plan.on(&source).observe(observe()).stream());
        if !events.lock().unwrap().is_empty() {
            return Err(StorageError::engine("unopened traversal reported progress"));
        }
        {
            let mut abandoned = plan.on(&source).observe(observe()).stream();
            if abandoned.next()$(.$wait)?.map_err(StorageError::engine)?.as_ref() != expected.first() {
                return Err(StorageError::engine("cursor first item disagrees with all()"));
            }
        }
        if *events.lock().unwrap() != [("start", 0), ("cancel", 1)] {
            return Err(StorageError::engine("dropped cursor reported incorrect delivery"));
        }
        for exact in [false, true] {
            events.lock().unwrap().clear();
            let query = plan.on(&source).observe(observe());
            let mut rows = if exact { query.with_total().stream() } else { query.stream() };
            let mut actual = rows.pull(2)$(.$wait)?.map_err(StorageError::engine)?.unwrap_or_default();
            if actual.len() != 2 || rows.position() != 2 {
                return Err(StorageError::engine("partial traversal reported incorrect delivery"));
            }
            while let Some(row) = rows.next()$(.$wait)?.map_err(StorageError::engine)? {
                actual.push(row);
            }
            if actual != expected || rows.next()$(.$wait)?.map_err(StorageError::engine)?.is_some() {
                return Err(StorageError::engine("cursor items or order disagree with all() after drop"));
            }
            if (exact || rows.total().is_some()) && rows.total() != Some(expected.len() as u64) {
                return Err(StorageError::engine("cursor total disagrees with the output window"));
            }
            drop(rows);
            if *events.lock().unwrap() != [("start", 0), ("finish", 3)] {
                return Err(StorageError::engine("exhausted cursor reported incorrect delivery"));
            }
        }
        let private = Product::rule(|p| p.tenant_id == PRIVATE_TENANT);
        let scoped = (&source).under(&private);
        let report = (scoped.query(|p| p.available).explain()$(.$wait)?)?;
        Ok(Some(report))
    }};
}

const PRIVATE_TENANT: u64 = 812_375_409;

mod local;
mod seeds;
mod suites;
mod sync_fixture;
use seeds::*;
pub use sync_fixture::{SplitStoreFixture, StoreFixture, certify_local};
mod async_fixture;
pub use async_fixture::{AsyncStoreFixture, certify_async, certify_local_async};

#[cfg(feature = "proptest")]
mod arbitrary;
#[cfg(feature = "proptest")]
pub use arbitrary::{GeneratedRow, arbitrary_row};

macro_rules! capabilities {
    ($( $(#[$doc:meta])* $tag:ident, )+) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[non_exhaustive]
        pub enum CapabilityTag {
            $( $(#[$doc])* $tag, )+
        }

        impl CapabilityTag {
            pub const ALL: &'static [Self] = &[$(Self::$tag),+];
        }
    };
}

capabilities! {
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
    /// Whole-query `min`, `max` (including declaration-order enums), `avg`, and multi-measure `aggregate`.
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
    /// Consecutive keyset pages ordered by a measure and a complete nullable composite group key.
    GroupedSeek,
    /// Multi-column equijoin (`a.k1 == b.k1 && a.k2 == b.k2`) and `left_join` preserving unmatched left rows with `None` right columns.
    CompositeAndLeftJoin,
    /// Fixed-dimension `Vector<N>` storage, equality, and exact `l2_distance`, `cosine_distance`, and `inner_product` with pre-filtering.
    VectorDistance,
    /// Per-group top-K / partition-order-slice windows (`group_by(..).top(..)`, `.bottom(..)`, `.order_by(..).skip(..).take(..)`).
    GroupWindow,
    /// Homogeneous array columns (`Vec<T>` and `Option<Vec<T>>`) with equality, `.contains`, `.len`, `.is_empty`, `.any`, and `.all`.
    ArrayColumn,
    /// Non-equijoin inner and left outer joins (`on` predicates with inequalities, ranges, or mixed
    /// equijoin + residual predicates evaluated before `LEFT JOIN` null-padding).
    NonEquiOuterJoin,
    /// Signed microsecond [`Duration`] columns, ordering, checked `Duration` and
    /// `Timestamp` arithmetic, aggregates, and `Vec<Duration>`.
    DurationColumn,
    /// Row-preserving analytic window functions (`.window()` / `.window_by(..)` with `row_number`,
    /// `rank`, `dense_rank`, `lag`, `lead`, and running or row-framed aggregates).
    AnalyticWindow,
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
    /// Candidate allowance used for the capability suite. Native runs have no allowance.
    pub local_budget: Option<usize>,
    pub outcomes: Vec<TckOutcome>,
    pub verified_capabilities: BTreeSet<CapabilityTag>,
    pub missing_mandatory: Vec<CapabilityTag>,
}

// A refusal in any case defeats verification, regardless of case order.
// An absent tag has no evidence and must never count as a refusal.
fn capability_states(outcomes: &[TckOutcome]) -> BTreeMap<CapabilityTag, bool> {
    let mut cap_states: BTreeMap<CapabilityTag, bool> = BTreeMap::new();
    for o in outcomes {
        match o {
            TckOutcome::Verified(c) => {
                cap_states.entry(*c).or_insert(true);
            }
            TckOutcome::Unsupported(c) | TckOutcome::Failed { capability: c, .. } => {
                cap_states.insert(*c, false);
            }
        }
    }

    cap_states
}

impl TckReport {
    pub fn is_compliant(&self) -> bool {
        let has_failures = self
            .outcomes
            .iter()
            .any(|o| matches!(o, TckOutcome::Failed { .. }));
        let states = capability_states(&self.outcomes);
        !has_failures
            && self.missing_mandatory.is_empty()
            && MANDATORY_BASELINE_CAPABILITIES
                .iter()
                .all(|tag| self.verified_capabilities.contains(tag))
            && CapabilityTag::ALL
                .iter()
                .all(|tag| states.get(tag) == Some(&self.verified_capabilities.contains(tag)))
    }
    pub fn failed(&self, cap: CapabilityTag) -> bool {
        self.outcomes
            .iter()
            .any(|o| matches!(o, TckOutcome::Failed { capability, .. } if *capability == cap))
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
    fn execute_rows<T: TckEntity>(
        &self,
        seed: &[T],
        plan: &Plan<T>,
    ) -> Result<Vec<T>, StorageError> {
        let (tpl, params) = lower_to_physical(None, plan, Fetch::All).unwrap();
        self.execute_template_rows(seed, &tpl, &params)
    }

    /// Executes deliberately altered physical inputs that cannot be represented by a plan.
    fn execute_template_rows<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<T>, StorageError> {
        decode_rows(self.execute_projected(seed, tpl, params)?)
    }
    fn execute_count<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<usize, StorageError>;
    fn execute_exists<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<bool, StorageError>;
    fn execute_aggregate<T: TckEntity>(
        &self,
        _: &[T],
        _: &PhysicalTemplate,
        _: &[Scalar],
    ) -> Result<Vec<Scalar>, StorageError> {
        Err(StorageError::unsupported("whole-query aggregate"))
    }
    fn execute_projected<T: TckEntity>(
        &self,
        _: &[T],
        _: &PhysicalTemplate,
        _: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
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

// --- Mutant 1: `RejectAllDriver` rejects everything (exercises the mandatory baseline) ---
#[derive(Clone)]
pub struct RejectAllDriver;

impl ConformanceTarget for RejectAllDriver {
    const NAME: &'static str = "Mutant::RejectAllDriver";

    fn execute_rows<T: TckEntity>(&self, _: &[T], _: &Plan<T>) -> Result<Vec<T>, StorageError> {
        Err(StorageError::unsupported("this mutant refuses everything"))
    }
    fn execute_count<T: TckEntity>(
        &self,
        _: &[T],
        _: &PhysicalTemplate,
        _: &[Scalar],
    ) -> Result<usize, StorageError> {
        Err(StorageError::unsupported("this mutant refuses everything"))
    }
    fn execute_exists<T: TckEntity>(
        &self,
        _: &[T],
        _: &PhysicalTemplate,
        _: &[Scalar],
    ) -> Result<bool, StorageError> {
        Err(StorageError::unsupported("this mutant refuses everything"))
    }
}

mod mutants;
mod source;
pub use mutants::*;
use source::*;

// ============================================================================
// Bag vs. sequence comparison and the suite runner
// ============================================================================

/// Check the same non-decreasing key sequence and the multiset of rows within each tie.
/// Use [`std::cmp::Reverse`] for descending keys.
pub fn rows_match_partial_order<T: Ord, K: Ord>(
    expected: &[T],
    actual: &[T],
    mut key: impl FnMut(&T) -> K,
) -> bool {
    if expected.len() != actual.len() {
        return false;
    }
    let mut start = 0;
    let mut previous = None;
    for (i, (want, got)) in expected.iter().zip(actual).enumerate() {
        let current = key(want);
        if current != key(got) {
            return false;
        }
        if let Some(prev) = &previous {
            if prev > &current {
                return false;
            }
            if prev != &current {
                if !rows_match_by_order_state(
                    &expected[start..i],
                    &actual[start..i],
                    OrderState::UnorderedBag,
                ) {
                    return false;
                }
                start = i;
            }
        }
        previous = Some(current);
    }
    rows_match_by_order_state(
        &expected[start..],
        &actual[start..],
        OrderState::UnorderedBag,
    )
}

/// Compare sequences or bags. Without a key, partial orders can only be checked as bags.
pub fn rows_match_by_order_state<T: Ord>(expected: &[T], actual: &[T], state: OrderState) -> bool {
    match state {
        OrderState::TotalOrder => expected == actual,
        OrderState::UnorderedBag | OrderState::PartialOrder => {
            if expected.len() != actual.len() {
                return false;
            }
            let mut multiset_a: BTreeMap<&T, usize> = BTreeMap::new();
            let mut multiset_b: BTreeMap<&T, usize> = BTreeMap::new();
            for r in expected {
                *multiset_a.entry(r).or_default() += 1;
            }
            for r in actual {
                *multiset_b.entry(r).or_default() += 1;
            }
            multiset_a == multiset_b
        }
    }
}

pub fn run_conformance_suite<D: ConformanceTarget>(driver: &D) -> TckReport {
    let seed = tck_seed_dataset();
    let work = tck_work_items();
    let mut outcomes: Vec<TckOutcome> = Vec::new();

    suites::aggregates(driver, &mut outcomes, &work);
    suites::baseline(driver, &mut outcomes, &seed, &work);
    let (readings, events) = suites::types(driver, &mut outcomes, &work, &seed);
    suites::distinct(driver, &mut outcomes, &seed);
    suites::decimal(driver, &mut outcomes);
    suites::joins(driver, &mut outcomes);
    suites::expressions(driver, &mut outcomes, &seed);
    suites::pagination(driver, &mut outcomes, &seed, &readings, &events);
    suites::left_join(driver, &mut outcomes);
    suites::vector(driver, &mut outcomes);
    suites::group_window(driver, &mut outcomes, &seed);
    suites::array(driver, &mut outcomes);
    suites::duration(driver, &mut outcomes);
    suites::analytic(driver, &mut outcomes, &seed);

    let verified_capabilities: BTreeSet<_> = capability_states(&outcomes)
        .into_iter()
        .filter_map(|(tag, ok)| ok.then_some(tag))
        .collect();

    let missing_mandatory: Vec<CapabilityTag> = MANDATORY_BASELINE_CAPABILITIES
        .iter()
        .copied()
        .filter(|req| !verified_capabilities.contains(req))
        .collect();

    TckReport {
        driver_name: driver.name(),
        local_budget: None,
        outcomes,
        verified_capabilities,
        missing_mandatory,
    }
}
