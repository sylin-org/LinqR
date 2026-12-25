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
use crate::ir::{ExprId, ExprNode as N, FieldId, LogicalStage, PlanArena, Real, eval_fields};
use crate::policy::{Policy, RuleSeverity};
use crate::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::marker::PhantomData;

const PRODUCT_BUDGET: usize = 65_536;

mod collect;
mod domains;
mod search;
#[cfg(test)]
mod tests;

use collect::*;
use domains::*;
use search::*;

/// Values for a row of `T`, keyed by column path, in schema order.
pub struct Witness<T>(Vec<(Vec<&'static str>, Scalar)>, PhantomData<fn() -> T>);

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
    /// A satisfying row exists, demonstrated by the contained [`Witness`].
    Satisfiable(Witness<T>),
    /// No possible row of `T` can satisfy the filter.
    Unsatisfiable,
    /// The verifier could not decide satisfiability within its search strategy.
    Unknown,
}

impl<T> Satisfiability<T> {
    /// Returns the witness if `self` is [`Satisfiability::Satisfiable`].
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
    /// The claim holds for every possible row of `T`.
    Proven,
    /// The claim is refuted by the contained counterexample [`Witness`].
    Counterexample(Witness<T>),
    /// The verifier could not decide the claim within its search strategy.
    Unknown,
}

impl<T> Proof<T> {
    /// Returns the counterexample witness if `self` is [`Proof::Counterexample`].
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

impl<T: Queryable> Rule<T> {
    /// Search for a possible match without reading a source. The verdict
    /// distinguishes a witness, a proof of impossibility and an undecided search.
    pub fn is_satisfiable(&self) -> Satisfiability<T> {
        search(self, &Rule::empty(), |a, _| a)
    }
    /// Checks whether every row satisfying `self` also satisfies `other`.
    pub fn implies(&self, other: &Self) -> Proof<T> {
        search(self, other, |a, b| a && !b).absence()
    }
    /// Checks whether no row can satisfy both `self` and `other`.
    pub fn is_disjoint(&self, other: &Self) -> Proof<T> {
        search(self, other, |a, b| a && b).absence()
    }
    /// Checks whether `self` and `other` match the exact same set of rows.
    pub fn equivalent(&self, other: &Self) -> Proof<T> {
        search(self, other, |a, b| a != b).absence()
    }
}

// ============================================================================
// Policy Static Rule Auditor (`Policy<T>::audit_rules`)
// ============================================================================

/// Kind of static anomaly detected while auditing rules in a [`Policy`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RuleAuditIssueKind {
    /// This rule alone is unsatisfiable for every possible entity `T`.
    UnsatisfiableRule,
    /// This rule holds for every possible entity `T` (tautology).
    Tautology,
    /// Conjoining this `Must` rule with preceding `Must` rules makes the policy unsatisfiable.
    ContradictsPriorMust {
        /// Codes of the preceding `Must` rules that conflict with this rule.
        prior_codes: Vec<String>,
    },
    /// Preceding rules already imply this rule (`prior => rule`), making it redundant.
    RedundantWithPrior {
        /// Codes of the preceding rules whose conjunction implies this rule.
        implied_by_codes: Vec<String>,
    },
}

/// A single static audit finding for a rule in a [`Policy`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleAuditIssue {
    /// Code of the rule that triggered this finding.
    pub code: String,
    /// Severity of the audited rule.
    pub severity: RuleSeverity,
    /// Specific static anomaly detected for this rule.
    pub kind: RuleAuditIssueKind,
}

/// Summary produced by statically auditing a [`Policy`] with `Policy::audit_rules`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyAuditReport {
    /// Static rule anomalies discovered during the audit.
    pub issues: Vec<RuleAuditIssue>,
    /// Codes of the rules for which at least one check could not be decided (`Unknown`).
    pub unchecked_codes: Vec<String>,
}

impl PolicyAuditReport {
    /// Whether every rule was checked and no issue was found. A rule the audit could not
    /// decide is in [`unchecked_codes`](Self::unchecked_codes) and keeps the report from
    /// being clean.
    pub fn is_clean(&self) -> bool {
        self.issues.is_empty() && self.unchecked_codes.is_empty()
    }
}

impl<T: Queryable> Policy<T> {
    /// Statically audits all `Must` and `Warn` rules in declaration order for unsatisfiable rules,
    /// tautologies, contradictions among required rules, and redundant / shadowed rules.
    pub fn audit_rules(&self) -> PolicyAuditReport {
        let mut issues = Vec::new();
        let mut unchecked_codes = Vec::new();
        let mut acc_must = Rule::<T>::empty();
        let mut prior_must_codes: Vec<String> = Vec::new();
        let mut prior_warns: Vec<(&str, &Rule<T>)> = Vec::new();

        for entry in &self.entries {
            let rule_filter = &entry.rule;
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
            match (!rule_filter).is_satisfiable() {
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
                match acc_must.implies(rule_filter) {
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
                for &(prior_code, warn) in &prior_warns {
                    match warn.implies(rule_filter) {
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
                            implied_by_codes: vec![prior_code.to_owned()],
                        },
                    });
                    redundant = true;
                }
            }

            match entry.severity {
                RuleSeverity::Must => {
                    let combined = &acc_must & rule_filter;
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
                        prior_warns.push((&entry.code, rule_filter));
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
