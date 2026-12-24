//! Define a rule once and use it for validation, selection and audits.
//!
//! A [`Policy`] stores named predicates in a shared expression arena. Validate
//! incoming rows, explain a rejection or apply a filter to stored data.
//! Application code supplies the rules and chooses how to handle violations.

use crate::entity::{ColumnDef, Schema};
use crate::ir::{eval_expr, ExprId, ExprNode, Rule, LogicalStage, PlanArena, Scalar};
use crate::query::IntoFilter;
use crate::{CaptureError, EvalError, PlanAlgebraError, Queryable};
use std::borrow::Borrow;
use std::marker::PhantomData;
use std::sync::OnceLock;

pub use crate::ScalarPresenter;
pub use linqr_macros::rules;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleSeverity {
    Must,
    Warn,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Violation {
    pub index: Option<usize>,
    pub code: String,
    pub severity: RuleSeverity,
    pub description: String,
    pub clauses: Vec<Clause>,
    pub error: Option<EvalError>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clause {
    pub expression: String,
    pub passed: bool,
    /// Structural schema definitions of the columns referenced by this clause.
    pub columns: Vec<&'static ColumnDef>,
    pub actual: Vec<(String, String)>,
}

/// Keeps the original input on either a failed decision or an evaluation error.
pub enum Rejected<S> {
    Violations { value: S, violations: Vec<Violation> },
    Evaluation { value: S, error: EvalError },
}

impl<S> std::fmt::Debug for Rejected<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Violations { violations, .. } => f.debug_tuple("Violations").field(violations).finish(),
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

#[derive(Clone)]
pub(crate) struct RuleEntry {
    pub(crate) code: String,
    pub(crate) severity: RuleSeverity,
    pub(crate) description: String,
    pub(crate) expr: ExprId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleError {
    Capture(CaptureError),
    DuplicateCode,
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

/// A composable set of domain rules over `T` interned into a single shared [`PlanArena`].
pub struct Policy<T: Queryable> {
    arena: PlanArena,
    entries: Vec<RuleEntry>,
    passing: OnceLock<Rule<T>>,
    failing: OnceLock<Rule<T>>,
    _entity: PhantomData<fn() -> T>,
}

impl<T: Queryable> Clone for Policy<T> {
    fn clone(&self) -> Self {
        Self {
            arena: self.arena.clone(),
            entries: self.entries.clone(),
            passing: self.passing.clone(),
            failing: self.failing.clone(),
            _entity: PhantomData,
        }
    }
}

impl<T: Queryable> Default for Policy<T> {
    fn default() -> Self {
        Self::new()
    }
}

/// Starts a [`Policy`] directly from an entity type (`Order::policy()`), mirroring `Order::plan()`.
pub trait PolicyExt: Queryable {
    fn policy() -> Policy<Self> {
        Policy::new()
    }
}
impl<T: Queryable> PolicyExt for T {}

pub mod prelude {
    pub use super::{
        rules, Clause, Policy, PolicyExt, Rejected, RuleError, RuleSeverity, Triage,
        Violation,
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
    pub fn new() -> Self {
        Self {
            arena: PlanArena::for_schema(T::schema()),
            entries: Vec::new(),
            passing: OnceLock::new(),
            failing: OnceLock::new(),
            _entity: PhantomData,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(feature = "verify")]
    pub(crate) fn arena(&self) -> &PlanArena {
        &self.arena
    }

    #[cfg(feature = "verify")]
    pub(crate) fn entries(&self) -> &[RuleEntry] {
        &self.entries
    }

    /// Appends a required rule directly from an inline or `q!` predicate closure.
    pub fn must<R, F>(
        self,
        code: impl Into<String>,
        description: impl Into<String>,
        predicate: F,
    ) -> Result<Self, RuleError>
    where
        R: IntoFilter<T>,
        F: Fn(&T::Proxy) -> R,
    {
        self.with_rule(code, RuleSeverity::Must, description, T::rule(predicate))
    }

    /// Appends an advisory warning rule directly from an inline or `q!` predicate closure.
    pub fn warn<R, F>(
        self,
        code: impl Into<String>,
        description: impl Into<String>,
        predicate: F,
    ) -> Result<Self, RuleError>
    where
        R: IntoFilter<T>,
        F: Fn(&T::Proxy) -> R,
    {
        self.with_rule(code, RuleSeverity::Warn, description, T::rule(predicate))
    }

    fn with_rule(
        mut self,
        code: impl Into<String>,
        severity: RuleSeverity,
        description: impl Into<String>,
        rule: Rule<T>,
    ) -> Result<Self, RuleError> {
        let prepared = rule.prepare().map_err(RuleError::Capture)?;
        let expr = prepared.import_predicate(&mut self.arena, 0);
        self.insert(RuleEntry { code: code.into(), severity, description: description.into(), expr })?;
        Ok(self)
    }

    fn insert(&mut self, entry: RuleEntry) -> Result<(), RuleError> {
        if self.entries.iter().any(|r| r.code == entry.code) {
            return Err(RuleError::DuplicateCode);
        }
        if let Some(error) = self.arena.capture_error() {
            return Err(RuleError::Capture(error));
        }
        if self.entries.iter().any(|r| self.arena.cmp_canonical(r.expr, entry.expr).is_eq()) {
            return Err(RuleError::DuplicatePredicate);
        }
        if entry.severity == RuleSeverity::Must {
            self.passing.take();
            self.failing.take();
        }
        self.entries.push(entry);
        Ok(())
    }

    /// Combine two policies in declaration order. Duplicate codes and predicates are refused.
    pub fn and(mut self, other: &Self) -> Result<Self, RuleError> {
        for entry in &other.entries {
            let expr = self.arena.import_expr(&other.arena, entry.expr);
            self.insert(RuleEntry { expr, ..entry.clone() })?;
        }
        Ok(self)
    }

    /// Returns a narrowed [`Policy`] containing only the rules with the given [`RuleSeverity`].
    ///
    /// Pass `policy.only(RuleSeverity::Must)` to `.audit(..)` when you want to push down and
    /// explain only required invariants, or `policy.only(RuleSeverity::Warn)` for advisories only.
    pub fn only(&self, severity: RuleSeverity) -> Self {
        let mut arena = PlanArena::for_schema(T::schema());
        let entries = self
            .entries
            .iter()
            .filter(|rule| rule.severity == severity)
            .map(|rule| RuleEntry {
                code: rule.code.clone(),
                severity: rule.severity,
                description: rule.description.clone(),
                expr: arena.import_expr(&self.arena, rule.expr),
            })
            .collect();
        Self {
            arena,
            entries,
            passing: OnceLock::new(),
            failing: OnceLock::new(),
            _entity: PhantomData,
        }
    }

    fn build_conjunction(
        source: &PlanArena,
        mut exprs: impl Iterator<Item = ExprId>,
    ) -> Rule<T> {
        let Some(first) = exprs.next() else {
            return Rule::empty();
        };
        let mut result = Rule::empty();
        let data = result.logical.data_mut();
        let mut acc = data.arena.import_expr(source, first);
        for next in exprs {
            let rhs = data.arena.import_expr(source, next);
            acc = data.arena.mk_and(acc, rhs);
        }
        data.stages.push(LogicalStage::Filter(acc));
        result
    }

    /// Rows that satisfy every required rule. Warnings never reject a submission.
    pub fn passing(&self) -> Rule<T> {
        self.passing.get_or_init(|| {
            Self::build_conjunction(&self.arena, self.entries.iter()
                .filter(|r| r.severity == RuleSeverity::Must).map(|r| r.expr))
        }).clone()
    }

    /// Rows that fail at least one required rule.
    pub fn failing(&self) -> Rule<T> {
        self.failing.get_or_init(|| self.passing().failing()).clone()
    }

    pub(crate) fn audit_filter(&self) -> Rule<T> {
        if self.entries.iter().all(|r| r.severity == RuleSeverity::Must) {
            return self.failing();
        }
        Self::build_conjunction(&self.arena, self.entries.iter().map(|r| r.expr)).failing()
    }

    /// Visits every column the rules read. An explanation holds the value of each one.
    pub fn visit_fields(&self, visit: &mut dyn FnMut(crate::ir::FieldId)) {
        for rule in &self.entries {
            self.arena.visit_fields(rule.expr, &mut |field| visit(field));
        }
    }

    /// Describes failed rules and includes the values of evaluated clauses.
    pub fn explain(&self, row: &T) -> Vec<Violation> {
        self.explain_with(row, &FieldLabels)
    }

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
        self.entries
            .iter()
            .filter(move |rule| !required_only || rule.severity == RuleSeverity::Must)
            .filter_map(move |rule| {
                let mut clauses = Vec::new();
                let evaluated = trace(&self.arena, schema, rule.expr, row, presenter, &mut clauses);
                if evaluated == Ok(true) {
                    return None;
                }
                Some(Violation {
                    index,
                    code: rule.code.clone(),
                    severity: rule.severity,
                    description: rule.description.clone(),
                    clauses,
                    error: evaluated.err(),
                })
            })
    }

    /// Return the original submission on either acceptance or rejection.
    pub fn validate<V: Borrow<T>>(&self, value: V) -> Result<V, Rejected<V>> {
        let result = self.required_failures(std::slice::from_ref(value.borrow()), false);
        decision(value, result)
    }

    /// Validate a whole submission, retaining its original batch type and row indices.
    pub fn validate_batch<B: AsRef<[T]>>(&self, batch: B) -> Result<B, Rejected<B>> {
        let result = self.required_failures(batch.as_ref(), true);
        decision(batch, result)
    }

    pub(crate) fn audit_rows(&self, rows: Vec<T>) -> Result<Vec<(T, Vec<Violation>)>, EvalError> {
        rows.into_iter().map(|row| {
            let violations = checked(self.explain_at(&row, None, &FieldLabels, false))?;
            Ok((row, violations))
        }).collect()
    }

    pub fn triage<'a>(&self, rows: &'a [T]) -> Result<Triage<'a, T>, EvalError> {
        let mut output = Triage {
            accepted: Vec::new(),
            rejected: Vec::new(),
            violations: Vec::new(),
        };
        let mut start = 0;
        self.visit_failures(rows, true, |index, violations| {
            output.accepted.extend(&rows[start..index]);
            output.rejected.push((index, &rows[index]));
            output.violations.extend(violations);
            start = index + 1;
        })?;
        output.accepted.extend(&rows[start..]);
        Ok(output)
    }

    fn required_failures(&self, rows: &[T], indexed: bool) -> Result<Vec<Violation>, EvalError> {
        let mut failures = Vec::new();
        self.visit_failures(rows, indexed, |_, violations| {
            failures.extend(violations)
        })?;
        Ok(failures)
    }

    fn visit_failures(
        &self,
        rows: &[T],
        indexed: bool,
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
                let failures = self.explain_at(&rows[index], indexed.then_some(index), &FieldLabels, true);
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

pub struct Triage<'a, T> {
    pub accepted: Vec<&'a T>,
    pub rejected: Vec<(usize, &'a T)>,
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
    violations.map(|mut violation| match violation.error.take() {
        Some(error) => Err(error),
        None => Ok(violation),
    }).collect()
}
