//! Compare LinqR filters, prove subset/disjointness/equivalence, materialize concrete
//! counterexample entities, and audit domain [`Policy`] rule sets
//! without opening a data source.
//!
//! Supported expression fragment:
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
use crate::entity::{ColType, DecodeError, ScalarDomain, SymVal};
use crate::ir::{eval_fields, ExprId, ExprNode as N, FieldId, LogicalStage, PlanArena, Real};
#[cfg(feature = "policy")]
use crate::policy::{Policy, RuleSeverity};
use crate::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::marker::PhantomData;

const PRODUCT_BUDGET: usize = 65_536;

/// Values for a row of `T`, keyed by column path, in schema order.
pub struct Witness<T>(
    Vec<(Vec<&'static str>, Scalar)>,
    PhantomData<fn() -> T>,
);

impl<T> Clone for Witness<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone(), PhantomData)
    }
}

impl<T> fmt::Debug for Witness<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Witness").field(&self.0).finish()
    }
}

impl<T> PartialEq for Witness<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<T> Eq for Witness<T> {}

impl<T> Witness<T> {
    /// Returns the witness entries `(column_path, scalar)` in schema order.
    pub fn entries(&self) -> &[(Vec<&'static str>, Scalar)] {
        &self.0
    }

    /// Looks up the witness scalar assigned to `path` (e.g. `&["price"]` or `&["meta", "tier"]`).
    pub fn get(&self, path: &[&str]) -> Option<&Scalar> {
        self.0
            .iter()
            .find(|(p, _)| p.as_slice() == path)
            .map(|(_, s)| s)
    }

}

impl<T: Queryable> Witness<T> {
    /// Hydrates a full entity, filling required siblings of present objects
    /// with type-appropriate defaults and leaving unconstrained options absent.
    pub fn materialize(&self) -> Result<T, DecodeError> {
        self.complete()?
            .ok_or_else(|| DecodeError::new("inconsistent optional object"))
    }

    // None rules out an impossible assignment. A decode error instead means
    // that we could not construct a representative, so no proof follows.
    fn complete(&self) -> Result<Option<T>, DecodeError> {
        let schema = T::schema();
        let mut scalars = Vec::with_capacity(schema.columns.len());
        for (idx, col) in schema.columns.iter().enumerate() {
            let required = !col.nullable
                || col.required_in.is_some_and(|depth| {
                    let parent = &col.path[..depth];
                    self.0.iter().any(|(path, value)| {
                        path.starts_with(parent) && !matches!(value, Scalar::Null)
                    })
                });
            scalars.push(match self.get(&col.path) {
                Some(Scalar::Null) if required => return Ok(None),
                Some(value) => value.clone(),
                None if !required => Scalar::Null,
                None => T::visit_column(FieldId(idx as u16), DefaultColumnScalar(col)).ok_or_else(
                    || {
                        DecodeError::new(format!(
                            "cannot synthesize default for {}",
                            col.path.join(".")
                        ))
                    },
                )?,
            });
        }
        T::try_from_row(&mut scalars.into_iter()).map(Some)
    }
}

/// Whether some row of `T` satisfies a filter, with an example row when one was found.
pub enum Satisfiability<T> {
    Satisfiable(Witness<T>),
    Unsatisfiable,
    Unknown,
}

impl<T> Satisfiability<T> {
    pub fn witness(&self) -> Option<&Witness<T>> {
        match self {
            Self::Satisfiable(w) => Some(w),
            _ => None,
        }
    }

    fn absence(self) -> Proof<T> {
        match self {
            Self::Unsatisfiable => Proof::Proven,
            Self::Satisfiable(w) => Proof::Counterexample(w),
            Self::Unknown => Proof::Unknown,
        }
    }
}

impl<T: Queryable> Satisfiability<T> {
    /// Hydrates a concrete entity when `self` is [`Satisfiability::Satisfiable`].
    pub fn materialize(&self) -> Result<Option<T>, DecodeError> {
        match self {
            Self::Satisfiable(w) => w.materialize().map(Some),
            _ => Ok(None),
        }
    }
}

/// Whether a claim about rows of `T` holds, with a row that refutes it when one was found.
pub enum Proof<T> {
    Proven,
    Counterexample(Witness<T>),
    Unknown,
}

impl<T> Proof<T> {
    pub fn counterexample(&self) -> Option<&Witness<T>> {
        match self {
            Self::Counterexample(w) => Some(w),
            _ => None,
        }
    }
}

impl<T: Queryable> Proof<T> {
    /// Hydrates a concrete counterexample entity when `self` is [`Proof::Counterexample`].
    pub fn materialize_counterexample(&self) -> Result<Option<T>, DecodeError> {
        match self {
            Self::Counterexample(w) => w.materialize().map(Some),
            _ => Ok(None),
        }
    }
}

/// How the rows of `T` a filter accepts differ from another filter's.
pub struct Comparison<T> {
    /// Accepted by the new filter only.
    pub added: Satisfiability<T>,
    /// Accepted by the original filter only.
    pub removed: Satisfiability<T>,
}

// The entity type is a marker here, so these hold for every `T`. A derive would require
// the entity itself to be `Clone`, `Debug` and `Eq`.
impl<T> Clone for Satisfiability<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Satisfiable(w) => Self::Satisfiable(w.clone()),
            Self::Unsatisfiable => Self::Unsatisfiable,
            Self::Unknown => Self::Unknown,
        }
    }
}

impl<T> fmt::Debug for Satisfiability<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Satisfiable(w) => f.debug_tuple("Satisfiable").field(w).finish(),
            Self::Unsatisfiable => f.write_str("Unsatisfiable"),
            Self::Unknown => f.write_str("Unknown"),
        }
    }
}

impl<T> PartialEq for Satisfiability<T> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Satisfiable(a), Self::Satisfiable(b)) => a == b,
            (Self::Unsatisfiable, Self::Unsatisfiable) | (Self::Unknown, Self::Unknown) => true,
            _ => false,
        }
    }
}

impl<T> Eq for Satisfiability<T> {}

impl<T> Clone for Proof<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Proven => Self::Proven,
            Self::Counterexample(w) => Self::Counterexample(w.clone()),
            Self::Unknown => Self::Unknown,
        }
    }
}

impl<T> fmt::Debug for Proof<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Proven => f.write_str("Proven"),
            Self::Counterexample(w) => f.debug_tuple("Counterexample").field(w).finish(),
            Self::Unknown => f.write_str("Unknown"),
        }
    }
}

impl<T> PartialEq for Proof<T> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Counterexample(a), Self::Counterexample(b)) => a == b,
            (Self::Proven, Self::Proven) | (Self::Unknown, Self::Unknown) => true,
            _ => false,
        }
    }
}

impl<T> Eq for Proof<T> {}

impl<T> Clone for Comparison<T> {
    fn clone(&self) -> Self {
        Self {
            added: self.added.clone(),
            removed: self.removed.clone(),
        }
    }
}

impl<T> fmt::Debug for Comparison<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Comparison")
            .field("added", &self.added)
            .field("removed", &self.removed)
            .finish()
    }
}

impl<T> PartialEq for Comparison<T> {
    fn eq(&self, other: &Self) -> bool {
        self.added == other.added && self.removed == other.removed
    }
}

impl<T> Eq for Comparison<T> {}

pub trait Verify {
    /// The row type the filter is about. Witnesses and counterexamples materialize into it.
    type Entity;

    fn is_satisfiable(&self) -> Satisfiability<Self::Entity>;
    fn is_subset_of(&self, other: &Self) -> Proof<Self::Entity>;
    fn is_disjoint(&self, other: &Self) -> Proof<Self::Entity>;
    fn compare(&self, new: &Self) -> Comparison<Self::Entity>;
}

impl<T: Queryable> Verify for Filter<T> {
    type Entity = T;

    fn is_satisfiable(&self) -> Satisfiability<T> {
        search(self, &Filter::empty(), |a, _| a)
    }
    fn is_subset_of(&self, other: &Self) -> Proof<T> {
        search(self, other, |a, b| a && !b).absence()
    }
    fn is_disjoint(&self, other: &Self) -> Proof<T> {
        search(self, other, |a, b| a && b).absence()
    }
    fn compare(&self, new: &Self) -> Comparison<T> {
        Comparison {
            added: search(self, new, |a, b| b && !a),
            removed: search(self, new, |a, b| a && !b),
        }
    }
}

pub fn is_satisfiable<T: Queryable>(filter: &Filter<T>) -> Satisfiability<T> {
    filter.is_satisfiable()
}

pub fn implies<T: Queryable>(lhs: &Filter<T>, rhs: &Filter<T>) -> Proof<T> {
    lhs.is_subset_of(rhs)
}

pub fn are_equivalent<T: Queryable>(lhs: &Filter<T>, rhs: &Filter<T>) -> Proof<T> {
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
    /// Codes of the rules for which at least one check could not be decided (`Unknown`).
    pub unchecked_codes: Vec<String>,
}

#[cfg(feature = "policy")]
impl PolicyAuditReport {
    /// Whether every rule was checked and no issue was found. A rule the audit could not
    /// decide is in [`unchecked_codes`](Self::unchecked_codes) and keeps the report from
    /// being clean.
    pub fn is_clean(&self) -> bool {
        self.issues.is_empty() && self.unchecked_codes.is_empty()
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
            let Ok(rule_filter) = Filter::<T>::from_arena::<crate::PlanAlgebraError>(|dest| Ok(dest.import_expr(source_arena, expr_id))) else {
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

            // One undecided check leaves the rule unchecked, whatever the other checks found.
            let mut undecided = false;
            match (!&rule_filter).is_satisfiable() {
                Satisfiability::Unsatisfiable => {
                    issues.push(RuleAuditIssue {
                        code: entry.code.clone(),
                        severity: entry.severity,
                        kind: RuleAuditIssueKind::Tautology,
                    });
                    continue;
                }
                Satisfiability::Unknown => undecided = true,
                Satisfiability::Satisfiable(_) => {}
            }

            let mut redundant = false;
            let mut implied_by_musts = false;
            if !prior_must_codes.is_empty() {
                match acc_must.is_subset_of(&rule_filter) {
                    Proof::Proven => implied_by_musts = true,
                    Proof::Unknown => undecided = true,
                    Proof::Counterexample(_) => {}
                }
            }
            if implied_by_musts {
                issues.push(RuleAuditIssue {
                    code: entry.code.clone(),
                    severity: entry.severity,
                    kind: RuleAuditIssueKind::RedundantWithPrior {
                        implied_by_codes: prior_must_codes.clone(),
                    },
                });
                redundant = true;
            } else if entry.severity == RuleSeverity::Warn {
                let mut implied_by = None;
                for (prior_code, warn) in &prior_warns {
                    match warn.is_subset_of(&rule_filter) {
                        Proof::Proven => {
                            implied_by = Some(prior_code);
                            break;
                        }
                        Proof::Unknown => undecided = true,
                        Proof::Counterexample(_) => {}
                    }
                }
                if let Some(prior_code) = implied_by {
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
                        Satisfiability::Unknown => undecided = true,
                    }
                }
                RuleSeverity::Warn => {
                    if !redundant {
                        prior_warns.push((entry.code.clone(), rule_filter));
                    }
                }
            }
            if undecided {
                unchecked_codes.push(entry.code.clone());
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
        default_domain_scalar(self.0)
    }

    fn column<C: ColumnType>(self, _: impl Fn(&T) -> &C) -> Self::Out {
        if let Some(s) = default_domain_scalar(self.0) {
            if C::try_from_scalar(s.clone()).is_ok() {
                return Some(s);
            }
        }
        let candidates = match self.0.ty {
            ColType::Bool => vec![Scalar::Bool(false), Scalar::Bool(true)],
            ColType::U64 => vec![Scalar::U64(0), Scalar::U64(1)],
            ColType::I64 => vec![Scalar::I64(0), Scalar::I64(1)],
            ColType::F64 => vec![Scalar::F64(Real(0.0)), Scalar::F64(Real(1.0))],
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
            ColType::Vector(dim) => vec![Scalar::Vector(crate::ir::VectorData::from_slice(&vec![
                0.0f32;
                usize::from(dim)
            ]))],
        };
        candidates
            .into_iter()
            .find(|s| C::try_from_scalar(s.clone()).is_ok())
    }
}

fn default_domain_scalar(col: &crate::entity::ColumnDef) -> Option<Scalar> {
    match col.domain {
        ScalarDomain::Bool => Some(Scalar::Bool(false)),
        ScalarDomain::Signed { min, max } => Some(Scalar::I64(0i64.clamp(min, max))),
        ScalarDomain::Unsigned { min, max } => Some(Scalar::U64(0u64.clamp(min, max))),
        ScalarDomain::F32 | ScalarDomain::F64 => Some(Scalar::F64(Real(0.0))),
        ScalarDomain::Decimal => Some(Scalar::Decimal(Decimal::ZERO)),
        ScalarDomain::Char => Some(Scalar::Str("a".into())),
        ScalarDomain::Text => Some(Scalar::Str(String::new())),
        ScalarDomain::Bytes => Some(Scalar::Bytes(Vec::new())),
        ScalarDomain::Date { min, max } => Some(Scalar::Date(0i32.clamp(min, max))),
        ScalarDomain::Timestamp { min, max } => Some(Scalar::Timestamp(0i64.clamp(min, max))),
        ScalarDomain::Uuid => Some(Scalar::Uuid(0)),
        ScalarDomain::Enum(variants) => {
            (!variants.is_empty()).then_some(Scalar::Sym(SymVal { ord: 0, variants }))
        }
        ScalarDomain::Vector(dim) => Some(Scalar::Vector(crate::ir::VectorData::from_slice(&vec![
            0.0f32;
            usize::from(dim)
        ]))),
        ScalarDomain::Custom => None,
    }
}

struct DomainSamples {
    values: Vec<Scalar>,
    /// True iff `values` is order-type complete for `k = density` over this column's Rust domain.
    complete: bool,
}

struct Representatives<'a> {
    col: &'a crate::entity::ColumnDef,
    constraints: &'a FieldConstraints,
    density: usize,
}

impl<T: Queryable> ColumnVisitor<T> for Representatives<'_> {
    type Out = Option<DomainSamples>;

    fn indirect(self, _: FieldId) -> Self::Out {
        sample_for_domain(self.col, self.constraints, self.density, &|s| {
            self.col.domain.contains(s)
        })
    }

    fn column<C: ColumnType>(self, _: impl Fn(&T) -> &C) -> Self::Out {
        sample_for_domain(self.col, self.constraints, self.density, &|s| {
            C::try_from_scalar(s.clone()).is_ok()
        })
    }
}

fn sample_for_domain(
    col: &crate::entity::ColumnDef,
    constraints: &FieldConstraints,
    density: usize,
    accept_non_null: &dyn Fn(&Scalar) -> bool,
) -> Option<DomainSamples> {
    let k = density.max(1);
    let mut values = BTreeSet::new();
    if col.nullable {
        values.insert(Scalar::Null);
    }
    let mut complete = !matches!(col.domain, ScalarDomain::Custom)
        && (!col.validates || matches!(col.domain, ScalarDomain::F32 | ScalarDomain::F64));
    let push_valid = |s: Scalar, set: &mut BTreeSet<Scalar>, comp: &mut bool| {
        if accept_non_null(&s) {
            set.insert(s);
        } else {
            *comp = false;
        }
    };

    match col.domain {
        ScalarDomain::Bool => {
            push_valid(Scalar::Bool(false), &mut values, &mut complete);
            push_valid(Scalar::Bool(true), &mut values, &mut complete);
        }
        ScalarDomain::Enum(variants) => {
            for ord in 0..variants.len() {
                push_valid(
                    Scalar::Sym(SymVal {
                        ord: ord as u16,
                        variants,
                    }),
                    &mut values,
                    &mut complete,
                );
            }
        }
        ScalarDomain::Signed { min, max } => {
            let mut cuts = Vec::new();
            for s in &constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::I64(n) => cuts.push(*n),
                    _ => return None,
                }
            }
            for n in sample_integers(min, max, cuts, k) {
                push_valid(Scalar::I64(n), &mut values, &mut complete);
            }
        }
        ScalarDomain::Unsigned { min, max } => {
            let mut cuts = Vec::new();
            for s in &constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::U64(n) => cuts.push(*n),
                    _ => return None,
                }
            }
            for n in sample_integers(min, max, cuts, k) {
                push_valid(Scalar::U64(n), &mut values, &mut complete);
            }
        }
        ScalarDomain::Date { min, max } => {
            let mut cuts = Vec::new();
            for s in &constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::Date(n) => cuts.push(*n),
                    _ => return None,
                }
            }
            for n in sample_integers(min, max, cuts, k) {
                push_valid(Scalar::Date(n), &mut values, &mut complete);
            }
        }
        ScalarDomain::Timestamp { min, max } => {
            let mut cuts = Vec::new();
            for s in &constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::Timestamp(n) => cuts.push(*n),
                    _ => return None,
                }
            }
            for n in sample_integers(min, max, cuts, k) {
                push_valid(Scalar::Timestamp(n), &mut values, &mut complete);
            }
        }
        ScalarDomain::Uuid => {
            let mut cuts = Vec::new();
            for s in &constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::Uuid(u) => cuts.push(*u),
                    _ => return None,
                }
            }
            for u in sample_integers(0, u128::MAX, cuts, k) {
                push_valid(Scalar::Uuid(u), &mut values, &mut complete);
            }
        }
        ScalarDomain::Decimal => {
            let mut cuts = Vec::new();
            for s in &constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::Decimal(d) => cuts.push(*d),
                    _ => return None,
                }
            }
            for d in sample_ordered(cuts, k, Decimal::ZERO, Decimal::next_down, Decimal::next_up) {
                push_valid(Scalar::Decimal(d), &mut values, &mut complete);
            }
        }
        ScalarDomain::F32 => {
            let mut cuts = Vec::new();
            for s in &constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::F64(r) if r.is_finite() => push_f32_bracket_ranks(r.0, &mut cuts),
                    _ => return None,
                }
            }
            for rank in sample_integers(-F32_MAX_RANK, F32_MAX_RANK, cuts, k) {
                let v = f64::from(rank_to_f32(rank));
                push_valid(Scalar::F64(Real(v)), &mut values, &mut complete);
            }
        }
        ScalarDomain::F64 => {
            let mut cuts = Vec::new();
            for s in &constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::F64(r) if r.is_finite() => cuts.push(f64_to_rank(r.0)),
                    _ => return None,
                }
            }
            for rank in sample_integers(-F64_MAX_RANK, F64_MAX_RANK, cuts, k) {
                let v = rank_to_f64(rank);
                push_valid(Scalar::F64(Real(v)), &mut values, &mut complete);
            }
        }
        ScalarDomain::Char => {
            if constraints.uses_affix() {
                return None;
            }
            let mut cuts = Vec::new();
            for s in &constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::Str(st) => {
                        let mut chars = st.chars();
                        if let (Some(ch), None) = (chars.next(), chars.next()) {
                            cuts.push(ch);
                        } else if let Some(first) = st.chars().next() {
                            cuts.push(first);
                        }
                    }
                    _ => return None,
                }
            }
            for ch in sample_chars(&cuts, k) {
                push_valid(Scalar::Str(ch.to_string()), &mut values, &mut complete);
            }
        }
        ScalarDomain::Text => {
            let mut exact_cuts = Vec::new();
            for s in &constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::Str(st) => exact_cuts.push(st.clone()),
                    _ => return None,
                }
            }
            if constraints.uses_affix() {
                if constraints.uses_order || k > 1 {
                    return None;
                }
                for st in sample_strings_affix(
                    &exact_cuts,
                    &constraints.prefixes,
                    &constraints.suffixes,
                )? {
                    push_valid(Scalar::Str(st), &mut values, &mut complete);
                }
            } else {
                for st in sample_strings_order(&exact_cuts, k) {
                    push_valid(Scalar::Str(st), &mut values, &mut complete);
                }
            }
        }
        ScalarDomain::Bytes => {
            let mut cuts = Vec::new();
            for s in &constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::Bytes(b) => cuts.push(b.clone()),
                    _ => return None,
                }
            }
            for b in sample_bytes_order(&cuts, k) {
                push_valid(Scalar::Bytes(b), &mut values, &mut complete);
            }
        }
        ScalarDomain::Custom => {
            complete = false;
            for s in &constraints.cuts {
                if !matches!(s, Scalar::Null | Scalar::Invalid(_) | Scalar::List(_)) {
                    push_valid(s.clone(), &mut values, &mut complete);
                }
            }
            match col.ty {
                ColType::I64 => {
                    let cuts = constraints
                        .cuts
                        .iter()
                        .filter_map(|s| match s {
                            Scalar::I64(n) => Some(*n),
                            _ => None,
                        })
                        .collect();
                    for n in sample_integers(i64::MIN, i64::MAX, cuts, k) {
                        push_valid(Scalar::I64(n), &mut values, &mut complete);
                    }
                }
                ColType::U64 => {
                    let cuts = constraints
                        .cuts
                        .iter()
                        .filter_map(|s| match s {
                            Scalar::U64(n) => Some(*n),
                            _ => None,
                        })
                        .collect();
                    for n in sample_integers(u64::MIN, u64::MAX, cuts, k) {
                        push_valid(Scalar::U64(n), &mut values, &mut complete);
                    }
                }
                _ => return None,
            }
        }
        ScalarDomain::Vector(_) => return None,
    }

    Some(DomainSamples {
        values: values.into_iter().collect(),
        complete,
    })
}

const F32_MAX_RANK: i128 = 0x7f7f_ffff;
const F64_MAX_RANK: i128 = 0x7fef_ffff_ffff_ffff;

fn f32_to_rank(v: f32) -> i128 {
    debug_assert!(v.is_finite());
    if v == 0.0 {
        0
    } else if v > 0.0 {
        i128::from(v.to_bits())
    } else {
        -i128::from((-v).to_bits())
    }
}

fn rank_to_f32(rank: i128) -> f32 {
    debug_assert!((-F32_MAX_RANK..=F32_MAX_RANK).contains(&rank));
    if rank == 0 {
        0.0
    } else if rank > 0 {
        f32::from_bits(rank as u32)
    } else {
        -f32::from_bits((-rank) as u32)
    }
}

fn push_f32_bracket_ranks(v: f64, out: &mut Vec<i128>) {
    if v >= f64::from(f32::MAX) {
        out.push(F32_MAX_RANK);
        return;
    }
    if v <= f64::from(f32::MIN) {
        out.push(-F32_MAX_RANK);
        return;
    }
    let approx = v as f32;
    let approx_w = f64::from(approx);
    let r = f32_to_rank(approx);
    out.push(r);
    if approx_w < v && r < F32_MAX_RANK {
        out.push(r + 1);
    } else if approx_w > v && r > -F32_MAX_RANK {
        out.push(r - 1);
    }
}

fn f64_to_rank(v: f64) -> i128 {
    debug_assert!(v.is_finite());
    if v == 0.0 {
        0
    } else if v > 0.0 {
        i128::from(v.to_bits())
    } else {
        -i128::from((-v).to_bits())
    }
}

fn rank_to_f64(rank: i128) -> f64 {
    debug_assert!((-F64_MAX_RANK..=F64_MAX_RANK).contains(&rank));
    if rank == 0 {
        0.0
    } else if rank > 0 {
        f64::from_bits(rank as u64)
    } else {
        -f64::from_bits((-rank) as u64)
    }
}

/// With k comparable fields, at most k distinct values can occupy any open
/// interval between literals. Keep every cut and walk the actual domain up
/// to k steps into each gap. Adjacent cuts have no representatives between them.
fn sample_ordered<T: Ord + Copy>(
    mut cuts: Vec<T>,
    k: usize,
    anchor: T,
    previous: impl Fn(T) -> Option<T>,
    next: impl Fn(T) -> Option<T>,
) -> BTreeSet<T> {
    cuts.sort_unstable();
    cuts.dedup();
    let mut out = BTreeSet::new();
    let Some(&first) = cuts.first() else {
        out.extend(std::iter::successors(Some(anchor), |&x| next(x)).take(k));
        let remaining = k - out.len();
        out.extend(std::iter::successors(previous(anchor), |&x| previous(x)).take(remaining));
        return out;
    };
    out.extend(std::iter::successors(previous(first), |&x| previous(x)).take(k));
    for (i, &cut) in cuts.iter().enumerate() {
        out.insert(cut);
        let upper = cuts.get(i + 1);
        out.extend(
            std::iter::successors(next(cut), |&x| next(x))
                .take_while(|x| upper.is_none_or(|end| x < end))
                .take(k),
        );
    }
    out
}

fn sample_integers<T>(min: T, max: T, mut cuts: Vec<T>, k: usize) -> BTreeSet<T>
where
    T: Ord + Copy + From<u8> + std::ops::Add<Output = T> + std::ops::Sub<Output = T>,
{
    cuts.retain(|&x| (min..=max).contains(&x));
    sample_ordered(
        cuts,
        k,
        T::from(0).clamp(min, max),
        |x| (x > min).then(|| x - T::from(1)),
        |x| (x < max).then(|| x + T::from(1)),
    )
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
    let cuts = raw_cuts.iter().copied().map(char_to_dense).collect();
    sample_integers(0, max_d, cuts, k)
        .into_iter()
        .filter_map(dense_to_char)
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
        let cmp = |ord: std::cmp::Ordering, op: crate::ir::CmpOp| match op {
            crate::ir::CmpOp::Eq => ord.is_eq(),
            crate::ir::CmpOp::Ne => ord.is_ne(),
            crate::ir::CmpOp::Lt => ord.is_lt(),
            crate::ir::CmpOp::Le => ord.is_le(),
            crate::ir::CmpOp::Gt => ord.is_gt(),
            crate::ir::CmpOp::Ge => ord.is_ge(),
        };
        return Some(match known {
            crate::ir::KnownExpr::Field(f) => row[f.0 as usize] == Scalar::Bool(true),
            crate::ir::KnownExpr::Signed(f, op, rhs) => match &row[f.0 as usize] {
                Scalar::I64(lhs) => cmp(lhs.cmp(&rhs), op),
                _ => false,
            },
            crate::ir::KnownExpr::Unsigned(f, op, rhs) => match &row[f.0 as usize] {
                Scalar::U64(lhs) => cmp(lhs.cmp(&rhs), op),
                _ => false,
            },
        });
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

/// Whether two columns compared with each other can share sampling points. Columns of one
/// domain always can. Integer columns of different widths can, because their bounds become
/// shared cuts. Any other pair is left undecided.
fn domains_link(a: &crate::entity::ColumnDef, b: &crate::entity::ColumnDef) -> bool {
    a.domain == b.domain
        || matches!(
            (a.domain, b.domain),
            (ScalarDomain::Signed { .. }, ScalarDomain::Signed { .. })
                | (ScalarDomain::Unsigned { .. }, ScalarDomain::Unsigned { .. })
        )
}

/// The least and greatest value of an integer domain, as cut points.
fn domain_bounds(domain: ScalarDomain) -> Vec<Scalar> {
    match domain {
        ScalarDomain::Signed { min, max } => vec![Scalar::I64(min), Scalar::I64(max)],
        ScalarDomain::Unsigned { min, max } => vec![Scalar::U64(min), Scalar::U64(max)],
        _ => Vec::new(),
    }
}

fn search<T: Queryable>(
    a: &Filter<T>,
    b: &Filter<T>,
    test: fn(bool, bool) -> bool,
) -> Satisfiability<T> {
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
        if schema.col(u).ty != schema.col(v).ty || !domains_link(schema.col(u), schema.col(v)) {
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
            // Members whose ranges differ sample around every member's bounds. A value of
            // one member then always has a representative that the other members sample.
            let first = schema.col(members[0]).domain;
            if members.iter().any(|&m| schema.col(m).domain != first) {
                for &m in members {
                    shared.cuts.extend(domain_bounds(schema.col(m).domain));
                }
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
    let mut all_complete = true;
    for (id, (fc, density)) in &merged_constraints {
        let col = schema.col(*id);
        let Some(sampled) = T::visit_column(
            *id,
            Representatives {
                col,
                constraints: fc,
                density: *density,
            },
        ) else {
            return Unknown;
        };
        all_complete &= sampled.complete;
        let values = sampled.values;
        if values.is_empty() {
            return if all_complete { Unsatisfiable } else { Unknown };
        }
        if values.len() > PRODUCT_BUDGET / size {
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
            let witness = Witness::<T>(fields, PhantomData);
            let entity = match witness.complete() {
                Ok(None) => continue,
                Ok(Some(entity)) => entity,
                Err(_) => {
                    all_complete = false;
                    continue;
                }
            };
            match (a.matches(&entity), b.matches(&entity)) {
                (Ok(x), Ok(y)) if test(x, y) => return Satisfiable(witness),
                _ => all_complete = false,
            }
        }
    }
    if all_complete {
        Unsatisfiable
    } else {
        Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::CmpOp;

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

    #[derive(Queryable)]
    struct Audit {
        note: Option<String>,
        actor: String,
        score: i64,
    }

    #[derive(Queryable)]
    struct Event {
        id: i64,
        audit: Option<Audit>,
    }

    #[derive(Queryable)]
    struct Envelope {
        event: Option<Event>,
    }

    #[test]
    fn optional_ancestors_follow_present_descendants_in_both_frontends() {
        let explicit = filter!(Envelope => |e| e.event.audit.score == Some(5));
        let plain = Envelope::filter(|e| e.event.audit.score == Some(5));
        let row = explicit
            .is_satisfiable()
            .materialize()
            .unwrap()
            .unwrap();
        assert!(plain.matches(&row).unwrap());
        assert!(row.event.unwrap().audit.unwrap().note.is_none());

        let missing = Envelope::filter(|e| e.event.is_none());
        assert_eq!(missing.is_disjoint(&explicit), Proof::Proven);
        let parent_only = Envelope::filter(|e| e.event.is_some() && e.event.audit.is_none());
        let row = parent_only
            .is_satisfiable()
            .materialize()
            .unwrap()
            .unwrap();
        assert!(row.event.unwrap().audit.is_none());
    }

    #[test]
    fn ordered_representatives_cover_short_intervals_at_both_extremes() {
        for (min, max) in [(0_u8, 5), (250, 255)] {
            for mask in 0..64 {
                let cuts: Vec<_> = (min..=max)
                    .filter(|x| mask & (1 << (x - min)) != 0)
                    .collect();
                for k in 1..=3 {
                    let samples = sample_integers(min, max, cuts.clone(), k);
                    for cut in &cuts {
                        assert!(samples.contains(cut));
                    }
                    for gap in 0..=cuts.len() {
                        let in_gap = |x: &u8| cuts.binary_search(x) == Err(gap);
                        let available = (min..=max).filter(in_gap).count();
                        assert_eq!(
                            samples.iter().copied().filter(in_gap).count(),
                            available.min(k)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn witnesses_respect_optional_objects_and_independently_optional_children() {
        let absent = Event::filter(|e| e.audit.is_none());
        let scored = Event::filter(|e| e.audit.score == Some(5));
        let impossible = Event::filter(|e| e.audit.is_none() && e.audit.score == Some(5));
        assert_eq!(impossible.is_satisfiable(), Satisfiability::Unsatisfiable);
        assert_eq!(absent.is_disjoint(&scored), Proof::Proven);
        let row = absent
            .compare(&scored)
            .added
            .materialize()
            .unwrap()
            .unwrap();
        assert!(!absent.matches(&row).unwrap());
        assert!(scored.matches(&row).unwrap());
        assert!(row.audit.unwrap().note.is_none());
        let row = absent
            .is_satisfiable()
            .materialize()
            .unwrap()
            .unwrap();
        assert!(row.audit.is_none());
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
        let entity = sat.materialize().unwrap().expect("satisfiable witness");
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
        let deal = fits.is_satisfiable().materialize().unwrap().unwrap();
        assert_eq!((deal.min_price, deal.max_price, deal.ceiling), (11, 12, 13));
    }

    /// `min_price < quota`, where `min_price` is `i64` and `quota` is `u8`. A closure cannot
    /// compare columns of two integer types, so the test builds the comparison directly, as a
    /// bridge from another policy language does.
    fn price_below_quota(extra: Option<(CmpOp, i64)>) -> Filter<Deal> {
        let field = |name: &str| {
            let index = Deal::schema().columns.iter().position(|c| c.path == [name]).unwrap();
            FieldId(index as u16)
        };
        Filter::try_from_expr(|b| {
            let price = b.intern(N::Field(field("min_price")));
            let quota = b.intern(N::Field(field("quota")));
            let below = b.intern(N::Cmp(CmpOp::Lt, price, quota));
            match extra {
                None => below,
                Some((op, value)) => {
                    let literal = b.compare_literal(op, price, Scalar::I64(value));
                    b.mk_and(below, literal)
                }
            }
        })
        .unwrap()
    }

    #[test]
    fn columns_of_different_integer_widths_share_sampling_points() {
        let nothing = Deal::filter(|_| false);
        let admits = |f: &Filter<Deal>, price: i64, quota: u8| {
            let deal = Deal {
                id: 1,
                status: Status::Draft,
                min_price: price,
                max_price: 0,
                ceiling: 0,
                margin: Decimal::from(1),
                code: String::new(),
                quota,
                note: None,
            };
            f.matches(&deal).unwrap()
        };

        // A literal outside the narrow column's range must not hide the rows the rule admits.
        for extra in [None, Some((CmpOp::Ne, 1000)), Some((CmpOp::Lt, 1000)), Some((CmpOp::Ne, -1000))] {
            let rule = price_below_quota(extra);
            assert!(admits(&rule, 0, 1));
            let found = rule.is_satisfiable().materialize().unwrap().expect("a row the rule admits");
            assert!(admits(&rule, found.min_price, found.quota));
            assert!(nothing.compare(&rule).added.witness().is_some());
            assert!(matches!(rule.is_subset_of(&nothing), Proof::Counterexample(_)));
        }

        // The only prices below a quota that are also above 253 are 254 with a quota of 255.
        let top = price_below_quota(Some((CmpOp::Gt, 253)));
        let found = top.is_satisfiable().materialize().unwrap().unwrap();
        assert_eq!((found.min_price, found.quota), (254, 255));

        // No `u8` exceeds 255, and no price below one is 255 or more.
        assert_eq!(price_below_quota(Some((CmpOp::Ge, 255))).is_satisfiable(), Satisfiability::Unsatisfiable);
        // A negative price is below every quota.
        let negative = price_below_quota(Some((CmpOp::Lt, -5)));
        assert!(negative.is_satisfiable().materialize().unwrap().unwrap().min_price < -5);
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
        let deal = affix.is_satisfiable().materialize().unwrap().unwrap();
        assert!(affix.matches(&deal).unwrap());
    }

    #[derive(Clone, Debug, PartialEq, Queryable)]
    struct FloatAndDecimalProbe {
        gain: f32,
        gain_b: f32,
        wide_a: f64,
        wide_b: f64,
        dec_a: Decimal,
        dec_b: Decimal,
        letter: char,
    }

    #[test]
    fn f32_ulp_boundary_subnormals_and_decimal_96bit_intervals_are_sound_and_complete() {
        // 1. Exact P0.2 `f32` `2^24` ULP boundary (`16_777_216.0_f32` -> next representable is `16_777_218.0_f32`):
        let above_2p24 = FloatAndDecimalProbe::filter(|s| s.gain > 16_777_216.0_f32);
        let witness = above_2p24
            .is_satisfiable()
            .materialize()
            .unwrap()
            .expect("must find witness >= 16_777_218.0_f32");
        assert!(above_2p24.matches(&witness).unwrap());
        assert!(witness.gain >= 16_777_218.0_f32);

        // Between `16_777_216.0_f32` and `16_777_218.0_f32`, NO `f32` exists -> truly Unsatisfiable!
        let squeezed_f32 = FloatAndDecimalProbe::filter(|s| {
            s.gain > 16_777_216.0_f32 && s.gain < 16_777_218.0_f32
        });
        assert_eq!(squeezed_f32.is_satisfiable(), Satisfiability::Unsatisfiable);

        // Subnormal `f32` chain (`0.0 < gain < gain_b < f32::from_bits(3)` has bits {1, 2} -> Satisfiable!):
        let sub_3 = f32::from_bits(3);
        let subnormal_chain = FloatAndDecimalProbe::filter(move |s| {
            s.gain > 0.0_f32 && s.gain < s.gain_b && s.gain_b < sub_3
        });
        let sub_w = subnormal_chain
            .is_satisfiable()
            .materialize()
            .unwrap()
            .expect("subnormal f32 chain witness");
        assert!(subnormal_chain.matches(&sub_w).unwrap());

        // 2. Exact P0.2 `Decimal` `10 < a && a < b && b < 11` (and high-magnitude `10^27 < a < b < 10^27 + 1`):
        let dec_chain = FloatAndDecimalProbe::filter(|s| {
            s.dec_a > Decimal::from(10)
                && s.dec_a < s.dec_b
                && s.dec_b < Decimal::from(11)
        });
        let dec_w = dec_chain
            .is_satisfiable()
            .materialize()
            .unwrap()
            .expect("must find witness in (10, 11)");
        assert!(dec_chain.matches(&dec_w).unwrap());

        let huge_lo = Decimal::try_new(10i128.pow(27), 0).unwrap();
        let huge_hi = Decimal::try_new(10i128.pow(27) + 1, 0).unwrap();
        let huge_chain = FloatAndDecimalProbe::filter(move |s| {
            s.dec_a > huge_lo && s.dec_a < s.dec_b && s.dec_b < huge_hi
        });
        let huge_w = huge_chain
            .is_satisfiable()
            .materialize()
            .unwrap()
            .expect("must find witness in (10^27, 10^27 + 1) at scale 1");
        assert!(huge_chain.matches(&huge_w).unwrap());

        // A high-precision interval with room for two ordered values, even
        // when a fixed-width arithmetic stride would exceed the mantissa.
        let ceiling = Decimal::try_new(6 * 10i128.pow(28) + 1, 27).unwrap();
        let interval = FloatAndDecimalProbe::filter(move |s| {
            s.dec_a > Decimal::ZERO && s.dec_a < s.dec_b && s.dec_b < ceiling
        });
        let row = interval
            .is_satisfiable()
            .materialize()
            .unwrap()
            .unwrap();
        assert!(interval.matches(&row).unwrap());

        // Verify `Decimal::next_up` / `next_down` round-trip across tricky 96-bit scale boundaries:
        let tricky = [
            Decimal::ZERO,
            Decimal::from(8),
            Decimal::from(10),
            Decimal::from(-10),
            Decimal::try_new(Decimal::MAX_MANTISSA, 28).unwrap(),
            Decimal::try_new(Decimal::MAX_MANTISSA, 1).unwrap(),
            Decimal::try_new(-Decimal::MAX_MANTISSA, 28).unwrap(),
        ];
        for d in tricky {
            let up = d.next_up().expect("below MAX");
            assert!(up > d);
            assert_eq!(up.next_down(), Some(d), "round-trip up/down failed at {d}");
            let down = d.next_down().expect("above MIN");
            assert!(down < d);
            assert_eq!(down.next_up(), Some(d), "round-trip down/up failed at {d}");
        }
        assert_eq!(Decimal::MAX.next_up(), None);
        assert_eq!(Decimal::MIN.next_down(), None);

        // Adjacent ULP Decimal squeeze (`d < a < d.next_up()`) is genuinely Unsatisfiable:
        let d10 = Decimal::from(10);
        let d10_next = d10.next_up().unwrap();
        let squeezed_dec = FloatAndDecimalProbe::filter(move |s| {
            s.dec_a > d10 && s.dec_a < d10_next
        });
        assert_eq!(squeezed_dec.is_satisfiable(), Satisfiability::Unsatisfiable);

        // 3. `char` witness materialization (`letter != 'a'` -> valid 1-Unicode-scalar `char` witness):
        let char_ne = FloatAndDecimalProbe::filter(|s| s.letter != 'a');
        let cw = char_ne
            .is_satisfiable()
            .materialize()
            .unwrap()
            .unwrap();
        assert_ne!(cw.letter, 'a');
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
        assert!(report.unchecked_codes.is_empty());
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

    #[cfg(feature = "policy")]
    #[test]
    fn an_audit_with_an_undecided_rule_is_not_clean() {
        // `contains` is outside what the audit decides.
        let undecided = Deal::policy()
            .must("MENTIONS_X", "code mentions x", |d| d.code.contains("x"))
            .unwrap();
        let report = undecided.audit_rules();
        assert!(report.issues.is_empty());
        assert_eq!(report.unchecked_codes, ["MENTIONS_X"]);
        assert!(!report.is_clean());

        // A decided rule beside an undecided one leaves exactly that one unchecked, once.
        let mixed = Deal::policy()
            .must("POSITIVE_MIN", "min_price >= 100", |d| d.min_price >= 100)
            .unwrap()
            .must("MENTIONS_X", "code mentions x", |d| d.code.contains("x"))
            .unwrap()
            .warn("CAPPED", "ceiling < 500", |d| d.ceiling < 500)
            .unwrap();
        let report = mixed.audit_rules();
        assert_eq!(report.unchecked_codes, ["MENTIONS_X"]);
        assert!(!report.is_clean());

        let decided = Deal::policy()
            .must("POSITIVE_MIN", "min_price >= 100", |d| d.min_price >= 100)
            .unwrap()
            .warn("CAPPED", "ceiling < 500", |d| d.ceiling < 500)
            .unwrap();
        let report = decided.audit_rules();
        assert!(report.unchecked_codes.is_empty());
        assert!(report.is_clean());
    }
}
