use crate::{supports_kind, supports_kind_cmp};
use cedar_policy::pst::{BinaryOp, Expr, Literal, NonEmpty, PatternElem, SmolStr, UnaryOp};
use cedar_policy::{
    ActionConstraint, Effect, PartialResponse, PrincipalConstraint, ResourceConstraint,
};
use cedar_policy_core::est::Clause;
use linqr::entity::{Schema, SymVal};
use linqr::guard::{Guard, GuardScope, Permit};
use linqr::ir::{
    CmpOp, ExprId, ExprNode, FieldId, PlanArena, Scalar, ValueKind, ValueType, MAX_ARENA_NODES,
};
use linqr::{Filter, Queryable};
use std::collections::BTreeSet;
use std::fmt;

/// Why a Cedar authorization residual cannot become an exact LinqR filter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CedarLiftRefusal {
    PolicyEvaluationError,
    InvalidResidual,
    UnresolvedScope,
    NonResourceAttribute,
    UnknownAttribute(String),
    UnsupportedAttribute(String),
    UnsupportedExpression,
    IncompatibleComparison,
    ExpectedBoolean,
    ExpressionLimit,
}

impl fmt::Display for CedarLiftRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PolicyEvaluationError => f.write_str("Cedar reported a policy evaluation error"),
            Self::InvalidResidual => {
                f.write_str("Cedar did not provide a structured policy residual")
            }
            Self::UnresolvedScope => {
                f.write_str("the residual still contains a Cedar scope constraint")
            }
            Self::NonResourceAttribute => {
                f.write_str("only attributes of the unknown resource can be lifted")
            }
            Self::UnknownAttribute(path) => {
                write!(f, "no LinqR field maps to resource attribute {path}")
            }
            Self::UnsupportedAttribute(path) => write!(
                f,
                "resource attribute {path} must be a supported Boolean, Long, String, or unit enum (and guarded by `has` when optional)"
            ),
            Self::UnsupportedExpression => {
                f.write_str("the Cedar residual contains an unsupported expression")
            }
            Self::IncompatibleComparison => {
                f.write_str("the Cedar comparison has incompatible operand types or ordering")
            }
            Self::ExpectedBoolean => f.write_str("a residual predicate must have Boolean type"),
            Self::ExpressionLimit => {
                f.write_str("the Cedar residual exceeds the LinqR expression limit")
            }
        }
    }
}

impl std::error::Error for CedarLiftRefusal {}

/// Lifts the allow decision for a Cedar request with a known principal, action, and context,
/// and an unknown resource into a typed [`Filter<T>`]. Cedar's forbid policies take precedence
/// over its permit policies.
///
/// Partially evaluate the request with its resource unknown before calling this function.
/// A response from a request with a known resource describes that resource alone.
///
/// Optional (`Option<T>`) attributes in the schema must be guarded in Cedar by `resource has attr`
/// (in a conjunction) or `!(resource has attr)` (in a disjunction); unguarded reads of optional
/// attributes are refused because Cedar skips a policy on `AttrDoesNotExist`.
pub fn lift_authorization<T: Queryable>(
    response: &PartialResponse,
) -> Result<Filter<T>, CedarLiftRefusal> {
    if response.definitely_errored().next().is_some() {
        return Err(CedarLiftRefusal::PolicyEvaluationError);
    }
    let mut cx = Lift {
        schema: T::schema(),
        arena: PlanArena::for_schema(T::schema()),
        guarded: BTreeSet::new(),
    };
    let mut permits = cx.allocate(|arena| arena.intern(ExprNode::ConstBool(false)))?;
    let mut forbids = permits;
    for policy in response.all_residuals() {
        if !matches!(policy.principal_constraint(), PrincipalConstraint::Any)
            || !matches!(policy.action_constraint(), ActionConstraint::Any)
            || !matches!(policy.resource_constraint(), ResourceConstraint::Any)
        {
            return Err(CedarLiftRefusal::UnresolvedScope);
        }
        // Cedar 4.15's policy-level PST conversion rejects unknowns. Decode its public
        // policy JSON and convert each condition directly, preserving unknown resource nodes.
        let mut document = policy
            .to_json()
            .map_err(|_| CedarLiftRefusal::InvalidResidual)?;
        let conditions = document
            .get_mut("conditions")
            .ok_or(CedarLiftRefusal::InvalidResidual)?;
        let clauses: Vec<Clause> = serde_json::from_value(conditions.take())
            .map_err(|_| CedarLiftRefusal::InvalidResidual)?;
        let mut condition = cx.allocate(|arena| arena.intern(ExprNode::ConstBool(true)))?;
        let mut clause_guards = BTreeSet::new();
        for clause in clauses {
            let (expr, negate) = match clause {
                Clause::When(expr) => (expr, false),
                Clause::Unless(expr) => (expr, true),
            };
            let expr = Expr::try_from(expr).map_err(|_| CedarLiftRefusal::InvalidResidual)?;
            let saved = cx.guarded.clone();
            cx.guarded.extend(clause_guards.iter().copied());
            let lifted = cx.boolean(&expr);
            cx.guarded = saved;
            let mut lifted = lifted?;
            if negate {
                clause_guards.extend(cx.negative_has_guards(&expr));
                lifted = cx.allocate(|arena| arena.intern(ExprNode::Not(lifted)))?;
            } else {
                clause_guards.extend(cx.positive_has_guards(&expr));
            }
            condition = cx.allocate(|arena| arena.mk_and(condition, lifted))?;
        }
        match policy.effect() {
            Effect::Permit => permits = cx.allocate(|arena| arena.mk_or(permits, condition))?,
            Effect::Forbid => forbids = cx.allocate(|arena| arena.mk_or(forbids, condition))?,
        }
    }
    let permitted = cx.allocate(|arena| arena.intern(ExprNode::Not(forbids)))?;
    let root = cx.allocate(|arena| arena.mk_and(permits, permitted))?;
    Filter::try_from_expr(|arena| arena.import_expr(&cx.arena, root))
        .map_err(|_| CedarLiftRefusal::ExpectedBoolean)
}

/// Lifts the allow decision for a Cedar partial-evaluation response into a unified [`Permit<T>`]
/// enforcing the lifted row filter with no column restrictions.
pub fn lift_permit<T: Queryable>(
    response: &PartialResponse,
) -> Result<Permit<T>, CedarLiftRefusal> {
    Ok(Permit::from_filter(lift_authorization::<T>(response)?))
}

/// Lifts the allow decision for a Cedar partial-evaluation response and pairs the resulting row
/// filter with a column [`Guard`] and `context` into a unified [`Permit<T>`].
pub fn lift_permit_with_guard<T, Ctx, Scope>(
    response: &PartialResponse,
    guard: Guard<Ctx, Scope>,
    context: Ctx,
) -> Result<Permit<T>, CedarLiftRefusal>
where
    T: Queryable,
    Ctx: Send + Sync + 'static,
    Scope: GuardScope<T> + Send + Sync + 'static,
{
    Ok(Permit::new(lift_authorization::<T>(response)?, guard, context))
}

struct Lift<'a> {
    schema: &'a Schema,
    arena: PlanArena,
    guarded: BTreeSet<FieldId>,
}

impl Lift<'_> {
    fn allocate(
        &mut self,
        insert: impl FnOnce(&mut PlanArena) -> ExprId,
    ) -> Result<ExprId, CedarLiftRefusal> {
        if self.arena.nodes.len() >= MAX_ARENA_NODES {
            return Err(CedarLiftRefusal::ExpressionLimit);
        }
        Ok(insert(&mut self.arena))
    }

    fn boolean(&mut self, expr: &Expr) -> Result<ExprId, CedarLiftRefusal> {
        let id = self.expr(expr)?;
        if self.arena.ty(id) == ValueType::BOOL {
            Ok(id)
        } else {
            Err(CedarLiftRefusal::ExpectedBoolean)
        }
    }

    fn positive_has_guards(&self, expr: &Expr) -> BTreeSet<FieldId> {
        match expr {
            Expr::HasAttr { expr, attrs } => {
                let mut out = BTreeSet::new();
                if let Ok(path) = extract_has_path(expr, attrs) {
                    if let Some((idx, col)) = self
                        .schema
                        .columns
                        .iter()
                        .enumerate()
                        .find(|(_, col)| col.path == path)
                    {
                        if col.nullable && supports_kind(col.value_type().kind) {
                            out.insert(FieldId(idx as u16));
                        }
                    }
                }
                out
            }
            Expr::BinaryOp {
                op: BinaryOp::And,
                left,
                right,
            } => {
                let mut g = self.positive_has_guards(left);
                g.extend(self.positive_has_guards(right));
                g
            }
            Expr::BinaryOp {
                op: BinaryOp::Or,
                left,
                right,
            } => {
                let gl = self.positive_has_guards(left);
                let gr = self.positive_has_guards(right);
                gl.intersection(&gr).copied().collect()
            }
            Expr::UnaryOp {
                op: UnaryOp::Not,
                expr,
            } => self.negative_has_guards(expr),
            _ => BTreeSet::new(),
        }
    }

    fn negative_has_guards(&self, expr: &Expr) -> BTreeSet<FieldId> {
        match expr {
            Expr::UnaryOp {
                op: UnaryOp::Not,
                expr,
            } => self.positive_has_guards(expr),
            Expr::BinaryOp {
                op: BinaryOp::Or,
                left,
                right,
            } => {
                let mut g = self.negative_has_guards(left);
                g.extend(self.negative_has_guards(right));
                g
            }
            Expr::BinaryOp {
                op: BinaryOp::And,
                left,
                right,
            } => {
                let gl = self.negative_has_guards(left);
                let gr = self.negative_has_guards(right);
                gl.intersection(&gr).copied().collect()
            }
            _ => BTreeSet::new(),
        }
    }

    fn expr(&mut self, expr: &Expr) -> Result<ExprId, CedarLiftRefusal> {
        match expr {
            Expr::Literal(Literal::Bool(value)) => {
                self.allocate(|arena| arena.intern(ExprNode::ConstBool(*value)))
            }
            Expr::Literal(Literal::Long(value)) => {
                self.allocate(|arena| arena.bind_param(Scalar::I64(*value)))
            }
            Expr::Literal(Literal::String(value)) => {
                self.allocate(|arena| arena.bind_param(Scalar::Str(value.to_string())))
            }
            Expr::GetAttr { .. } => {
                let (fid, _) = self.attribute_field(expr)?;
                self.allocate(|arena| arena.intern(ExprNode::Field(fid)))
            }
            Expr::HasAttr { expr, attrs } => self.has_attribute(expr, attrs),
            Expr::UnaryOp {
                op: UnaryOp::Not,
                expr,
            } => {
                let expr = self.boolean(expr)?;
                self.allocate(|arena| arena.intern(ExprNode::Not(expr)))
            }
            Expr::BinaryOp {
                op: BinaryOp::And,
                left,
                right,
            } => {
                let a = self.boolean(left)?;
                let added = self.positive_has_guards(left);
                let saved = self.guarded.clone();
                self.guarded.extend(added);
                let b = self.boolean(right);
                self.guarded = saved;
                let b = b?;
                self.allocate(|arena| arena.mk_and(a, b))
            }
            Expr::BinaryOp {
                op: BinaryOp::Or,
                left,
                right,
            } => {
                let a = self.boolean(left)?;
                let added = self.negative_has_guards(left);
                let saved = self.guarded.clone();
                self.guarded.extend(added);
                let b = self.boolean(right);
                self.guarded = saved;
                let b = b?;
                self.allocate(|arena| arena.mk_or(a, b))
            }
            Expr::BinaryOp {
                op: BinaryOp::Contains,
                left,
                right,
            } => self.lift_contains(left, right),
            Expr::Like { expr, pattern } => self.lift_like(expr, pattern),
            Expr::BinaryOp { op, left, right } => {
                let op = match op {
                    BinaryOp::Eq => CmpOp::Eq,
                    BinaryOp::NotEq => CmpOp::Ne,
                    BinaryOp::Less => CmpOp::Lt,
                    BinaryOp::LessEq => CmpOp::Le,
                    BinaryOp::Greater => CmpOp::Gt,
                    BinaryOp::GreaterEq => CmpOp::Ge,
                    _ => return Err(CedarLiftRefusal::UnsupportedExpression),
                };
                let (left_id, right_id) = self.lift_cmp_operands(left, right)?;
                let left_kind = self.arena.ty(left_id).kind;
                let right_kind = self.arena.ty(right_id).kind;
                if !supports_kind_cmp(op, left_kind, right_kind) {
                    return Err(CedarLiftRefusal::IncompatibleComparison);
                }
                self.allocate(|arena| arena.intern(ExprNode::Cmp(op, left_id, right_id)))
            }
            _ => Err(CedarLiftRefusal::UnsupportedExpression),
        }
    }

    fn lift_cmp_operands(
        &mut self,
        left: &Expr,
        right: &Expr,
    ) -> Result<(ExprId, ExprId), CedarLiftRefusal> {
        match (left, right) {
            (Expr::GetAttr { .. }, Expr::Literal(lit)) => {
                let (fid, ty) = self.attribute_field(left)?;
                let lhs = self.allocate(|arena| arena.intern(ExprNode::Field(fid)))?;
                let scalar = coerce_literal(lit, ty.kind)?;
                let rhs = self.allocate(|arena| arena.bind_param(scalar))?;
                Ok((lhs, rhs))
            }
            (Expr::Literal(lit), Expr::GetAttr { .. }) => {
                let (fid, ty) = self.attribute_field(right)?;
                let scalar = coerce_literal(lit, ty.kind)?;
                let lhs = self.allocate(|arena| arena.bind_param(scalar))?;
                let rhs = self.allocate(|arena| arena.intern(ExprNode::Field(fid)))?;
                Ok((lhs, rhs))
            }
            _ => Ok((self.expr(left)?, self.expr(right)?)),
        }
    }

    fn lift_contains(&mut self, left: &Expr, right: &Expr) -> Result<ExprId, CedarLiftRefusal> {
        let Expr::Set(items) = left else {
            if matches!(left, Expr::GetAttr { .. }) {
                let _ = self.attribute_field(left)?;
            }
            return Err(CedarLiftRefusal::UnsupportedExpression);
        };
        let Expr::GetAttr { .. } = right else {
            return Err(CedarLiftRefusal::UnsupportedExpression);
        };
        let (fid, ty) = self.attribute_field(right)?;
        let mut scalars = Vec::with_capacity(items.len());
        for item in items {
            let Expr::Literal(lit) = item.as_ref() else {
                return Err(CedarLiftRefusal::UnsupportedExpression);
            };
            scalars.push(coerce_literal(lit, ty.kind)?);
        }
        self.allocate(|arena| {
            let pid = arena.alloc_param_id(Scalar::List(scalars));
            let value = arena.intern(ExprNode::Field(fid));
            arena.intern(ExprNode::InSet(value, pid))
        })
    }

    fn lift_like(
        &mut self,
        expr: &Expr,
        pattern: &[PatternElem],
    ) -> Result<ExprId, CedarLiftRefusal> {
        let target = self.expr(expr)?;
        if self.arena.ty(target).kind != ValueKind::Str {
            return Err(CedarLiftRefusal::IncompatibleComparison);
        }
        // Collapse consecutive wildcards; only `*` (empty substring) and `*<chars>*`
        // (literal substring containment) have an exact `ExprNode::Contains` equivalent.
        let mut normalized: Vec<PatternElem> = Vec::with_capacity(pattern.len());
        for elem in pattern {
            if *elem == PatternElem::Wildcard && normalized.last() == Some(&PatternElem::Wildcard) {
                continue;
            }
            normalized.push(elem.clone());
        }
        let needle = match normalized.as_slice() {
            [PatternElem::Wildcard] => String::new(),
            [PatternElem::Wildcard, middle @ .., PatternElem::Wildcard] => {
                let mut text = String::with_capacity(middle.len());
                for elem in middle {
                    match elem {
                        PatternElem::Char(ch) => text.push(*ch),
                        PatternElem::Wildcard => {
                            return Err(CedarLiftRefusal::UnsupportedExpression);
                        }
                    }
                }
                text
            }
            _ => return Err(CedarLiftRefusal::UnsupportedExpression),
        };
        self.allocate(|arena| {
            let pid = arena.alloc_param_id(Scalar::Str(needle));
            arena.intern(ExprNode::Contains(target, pid))
        })
    }

    fn has_attribute(
        &mut self,
        expr: &Expr,
        attrs: &NonEmpty<SmolStr>,
    ) -> Result<ExprId, CedarLiftRefusal> {
        let path = extract_has_path(expr, attrs)?;
        let (index, column) = self
            .schema
            .columns
            .iter()
            .enumerate()
            .find(|(_, col)| col.path == path)
            .ok_or_else(|| CedarLiftRefusal::UnknownAttribute(path.join(".")))?;
        if !supports_kind(column.value_type().kind) {
            return Err(CedarLiftRefusal::UnsupportedAttribute(path.join(".")));
        }
        if !column.nullable {
            return self.allocate(|arena| arena.intern(ExprNode::ConstBool(true)));
        }
        let fid = FieldId(index as u16);
        let field_id = self.allocate(|arena| arena.intern(ExprNode::Field(fid)))?;
        self.allocate(|arena| arena.intern(ExprNode::IsNotNull(field_id)))
    }

    fn attribute_field(&self, mut expr: &Expr) -> Result<(FieldId, ValueType), CedarLiftRefusal> {
        let mut path = Vec::new();
        while let Expr::GetAttr { expr: parent, attr } = expr {
            path.push(attr.as_str());
            expr = parent;
        }
        // The EST-to-PST conversion keeps the quoted Cedar string literal as the name.
        if !matches!(expr, Expr::Unknown { name } if name.as_str() == "\"resource\"") {
            return Err(CedarLiftRefusal::NonResourceAttribute);
        }
        path.reverse();
        let (index, column) = self
            .schema
            .columns
            .iter()
            .enumerate()
            .find(|(_, col)| col.path == path)
            .ok_or_else(|| CedarLiftRefusal::UnknownAttribute(path.join(".")))?;
        let ty = column.value_type();
        let fid = FieldId(index as u16);
        if !supports_kind(ty.kind) || (ty.nullable && !self.guarded.contains(&fid)) {
            return Err(CedarLiftRefusal::UnsupportedAttribute(path.join(".")));
        }
        Ok((fid, ty))
    }
}

fn extract_has_path<'a>(
    mut expr: &'a Expr,
    attrs: &'a NonEmpty<SmolStr>,
) -> Result<Vec<&'a str>, CedarLiftRefusal> {
    let mut prefix = Vec::new();
    while let Expr::GetAttr { expr: parent, attr } = expr {
        prefix.push(attr.as_str());
        expr = parent;
    }
    if !matches!(expr, Expr::Unknown { name } if name.as_str() == "\"resource\"") {
        return Err(CedarLiftRefusal::NonResourceAttribute);
    }
    prefix.reverse();
    prefix.extend(attrs.iter().map(SmolStr::as_str));
    Ok(prefix)
}

fn coerce_literal(lit: &Literal, target: ValueKind) -> Result<Scalar, CedarLiftRefusal> {
    match (lit, target) {
        (Literal::Bool(v), ValueKind::Bool) => Ok(Scalar::Bool(*v)),
        (Literal::Long(v), ValueKind::I64) => Ok(Scalar::I64(*v)),
        (Literal::Long(v), ValueKind::U64) => u64::try_from(*v)
            .map(Scalar::U64)
            .map_err(|_| CedarLiftRefusal::IncompatibleComparison),
        (Literal::String(v), ValueKind::Str) => Ok(Scalar::Str(v.to_string())),
        (Literal::String(v), ValueKind::Enum(meta)) => meta
            .rank(v.as_str())
            .map(|ord| {
                Scalar::Sym(SymVal {
                    ord: ord as u16,
                    variants: meta.variants,
                })
            })
            .ok_or(CedarLiftRefusal::IncompatibleComparison),
        (Literal::EntityUID(_), _) => Err(CedarLiftRefusal::UnsupportedExpression),
        _ => Err(CedarLiftRefusal::IncompatibleComparison),
    }
}
