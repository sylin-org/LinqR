//! Define a rule once and use it for validation, selection and audits.
//!
//! A [`Policy`] stores named predicates in a shared expression arena. Validate
//! incoming rows, explain a rejection or apply a filter to stored data.
//! Application code supplies the rules and chooses how to handle violations.

extern crate self as linqr_rules;

use linqr::entity::{ColumnDef, Schema};
use linqr::ir::{eval_expr, ExprId, ExprNode, Filter, LogicalPlan, LogicalStage, PlanArena, Scalar};
use linqr::query::{AsyncExecutor, Fetch, IntoFilter, LinqSource};
use linqr::{CaptureError, EvalError, Plan, PlanAlgebraError, Queryable};
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::sync::OnceLock;

pub use linqr::ScalarPresenter;
pub use linqr_rules_macros::{rules, Validatable};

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

pub struct Rejected<S> {
    pub value: S,
    pub violations: Vec<Violation>,
}

impl<S> std::fmt::Debug for Rejected<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Rejected")
            .field("violations", &self.violations)
            .finish_non_exhaustive()
    }
}

impl<S> std::fmt::Display for Rejected<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let codes: Vec<&str> = self.violations.iter().map(|v| v.code.as_str()).collect();
        write!(
            f,
            "policy validation rejected input ({} violation(s): {})",
            self.violations.len(),
            codes.join(", ")
        )
    }
}

impl<S> std::error::Error for Rejected<S> {}

impl<S> Rejected<S> {
    pub fn into_parts(self) -> (S, Vec<Violation>) {
        (self.value, self.violations)
    }
}

pub trait Validate<T: Queryable>: Sized {
    fn validate(self, policy: &Policy<T>) -> Result<Self, Rejected<Self>>;
}

#[derive(Clone)]
struct RuleEntry {
    code: String,
    severity: RuleSeverity,
    description: String,
    expr: ExprId,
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
        match self { Self::Capture(error) => Some(error), _ => None }
    }
}

/// A composable set of domain rules over `T` interned into a single shared [`PlanArena`].
pub struct Policy<T: Queryable> {
    arena: PlanArena,
    entries: Vec<RuleEntry>,
    compliant: OnceLock<Filter<T>>,
    violating: OnceLock<Filter<T>>,
    _entity: PhantomData<fn() -> T>,
}

impl<T: Queryable> Clone for Policy<T> {
    fn clone(&self) -> Self {
        Self {
            arena: self.arena.clone(),
            entries: self.entries.clone(),
            compliant: self.compliant.clone(),
            violating: self.violating.clone(),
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
    pub use crate::{
        rules, Clause, Policy, PolicyAuditExt, PolicyExt, Rejected, RuleBatch, RuleError,
        RuleSeverity, Triage, Validatable, Validate, Violation,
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
    fn scalar(&self, _column: Option<&ColumnDef>, value: &Scalar) -> String {
        value.display_human()
    }
}

impl<T: Queryable> Policy<T> {
    pub fn new() -> Self {
        Self {
            arena: PlanArena::for_schema(T::schema()),
            entries: Vec::new(),
            compliant: OnceLock::new(),
            violating: OnceLock::new(),
            _entity: PhantomData,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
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

    pub fn add_rule<M>(
        &mut self,
        code: impl Into<String>,
        severity: RuleSeverity,
        description: impl Into<String>,
        plan: Plan<T, T, M>,
    ) -> Result<(), RuleError> {
        if let Some(error) = plan.capture_error() { return Err(RuleError::Capture(error)); }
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
        if let Some(error) = candidate_arena.capture_error() { return Err(RuleError::Capture(error)); }
        if self
            .entries
            .iter()
            .any(|rule| candidate_arena.cmp_canonical(rule.expr, candidate).is_eq())
        {
            return Err(RuleError::DuplicatePredicate);
        }
        if severity == RuleSeverity::Must {
            let required = self.entries.iter().filter(|rule| rule.severity == RuleSeverity::Must).map(|rule| rule.expr);
            let (compliant, violating) = Self::policy_filters(&candidate_arena, required.chain([candidate]))?;
            self.compliant = OnceLock::from(compliant);
            self.violating = OnceLock::from(violating);
        }
        self.arena = candidate_arena;
        self.entries.push(RuleEntry {
            code,
            severity,
            description: description.into(),
            expr: candidate,
        });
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
            if let Some(error) = candidate_arena.capture_error() { return Err(RuleError::Capture(error)); }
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
        let required = combined_entries.iter().filter(|rule| rule.severity == RuleSeverity::Must).map(|rule| rule.expr);
        let (compliant, violating) = Self::policy_filters(&candidate_arena, required)?;
        self.arena = candidate_arena;
        self.entries = combined_entries;
        self.compliant = OnceLock::from(compliant);
        self.violating = OnceLock::from(violating);
        Ok(())
    }

    /// Builder form of [`Policy::merge`].
    pub fn with_policy(mut self, other: &Policy<T>) -> Result<Self, RuleError> {
        self.merge(other)?;
        Ok(self)
    }

    fn policy_filters(
        source: &PlanArena,
        mut required: impl Iterator<Item = ExprId>,
    ) -> Result<(Filter<T>, Filter<T>), RuleError> {
        let Some(first) = required.next() else {
            return Ok((Filter::empty(), Filter::empty().not()));
        };
        let compliant = Filter::try_from_expr(|arena| {
            let mut acc = arena.import_expr(source, first);
            for next in required {
                let rhs = arena.import_expr(source, next);
                acc = arena.mk_and(acc, rhs);
            }
            acc
        }).map_err(|error| match error {
            PlanAlgebraError::Capture(error) => RuleError::Capture(error),
            _ => RuleError::ExpectedFilterOnly,
        })?;
        let violating = compliant.clone().not();
        if let Some(error) = violating.capture_error() { return Err(RuleError::Capture(error)); }
        Ok((compliant, violating))
    }

    fn compliant(&self) -> &Filter<T> {
        self.compliant.get_or_init(Filter::empty)
    }

    fn violating(&self) -> &Filter<T> {
        self.violating
            .get_or_init(|| self.compliant().clone().not())
    }

    /// Statically filter-only [`Filter<T>`] selecting rows that satisfy every `Must` rule.
    pub fn compliant_filter(&self) -> Filter<T> {
        self.compliant().clone()
    }

    /// Statically filter-only [`Filter<T>`] selecting rows that violate at least one `Must` rule.
    pub fn violating_filter(&self) -> Filter<T> {
        self.violating().clone()
    }

    pub fn compliant_plan(&self) -> Plan<T> {
        self.compliant_filter().into_plan()
    }

    pub fn violating_plan(&self) -> Plan<T> {
        self.violating_filter().into_plan()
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

    /// Lazily audits a slice in 64-row bitmask blocks, yielding `(index, &row, violations)`
    /// for each row that violates a required `Must` rule.
    pub fn audit_slice<'a>(
        &'a self,
        rows: &'a [T],
    ) -> impl Iterator<Item = (usize, &'a T, Vec<Violation>)> + 'a {
        let mut results = Vec::new();
        self.visit_failures(rows, |idx, violations| {
            results.push((idx, &rows[idx], violations));
        });
        results.into_iter()
    }

    pub fn triage<'a>(&self, rows: &'a [T]) -> Triage<'a, T> {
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
        });
        output.accepted.extend(&rows[start..]);
        output
    }

    fn required_failures(&self, rows: &[T]) -> Vec<Violation> {
        let mut failures = Vec::new();
        self.visit_failures(rows, |_, violations| failures.extend(violations));
        failures
    }

    fn visit_failures(&self, rows: &[T], mut visit: impl FnMut(usize, Vec<Violation>)) {
        let blocks = self
            .compliant()
            .selection_masks(rows)
            .expect("policy contains only filters");
        for (start, result) in blocks {
            let block = &rows[start..rows.len().min(start + 64)];
            let failing = match result {
                Ok(mask) => (!mask) & (u64::MAX >> (64 - block.len())),
                Err(_) => u64::MAX >> (64 - block.len()),
            };
            let mut rest = failing;
            while rest != 0 {
                let offset = rest.trailing_zeros() as usize;
                rest &= rest - 1;
                let violations =
                    self.explain_at(&block[offset], Some(start + offset), &FieldLabels);
                if violations.iter().any(|v| v.severity == RuleSeverity::Must) {
                    visit(start + offset, violations);
                }
            }
        }
    }
}

/// Future returned by [`PolicyAuditExt::audit_async`], pushing `policy.violating_filter()` down to
/// the source and explaining each violating row that returns.
pub struct AuditFuture<F, T: Queryable> {
    fut: F,
    policy: Option<Policy<T>>,
}

impl<F, T, E> std::future::Future for AuditFuture<F, T>
where
    T: Queryable,
    F: std::future::Future<Output = Result<Vec<T>, E>>,
{
    type Output = Result<Vec<(T, Vec<Violation>)>, E>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };
        match unsafe { std::pin::Pin::new_unchecked(&mut this.fut) }.poll(cx) {
            std::task::Poll::Pending => std::task::Poll::Pending,
            std::task::Poll::Ready(Err(err)) => {
                this.policy = None;
                std::task::Poll::Ready(Err(err))
            }
            std::task::Poll::Ready(Ok(rows)) => {
                let policy = this
                    .policy
                    .take()
                    .expect("AuditFuture polled after completion");
                let explained = rows
                    .into_iter()
                    .map(|row| {
                        let violations = policy.explain(&row);
                        (row, violations)
                    })
                    .collect();
                std::task::Poll::Ready(Ok(explained))
            }
        }
    }
}

/// Pushes a policy's negated `Must` filter down to any async or sync source so only violating
/// rows cross the wire, attaching structured [`Violation`] diagnostics to each.
pub trait PolicyAuditExt: LinqSource {
    /// Asynchronously fetches only violating rows from `self` and attaches [`Policy::explain`].
    fn audit_async(
        self,
        policy: &Policy<Self::Entity>,
    ) -> AuditFuture<<Self as AsyncExecutor>::FetchFuture<Self::Entity>, Self::Entity>
    where
        Self: AsyncExecutor,
    {
        let violating: LogicalPlan<Self::Entity> = (*policy.violating_filter()).clone();
        AuditFuture {
            fut: self.fetch_async::<Self::Entity>(violating, Fetch::All),
            policy: Some(policy.clone()),
        }
    }

    /// Synchronously fetches only violating rows from an [`linqr::query::Executor`] and attaches [`Policy::explain`].
    fn audit_sync(
        &self,
        policy: &Policy<Self::Entity>,
    ) -> Result<Vec<(Self::Entity, Vec<Violation>)>, Self::Error>
    where
        Self: linqr::query::Executor,
    {
        let rows: Vec<Self::Entity> = self.fetch(&policy.violating_filter(), Fetch::All)?;
        Ok(rows
            .into_iter()
            .map(|row| {
                let violations = policy.explain(&row);
                (row, violations)
            })
            .collect())
    }
}

impl<S: LinqSource> PolicyAuditExt for S {}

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

fn decision<S>(value: S, violations: Vec<Violation>) -> Result<S, Rejected<S>> {
    if violations.is_empty() {
        Ok(value)
    } else {
        Err(Rejected { value, violations })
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
        for violation in &mut failures {
            violation.index = None;
        }
        decision(self, failures)
    }
}

impl<T: Queryable> Validate<T> for &T {
    fn validate(self, policy: &Policy<T>) -> Result<Self, Rejected<Self>> {
        let mut failures = policy.required_failures(std::slice::from_ref(self));
        for violation in &mut failures {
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
fn deque_failures<T: Queryable>(policy: &Policy<T>, front: &[T], back: &[T]) -> Vec<Violation> {
    let mut failures = policy.required_failures(front);
    failures.extend(
        policy
            .required_failures(back)
            .into_iter()
            .map(|mut failure| {
                failure.index = failure.index.map(|index| front.len() + index);
                failure
            }),
    );
    failures
}
