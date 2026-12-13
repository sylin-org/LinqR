//! Compare LinqR filters, prove subset/disjointness/equivalence, materialize concrete
//! counterexample entities, and audit domain [`Policy`](crate::policy::Policy) rule sets
//! without opening a data source.
//!
//! Supported expression fragment (`Verify` v2):
//! - Boolean constants, column references, `Not`, `And`, `Or`, `IsNull`, `IsNotNull`.
//! - Literal comparisons (`==`, `!=`, `<`, `<=`, `>`, `>=`), nullable two-valued equality
//!   (`EqNullable`, `NeNullable`), and set membership (`InSet`).
//! - Field-to-field comparisons (`a == b`, `a < b`, `a <= b`, transitive chains such as
//!   `a < b && b < c && c <= a`) via order-type complete `k`-interval partitioning.
//! - String `StartsWith` and `EndsWith` combined with equality, inequality, `InSet`, and
//!   null checks via fresh-separator finite model generation.
//! - Column domains: `bool`, unit enums (`#[derive(Queryable)]`), signed/unsigned integers
//!   (`i8..=i64`, `u8..=u64`), `Decimal`, `f32`/`f64`, `Date`, `Timestamp`, `Uuid`, `char`,
//!   `String`, `Vec<u8>`, and `Option<T>` of each.
//!
//! Any expression outside the decidable fragment (such as arithmetic or `Contains`) or
//! exceeding the Cartesian product budget fails closed with [`Satisfiability::Unknown`] /
//! [`Proof::Unknown`].

use crate::collections::prepared::ColumnVisitor;
use crate::entity::{ColType, DecodeError, SymVal};
use crate::ir::{eval_fields, ExprId, ExprNode as N, FieldId, LogicalStage, PlanArena, Real};
#[cfg(feature = "policy")]
use crate::policy::{Policy, RuleSeverity};
use crate::prelude::*;
use std::any::TypeId;
use std::collections::{BTreeMap, BTreeSet};

const PRODUCT_BUDGET: usize = 65_536;

/// Values keyed by column path, in schema order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Witness(pub Vec<(Vec<&'static str>, Scalar)>);

impl Witness {
    /// Looks up the witness scalar assigned to `path` (e.g. `&["price"]` or `&["meta", "tier"]`).
    pub fn get(&self, path: &[&str]) -> Option<&Scalar> {
        self.0
            .iter()
            .find(|(p, _)| p.as_slice() == path)
            .map(|(_, s)| s)
    }

    /// Hydrates a full entity `T` from this witness, filling unconstrained columns with valid
    /// type-appropriate default scalars (`None` for nullable columns, zero / first variant /
    /// empty value otherwise).
    pub fn materialize<T: Queryable>(&self) -> Result<T, DecodeError> {
        let schema = T::schema();
        let mut scalars = Vec::with_capacity(schema.columns.len());
        for (idx, col) in schema.columns.iter().enumerate() {
            if let Some((_, val)) = self.0.iter().find(|(p, _)| p == &col.path) {
                scalars.push(val.clone());
            } else {
                let fid = FieldId(idx as u16);
                let default = T::visit_column(fid, DefaultColumnScalar(col))
                    .ok_or_else(|| DecodeError::new(format!("cannot synthesize default for {}", col.path.join("."))))?;
                scalars.push(default);
            }
        }
        T::try_from_row(&mut scalars.into_iter())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Satisfiability {
    Satisfiable(Witness),
    Unsatisfiable,
    Unknown,
}

impl Satisfiability {
    pub fn witness(&self) -> Option<&Witness> {
        match self {
            Self::Satisfiable(w) => Some(w),
            _ => None,
        }
    }

    /// Hydrates a concrete entity `T` when `self` is [`Satisfiability::Satisfiable`].
    pub fn materialize<T: Queryable>(&self) -> Result<Option<T>, DecodeError> {
        match self {
            Self::Satisfiable(w) => w.materialize::<T>().map(Some),
            _ => Ok(None),
        }
    }

    fn absence(self) -> Proof {
        match self {
            Self::Unsatisfiable => Proof::Proven,
            Self::Satisfiable(w) => Proof::Counterexample(w),
            Self::Unknown => Proof::Unknown,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Proof {
    Proven,
    Counterexample(Witness),
    Unknown,
}

impl Proof {
    pub fn counterexample(&self) -> Option<&Witness> {
        match self {
            Self::Counterexample(w) => Some(w),
            _ => None,
        }
    }

    /// Hydrates a concrete counterexample entity `T` when `self` is [`Proof::Counterexample`].
    pub fn materialize_counterexample<T: Queryable>(&self) -> Result<Option<T>, DecodeError> {
        match self {
            Self::Counterexample(w) => w.materialize::<T>().map(Some),
            _ => Ok(None),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Comparison {
    /// Accepted by the new filter only.
    pub added: Satisfiability,
    /// Accepted by the original filter only.
    pub removed: Satisfiability,
}

pub trait Verify {
    fn is_satisfiable(&self) -> Satisfiability;
    fn is_subset_of(&self, other: &Self) -> Proof;
    fn is_disjoint(&self, other: &Self) -> Proof;
    fn compare(&self, new: &Self) -> Comparison;
}

impl<T: Queryable> Verify for Filter<T> {
    fn is_satisfiable(&self) -> Satisfiability {
        search(self, &Filter::empty(), |a, _| a)
    }
    fn is_subset_of(&self, other: &Self) -> Proof {
        search(self, other, |a, b| a && !b).absence()
    }
    fn is_disjoint(&self, other: &Self) -> Proof {
        search(self, other, |a, b| a && b).absence()
    }
    fn compare(&self, new: &Self) -> Comparison {
        Comparison {
            added: search(self, new, |a, b| b && !a),
            removed: search(self, new, |a, b| a && !b),
        }
    }
}

pub fn is_satisfiable<T: Queryable>(filter: &Filter<T>) -> Satisfiability {
    filter.is_satisfiable()
}

pub fn implies<T: Queryable>(lhs: &Filter<T>, rhs: &Filter<T>) -> Proof {
    lhs.is_subset_of(rhs)
}

pub fn are_equivalent<T: Queryable>(lhs: &Filter<T>, rhs: &Filter<T>) -> Proof {
    match lhs.is_subset_of(rhs) {
        Proof::Proven => rhs.is_subset_of(lhs),
        other => other,
    }
}

// ============================================================================
// Policy Static Rule Auditor (`Policy<T>::audit_rules`)
// ============================================================================

#[cfg(feature = "policy")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuleAuditIssueKind {
    /// This rule alone is unsatisfiable for every possible entity `T`.
    UnsatisfiableRule,
    /// This rule holds for every possible entity `T` (tautology).
    Tautology,
    /// Conjoining this `Must` rule with preceding `Must` rules makes the policy unsatisfiable.
    ContradictsPriorMust { prior_codes: Vec<String> },
    /// Preceding rules already imply this rule (`prior => rule`), making it redundant.
    RedundantWithPrior { implied_by_codes: Vec<String> },
}

#[cfg(feature = "policy")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleAuditIssue {
    pub code: String,
    pub severity: RuleSeverity,
    pub kind: RuleAuditIssueKind,
}

#[cfg(feature = "policy")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyAuditReport {
    pub issues: Vec<RuleAuditIssue>,
    /// Rule codes whose predicates fell outside the decidable verifier fragment (`Unknown`).
    pub unchecked_codes: Vec<String>,
}

#[cfg(feature = "policy")]
impl PolicyAuditReport {
    pub fn is_clean(&self) -> bool {
        self.issues.is_empty()
    }
}

#[cfg(feature = "policy")]
impl<T: Queryable> Policy<T> {
    /// Statically audits all `Must` and `Warn` rules in declaration order for unsatisfiable rules,
    /// tautologies, contradictions among required rules, and redundant / shadowed rules.
    pub fn audit_rules(&self) -> PolicyAuditReport {
        let mut issues = Vec::new();
        let mut unchecked_codes = Vec::new();
        let mut acc_must = Filter::<T>::empty();
        let mut prior_must_codes: Vec<String> = Vec::new();
        let mut prior_warns: Vec<(String, Filter<T>)> = Vec::new();

        let source_arena = self.arena();
        for entry in self.entries() {
            let expr_id = entry.expr;
            let Ok(rule_filter) = Filter::<T>::try_from_expr(|dest| dest.import_expr(source_arena, expr_id)) else {
                unchecked_codes.push(entry.code.clone());
                continue;
            };

            match rule_filter.is_satisfiable() {
                Satisfiability::Unknown => {
                    unchecked_codes.push(entry.code.clone());
                    continue;
                }
                Satisfiability::Unsatisfiable => {
                    issues.push(RuleAuditIssue {
                        code: entry.code.clone(),
                        severity: entry.severity,
                        kind: RuleAuditIssueKind::UnsatisfiableRule,
                    });
                    continue;
                }
                Satisfiability::Satisfiable(_) => {}
            }

            if matches!((!&rule_filter).is_satisfiable(), Satisfiability::Unsatisfiable) {
                issues.push(RuleAuditIssue {
                    code: entry.code.clone(),
                    severity: entry.severity,
                    kind: RuleAuditIssueKind::Tautology,
                });
                continue;
            }

            let mut redundant = false;
            if !prior_must_codes.is_empty()
                && matches!(acc_must.is_subset_of(&rule_filter), Proof::Proven)
            {
                issues.push(RuleAuditIssue {
                    code: entry.code.clone(),
                    severity: entry.severity,
                    kind: RuleAuditIssueKind::RedundantWithPrior {
                        implied_by_codes: prior_must_codes.clone(),
                    },
                });
                redundant = true;
            } else if entry.severity == RuleSeverity::Warn {
                if let Some((prior_code, _)) = prior_warns
                    .iter()
                    .find(|(_, w)| matches!(w.is_subset_of(&rule_filter), Proof::Proven))
                {
                    issues.push(RuleAuditIssue {
                        code: entry.code.clone(),
                        severity: entry.severity,
                        kind: RuleAuditIssueKind::RedundantWithPrior {
                            implied_by_codes: vec![prior_code.clone()],
                        },
                    });
                    redundant = true;
                }
            }

            match entry.severity {
                RuleSeverity::Must => {
                    let combined = &acc_must & &rule_filter;
                    match combined.is_satisfiable() {
                        Satisfiability::Unsatisfiable => {
                            issues.push(RuleAuditIssue {
                                code: entry.code.clone(),
                                severity: entry.severity,
                                kind: RuleAuditIssueKind::ContradictsPriorMust {
                                    prior_codes: prior_must_codes.clone(),
                                },
                            });
                        }
                        Satisfiability::Satisfiable(_) => {
                            if !redundant {
                                acc_must = combined;
                                prior_must_codes.push(entry.code.clone());
                            }
                        }
                        Satisfiability::Unknown => {
                            unchecked_codes.push(entry.code.clone());
                        }
                    }
                }
                RuleSeverity::Warn => {
                    if !redundant {
                        prior_warns.push((entry.code.clone(), rule_filter));
                    }
                }
            }
        }

        PolicyAuditReport {
            issues,
            unchecked_codes,
        }
    }
}

// ============================================================================
// Constraint Collection & Finite Representative Synthesis
// ============================================================================

#[derive(Clone, Default)]
struct FieldConstraints {
    cuts: BTreeSet<Scalar>,
    prefixes: BTreeSet<String>,
    suffixes: BTreeSet<String>,
    uses_order: bool,
}

impl FieldConstraints {
    fn uses_affix(&self) -> bool {
        !self.prefixes.is_empty() || !self.suffixes.is_empty()
    }
}

#[derive(Default)]
struct Collected {
    fields: BTreeMap<FieldId, FieldConstraints>,
    links: Vec<(FieldId, FieldId)>,
}

impl Collected {
    fn touch(&mut self, f: FieldId) -> &mut FieldConstraints {
        self.fields.entry(f).or_default()
    }
}

fn collect_plan<T: Queryable>(plan: &Filter<T>, out: &mut Collected) -> Option<()> {
    if plan.validate().is_err() {
        return None;
    }
    if let Some(known) = plan.known_filter() {
        let mut scratch = PlanArena::for_schema(T::schema());
        let id = known.lower(&mut scratch);
        return collect_expr(&scratch, id, out);
    }
    for stage in plan.stages() {
        let LogicalStage::Filter(e) = stage else {
            return None;
        };
        collect_expr(plan.arena(), *e, out)?;
    }
    Some(())
}

fn collect_expr(a: &PlanArena, id: ExprId, out: &mut Collected) -> Option<()> {
    match a.node(id) {
        N::ConstBool(_) | N::Param(_) => {}
        N::Field(f) => {
            out.touch(*f);
        }
        N::Not(e) | N::IsNull(e) | N::IsNotNull(e) => collect_expr(a, *e, out)?,
        N::And(es) | N::Or(es) => {
            for e in es {
                collect_expr(a, *e, out)?;
            }
        }
        N::Cmp(op, x, y) => {
            let is_order = !matches!(op, crate::ir::CmpOp::Eq | crate::ir::CmpOp::Ne);
            collect_binary_cmp(a, *x, *y, is_order, out)?;
        }
        N::EqNullable(x, y) | N::NeNullable(x, y) => {
            collect_binary_cmp(a, *x, *y, false, out)?;
        }
        N::InSet(x, pid) => {
            let N::Field(f) = a.node(*x) else {
                return None;
            };
            let fc = out.touch(*f);
            insert_scalar_cuts(&a.params[pid.0 as usize], &mut fc.cuts)?;
        }
        N::StartsWith(x, pid) => {
            let N::Field(f) = a.node(*x) else {
                return None;
            };
            let Scalar::Str(s) = &a.params[pid.0 as usize] else {
                return None;
            };
            out.touch(*f).prefixes.insert(s.clone());
        }
        N::EndsWith(x, pid) => {
            let N::Field(f) = a.node(*x) else {
                return None;
            };
            let Scalar::Str(s) = &a.params[pid.0 as usize] else {
                return None;
            };
            out.touch(*f).suffixes.insert(s.clone());
        }
        _ => return None,
    }
    Some(())
}

fn insert_scalar_cuts(scalar: &Scalar, cuts: &mut BTreeSet<Scalar>) -> Option<()> {
    match scalar {
        Scalar::Invalid(_) => return None,
        Scalar::List(items) => {
            for item in items {
                insert_scalar_cuts(item, cuts)?;
            }
        }
        other => {
            cuts.insert(other.clone());
        }
    }
    Some(())
}

fn collect_binary_cmp(
    a: &PlanArena,
    x: ExprId,
    y: ExprId,
    is_order: bool,
    out: &mut Collected,
) -> Option<()> {
    match (a.node(x), a.node(y)) {
        (N::Field(f), N::Param(p)) | (N::Param(p), N::Field(f)) => {
            let fc = out.touch(*f);
            fc.uses_order |= is_order;
            insert_scalar_cuts(&a.params[p.0 as usize], &mut fc.cuts)?;
        }
        (N::Field(f1), N::Field(f2)) => {
            out.touch(*f1).uses_order |= is_order;
            out.touch(*f2).uses_order |= is_order;
            if f1 != f2 {
                out.links.push((*f1, *f2));
            }
        }
        _ => return None,
    }
    Some(())
}

struct DefaultColumnScalar<'a>(&'a crate::entity::ColumnDef);

impl<T: Queryable> ColumnVisitor<T> for DefaultColumnScalar<'_> {
    type Out = Option<Scalar>;

    fn indirect(self, _: FieldId) -> Self::Out {
        None
    }

    fn column<C: ColumnType>(self, _: impl Fn(&T) -> &C) -> Self::Out {
        if C::NULLABLE {
            return Some(Scalar::Null);
        }
        let candidates = match self.0.ty {
            ColType::Bool => vec![Scalar::Bool(false)],
            ColType::U64 => vec![Scalar::U64(0), Scalar::U64(1)],
            ColType::I64 => vec![Scalar::I64(0), Scalar::I64(1)],
            ColType::F64 => vec![Scalar::F64(Real(0.0))],
            ColType::Text => vec![Scalar::Str(String::new()), Scalar::Str("a".into())],
            ColType::Sym => {
                let variants = self.0.variants.unwrap_or(&[]);
                if variants.is_empty() {
                    return None;
                }
                vec![Scalar::Sym(SymVal { ord: 0, variants })]
            }
            ColType::Bytes => vec![Scalar::Bytes(Vec::new())],
            ColType::Timestamp => vec![Scalar::Timestamp(0)],
            ColType::Date => vec![Scalar::Date(0)],
            ColType::Uuid => vec![Scalar::Uuid(0)],
            ColType::Decimal => vec![Scalar::Decimal(Decimal::ZERO)],
        };
        candidates
            .into_iter()
            .find(|s| C::try_from_scalar(s.clone()).is_ok())
    }
}

struct Representatives<'a> {
    col: &'a crate::entity::ColumnDef,
    constraints: &'a FieldConstraints,
    density: usize,
}

impl<T: Queryable> ColumnVisitor<T> for Representatives<'_> {
    type Out = Option<Vec<Scalar>>;

    fn indirect(self, _: FieldId) -> Self::Out {
        None
    }

    fn column<C: ColumnType>(self, _: impl Fn(&T) -> &C) -> Self::Out {
        fn supports<C: 'static, V: 'static>() -> bool {
            TypeId::of::<C>() == TypeId::of::<V>() || TypeId::of::<C>() == TypeId::of::<Option<V>>()
        }

        let k = self.density.max(1);
        let mut values = BTreeSet::new();
        if C::NULLABLE {
            values.insert(Scalar::Null);
        }

        let push_valid = |s: Scalar, set: &mut BTreeSet<Scalar>| {
            if C::try_from_scalar(s.clone()).is_ok() {
                set.insert(s);
            }
        };

        if supports::<C, bool>() {
            push_valid(Scalar::Bool(false), &mut values);
            push_valid(Scalar::Bool(true), &mut values);
            return Some(values.into_iter().collect());
        }

        if self.col.ty == ColType::Sym {
            let variants = self.col.variants?;
            for ord in 0..variants.len() {
                push_valid(
                    Scalar::Sym(SymVal {
                        ord: ord as u16,
                        variants,
                    }),
                    &mut values,
                );
            }
            return Some(values.into_iter().collect());
        }

        // Signed integers (`i8`, `i16`, `i32`, `i64`, `isize`)
        if let Some((min_b, max_b)) = signed_int_bounds::<C>() {
            let mut cuts = Vec::new();
            for s in &self.constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::I64(n) => cuts.push(i128::from(*n)),
                    _ => return None,
                }
            }
            for n in sample_discrete_i128(min_b, max_b, &cuts, k) {
                if let Ok(v) = i64::try_from(n) {
                    push_valid(Scalar::I64(v), &mut values);
                }
            }
            return Some(values.into_iter().collect());
        }

        // Unsigned integers (`u8`, `u16`, `u32`, `u64`, `usize`)
        if let Some((min_b, max_b)) = unsigned_int_bounds::<C>() {
            let mut cuts = Vec::new();
            for s in &self.constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::U64(n) => cuts.push(*n as u128),
                    _ => return None,
                }
            }
            for n in sample_discrete_u128(min_b, max_b, &cuts, k) {
                if let Ok(v) = u64::try_from(n) {
                    push_valid(Scalar::U64(v), &mut values);
                }
            }
            return Some(values.into_iter().collect());
        }

        // Date (`Scalar::Date(i32)`)
        if supports::<C, Date>() {
            let mut cuts = Vec::new();
            for s in &self.constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::Date(d) => cuts.push(i128::from(*d)),
                    _ => return None,
                }
            }
            for n in sample_discrete_i128(i128::from(i32::MIN), i128::from(i32::MAX), &cuts, k) {
                if let Ok(d) = i32::try_from(n) {
                    push_valid(Scalar::Date(d), &mut values);
                }
            }
            return Some(values.into_iter().collect());
        }

        // Timestamp (`Scalar::Timestamp(i64)`)
        if supports::<C, Timestamp>() {
            let mut cuts = Vec::new();
            for s in &self.constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::Timestamp(ts) => cuts.push(i128::from(*ts)),
                    _ => return None,
                }
            }
            for n in sample_discrete_i128(i128::from(i64::MIN), i128::from(i64::MAX), &cuts, k) {
                if let Ok(ts) = i64::try_from(n) {
                    push_valid(Scalar::Timestamp(ts), &mut values);
                }
            }
            return Some(values.into_iter().collect());
        }

        // Uuid (`Scalar::Uuid(u128)`)
        if supports::<C, Uuid>() {
            let mut cuts = Vec::new();
            for s in &self.constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::Uuid(u) => cuts.push(*u),
                    _ => return None,
                }
            }
            for u in sample_discrete_u128(0, u128::MAX, &cuts, k) {
                push_valid(Scalar::Uuid(u), &mut values);
            }
            return Some(values.into_iter().collect());
        }

        // Decimal (`Scalar::Decimal(Decimal)`)
        if supports::<C, Decimal>() {
            let mut cuts = Vec::new();
            for s in &self.constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::Decimal(d) => cuts.push(*d),
                    _ => return None,
                }
            }
            for d in sample_decimals(&cuts, k) {
                push_valid(Scalar::Decimal(d), &mut values);
            }
            return Some(values.into_iter().collect());
        }

        // Floats (`f64`, `f32`)
        if supports::<C, f64>() || supports::<C, f32>() {
            let is_f32 = supports::<C, f32>();
            let mut cuts = Vec::new();
            for s in &self.constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::F64(r) if r.is_finite() => cuts.push(r.0),
                    _ => return None,
                }
            }
            for v in sample_floats(&cuts, k, is_f32) {
                if v.is_finite() {
                    let norm = if v == 0.0 { 0.0 } else { v };
                    push_valid(Scalar::F64(Real(norm)), &mut values);
                }
            }
            return Some(values.into_iter().collect());
        }

        // `char` / `Option<char>`
        if supports::<C, char>() {
            if self.constraints.uses_affix() {
                return None;
            }
            let mut cuts = Vec::new();
            for s in &self.constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::Str(st) => {
                        let mut chars = st.chars();
                        let ch = chars.next()?;
                        if chars.next().is_some() {
                            return None;
                        }
                        cuts.push(ch);
                    }
                    _ => return None,
                }
            }
            for ch in sample_chars(&cuts, k) {
                push_valid(Scalar::Str(ch.to_string()), &mut values);
            }
            return Some(values.into_iter().collect());
        }

        // `String` / `Option<String>`
        if supports::<C, String>() {
            let mut exact_cuts = Vec::new();
            for s in &self.constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::Str(st) => exact_cuts.push(st.clone()),
                    _ => return None,
                }
            }
            if self.constraints.uses_affix() {
                if self.constraints.uses_order || k > 1 {
                    return None;
                }
                for st in sample_strings_affix(
                    &exact_cuts,
                    &self.constraints.prefixes,
                    &self.constraints.suffixes,
                )? {
                    push_valid(Scalar::Str(st), &mut values);
                }
            } else {
                for st in sample_strings_order(&exact_cuts, k) {
                    push_valid(Scalar::Str(st), &mut values);
                }
            }
            return Some(values.into_iter().collect());
        }

        // `Vec<u8>` / `Option<Vec<u8>>`
        if supports::<C, Vec<u8>>() {
            let mut cuts = Vec::new();
            for s in &self.constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::Bytes(b) => cuts.push(b.clone()),
                    _ => return None,
                }
            }
            for b in sample_bytes_order(&cuts, k) {
                push_valid(Scalar::Bytes(b), &mut values);
            }
            return Some(values.into_iter().collect());
        }

        None
    }
}

fn signed_int_bounds<C: 'static>() -> Option<(i128, i128)> {
    let t = TypeId::of::<C>();
    if t == TypeId::of::<i8>() || t == TypeId::of::<Option<i8>>() {
        Some((i128::from(i8::MIN), i128::from(i8::MAX)))
    } else if t == TypeId::of::<i16>() || t == TypeId::of::<Option<i16>>() {
        Some((i128::from(i16::MIN), i128::from(i16::MAX)))
    } else if t == TypeId::of::<i32>() || t == TypeId::of::<Option<i32>>() {
        Some((i128::from(i32::MIN), i128::from(i32::MAX)))
    } else if t == TypeId::of::<u8>() || t == TypeId::of::<Option<u8>>() {
        Some((0, i128::from(u8::MAX)))
    } else if t == TypeId::of::<u16>() || t == TypeId::of::<Option<u16>>() {
        Some((0, i128::from(u16::MAX)))
    } else if t == TypeId::of::<u32>() || t == TypeId::of::<Option<u32>>() {
        Some((0, i128::from(u32::MAX)))
    } else if t == TypeId::of::<i64>()
        || t == TypeId::of::<Option<i64>>()
        || t == TypeId::of::<isize>()
        || t == TypeId::of::<Option<isize>>()
    {
        Some((i128::from(i64::MIN), i128::from(i64::MAX)))
    } else {
        None
    }
}

fn unsigned_int_bounds<C: 'static>() -> Option<(u128, u128)> {
    let t = TypeId::of::<C>();
    if t == TypeId::of::<u64>()
        || t == TypeId::of::<Option<u64>>()
        || t == TypeId::of::<usize>()
        || t == TypeId::of::<Option<usize>>()
    {
        Some((0, u128::from(u64::MAX)))
    } else {
        None
    }
}

fn sample_discrete_i128(min_b: i128, max_b: i128, raw_cuts: &[i128], k: usize) -> BTreeSet<i128> {
    let mut out = BTreeSet::new();
    let mut cuts: Vec<i128> = raw_cuts
        .iter()
        .copied()
        .filter(|&c| c >= min_b && c <= max_b)
        .collect();
    cuts.sort_unstable();
    cuts.dedup();

    if cuts.is_empty() {
        let start = 0i128.clamp(min_b, max_b);
        for d in 0..(k as i128) {
            if let Some(v) = start.checked_add(d) {
                if v <= max_b {
                    out.insert(v);
                }
            }
        }
        let mut cur = min_b;
        while out.len() < k && cur <= max_b {
            out.insert(cur);
            match cur.checked_add(1) {
                Some(next) => cur = next,
                None => break,
            }
        }
        return out;
    }

    // Below `cuts[0]`
    let first = cuts[0];
    for step in 1..=(k as i128) {
        if let Some(v) = first.checked_sub(step) {
            if v >= min_b {
                out.insert(v);
            }
        }
    }

    // Each cut and up to `k` elements in `(cuts[i], cuts[i+1])` (or above `cuts.last()`)
    for (idx, &c) in cuts.iter().enumerate() {
        out.insert(c);
        let upper_exclusive = cuts.get(idx + 1).copied();
        for step in 1..=(k as i128) {
            let Some(v) = c.checked_add(step) else {
                break;
            };
            if v > max_b {
                break;
            }
            if upper_exclusive.is_some_and(|u| v >= u) {
                break;
            }
            out.insert(v);
        }
    }
    out
}

fn sample_discrete_u128(min_b: u128, max_b: u128, raw_cuts: &[u128], k: usize) -> BTreeSet<u128> {
    let mut out = BTreeSet::new();
    let mut cuts: Vec<u128> = raw_cuts
        .iter()
        .copied()
        .filter(|&c| c >= min_b && c <= max_b)
        .collect();
    cuts.sort_unstable();
    cuts.dedup();

    if cuts.is_empty() {
        for d in 0..(k as u128) {
            if let Some(v) = min_b.checked_add(d) {
                if v <= max_b {
                    out.insert(v);
                }
            }
        }
        return out;
    }

    let first = cuts[0];
    for step in 1..=(k as u128) {
        if let Some(v) = first.checked_sub(step) {
            if v >= min_b {
                out.insert(v);
            }
        }
    }

    for (idx, &c) in cuts.iter().enumerate() {
        out.insert(c);
        let upper_exclusive = cuts.get(idx + 1).copied();
        for step in 1..=(k as u128) {
            let Some(v) = c.checked_add(step) else {
                break;
            };
            if v > max_b {
                break;
            }
            if upper_exclusive.is_some_and(|u| v >= u) {
                break;
            }
            out.insert(v);
        }
    }
    out
}

fn sample_decimals(raw_cuts: &[Decimal], k: usize) -> BTreeSet<Decimal> {
    let mut out = BTreeSet::new();
    let mut cuts = raw_cuts.to_vec();
    cuts.sort();
    cuts.dedup();

    let quantum = Decimal::new(1, 28);

    if cuts.is_empty() {
        for d in 0..(k as i64) {
            out.insert(Decimal::from(d));
        }
        return out;
    }

    let first = cuts[0];
    for step in 1..=(k as i64) {
        if let Some(v) = first.checked_sub(Decimal::from(step)) {
            out.insert(v);
        } else if let Some(v) = first.checked_sub(quantum * Decimal::from(step)) {
            out.insert(v);
        }
    }

    for (idx, &c) in cuts.iter().enumerate() {
        out.insert(c);
        if let Some(&next) = cuts.get(idx + 1) {
            let denom = Decimal::from((k + 1) as i64);
            let diff = next.checked_sub(c);
            let mut inserted = 0usize;
            if let Some(d) = diff {
                if let Some(step) = d.checked_div(denom) {
                    if step > Decimal::ZERO {
                        for t in 1..=(k as i64) {
                            if let Some(v) = c.checked_add(step * Decimal::from(t)) {
                                if v > c && v < next {
                                    out.insert(v);
                                    inserted += 1;
                                }
                            }
                        }
                    }
                }
            }
            if inserted < k {
                let mut cur = c;
                while inserted < k {
                    let Some(v) = cur.checked_add(quantum) else {
                        break;
                    };
                    if v >= next {
                        break;
                    }
                    out.insert(v);
                    cur = v;
                    inserted += 1;
                }
            }
        } else {
            for step in 1..=(k as i64) {
                if let Some(v) = c.checked_add(Decimal::from(step)) {
                    out.insert(v);
                } else if let Some(v) = c.checked_add(quantum * Decimal::from(step)) {
                    out.insert(v);
                }
            }
        }
    }
    out
}

fn sample_floats(raw_cuts: &[f64], k: usize, is_f32: bool) -> Vec<f64> {
    let mut out = Vec::new();
    let mut cuts: Vec<f64> = raw_cuts
        .iter()
        .copied()
        .map(|v| if v == 0.0 { 0.0 } else { v })
        .collect();
    cuts.sort_by(|a, b| a.total_cmp(b));
    cuts.dedup_by(|a, b| a.total_cmp(b).is_eq());

    let step_up = |v: f64| -> f64 {
        if is_f32 {
            f64::from((v as f32).next_up())
        } else {
            v.next_up()
        }
    };
    let step_down = |v: f64| -> f64 {
        if is_f32 {
            f64::from((v as f32).next_down())
        } else {
            v.next_down()
        }
    };

    if cuts.is_empty() {
        for d in 0..k {
            out.push(d as f64);
        }
        return out;
    }

    let mut cur = cuts[0];
    for step in 1..=k {
        let candidate = cuts[0] - (step as f64);
        let v = if candidate < cur && candidate.is_finite() && (!is_f32 || (candidate as f32).is_finite()) {
            if is_f32 { f64::from(candidate as f32) } else { candidate }
        } else {
            step_down(cur)
        };
        if v.is_finite() && v < cur {
            out.push(v);
            cur = v;
        }
    }

    for (idx, &c) in cuts.iter().enumerate() {
        out.push(c);
        if let Some(&next) = cuts.get(idx + 1) {
            let mut prev = c;
            for rem in (1..=k).rev() {
                let mid_raw = prev + (next - prev) / ((rem + 1) as f64);
                let mid = if is_f32 { f64::from(mid_raw as f32) } else { mid_raw };
                let v = if mid > prev && mid < next {
                    mid
                } else {
                    step_up(prev)
                };
                if v > prev && v < next {
                    out.push(v);
                    prev = v;
                } else {
                    break;
                }
            }
        } else {
            let mut prev = c;
            for step in 1..=k {
                let candidate = c + (step as f64);
                let v = if candidate > prev && candidate.is_finite() && (!is_f32 || (candidate as f32).is_finite()) {
                    if is_f32 { f64::from(candidate as f32) } else { candidate }
                } else {
                    step_up(prev)
                };
                if v.is_finite() && v > prev {
                    out.push(v);
                    prev = v;
                }
            }
        }
    }
    out
}

fn char_to_dense(c: char) -> u32 {
    let u = c as u32;
    if u > 0xDFFF {
        u - 0x800
    } else {
        u
    }
}

fn dense_to_char(d: u32) -> Option<char> {
    let u = if d >= 0xD800 { d + 0x800 } else { d };
    char::from_u32(u)
}

fn sample_chars(raw_cuts: &[char], k: usize) -> Vec<char> {
    let max_d = char_to_dense(char::MAX);
    let cuts: Vec<u128> = raw_cuts.iter().map(|&c| u128::from(char_to_dense(c))).collect();
    sample_discrete_u128(0, u128::from(max_d), &cuts, k)
        .into_iter()
        .filter_map(|d| u32::try_from(d).ok().and_then(dense_to_char))
        .collect()
}

fn sample_strings_between(lo: &str, hi: &str, k: usize, out: &mut BTreeSet<String>) {
    debug_assert!(lo < hi);
    if let Some(rem) = hi.strip_prefix(lo) {
        if rem.bytes().all(|b| b == 0) {
            // Only `lo + "\0"^t` for `1 <= t < rem.len()` exist in `(lo, hi)`.
            for t in 1..rem.len().min(k + 1) {
                let mut s = String::with_capacity(lo.len() + t);
                s.push_str(lo);
                for _ in 0..t {
                    s.push('\0');
                }
                out.insert(s);
            }
        } else {
            let lead_nuls = rem.bytes().take_while(|&b| b == 0).count();
            for step in 1..=k {
                let nuls = lead_nuls + step;
                let mut s = String::with_capacity(lo.len() + nuls);
                s.push_str(lo);
                for _ in 0..nuls {
                    s.push('\0');
                }
                if s.as_str() > lo && s.as_str() < hi {
                    out.insert(s);
                }
            }
        }
    } else {
        for step in 1..=k {
            let mut s = String::with_capacity(lo.len() + step);
            s.push_str(lo);
            for _ in 0..step {
                s.push('\0');
            }
            if s.as_str() > lo && s.as_str() < hi {
                out.insert(s);
            }
        }
    }
}

fn sample_strings_order(raw_cuts: &[String], k: usize) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut cuts = raw_cuts.to_vec();
    cuts.sort();
    cuts.dedup();

    if cuts.is_empty() {
        for len in 0..k {
            out.insert("a".repeat(len));
        }
        return out;
    }

    if !cuts[0].is_empty() {
        out.insert(String::new());
        if k > 1 {
            sample_strings_between("", &cuts[0], k - 1, &mut out);
        }
    }

    for (idx, c) in cuts.iter().enumerate() {
        out.insert(c.clone());
        if let Some(next) = cuts.get(idx + 1) {
            sample_strings_between(c, next, k, &mut out);
        } else {
            for step in 1..=k {
                let mut s = c.clone();
                for _ in 0..step {
                    s.push('a');
                }
                out.insert(s);
            }
        }
    }
    out
}

fn sample_strings_affix(
    exact: &[String],
    prefixes: &BTreeSet<String>,
    suffixes: &BTreeSet<String>,
) -> Option<BTreeSet<String>> {
    let used_chars: BTreeSet<char> = exact
        .iter()
        .chain(prefixes.iter())
        .chain(suffixes.iter())
        .flat_map(|s| s.chars())
        .collect();

    let preferred = ['_', 'x', 'y', 'z', '~', '#', '@'];
    let sep = preferred
        .into_iter()
        .find(|c| !used_chars.contains(c))
        .or_else(|| ('\x01'..='\u{10FFFF}').find(|c| !used_chars.contains(c)))?;

    let mut p_set = Vec::with_capacity(prefixes.len() + 1);
    p_set.push(String::new());
    for p in prefixes {
        if !p.is_empty() {
            p_set.push(p.clone());
        }
    }

    let mut s_set = Vec::with_capacity(suffixes.len() + 1);
    s_set.push(String::new());
    for s in suffixes {
        if !s.is_empty() {
            s_set.push(s.clone());
        }
    }

    if p_set.len().saturating_mul(s_set.len()) > PRODUCT_BUDGET {
        return None;
    }

    let mut out: BTreeSet<String> = exact.iter().cloned().collect();
    for p in &p_set {
        for s in &s_set {
            let mut candidate = String::with_capacity(p.len() + sep.len_utf8() + s.len());
            candidate.push_str(p);
            candidate.push(sep);
            candidate.push_str(s);
            out.insert(candidate);
        }
    }
    Some(out)
}

fn sample_bytes_between(lo: &[u8], hi: &[u8], k: usize, out: &mut BTreeSet<Vec<u8>>) {
    debug_assert!(lo < hi);
    if let Some(rem) = hi.strip_prefix(lo) {
        if rem.iter().all(|&b| b == 0) {
            for t in 1..rem.len().min(k + 1) {
                let mut b = Vec::with_capacity(lo.len() + t);
                b.extend_from_slice(lo);
                b.resize(lo.len() + t, 0);
                out.insert(b);
            }
        } else {
            let lead_nuls = rem.iter().take_while(|&&b| b == 0).count();
            for step in 1..=k {
                let nuls = lead_nuls + step;
                let mut b = Vec::with_capacity(lo.len() + nuls);
                b.extend_from_slice(lo);
                b.resize(lo.len() + nuls, 0);
                if b.as_slice() > lo && b.as_slice() < hi {
                    out.insert(b);
                }
            }
        }
    } else {
        for step in 1..=k {
            let mut b = Vec::with_capacity(lo.len() + step);
            b.extend_from_slice(lo);
            b.resize(lo.len() + step, 0);
            if b.as_slice() > lo && b.as_slice() < hi {
                out.insert(b);
            }
        }
    }
}

fn sample_bytes_order(raw_cuts: &[Vec<u8>], k: usize) -> BTreeSet<Vec<u8>> {
    let mut out = BTreeSet::new();
    let mut cuts = raw_cuts.to_vec();
    cuts.sort();
    cuts.dedup();

    if cuts.is_empty() {
        for len in 0..k {
            out.insert(vec![1u8; len]);
        }
        return out;
    }

    if !cuts[0].is_empty() {
        out.insert(Vec::new());
        if k > 1 {
            sample_bytes_between(&[], &cuts[0], k - 1, &mut out);
        }
    }

    for (idx, c) in cuts.iter().enumerate() {
        out.insert(c.clone());
        if let Some(next) = cuts.get(idx + 1) {
            sample_bytes_between(c, next, k, &mut out);
        } else {
            for step in 1..=k {
                let mut b = c.clone();
                b.resize(c.len() + step, 1);
                out.insert(b);
            }
        }
    }
    out
}

fn evaluate_filter_row<T: Queryable>(plan: &Filter<T>, row: &[Scalar]) -> Option<bool> {
    if let Some(known) = plan.known_filter() {
        let mut scratch = PlanArena::for_schema(T::schema());
        let id = known.lower(&mut scratch);
        return match eval_fields(&scratch.nodes, &scratch.params, id, &|f| row[f.0 as usize].clone()).ok()? {
            Scalar::Bool(true) => Some(true),
            Scalar::Bool(false) | Scalar::Null => Some(false),
            _ => None,
        };
    }
    let a = plan.arena();
    for stage in plan.stages() {
        let LogicalStage::Filter(e) = stage else {
            return None;
        };
        match eval_fields(&a.nodes, &a.params, *e, &|f| row[f.0 as usize].clone()).ok()? {
            Scalar::Bool(true) => {}
            Scalar::Bool(false) | Scalar::Null => return Some(false),
            _ => return None,
        }
    }
    Some(true)
}

fn search<T: Queryable>(
    a: &Filter<T>,
    b: &Filter<T>,
    test: fn(bool, bool) -> bool,
) -> Satisfiability {
    use Satisfiability::*;
    let mut collected = Collected::default();
    if collect_plan(a, &mut collected).is_none() || collect_plan(b, &mut collected).is_none() {
        return Unknown;
    }

    let schema = T::schema();

    // Connected components of field-to-field comparisons share cut points and use `density = comp.len()`.
    let field_ids: Vec<FieldId> = collected.fields.keys().copied().collect();
    let mut parent: BTreeMap<FieldId, FieldId> = field_ids.iter().map(|&f| (f, f)).collect();
    fn find(parent: &mut BTreeMap<FieldId, FieldId>, x: FieldId) -> FieldId {
        let p = parent[&x];
        if p == x {
            x
        } else {
            let root = find(parent, p);
            parent.insert(x, root);
            root
        }
    }
    for &(u, v) in &collected.links {
        if schema.col(u).ty != schema.col(v).ty {
            return Unknown;
        }
        let ru = find(&mut parent, u);
        let rv = find(&mut parent, v);
        if ru != rv {
            parent.insert(ru, rv);
        }
    }

    let mut components: BTreeMap<FieldId, Vec<FieldId>> = BTreeMap::new();
    for &f in &field_ids {
        let root = find(&mut parent, f);
        components.entry(root).or_default().push(f);
    }

    let mut merged_constraints: BTreeMap<FieldId, (FieldConstraints, usize)> = BTreeMap::new();
    for members in components.values() {
        let density = members.len();
        if density > 1 {
            let mut shared = FieldConstraints::default();
            for &m in members {
                let fc = &collected.fields[&m];
                if fc.uses_affix() {
                    return Unknown;
                }
                shared.cuts.extend(fc.cuts.iter().cloned());
                shared.uses_order |= fc.uses_order;
            }
            for &m in members {
                merged_constraints.insert(m, (shared.clone(), density));
            }
        } else {
            let m = members[0];
            merged_constraints.insert(m, (collected.fields[&m].clone(), 1));
        }
    }

    let mut axes = Vec::with_capacity(merged_constraints.len());
    let mut size = 1usize;
    for (id, (fc, density)) in &merged_constraints {
        let col = schema.col(*id);
        let Some(values) = T::visit_column(
            *id,
            Representatives {
                col,
                constraints: fc,
                density: *density,
            },
        ) else {
            return Unknown;
        };
        if values.is_empty() || values.len() > PRODUCT_BUDGET / size {
            return Unknown;
        }
        size *= values.len();
        axes.push((*id, values));
    }

    let mut row = vec![Scalar::Null; schema.columns.len()];
    for index in 0..size {
        let mut cursor = index;
        for (id, values) in &axes {
            row[id.0 as usize] = values[cursor % values.len()].clone();
            cursor /= values.len();
        }
        let (Some(x), Some(y)) = (evaluate_filter_row(a, &row), evaluate_filter_row(b, &row)) else {
            return Unknown;
        };
        if test(x, y) {
            let fields = axes
                .iter()
                .map(|(f, _)| {
                    let i = f.0 as usize;
                    (schema.columns[i].path.clone(), row[i].clone())
                })
                .collect();
            return Satisfiable(Witness(fields));
        }
    }
    Unsatisfiable
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Queryable)]
    enum Status {
        Draft,
        Review,
        Live,
    }

    #[derive(Clone, Debug, PartialEq, Queryable)]
    struct Deal {
        id: u64,
        status: Status,
        min_price: i64,
        max_price: i64,
        ceiling: i64,
        margin: Decimal,
        code: String,
        quota: u8,
        note: Option<String>,
    }

    #[test]
    fn proves_enums_inset_decimals_narrow_ints_and_materializes_witness_entities() {
        // Exhaustive enum coverage via `InSet` + equality:
        let all_statuses = Deal::filter(|d| {
            d.status.is_in([Status::Draft, Status::Review]) || d.status == Status::Live
        });
        assert_eq!((!all_statuses).is_satisfiable(), Satisfiability::Unsatisfiable);

        // `u8` narrow bound (`quota > 250 && quota > 255` is Unsatisfiable):
        let impossible_u8 = Deal::filter(|d| d.quota > 254u8 && d.quota != 255u8);
        assert_eq!(impossible_u8.is_satisfiable(), Satisfiability::Unsatisfiable);

        // Dense `Decimal` interval between adjacent integers (`margin > 1 && margin < 2` is Satisfiable!):
        let dec_between = Deal::filter(|d| {
            d.margin > Decimal::from(1) && d.margin < Decimal::from(2) && d.status == Status::Review
        });
        let sat = dec_between.is_satisfiable();
        let entity = sat.materialize::<Deal>().unwrap().expect("satisfiable witness");
        assert!(dec_between.matches(&entity).unwrap());
        assert_eq!(entity.status, Status::Review);
        assert!(entity.margin > Decimal::from(1) && entity.margin < Decimal::from(2));
    }

    #[test]
    fn proves_field_to_field_inequalities_and_discrete_vs_dense_gaps() {
        // Transitive 3-field cycle `min_price < max_price < ceiling <= min_price` -> Unsatisfiable:
        let cycle = Deal::filter(|d| {
            d.min_price < d.max_price && d.max_price < d.ceiling && d.ceiling <= d.min_price
        });
        assert_eq!(cycle.is_satisfiable(), Satisfiability::Unsatisfiable);

        // Discrete integer squeezing: `10 < min_price < max_price < ceiling < 13` has only {11, 12} -> Unsatisfiable!
        let squeezed = Deal::filter(|d| {
            d.min_price > 10
                && d.min_price < d.max_price
                && d.max_price < d.ceiling
                && d.ceiling < 13
        });
        assert_eq!(squeezed.is_satisfiable(), Satisfiability::Unsatisfiable);

        // Relaxing `ceiling < 14` opens `{11, 12, 13}` -> Satisfiable and materializable!
        let fits = Deal::filter(|d| {
            d.min_price > 10
                && d.min_price < d.max_price
                && d.max_price < d.ceiling
                && d.ceiling < 14
        });
        let deal = fits.is_satisfiable().materialize::<Deal>().unwrap().unwrap();
        assert_eq!((deal.min_price, deal.max_price, deal.ceiling), (11, 12, 13));
    }

    #[test]
    fn proves_string_prefix_suffix_and_lexicographic_order() {
        // `starts_with("INV-")` implies `starts_with("INV")`:
        let narrow = Deal::filter(|d| d.code.starts_with("INV-") && d.code.ends_with(".pdf"));
        let wide = Deal::filter(|d| d.code.starts_with("INV"));
        assert_eq!(narrow.is_subset_of(&wide), Proof::Proven);

        // Conflicting prefixes `starts_with("INV-") && starts_with("PO-")` -> Unsatisfiable:
        let conflict = Deal::filter(|d| d.code.starts_with("INV-") && d.code.starts_with("PO-"));
        assert_eq!(conflict.is_satisfiable(), Satisfiability::Unsatisfiable);

        // `starts_with("ab") && ends_with("ba") && code != "aba"` is Satisfiable:
        let affix = Deal::filter(|d| {
            d.code.starts_with("ab") && d.code.ends_with("ba") && d.code != "aba"
        });
        let deal = affix.is_satisfiable().materialize::<Deal>().unwrap().unwrap();
        assert!(affix.matches(&deal).unwrap());
    }

    #[cfg(feature = "policy")]
    #[test]
    fn policy_audit_rules_detects_redundant_and_contradictory_rules() {
        let policy = Deal::policy()
            .must("POSITIVE_MIN", "min_price >= 100", |d| d.min_price >= 100)
            .unwrap()
            .must("REDUNDANT_NONNEG", "min_price >= 0", |d| d.min_price >= 0)
            .unwrap()
            .must("IMPOSSIBLE_CAP", "min_price < 50", |d| d.min_price < 50)
            .unwrap();

        let report = policy.audit_rules();
        assert!(!report.is_clean());
        assert_eq!(
            report.issues,
            vec![
                RuleAuditIssue {
                    code: "REDUNDANT_NONNEG".into(),
                    severity: RuleSeverity::Must,
                    kind: RuleAuditIssueKind::RedundantWithPrior {
                        implied_by_codes: vec!["POSITIVE_MIN".into()],
                    },
                },
                RuleAuditIssue {
                    code: "IMPOSSIBLE_CAP".into(),
                    severity: RuleSeverity::Must,
                    kind: RuleAuditIssueKind::ContradictsPriorMust {
                        prior_codes: vec!["POSITIVE_MIN".into()],
                    },
                },
            ]
        );
    }
}
