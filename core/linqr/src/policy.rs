//! Define a rule once and use it for validation, selection and audits.
//!
//! A [`Policy`] gives ordinary rules codes, descriptions and severities. Validate
//! incoming rows, explain a rejection or apply a filter to stored data.
//! Application code supplies the rules and chooses how to handle violations.

use crate::entity::{ColumnDef, Schema};
use crate::ir::{
    ColumnUsage, ExprId, ExprNode, FieldId, LogicalPlan, LogicalStage, PlanArena, Rule, Scalar,
    eval_expr,
};
use crate::query::IntoFilter;
use crate::{CaptureError, EvalError, PlanAlgebraError, Queryable};
use std::borrow::Borrow;
use std::sync::Arc;

pub use crate::ScalarPresenter;
pub use linqr_macros::rules;

/// Enforcement level of a rule inside a [`Policy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleSeverity {
    /// Failure rejects the row during validation and triage.
    Must,
    /// Failure is reported during explanation and audit without rejecting validation.
    Warn,
}

/// Diagnostic record for a single failed policy rule on a row.
#[derive(Debug, Clone, PartialEq)]
pub struct Violation {
    /// Zero-based index of the row within a validated batch, if applicable.
    pub index: Option<usize>,
    /// Unique identifier code of the rule that failed.
    pub code: String,
    /// Severity level of the rule.
    pub severity: RuleSeverity,
    /// Human-readable description of the rule.
    pub description: String,
    /// Evaluated sub-clauses and observed field values explaining the failure.
    pub clauses: Vec<Clause>,
    /// Evaluation error encountered while checking this rule, if any.
    pub error: Option<EvalError>,
}

/// One evaluated predicate clause captured during policy explanation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clause {
    /// Formatted expression text for this clause.
    pub expression: String,
    /// Whether this clause evaluated to `true`.
    pub passed: bool,
    /// Structural schema definitions of the columns referenced by this clause.
    pub columns: Vec<&'static ColumnDef>,
    /// Formatted `(field_label, field_value)` pairs observed on the row.
    pub actual: Vec<(String, String)>,
}

/// Keeps the original input on either a failed decision or an evaluation error.
pub enum Rejected<S> {
    /// One or more required rules failed on the input.
    Violations {
        /// Original submitted value returned to the caller.
        value: S,
        /// Violations collected for the rejected input.
        violations: Vec<Violation>,
    },
    /// Evaluating a rule produced a runtime evaluation error.
    Evaluation {
        /// Original submitted value returned to the caller.
        value: S,
        /// Evaluation error that prevented a policy decision.
        error: EvalError,
    },
}

impl<S> std::fmt::Debug for Rejected<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Violations { violations, .. } => {
                f.debug_tuple("Violations").field(violations).finish()
            }
            Self::Evaluation { error, .. } => f.debug_tuple("Evaluation").field(error).finish(),
        }
    }
}

impl<S> std::fmt::Display for Rejected<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Violations { violations, .. } => {
                let codes: Vec<_> = violations.iter().map(|v| v.code.as_str()).collect();
                write!(f, "policy validation rejected input ({})", codes.join(", "))
            }
            Self::Evaluation { error, .. } => std::fmt::Display::fmt(error, f),
        }
    }
}

impl<S> std::error::Error for Rejected<S> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Evaluation { error, .. } => Some(error),
            Self::Violations { .. } => None,
        }
    }
}

pub(crate) struct RuleEntry<T: Queryable> {
    pub(crate) code: String,
    pub(crate) severity: RuleSeverity,
    description: String,
    pub(crate) rule: Rule<T>,
}

impl<T: Queryable> RuleEntry<T> {
    fn expression(&self) -> ExprId {
        // Each declaration captures one predicate, even for a borrowed rule.test().
        let [LogicalStage::Filter(id)] = self.rule.stages() else {
            unreachable!("a checked predicate capture has one filter")
        };
        *id
    }
}

/// Error returned when adding a rule to a [`Policy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RuleError {
    /// Capturing the rule's predicate closure failed.
    Capture(CaptureError),
    /// Another rule with the same code is already registered in this policy.
    DuplicateCode,
    /// Another rule with an identical predicate is already registered in this policy.
    DuplicatePredicate,
}
impl std::fmt::Display for RuleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Capture(error) => return std::fmt::Display::fmt(error, f),
            Self::DuplicateCode => "a rule with this code already exists",
            Self::DuplicatePredicate => "a rule with this predicate already exists",
        })
    }
}
impl std::error::Error for RuleError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Capture(error) => Some(error),
            _ => None,
        }
    }
}

/// Named rules in declaration order. Composing and narrowing policies
/// shares each declaration, including its captured values.
pub struct Policy<T: Queryable> {
    pub(crate) entries: Vec<Arc<RuleEntry<T>>>,
}

impl<T: Queryable> crate::question::Terminal for Policy<T> {
    fn describe<E: Queryable>(&self, _: &LogicalPlan<E>) -> String {
        "audit".into()
    }

    fn visit_columns(&self, visit: &mut dyn FnMut(FieldId, ColumnUsage)) {
        // A constant failure can end selection. Each independent diagnosis
        // still tests its predicate and prints the fields it reads.
        for entry in &self.entries {
            entry.rule.visit_columns(false, |field, usage| {
                visit(field, usage);
                visit(field, ColumnUsage::Explain);
            });
        }
    }
}

impl<T: Queryable> Clone for Policy<T> {
    fn clone(&self) -> Self {
        Self {
            entries: self.entries.clone(),
        }
    }
}

impl<T: Queryable> Default for Policy<T> {
    fn default() -> Self {
        Self::new()
    }
}

/// The policy declared on a model. Use this bound when generic code must
/// enforce the same rules as a concrete caller.
///
/// An invariant-bearing [`#[rules]`](macro@rules) implementation provides this
/// trait. A named struct may explicitly opt into an empty declaration with
/// `#[derive(Queryable)] #[linqr(no_policy)]`. To construct independent rules
/// for any queryable type, start with [`Policy::new`].
///
/// ```compile_fail
/// use linqr::prelude::*;
/// fn missing<T: Queryable>() -> Result<Policy<T>, RuleError> {
///     T::declared_policy()
/// }
/// ```
pub trait DeclaredPolicy: Queryable {
    /// Capture and check all declarations in order, propagating [`RuleError`].
    fn declared_policy() -> Result<Policy<Self>, RuleError>;
}

/// Compatibility constructor for an empty [`Policy`]. This never reads declarations.
pub trait PolicyExt: Queryable {
    /// Creates an empty [`Policy`] for `Self`.
    #[deprecated(
        note = "use Policy::<T>::new() for an empty policy or T::declared_policy() for declarations"
    )]
    fn policy() -> Policy<Self> {
        Policy::new()
    }
}
impl<T: Queryable> PolicyExt for T {}

/// Convenience re-exports for declaring and evaluating policies.
pub mod prelude {
    pub use super::{
        Clause, DeclaredPolicy, Policy, PolicyExt, Rejected, RuleError, RuleSeverity, Triage,
        Violation, rules,
    };
}

struct FieldLabels;
impl ScalarPresenter for FieldLabels {
    fn field(&self, column: &ColumnDef) -> String {
        column
            .note("rules", "label")
            .map(str::to_owned)
            .unwrap_or_else(|| column.path.join("."))
    }
    fn replacement(&self, _column: Option<&ColumnDef>, _value: &Scalar) -> Option<String> {
        None
    }
}

impl<T: Queryable> Policy<T> {
    /// Creates an empty policy containing no rules.
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Returns the number of rules registered in this policy.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if this policy contains no rules.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Borrow one declared condition by its code, regardless of severity.
    pub fn rule(&self, code: &str) -> Option<&Rule<T>> {
        self.entries
            .iter()
            .find(|entry| entry.code == code)
            .map(|entry| &entry.rule)
    }

    /// Appends a required rule directly from an inline or `q!` predicate closure.
    pub fn must<R: IntoFilter<T>>(
        self,
        code: impl Into<String>,
        description: impl Into<String>,
        predicate: impl Fn(&T::Proxy) -> R,
    ) -> Result<Self, RuleError> {
        self.with_rule(code, RuleSeverity::Must, description, predicate)
    }

    /// Appends an advisory warning rule directly from an inline or `q!` predicate closure.
    pub fn warn<R: IntoFilter<T>>(
        self,
        code: impl Into<String>,
        description: impl Into<String>,
        predicate: impl Fn(&T::Proxy) -> R,
    ) -> Result<Self, RuleError> {
        self.with_rule(code, RuleSeverity::Warn, description, predicate)
    }

    fn with_rule<R: IntoFilter<T>>(
        mut self,
        code: impl Into<String>,
        severity: RuleSeverity,
        description: impl Into<String>,
        predicate: impl Fn(&T::Proxy) -> R,
    ) -> Result<Self, RuleError> {
        let rule = T::try_rule(predicate).map_err(RuleError::Capture)?;
        let rule = if matches!(rule.stages(), [LogicalStage::Filter(_)]) {
            rule
        } else {
            let mut normalized = Rule::empty();
            let id = {
                let prepared = rule.prepare().map_err(RuleError::Capture)?;
                let mut arena = PlanArena::for_schema(T::schema());
                let id = prepared.import_predicate(&mut arena, 0);
                normalized.logical.data_mut().arena = arena;
                id
            };
            normalized
                .logical
                .data_mut()
                .stages
                .push(LogicalStage::Filter(id));
            normalized.checked().map_err(RuleError::Capture)?
        };
        self.insert(Arc::new(RuleEntry {
            code: code.into(),
            severity,
            description: description.into(),
            rule,
        }))?;
        Ok(self)
    }

    fn insert(&mut self, entry: Arc<RuleEntry<T>>) -> Result<(), RuleError> {
        if self.rule(&entry.code).is_some() {
            return Err(RuleError::DuplicateCode);
        }
        if self.entries.iter().any(|prior| {
            prior
                .rule
                .arena()
                .cmp_structural(prior.expression(), entry.rule.arena(), entry.expression())
                .is_eq()
        }) {
            return Err(RuleError::DuplicatePredicate);
        }
        self.entries.push(entry);
        Ok(())
    }

    /// Combine two policies in declaration order. Duplicate codes and predicates are refused.
    pub fn and(mut self, other: &Self) -> Result<Self, RuleError> {
        for entry in &other.entries {
            self.insert(entry.clone())?;
        }
        Ok(self)
    }

    /// Keep one severity for an audit. Warnings remain advisory.
    pub fn only(&self, severity: RuleSeverity) -> Self {
        Self {
            entries: self
                .entries
                .iter()
                .filter(|entry| entry.severity == severity)
                .cloned()
                .collect(),
        }
    }

    fn checks(&self, required_only: bool) -> impl Iterator<Item = &RuleEntry<T>> {
        self.entries
            .iter()
            .map(Arc::as_ref)
            .filter(move |entry| !required_only || entry.severity == RuleSeverity::Must)
    }

    fn conjunction(&self, required_only: bool) -> Rule<T> {
        self.checks(required_only)
            .map(|entry| entry.rule.clone())
            .reduce(|left, right| left & right)
            .unwrap_or_default()
    }

    /// Rows that satisfy every required rule. Warnings never reject a submission.
    pub fn passing(&self) -> Rule<T> {
        self.conjunction(true)
    }

    /// Rows that fail at least one required rule.
    pub fn failing(&self) -> Rule<T> {
        self.passing().failing()
    }

    pub(crate) fn audit_filter(&self) -> Rule<T> {
        self.conjunction(false).failing()
    }

    /// Describes failed rules and includes the values of evaluated clauses.
    pub fn explain(&self, row: &T) -> Vec<Violation> {
        self.explain_with(row, &FieldLabels)
    }

    /// Explains all failed rules on `row`, formatting fields and values with `presenter`.
    pub fn explain_with(&self, row: &T, presenter: &impl ScalarPresenter) -> Vec<Violation> {
        self.explain_at(row, None, presenter, false).collect()
    }

    fn explain_at<'a>(
        &'a self,
        row: &'a T,
        index: Option<usize>,
        presenter: &'a impl ScalarPresenter,
        required_only: bool,
    ) -> impl Iterator<Item = Violation> + 'a {
        let schema = T::schema();
        self.checks(required_only).filter_map(move |entry| {
            if entry.rule.matches(row) == Ok(true) {
                return None;
            }
            let mut clauses = Vec::new();
            let evaluated = trace(
                entry.rule.arena(),
                schema,
                entry.expression(),
                row,
                presenter,
                &mut clauses,
            );
            Some(Violation {
                index,
                code: entry.code.clone(),
                severity: entry.severity,
                description: entry.description.clone(),
                clauses,
                error: evaluated.err(),
            })
        })
    }

    /// Return the original submission on either acceptance or rejection.
    pub fn validate<V: Borrow<T>>(&self, value: V) -> Result<V, Rejected<V>> {
        let result = checked(self.explain_at(value.borrow(), None, &FieldLabels, true));
        decision(value, result)
    }

    /// Validate a whole submission, retaining its original batch type and row indices.
    pub fn validate_batch<B: AsRef<[T]>>(&self, batch: B) -> Result<B, Rejected<B>> {
        let mut failures = Vec::new();
        let result =
            self.visit_failures(batch.as_ref(), |_, violations| failures.extend(violations));
        decision(batch, result.map(|()| failures))
    }

    pub(crate) fn audit_rows(&self, rows: Vec<T>) -> Result<Vec<(T, Vec<Violation>)>, EvalError> {
        rows.into_iter()
            .map(|row| {
                let violations = checked(self.explain_at(&row, None, &FieldLabels, false))?;
                Ok((row, violations))
            })
            .collect()
    }

    /// Partitions `rows` into accepted rows, rejected rows with indices, and their violations.
    pub fn triage<'a>(&self, rows: &'a [T]) -> Result<Triage<'a, T>, EvalError> {
        let mut output = Triage {
            accepted: Vec::new(),
            rejected: Vec::new(),
            violations: Vec::new(),
        };
        let mut start = 0;
        self.visit_failures(rows, |index, violations| {
            output.accepted.extend(&rows[start..index]);
            output.rejected.push((index, &rows[index]));
            output.violations.extend(violations);
            start = index + 1;
        })?;
        output.accepted.extend(&rows[start..]);
        Ok(output)
    }

    fn visit_failures(
        &self,
        rows: &[T],
        mut visit: impl FnMut(usize, Vec<Violation>),
    ) -> Result<(), EvalError> {
        let filter = self.failing();
        let blocks = match filter.selection_masks(rows) {
            Ok(blocks) => blocks,
            Err(PlanAlgebraError::Capture(cap)) => return Err(EvalError::Capture(cap)),
            Err(_) => unreachable!("policy contains only filters"),
        };
        for (start, result) in blocks {
            let mut rest = result?;
            while rest != 0 {
                let index = start + rest.trailing_zeros() as usize;
                rest &= rest - 1;
                let failures = self.explain_at(&rows[index], Some(index), &FieldLabels, true);
                visit(index, checked(failures)?);
            }
        }
        Ok(())
    }
}

fn trace<T: Queryable>(
    arena: &PlanArena,
    schema: &'static Schema,
    expr: ExprId,
    row: &T,
    presenter: &impl ScalarPresenter,
    clauses: &mut Vec<Clause>,
) -> Result<bool, EvalError> {
    match arena.node(expr) {
        ExprNode::And(parts) => {
            let mut all_passed = true;
            for &part in parts {
                // If an earlier guard conjunct failed (`x != 0 && 100 / x > 5`), do not evaluate
                // a subsequent conjunct that could fail with DivisionByZero / ArithmeticOverflow.
                if !all_passed && arena.can_error(part) {
                    break;
                }
                if !trace(arena, schema, part, row, presenter, clauses)? {
                    all_passed = false;
                }
            }
            return Ok(all_passed);
        }
        ExprNode::Or(parts) => {
            for &part in parts {
                if trace(arena, schema, part, row, presenter, clauses)? {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        _ => {}
    }
    let result = eval_expr(&arena.nodes, &arena.params, expr, row);
    let passed = result
        .as_ref()
        .is_ok_and(|value| *value == Scalar::Bool(true));
    let mut fields = Vec::new();
    arena.visit_fields(expr, &mut |id| {
        if !fields.contains(&id) {
            fields.push(id);
        }
    });
    let mut columns = Vec::with_capacity(fields.len());
    let mut actual = Vec::with_capacity(fields.len());
    for id in fields {
        let column = schema.col(id);
        columns.push(column);
        actual.push((
            presenter.field(column),
            presenter.scalar(Some(column), &row.field_scalar(id)),
        ));
    }
    clauses.push(Clause {
        expression: arena.describe_expression(schema, expr, presenter),
        passed,
        columns,
        actual,
    });
    result.map(|_| passed)
}

/// Result of partitioning a slice of rows with [`Policy::triage`].
pub struct Triage<'a, T> {
    /// References to rows that satisfied every required rule.
    pub accepted: Vec<&'a T>,
    /// `(index, row)` pairs for rows that failed at least one required rule.
    pub rejected: Vec<(usize, &'a T)>,
    /// All required-rule violations collected across the rejected rows.
    pub violations: Vec<Violation>,
}

fn decision<S>(value: S, result: Result<Vec<Violation>, EvalError>) -> Result<S, Rejected<S>> {
    match result {
        Ok(violations) if violations.is_empty() => Ok(value),
        Ok(violations) => Err(Rejected::Violations { value, violations }),
        Err(error) => Err(Rejected::Evaluation { value, error }),
    }
}

// The selection can short-circuit on the first failed rule. A later diagnostic
// can still fail to evaluate. Never return a partial decision as an answer.
fn checked(violations: impl Iterator<Item = Violation>) -> Result<Vec<Violation>, EvalError> {
    violations
        .map(|mut violation| match violation.error.take() {
            Some(error) => Err(error),
            None => Ok(violation),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prelude::*;

    #[derive(Queryable, Debug, PartialEq)]
    struct Item {
        id: i64,
        open: bool,
        points: i64,
    }

    #[test]
    fn policy_accepts_multi_stage_and_empty_rule_tests() {
        let r1 = Item::rule(|i| i.open);
        let r2 = Item::rule(|i| i.points > 0);
        let combined = r1.and(|i| i.points > 0);
        let intersected = &r1 & &r2;
        let base = Policy::<Item>::new()
            .must("open", "must be open", r1.test())
            .unwrap();
        let passing = base.passing();

        let p = Policy::<Item>::new()
            .must("combo", "open and positive", combined.test())
            .unwrap()
            .must("id", "positive id", |i| i.id > 0)
            .unwrap();
        let items = vec![
            Item {
                id: 1,
                open: true,
                points: 5,
            },
            Item {
                id: 2,
                open: false,
                points: 5,
            },
            Item {
                id: 3,
                open: true,
                points: 0,
            },
        ];
        assert!(p.validate(&items[0]).is_ok());
        assert!(p.validate(&items[1]).is_err());
        assert_eq!(p.explain(&items[2])[0].code, "combo");
        assert_eq!(p.triage(&items).unwrap().rejected.len(), 2);
        assert_eq!(items.audit(&p).unwrap().len(), 2);

        assert!(matches!(
            p.clone().must("dup", "duplicate", intersected.test()),
            Err(RuleError::DuplicatePredicate)
        ));

        let from_passing = Policy::<Item>::new()
            .must("pass", "passes base", passing.test())
            .unwrap()
            .must("pos", "positive", |i| i.points > 0)
            .unwrap();
        assert!(from_passing.validate(&items[1]).is_err());

        let always = Policy::<Item>::new()
            .must("all", "always true", Rule::<Item>::empty().test())
            .unwrap()
            .must("id", "positive id", |i| i.id > 0)
            .unwrap();
        assert!(always.validate(&items[1]).is_ok());
        assert!(always.explain(&items[1]).is_empty());
        assert!(matches!(
            always.clone().must("dup_all", "dup", |_| true),
            Err(RuleError::DuplicatePredicate)
        ));
    }
}
