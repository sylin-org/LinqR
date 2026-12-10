//! `linqr-conformance` Technology Compatibility Kit (TCK) & Mutant Sabotage Suite.
//!
//! Enforces:
//!   1. Three-outcome classification: `Verified`, `Unsupported`, `Failed`.
//!   2. Mandatory Baseline Capabilities (defeats vacuous "reject-everything" drivers!).
//!   3. `OrderState`-aware comparison: exact sequence equality for `TotalOrder`,
//!      bag/multiset equality for `UnorderedBag` / `PartialOrder`.
//!   4. Deliberately broken mutant drivers (`RejectAllDriver`, `FilterDroppingDriver`,
//!      `SortReversingDriver`, `OffsetIgnoringDriver`, `EnumLexicalSortDriver`) that MUST fail the TCK.
//!
//! SPIKE CHANGE: the kit is generic over the entity and over the driver a mutant wraps, so the
//! same cases and the same sabotage run against the relational and the document provider.

use crate::fixture::{Priority, Product, Tier, WorkItem, WorkMeta};
use crate::ir::*;
use crate::sqlite::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CapabilityTag {
    BasicFilter,
    NullableTwoValuedEq,
    TotalOrderSort,
    WindowTakeOffset,
    MultiBlockStageBarrier,
    WindowedCount,
    WindowedExists,
    Utf8ByteLen,
    UnicodeCharCount,
    EmbeddedNulDomainGuard,
    /// Sorting by an enum follows its declaration order (Rust `Ord`), not its stored name.
    EnumDeclarationOrderSort,
    /// `<` / `>=` on an enum follows its declaration order.
    EnumOrderedComparison,
    /// Filtering and sorting on a field of a nested `1:1` value struct.
    NestedValuePath,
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

/// An entity the kit can seed any driver with: `serde` for document providers, `Ord` for bag comparison.
pub trait TckEntity: Queryable + serde::Serialize + serde::de::DeserializeOwned + Ord + std::fmt::Debug {}
impl<T: Queryable + serde::Serialize + serde::de::DeserializeOwned + Ord + std::fmt::Debug> TckEntity for T {}

/// Abstract driver under test by `linqr-conformance`.
pub trait ConformanceTarget {
    const NAME: &'static str;

    fn execute_rows<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<T>, DriverError>;
    fn execute_count<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<usize, DriverError>;
    fn execute_exists<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<bool, DriverError>;
}

// --- PRODUCTION TARGET: Live `SqliteConformanceDriver` ---
pub struct SqliteConformanceDriver;

impl ConformanceTarget for SqliteConformanceDriver {
    const NAME: &'static str = "SqliteDriver";

    fn execute_rows<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<T>, DriverError> {
        let store = SqliteStore::open_in_memory(seed)?;
        store.exec_artifact_rows(&SqliteCompiler::compile(tpl)?, params)
    }
    fn execute_count<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<usize, DriverError> {
        let store = SqliteStore::open_in_memory(seed)?;
        Ok(store.exec_artifact_scalar_u64(&SqliteCompiler::compile(tpl)?, params)? as usize)
    }
    fn execute_exists<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<bool, DriverError> {
        let store = SqliteStore::open_in_memory(seed)?;
        Ok(store.exec_artifact_scalar_u64(&SqliteCompiler::compile(tpl)?, params)? != 0)
    }
}

// --- MUTANT 1: Vacuous `RejectAllDriver` (Tests Anti-Vacuous Baseline Enforcement!) ---
pub struct RejectAllDriver;

impl ConformanceTarget for RejectAllDriver {
    const NAME: &'static str = "Mutant::RejectAllDriver";

    fn execute_rows<T: TckEntity>(&self, _: &[T], _: &PhysicalTemplate, _: &[Scalar]) -> Result<Vec<T>, DriverError> {
        Err(DriverError::Unsupported(Unsupported::Operator("All")))
    }
    fn execute_count<T: TckEntity>(&self, _: &[T], _: &PhysicalTemplate, _: &[Scalar]) -> Result<usize, DriverError> {
        Err(DriverError::Unsupported(Unsupported::Operator("All")))
    }
    fn execute_exists<T: TckEntity>(&self, _: &[T], _: &PhysicalTemplate, _: &[Scalar]) -> Result<bool, DriverError> {
        Err(DriverError::Unsupported(Unsupported::Operator("All")))
    }
}

/// A mutant: a real driver handed a sabotaged copy of the template.
macro_rules! mutant {
    ($(#[$doc:meta])* $name:ident, $label:literal, $sabotage:expr) => {
        $(#[$doc])*
        pub struct $name<D = SqliteConformanceDriver>(pub D);

        impl<D: ConformanceTarget> ConformanceTarget for $name<D> {
            const NAME: &'static str = $label;

            fn execute_rows<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<T>, DriverError> {
                let sabotage: fn(&PhysicalTemplate) -> PhysicalTemplate = $sabotage;
                self.0.execute_rows(seed, &sabotage(tpl), params)
            }
            fn execute_count<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<usize, DriverError> {
                let sabotage: fn(&PhysicalTemplate) -> PhysicalTemplate = $sabotage;
                self.0.execute_count(seed, &sabotage(tpl), params)
            }
            fn execute_exists<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<bool, DriverError> {
                let sabotage: fn(&PhysicalTemplate) -> PhysicalTemplate = $sabotage;
                self.0.execute_exists(seed, &sabotage(tpl), params)
            }
        }
    };
}

mutant!(
    /// MUTANT 2: silently ignores every filter.
    FilterDroppingDriver, "Mutant::FilterDroppingDriver", |tpl| {
        let mut t = tpl.clone();
        for b in &mut t.blocks {
            b.filter = None;
        }
        t
    }
);

mutant!(
    /// MUTANT 3: flips `Asc` <-> `Desc`.
    SortReversingDriver, "Mutant::SortReversingDriver", |tpl| {
        let mut t = tpl.clone();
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
    /// MUTANT 4: honors `Take` while silently dropping the `skip` of an `Offset`.
    OffsetIgnoringDriver, "Mutant::OffsetIgnoringDriver", |tpl| {
        let mut t = tpl.clone();
        for b in &mut t.blocks {
            if let PhysicalWindow::Offset { take, .. } = b.window {
                b.window = take.map_or(PhysicalWindow::Unbounded, PhysicalWindow::Take);
            }
        }
        t
    }
);

mutant!(
    /// MUTANT 5 (SPIKE ADDITION): orders enums by their stored NAME. It hands the wrapped driver a
    /// schema whose variant tables are sorted alphabetically, which is exactly what a provider
    /// does when it sorts the text column (or the JSON string) directly.
    EnumLexicalSortDriver, "Mutant::EnumLexicalSortDriver", |tpl| {
        let mut t = tpl.clone();
        let columns = tpl
            .schema
            .columns
            .iter()
            .map(|c| {
                let mut c = c.clone();
                if let Some(v) = c.variants {
                    let mut sorted = v.to_vec();
                    sorted.sort_unstable();
                    c.variants = Some(Box::leak(sorted.into_boxed_slice())); // test-only driver
                }
                c
            })
            .collect();
        t.schema = Box::leak(Box::new(Schema { table: tpl.schema.table, columns, key: tpl.schema.key }));
        t
    }
);

// ============================================================================
// BAG VS. SEQUENCE COMPARISON & TCK RUNNER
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
        Ok(actual) if rows_match_by_order_state(&expected, &actual, order_state) => TckOutcome::Verified(cap),
        Ok(actual) => TckOutcome::Failed {
            case_name,
            capability: cap,
            reason: format!(
                "order_state={order_state:?}, expected IDs {:?}, got IDs {:?}",
                key_ids(&expected),
                key_ids(&actual)
            ),
        },
        Err(DriverError::Unsupported(_)) | Err(DriverError::DataDomain(_)) => TckOutcome::Unsupported(cap),
        Err(other) => TckOutcome::Failed {
            case_name,
            capability: cap,
            reason: format!("unexpected engine error: {other:?}"),
        },
    });
}

fn tck_seed_dataset() -> Vec<Product> {
    vec![
        Product {
            id: 1, tenant_id: 42, name: "RTX 3060 Ti".into(), category: "GPU".into(),
            available: true, featured: false, adult_only: false,
            tier: Tier::Vip, price: 400, discount: None, tag: None,
        },
        Product {
            id: 2, tenant_id: 42, name: "Café 🦀".into(), category: "GPU".into(), // UTF-8: 10 bytes, 6 chars!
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

    // 1. BasicFilter (UnorderedBag multiset comparison)
    check_rows(driver, &mut outcomes, &seed,
        "basic_filter_available_price",
        CapabilityTag::BasicFilter,
        Product::plan().query(|p| p.available && p.price >= 400),
    );

    // 2. NullableTwoValuedEq (`None != Some("INTERNAL")` -> `true`!)
    check_rows(driver, &mut outcomes, &seed,
        "nullable_2vl_ne_some",
        CapabilityTag::NullableTwoValuedEq,
        Product::plan().query(|p| p.available && p.tag != Some("INTERNAL")),
    );

    // 3. TotalOrderSort (`price DESC, id ASC` — breaks tie on price=400 deterministically!)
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

    // 5. MultiBlockStageBarrier (`order_by(id).take(2).query(|p| p.featured)` != `query(featured).take(2)`!)
    check_rows(driver, &mut outcomes, &seed,
        "stage_barrier_take_then_filter",
        CapabilityTag::MultiBlockStageBarrier,
        Product::plan().order_by(|p| p.id).take(2).query(|p| p.featured),
    );

    // 6. WindowedCount (`query(available).order_by(id).skip(3).take(2)` -> count MUST be 1; ignoring the offset gives 2. SPIKE PATCH 6: was skip(1), which gives 2 either way)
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
            Err(DriverError::Unsupported(_)) => {
                outcomes.push(TckOutcome::Unsupported(CapabilityTag::WindowedCount));
            }
            Err(e) => outcomes.push(TckOutcome::Failed {
                case_name: "windowed_count_respects_skip_take",
                capability: CapabilityTag::WindowedCount,
                reason: format!("{e:?}"),
            }),
        }
    }

    // 7. WindowedExists (`query(available).order_by(id).skip(10)` -> exists MUST be false, NOT true!)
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
            Err(DriverError::Unsupported(_)) => {
                outcomes.push(TckOutcome::Unsupported(CapabilityTag::WindowedExists));
            }
            Err(e) => outcomes.push(TckOutcome::Failed {
                case_name: "windowed_exists_respects_offset",
                capability: CapabilityTag::WindowedExists,
                reason: format!("{e:?}"),
            }),
        }
    }

    // 8. Utf8ByteLen (`"Café 🦀".len() == 10` UTF-8 bytes!)
    check_rows(driver, &mut outcomes, &seed,
        "utf8_byte_len_exact",
        CapabilityTag::Utf8ByteLen,
        Product::plan().query(|p| p.name.len() == 10usize),
    );

    // 9. UnicodeCharCount (`"Café 🦀".chars().count() == 6` Unicode scalar values!)
    check_rows(driver, &mut outcomes, &seed,
        "unicode_char_count_exact",
        CapabilityTag::UnicodeCharCount,
        Product::plan().query(|p| p.name.chars().count() == 6usize),
    );

    // 10. EmbeddedNulDomainGuard (`"a\0b"` MUST either match length 3 OR return honest `DataDomainError`, NEVER 1!)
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
                if rows_match_by_order_state(&expected, &actual, OrderState::UnorderedBag) {
                    outcomes.push(TckOutcome::Verified(CapabilityTag::EmbeddedNulDomainGuard));
                } else {
                    outcomes.push(TckOutcome::Failed {
                        case_name: "embedded_nul_char_count",
                        capability: CapabilityTag::EmbeddedNulDomainGuard,
                        reason: "driver silently truncated string at embedded NUL byte!".into(),
                    });
                }
            }
            Err(DriverError::DataDomain(DataDomainError::EmbeddedNul { .. }))
            | Err(DriverError::Unsupported(_)) => {
                // Honest domain rejection is valid for non-mandatory NUL capability,
                // OR we record Verified(EmbeddedNulDomainGuard) when explicitly guarded!
                outcomes.push(TckOutcome::Verified(CapabilityTag::EmbeddedNulDomainGuard));
            }
            Err(other) => outcomes.push(TckOutcome::Failed {
                case_name: "embedded_nul_char_count",
                capability: CapabilityTag::EmbeddedNulDomainGuard,
                reason: format!("unexpected error: {other:?}"),
            }),
        }
    }

    // 11. EnumDeclarationOrderSort (SPIKE ADDITION): `Low < Medium < High < Critical`, with `id` as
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
        WorkItem::plan().query(crate::q!(|w| w.meta.priority >= Priority::High)).order_by(|w| w.id),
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

    // Compute Verified Capability Matrix & check Mandatory Baseline!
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
