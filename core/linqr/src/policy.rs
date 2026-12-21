//! Define a rule once and use it for validation, selection and audits.
//!
//! A [`Policy`] stores named predicates in a shared expression arena. Validate
//! incoming rows, explain a rejection or apply a filter to stored data.
//! Application code supplies the rules and chooses how to handle violations.

use crate::entity::{ColumnDef, Schema};
use crate::ir::{eval_expr, ExprId, ExprNode, Filter, LogicalStage, PlanArena, Scalar};
use crate::query::IntoFilter;
use crate::{CaptureError, EvalError, Plan, PlanAlgebraError, Queryable};
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::sync::OnceLock;

pub use crate::ScalarPresenter;
pub use linqr_macros::{rules, Validatable};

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

pub trait Validate<T: Queryable>: Sized {
    fn validate(self, policy: &Policy<T>) -> Result<Self, Rejected<Self>>;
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
    ExpectedFilterOnly,
    DuplicateCode,
    DuplicatePredicate,
}
impl std::fmt::Display for RuleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Capture(error) => return std::fmt::Display::fmt(error, f),
            Self::ExpectedFilterOnly => "policy rules require filter-only plans",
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
    compliant: OnceLock<Filter<T>>,
    violating: OnceLock<Filter<T>>,
    any_violating: OnceLock<Filter<T>>,
    _entity: PhantomData<fn() -> T>,
}

impl<T: Queryable> Clone for Policy<T> {
    fn clone(&self) -> Self {
        Self {
            arena: self.arena.clone(),
            entries: self.entries.clone(),
            compliant: self.compliant.clone(),
            violating: self.violating.clone(),
            any_violating: self.any_violating.clone(),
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
        rules, Clause, Policy, PolicyExt, Rejected, RuleBatch, RuleError, RuleSeverity, Triage,
        Validatable, Validate, Violation,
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
            compliant: OnceLock::new(),
            violating: OnceLock::new(),
            any_violating: OnceLock::new(),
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

    pub fn with_rule<M>(
        mut self,
        code: impl Into<String>,
        severity: RuleSeverity,
        description: impl Into<String>,
        plan: Plan<T, T, M>,
    ) -> Result<Self, RuleError> {
        self.add_rule(code, severity, description, plan)?;
        Ok(self)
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
        self.with_rule(code, RuleSeverity::Must, description, T::filter(predicate))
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
        self.with_rule(code, RuleSeverity::Warn, description, T::filter(predicate))
    }

    /// Appends a required rule from a saved filter-only plan or [`Filter`].
    pub fn must_plan<M>(
        self,
        code: impl Into<String>,
        description: impl Into<String>,
        plan: Plan<T, T, M>,
    ) -> Result<Self, RuleError> {
        self.with_rule(code, RuleSeverity::Must, description, plan)
    }

    /// Appends an advisory warning rule from a saved filter-only plan or [`Filter`].
    pub fn warn_plan<M>(
        self,
        code: impl Into<String>,
        description: impl Into<String>,
        plan: Plan<T, T, M>,
    ) -> Result<Self, RuleError> {
        self.with_rule(code, RuleSeverity::Warn, description, plan)
    }

    /// Appends a required rule from a borrowed [`Filter`].
    pub fn must_filter(
        self,
        code: impl Into<String>,
        description: impl Into<String>,
        filter: &Filter<T>,
    ) -> Result<Self, RuleError> {
        self.with_rule(code, RuleSeverity::Must, description, filter.clone())
    }

    /// Appends an advisory warning rule from a borrowed [`Filter`].
    pub fn warn_filter(
        self,
        code: impl Into<String>,
        description: impl Into<String>,
        filter: &Filter<T>,
    ) -> Result<Self, RuleError> {
        self.with_rule(code, RuleSeverity::Warn, description, filter.clone())
    }

    pub fn add_rule<M>(
        &mut self,
        code: impl Into<String>,
        severity: RuleSeverity,
        description: impl Into<String>,
        plan: Plan<T, T, M>,
    ) -> Result<(), RuleError> {
        if let Some(error) = plan.capture_error() {
            return Err(RuleError::Capture(error));
        }
        if !plan.is_filter_only() {
            return Err(RuleError::ExpectedFilterOnly);
        }
        let code = code.into();
        if self.entries.iter().any(|rule| rule.code == code) {
            return Err(RuleError::DuplicateCode);
        }
        // Check canonical duplicate inside a scratch clone only on failure, or intern directly:
        let mut candidate_arena = self.arena.clone();
        let candidate = merge_filters(&plan, &mut candidate_arena);
        if let Some(error) = candidate_arena.capture_error() {
            return Err(RuleError::Capture(error));
        }
        if self
            .entries
            .iter()
            .any(|rule| candidate_arena.cmp_canonical(rule.expr, candidate).is_eq())
        {
            return Err(RuleError::DuplicatePredicate);
        }
        self.arena = candidate_arena;
        self.entries.push(RuleEntry {
            code,
            severity,
            description: description.into(),
            expr: candidate,
        });
        if severity == RuleSeverity::Must {
            self.compliant = OnceLock::new();
            self.violating = OnceLock::new();
        }
        self.any_violating = OnceLock::new();
        Ok(())
    }

    /// Atomically merges every rule from `other` into `self` on the shared arena.
    /// If any rule conflicts by code or canonical predicate, `self` is left unchanged.
    pub fn merge(&mut self, other: &Policy<T>) -> Result<(), RuleError> {
        let mut candidate_arena = self.arena.clone();
        let mut combined_entries = self.entries.clone();
        for incoming in &other.entries {
            if combined_entries.iter().any(|r| r.code == incoming.code) {
                return Err(RuleError::DuplicateCode);
            }
            let mapped = candidate_arena.import_expr(&other.arena, incoming.expr);
            if let Some(error) = candidate_arena.capture_error() {
                return Err(RuleError::Capture(error));
            }
            if combined_entries
                .iter()
                .any(|r| candidate_arena.cmp_canonical(r.expr, mapped).is_eq())
            {
                return Err(RuleError::DuplicatePredicate);
            }
            combined_entries.push(RuleEntry {
                code: incoming.code.clone(),
                severity: incoming.severity,
                description: incoming.description.clone(),
                expr: mapped,
            });
        }
        self.arena = candidate_arena;
        self.entries = combined_entries;
        self.compliant = OnceLock::new();
        self.violating = OnceLock::new();
        self.any_violating = OnceLock::new();
        Ok(())
    }

    /// Builder form of [`Policy::merge`].
    pub fn with_policy(mut self, other: &Policy<T>) -> Result<Self, RuleError> {
        self.merge(other)?;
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
            compliant: OnceLock::new(),
            violating: OnceLock::new(),
            any_violating: OnceLock::new(),
            _entity: PhantomData,
        }
    }

    fn build_conjunction(
        source: &PlanArena,
        mut exprs: impl Iterator<Item = ExprId>,
    ) -> Filter<T> {
        let Some(first) = exprs.next() else {
            return Filter::empty();
        };
        let mut result = Filter::empty();
        let data = result.logical.data_mut();
        let mut acc = data.arena.import_expr(source, first);
        for next in exprs {
            let rhs = data.arena.import_expr(source, next);
            acc = data.arena.mk_and(acc, rhs);
        }
        data.stages.push(LogicalStage::Filter(acc));
        result
    }

    fn compliant(&self) -> &Filter<T> {
        self.compliant.get_or_init(|| {
            Self::build_conjunction(
                &self.arena,
                self.entries
                    .iter()
                    .filter(|rule| rule.severity == RuleSeverity::Must)
                    .map(|rule| rule.expr),
            )
        })
    }

    fn violating(&self) -> &Filter<T> {
        self.violating
            .get_or_init(|| self.compliant().clone().not())
    }

    fn any_violating(&self) -> &Filter<T> {
        self.any_violating.get_or_init(|| {
            if self.entries.iter().all(|rule| rule.severity == RuleSeverity::Must) {
                return self.violating().clone();
            }
            Self::build_conjunction(&self.arena, self.entries.iter().map(|rule| rule.expr)).not()
        })
    }

    /// Statically filter-only [`Filter<T>`] selecting rows that satisfy every `Must` rule.
    pub fn compliant_filter(&self) -> Filter<T> {
        self.compliant().clone()
    }

    /// Statically filter-only [`Filter<T>`] selecting rows that violate at least one `Must` rule.
    pub fn violating_filter(&self) -> Filter<T> {
        self.violating().clone()
    }

    /// Statically filter-only [`Filter<T>`] selecting rows that violate at least one rule of any
    /// severity (`Must` or `Warn`).
    pub fn any_violating_filter(&self) -> Filter<T> {
        self.any_violating().clone()
    }

    pub fn compliant_plan(&self) -> Plan<T> {
        self.compliant_filter().into_plan()
    }

    pub fn violating_plan(&self) -> Plan<T> {
        self.violating_filter().into_plan()
    }

    /// Detached [`Plan<T>`] selecting rows that violate at least one rule of any severity
    /// (`Must` or `Warn`).
    pub fn any_violating_plan(&self) -> Plan<T> {
        self.any_violating_filter().into_plan()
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
        self.explain_at(row, None, presenter)
    }

    fn explain_at(
        &self,
        row: &T,
        index: Option<usize>,
        presenter: &impl ScalarPresenter,
    ) -> Vec<Violation> {
        let schema = T::schema();
        self.entries
            .iter()
            .filter_map(|rule| {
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
            .collect()
    }

    /// Selects every row violating any rule in this policy (`Must` or `Warn`) with the same
    /// filter as a source audit. An evaluation error aborts selection. Only selected rows receive
    /// diagnostic explanations. Narrow first with [`Policy::only`] to audit a single severity.
    pub fn audit_slice<'a>(
        &self,
        rows: &'a [T],
    ) -> Result<Vec<(usize, &'a T, Vec<Violation>)>, EvalError> {
        let mut results = Vec::new();
        self.visit_failures(self.any_violating(), rows, |index, violations| {
            results.push((index, &rows[index], violations));
        })?;
        Ok(results)
    }

    pub fn triage<'a>(&self, rows: &'a [T]) -> Result<Triage<'a, T>, EvalError> {
        let mut output = Triage {
            accepted: Vec::new(),
            rejected: Vec::new(),
            violations: Vec::new(),
        };
        let mut start = 0;
        self.visit_failures(self.violating(), rows, |index, violations| {
            output.accepted.extend(&rows[start..index]);
            output.rejected.push((index, &rows[index]));
            output.violations.extend(violations);
            start = index + 1;
        })?;
        output.accepted.extend(&rows[start..]);
        Ok(output)
    }

    fn required_failures(&self, rows: &[T]) -> Result<Vec<Violation>, EvalError> {
        let mut failures = Vec::new();
        self.visit_failures(self.violating(), rows, |_, violations| {
            failures.extend(violations)
        })?;
        Ok(failures)
    }

    fn visit_failures(
        &self,
        filter: &Filter<T>,
        rows: &[T],
        mut visit: impl FnMut(usize, Vec<Violation>),
    ) -> Result<(), EvalError> {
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
                visit(index, self.explain_at(&rows[index], Some(index), &FieldLabels));
            }
        }
        Ok(())
    }
}

fn merge_filters<T: Queryable, M>(plan: &Plan<T, T, M>, arena: &mut PlanArena) -> ExprId {
    let parts = plan
        .stages()
        .iter()
        .filter_map(|stage| match stage {
            LogicalStage::Filter(expr) => Some(arena.import_expr(plan.arena(), *expr)),
            _ => None,
        })
        .collect::<Vec<_>>();
    parts
        .into_iter()
        .reduce(|lhs, rhs| arena.mk_and(lhs, rhs))
        .unwrap_or_else(|| arena.intern(ExprNode::ConstBool(true)))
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

pub trait RuleBatch<T: Queryable>: AsRef<[T]> + Sized {
    fn validate_batch(self, policy: &Policy<T>) -> Result<Self, Rejected<Self>> {
        let violations = policy.required_failures(self.as_ref());
        decision(self, violations)
    }
}
impl<T: Queryable, S: AsRef<[T]>> RuleBatch<T> for S {}

impl<T: Queryable> Validate<T> for T {
    fn validate(self, policy: &Policy<T>) -> Result<Self, Rejected<Self>> {
        let mut failures = policy.required_failures(std::slice::from_ref(&self));
        for violation in failures.iter_mut().flatten() {
            violation.index = None;
        }
        decision(self, failures)
    }
}

impl<T: Queryable> Validate<T> for &T {
    fn validate(self, policy: &Policy<T>) -> Result<Self, Rejected<Self>> {
        let mut failures = policy.required_failures(std::slice::from_ref(self));
        for violation in failures.iter_mut().flatten() {
            violation.index = None;
        }
        decision(self, failures)
    }
}

macro_rules! validate_slice {
    ($($source:ty),+ $(,)?) => {$(
        impl<T: Queryable> Validate<T> for $source {
            fn validate(self, policy: &Policy<T>) -> Result<Self, Rejected<Self>> {
                let failures = policy.required_failures(self.as_ref());
                decision(self, failures)
            }
        }
    )+};
}
validate_slice!(&[T], Vec<T>, &Vec<T>);

impl<T: Queryable, const N: usize> Validate<T> for [T; N] {
    fn validate(self, policy: &Policy<T>) -> Result<Self, Rejected<Self>> {
        let failures = policy.required_failures(&self);
        decision(self, failures)
    }
}
impl<T: Queryable, const N: usize> Validate<T> for &[T; N] {
    fn validate(self, policy: &Policy<T>) -> Result<Self, Rejected<Self>> {
        let failures = policy.required_failures(self.as_slice());
        decision(self, failures)
    }
}

impl<T: Queryable> Validate<T> for VecDeque<T> {
    fn validate(self, policy: &Policy<T>) -> Result<Self, Rejected<Self>> {
        let (front, back) = self.as_slices();
        let failures = deque_failures(policy, front, back);
        decision(self, failures)
    }
}
impl<T: Queryable> Validate<T> for &VecDeque<T> {
    fn validate(self, policy: &Policy<T>) -> Result<Self, Rejected<Self>> {
        let (front, back) = self.as_slices();
        decision(self, deque_failures(policy, front, back))
    }
}
fn deque_failures<T: Queryable>(policy: &Policy<T>, front: &[T], back: &[T]) -> Result<Vec<Violation>, EvalError> {
    let mut failures = policy.required_failures(front)?;
    failures.extend(
        policy
            .required_failures(back)?
            .into_iter()
            .map(|mut failure| {
                failure.index = failure.index.map(|index| front.len() + index);
                failure
            }),
    );
    Ok(failures)
}
