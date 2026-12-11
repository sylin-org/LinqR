//! The `linqr` conformance kit: a suite any provider runs to show it implements the semantic
//! contract, plus mutant drivers that show the suite can fail.
//!
//! The suite enforces:
//!   1. Three-outcome classification: `Verified`, `Unsupported`, `Failed`.
//!   2. Mandatory baseline capabilities, so a driver that rejects everything does not pass.
//!   3. `OrderState`-aware comparison: exact sequence equality for `TotalOrder`,
//!      bag/multiset equality for `UnorderedBag` / `PartialOrder`.
//!   4. Deliberately broken mutant drivers (`RejectAllDriver`, `FilterDroppingDriver`,
//!      `SortReversingDriver`, `OffsetIgnoringDriver`, `LexicalEnumSortDriver`, and others)
//!      that must fail the suite.
//!
//! The kit is generic over the entity and over the driver a mutant wraps, so the
//! same cases and the same sabotage run against the relational and the document provider.

pub use linqr_fixture as fixture;

use fixture::{Event, Measurement, Priority, Product, Reading, Tier, WorkItem, WorkMeta};
use linqr_storage::*;
use linqr::q;
use linqr::{Date, Timestamp, Uuid};
use std::collections::{BTreeMap, BTreeSet};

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
    MultiBlockStageBarrier,
    WindowedCount,
    WindowedExists,
    BoundedCount,
    Utf8ByteLen,
    UnicodeCharCount,
    NulInText,
    /// Sorting by an enum follows its declaration order (Rust `Ord`), not its stored name.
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
}

impl CapabilityTag {
    pub const ALL: &'static [CapabilityTag] = &[
        CapabilityTag::BasicFilter,
        CapabilityTag::InSet,
        CapabilityTag::NullableTwoValuedEq,
        CapabilityTag::TotalOrderSort,
        CapabilityTag::WindowTakeOffset,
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
pub trait TckEntity: Queryable + std::fmt::Debug {}
impl<T: Queryable + std::fmt::Debug> TckEntity for T {}

fn column_values<T: Queryable>(rows: &[T]) -> Vec<Vec<Scalar>> {
    rows.iter().map(Queryable::leaf_scalars).collect()
}

/// Abstract driver under test by `linqr-conformance`.
pub trait ConformanceTarget {
    const NAME: &'static str;
    fn execute_rows<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<T>, StorageError>;
    fn execute_count<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<usize, StorageError>;
    fn execute_exists<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<bool, StorageError>;
    fn execute_aggregate<T: TckEntity>(&self, _: &[T], _: &PhysicalTemplate, _: &[Scalar]) -> Result<Vec<Scalar>, StorageError> {
        Err(StorageError::unsupported("whole-query aggregate"))
    }
    fn execute_projected<T: TckEntity>(&self, _: &[T], _: &PhysicalTemplate, _: &[Scalar]) -> Result<Vec<Vec<Scalar>>, StorageError> {
        Err(StorageError::unsupported("projected or grouped rows"))
    }
}

// --- Mutant 1: `RejectAllDriver` rejects everything (exercises the mandatory baseline) ---
#[derive(Clone)]
pub struct RejectAllDriver;

impl ConformanceTarget for RejectAllDriver {
    const NAME: &'static str = "Mutant::RejectAllDriver";

    fn execute_rows<T: TckEntity>(&self, _: &[T], _: &PhysicalTemplate, _: &[Scalar]) -> Result<Vec<T>, StorageError> {
        Err(StorageError::unsupported("this mutant refuses everything"))
    }
    fn execute_count<T: TckEntity>(&self, _: &[T], _: &PhysicalTemplate, _: &[Scalar]) -> Result<usize, StorageError> {
        Err(StorageError::unsupported("this mutant refuses everything"))
    }
    fn execute_exists<T: TckEntity>(&self, _: &[T], _: &PhysicalTemplate, _: &[Scalar]) -> Result<bool, StorageError> {
        Err(StorageError::unsupported("this mutant refuses everything"))
    }
}

/// A mutant: a real driver handed a sabotaged copy of the template.
macro_rules! mutant {
    ($(#[$doc:meta])* $name:ident, $label:literal, $sabotage:expr) => {
        $(#[$doc])*
        #[derive(Clone)]
        pub struct $name<D>(pub D);

        impl<D: ConformanceTarget> ConformanceTarget for $name<D> {
            const NAME: &'static str = $label;

            fn execute_rows<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<T>, StorageError> {
                let sabotage: fn(&PhysicalTemplate) -> PhysicalTemplate = $sabotage;
                self.0.execute_rows(seed, &sabotage(tpl), params)
            }
            fn execute_aggregate<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<Scalar>, StorageError> {
                let sabotage: fn(&PhysicalTemplate) -> PhysicalTemplate = $sabotage;
                self.0.execute_aggregate(seed, &sabotage(tpl), params)
            }
            fn execute_projected<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<Vec<Scalar>>, StorageError> {
                let sabotage: fn(&PhysicalTemplate) -> PhysicalTemplate = $sabotage;
                self.0.execute_projected(seed, &sabotage(tpl), params)
            }
            fn execute_count<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<usize, StorageError> {
                let sabotage: fn(&PhysicalTemplate) -> PhysicalTemplate = $sabotage;
                self.0.execute_count(seed, &sabotage(tpl), params)
            }
            fn execute_exists<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<bool, StorageError> {
                let sabotage: fn(&PhysicalTemplate) -> PhysicalTemplate = $sabotage;
                self.0.execute_exists(seed, &sabotage(tpl), params)
            }
        }
    };
}

mutant!(
    /// Mutant 2: silently ignores every filter (both pre-group and post-group).
    FilterDroppingDriver, "Mutant::FilterDroppingDriver", |tpl| {
        let mut t = tpl.clone();
        for seg in &mut t.groups {
            for b in &mut seg.blocks {
                b.filter = None;
            }
        }
        for b in &mut t.blocks {
            b.filter = None;
        }
        t
    }
);

mutant!(
    /// Silently ignores post-group (`HAVING`) filters while preserving pre-group `WHERE` filters.
    HavingDroppingDriver, "Mutant::HavingDroppingDriver", |tpl| {
        let mut t = tpl.clone();
        if !t.groups.is_empty() {
            for b in &mut t.blocks {
                b.filter = None;
            }
        }
        t
    }
);

mutant!(
    /// Ignores membership predicates over ordinary columns.
    MembershipIgnoringDriver, "Mutant::MembershipIgnoringDriver", |tpl| {
        let mut t = tpl.clone();
        for node in &mut t.nodes {
            if let ExprNode::InSet(field, _) = node.op {
                // Keep the concolic enum subset tests used by other capabilities intact.
                if t.schema.col(field).variants.is_none() {
                    node.op = ExprNode::ConstBool(true);
                }
            }
        }
        t
    }
);

mutant!(
    /// Mutant 3: flips `Asc` <-> `Desc`.
    SortReversingDriver, "Mutant::SortReversingDriver", |tpl| {
        let mut t = tpl.clone();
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
        t
    }
);

mutant!(
    /// Mutant 4: honors `Take` while silently dropping the `skip` of an `Offset`.
    OffsetIgnoringDriver, "Mutant::OffsetIgnoringDriver", |tpl| {
        let mut t = tpl.clone();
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
        t
    }
);

mutant!(
    /// Drops windows before the final block of a count.
    EarlierCountWindowDroppingDriver, "Mutant::EarlierCountWindowDroppingDriver", |tpl| {
        let mut t = tpl.clone();
        if matches!(t.demand, TerminalDemand::Count) {
            if let Some((_, preceding)) = t.blocks.split_last_mut() {
                for block in preceding {
                    block.window = PhysicalWindow::Unbounded;
                }
            }
        }
        t
    }
);

mutant!(
    /// Mutant 5: orders enums by their stored name. It hands the wrapped driver a
    /// schema whose variant tables are sorted alphabetically, which is exactly what a provider
    /// does when it sorts the text column (or the JSON string) directly.
    LexicalEnumSortDriver, "Mutant::LexicalEnumSortDriver", |tpl| {
        // Node types carry the variant tables drivers rank by; sorting them by name is what a
        // provider does when it orders the stored text directly.
        let mut t = tpl.clone();
        for node in &mut t.nodes {
            if let ValueKind::Enum(meta) = node.ty.kind {
                let mut sorted = meta.variants.to_vec();
                sorted.sort_unstable();
                node.ty.kind = ValueKind::Enum(EnumMeta { variants: Box::leak(sorted.into_boxed_slice()) }); // test-only driver
            }
        }
        t
    }
);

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

fn key_ids<T: TckEntity>(rows: &[T]) -> Vec<Scalar> {
    match T::KEY {
        Some(k) => rows.iter().map(|r| r.field_scalar(k)).collect(),
        None => Vec::new(),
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
    let (tpl, params) = lower_to_physical(None, &plan, TerminalDemand::Rows(ProjectionShape::AllEntityColumns));
    outcomes.push(match driver.execute_rows(seed, &tpl, &params) {
        Ok(actual) if rows_match_by_order_state(&column_values(&expected), &column_values(&actual), order_state) => TckOutcome::Verified(cap),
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
    let (template, params) = lower_bounded_count(scope, plan, bound);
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

    let selection = WorkItem::plan().query(|w| !w.done).order_by(|w| w.id).skip(1).select(|w| w.points);
    let (tpl, params) = lower_to_physical(
        None,
        &selection,
        TerminalDemand::Aggregate(vec![AggregateOp::Sum {
            expr: selection.projections()[0],
            total: ValueKind::I64,
        }]),
    );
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
    let selection = WorkItem::plan().order_by(|w| w.id).select(|w| w.points);
    let demand = TerminalDemand::Aggregate(vec![AggregateOp::Sum {
        expr: selection.projections()[0],
        total: ValueKind::I64,
    }]);
    let (tpl, params) = lower_to_physical(None, &selection, demand);
    outcomes.push(match driver.execute_aggregate(&extremes, &tpl, &params) {
        Err(StorageError::Eval(EvalError::ArithmeticOverflow)) => {
            TckOutcome::Verified(CapabilityTag::CheckedSum)
        }
        Err(e) if e.is_refusal() => TckOutcome::Unsupported(CapabilityTag::CheckedSum),
        other => TckOutcome::Failed {
            case_name: "sum_overflow_before_cancellation",
            capability: CapabilityTag::CheckedSum,
            reason: format!("expected checked overflow before the final subtraction, got {other:?}"),
        },
    });

    let selection = WorkItem::plan()
        .query(|w| !w.done)
        .order_by(|w| w.id)
        .skip(1)
        .take(2)
        .select(|w| w.points);
    let demand = TerminalDemand::Aggregate(vec![
        AggregateOp::Count,
        AggregateOp::Sum {
            expr: selection.projections()[0],
            total: ValueKind::I64,
        },
    ]);
    let (tpl, params) = lower_to_physical(None, &selection, demand);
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

    // WholeQueryExtremesAndAvg: `min`, `max` (including declaration-order enums & empty/null populations),
    // `avg`, and multi-measure `summarize`.
    {
        let check_agg = |outcomes: &mut Vec<TckOutcome>,
                         case_name: &'static str,
                         data: &[WorkItem],
                         plan: &LogicalPlan<WorkItem>,
                         ops: Vec<AggregateOp>| {
            let expected =
                eval_unfused_aggregate(None, plan, &ops, data).expect("reference aggregate succeeded");
            let (tpl, params) = lower_to_physical(None, plan, TerminalDemand::Aggregate(ops));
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

        // 1. Multi-measure filtered extremes & exact power-of-two average (`5 + 8 + 3 + 2 = 18`, count 4, avg 4.5),
        //    plus declaration-order enum `Min`/`Max` (`Low` and `Critical`; lexical order would yield `Critical` and `Medium`).
        let open_proj = WorkItem::plan()
            .query(|w| !w.done)
            .select(|w| (w.points, w.meta.priority, w.meta.reviewer));
        let p_pts = open_proj.projections()[0];
        let p_pri = open_proj.projections()[1];
        let p_rev = open_proj.projections()[2];
        check_agg(
            &mut outcomes,
            "whole_query_open_extremes_enum_and_avg",
            &work,
            &open_proj,
            vec![
                AggregateOp::Count,
                AggregateOp::Min { expr: p_pts },
                AggregateOp::Max { expr: p_pts },
                AggregateOp::Avg { expr: p_pts },
                AggregateOp::Min { expr: p_pri },
                AggregateOp::Max { expr: p_pri },
                AggregateOp::Min { expr: p_rev },
                AggregateOp::Max { expr: p_rev },
            ],
        );

        // 2. Empty population (`count = 0`, `min/max/avg = Null`).
        let empty_proj = WorkItem::plan()
            .query(|w| w.id > 9_999)
            .select(|w| (w.points, w.meta.priority));
        check_agg(
            &mut outcomes,
            "whole_query_empty_extremes_and_avg",
            &work,
            &empty_proj,
            vec![
                AggregateOp::Count,
                AggregateOp::Min { expr: empty_proj.projections()[0] },
                AggregateOp::Max { expr: empty_proj.projections()[0] },
                AggregateOp::Avg { expr: empty_proj.projections()[0] },
                AggregateOp::Min { expr: empty_proj.projections()[1] },
            ],
        );

        // 3. Non-empty population where the nullable measure is all-null (`count = 3`, `min/max = Null`).
        let all_null_rev = WorkItem::plan()
            .query(|w| w.meta.reviewer.is_none())
            .select(|w| w.meta.reviewer);
        check_agg(
            &mut outcomes,
            "whole_query_all_null_measure_extremes",
            &work,
            &all_null_rev,
            vec![
                AggregateOp::Count,
                AggregateOp::Min { expr: all_null_rev.projections()[0] },
                AggregateOp::Max { expr: all_null_rev.projections()[0] },
            ],
        );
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
                TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
            );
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

        // 3. Checked per-group integer overflow before cancellation (`[i64::MAX, 1, -1]` in ascending `id` order).
        let mut group_extremes = work[..3].to_vec();
        for (row, points) in group_extremes.iter_mut().zip([i64::MAX, 1, -1]) {
            row.done = false;
            row.points = points;
        }
        let overflow_group = WorkItem::plan()
            .order_by(|w| w.id)
            .group_by(|w| w.done)
            .select(|g| (g.key, g.sum(|w| w.points)));
        assert_eq!(
            eval_unfused_projected(None, &overflow_group, &group_extremes),
            Err(EvalError::ArithmeticOverflow),
        );
        let (ov_tpl, ov_params) = lower_to_physical(
            None,
            &overflow_group,
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        );
        assert_eq!(
            eval_fused_projected(&ov_tpl, &ov_params, &group_extremes),
            Err(EvalError::ArithmeticOverflow),
        );
        outcomes.push(match driver.execute_projected(&group_extremes, &ov_tpl, &ov_params) {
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
        let (cnt_tpl, cnt_params) = lower_to_physical(None, &by_composite, TerminalDemand::Count);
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
        let (tpl, params) = lower_to_physical(None, &plan, TerminalDemand::Count);
        match driver.execute_count(&seed, &tpl, &params) {
            Ok(actual_cnt) if actual_cnt == expected_cnt => {
                outcomes.push(TckOutcome::Verified(CapabilityTag::WindowedCount));
            }
            Ok(actual_cnt) => outcomes.push(TckOutcome::Failed {
                case_name: "windowed_count_respects_skip_take",
                capability: CapabilityTag::WindowedCount,
                reason: format!("expected count {expected_cnt}, got {actual_cnt}"),
            }),
            Err(StorageError::Unsupported(_)) => {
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
        let (tpl, params) = lower_to_physical(None, &plan, TerminalDemand::Exists);
        match driver.execute_exists(&seed, &tpl, &params) {
            Ok(actual) if actual == expected_exists => {
                outcomes.push(TckOutcome::Verified(CapabilityTag::WindowedExists));
            }
            Ok(actual) => outcomes.push(TckOutcome::Failed {
                case_name: "windowed_exists_respects_offset",
                capability: CapabilityTag::WindowedExists,
                reason: format!("expected exists={expected_exists}, got {actual}"),
            }),
            Err(StorageError::Unsupported(_)) => {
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

    // 10. NulInText (`"a\0b"` must either match length 3 or return an honest refusal, never 1)
    {
        let mut nul_seed = seed.clone();
        nul_seed[0].name = "a\0b".to_owned();
        let plan = Product::plan().query(|p| p.name.chars().count() == 3usize);
        let expected = eval_unfused_rows(None, &plan, &nul_seed).unwrap();
        let (tpl, params) = lower_to_physical(
            None,
            &plan,
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        );
        match driver.execute_rows(&nul_seed, &tpl, &params) {
            Ok(actual) => {
                if rows_match_by_order_state(&column_values(&expected), &column_values(&actual), OrderState::UnorderedBag) {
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
            let (tpl, params) = lower_to_physical(None, &plan, TerminalDemand::Rows(ProjectionShape::AllEntityColumns));
            match driver.execute_rows(seed, &tpl, &params) {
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
        driver_name: D::NAME,
        outcomes,
        verified_capabilities,
        missing_mandatory,
    }
}

// ============================================================================
// Certification: the suite, plus proof that the suite can fail for this driver
// ============================================================================

/// Runs the suite on `driver`, then on every mutant wrapped around it.
///
/// `Ok(report)` means the driver is compliant and each mutant was caught on every capability it
/// sabotages that the honest driver verified. A driver passes nothing by refusing everything
/// (mandatory baseline) and the suite is shown able to fail against this very driver (mutants).
pub fn certify<D: ConformanceTarget + Clone>(driver: &D) -> Result<TckReport, String> {
    use CapabilityTag::*;

    let report = run_conformance_suite(driver);
    if !report.is_compliant() {
        return Err(format!(
            "{} is not compliant: missing mandatory {:?}, outcomes {:#?}",
            report.driver_name, report.missing_mandatory, report.outcomes
        ));
    }

    let caught = |mutant: TckReport, sabotaged: &[CapabilityTag], exact: bool| -> Result<(), String> {
        let expected: Vec<_> = sabotaged.iter().copied().filter(|c| report.verified_capabilities.contains(c)).collect();
        if let Some(missed) = expected.iter().find(|c| !mutant.failed(**c)) {
            return Err(format!("{} around {} was not caught on {missed:?}", mutant.driver_name, report.driver_name));
        }
        let failed: BTreeSet<_> = CapabilityTag::ALL.iter().copied().filter(|c| mutant.failed(*c)).collect();
        if exact && failed != expected.iter().copied().collect() {
            return Err(format!("{} around {} failed {failed:?}, expected exactly {expected:?}", mutant.driver_name, report.driver_name));
        }
        Ok(())
    };
    caught(
        run_conformance_suite(&FilterDroppingDriver(driver.clone())),
        &[
            BasicFilter,
            NullableTwoValuedEq,
            NestedValuePath,
            IntegerWidths,
            CharColumn,
            BytesEquality,
            FloatOrder,
            TimestampOrder,
            DateOrder,
            UuidColumn,
            CheckedSum,
            WholeQueryExtremesAndAvg,
            GroupByAggregate,
        ],
        false,
    )?;
    caught(run_conformance_suite(&HavingDroppingDriver(driver.clone())), &[GroupByAggregate], true)?;
    caught(run_conformance_suite(&MembershipIgnoringDriver(driver.clone())), &[InSet], true)?;
    caught(
        run_conformance_suite(&SortReversingDriver(driver.clone())),
        &[
            TotalOrderSort,
            EnumDeclarationOrderSort,
            IntegerWidths,
            CharColumn,
            BytesOrder,
            FloatOrder,
            TimestampOrder,
            SubMillisecondTimestamps,
            DateOrder,
            UuidColumn,
            CheckedSum,
            GroupByAggregate,
        ],
        false,
    )?;
    caught(
        run_conformance_suite(&OffsetIgnoringDriver(driver.clone())),
        &[
            WindowTakeOffset,
            WindowedCount,
            WindowedExists,
            CheckedSum,
            CountAndCheckedSum,
            GroupByAggregate,
        ],
        false,
    )?;
    caught(run_conformance_suite(&EarlierCountWindowDroppingDriver(driver.clone())), &[BoundedCount], false)?;
    // Ordering enums by stored name breaks enum-order sort/comparison/extremes and nothing else.
    caught(
        run_conformance_suite(&LexicalEnumSortDriver(driver.clone())),
        &[
            EnumDeclarationOrderSort,
            EnumOrderedComparison,
            WholeQueryExtremesAndAvg,
            GroupByAggregate,
        ],
        true,
    )?;
    Ok(report)
}
