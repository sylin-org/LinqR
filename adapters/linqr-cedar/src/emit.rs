use crate::{supports_kind, supports_kind_cmp};
use cedar_policy::pst::{BinaryOp, Clause, Expr, Literal, NonEmpty, PatternElem, UnaryOp, Var};
use linqr::entity::Schema;
use linqr::ir::{
    CmpOp, ExprId, ExprNode, FieldId, LogicalPlan, LogicalStage, PlanArena, Scalar, ValueKind,
    ValueType,
};
use linqr::{CaptureError, Queryable};
use std::fmt;
use std::sync::Arc;

/// Why a LinqR plan cannot become an exact Cedar condition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CedarEmitRefusal {
    Capture(CaptureError),
    FilterPlanRequired,
    UnsupportedAttribute(String),
    UnsupportedExpression,
    IncompatibleComparison,
    ExpectedBoolean,
}

impl fmt::Display for CedarEmitRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Capture(error) => fmt::Display::fmt(error, f),
            Self::FilterPlanRequired => {
                f.write_str("a Cedar condition requires a filter-only plan")
            }
            Self::UnsupportedAttribute(path) => write!(
                f,
                "resource attribute {path} must be a Boolean, Long, String, or unit enum"
            ),
            Self::UnsupportedExpression => {
                f.write_str("the LinqR filter contains an unsupported expression")
            }
            Self::IncompatibleComparison => {
                f.write_str("Cedar cannot preserve the comparison's operand types or ordering")
            }
            Self::ExpectedBoolean => f.write_str("a Cedar condition must have Boolean type"),
        }
    }
}

impl std::error::Error for CedarEmitRefusal {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Capture(error) => Some(error),
            _ => None,
        }
    }
}

/// Emits a Cedar `when` clause for a filter-only plan, such as
/// `emit_when(&policy.compliant_filter())` or `emit_when(&policy.compliant_plan())`.
///
/// The resource must provide attributes matching the entity schema's field paths (omitting
/// `Option<T>` attributes when `None`). Boolean logic, same-type equality (including unit enums
/// and `Option<T>`), signed and in-range unsigned integer comparisons, string `.contains(..)`
/// (`like "*...*"`), and `.is_in(..)` set membership are translated. Types Cedar cannot represent
/// losslessly (such as `Decimal`, `f64`, `Bytes`, `Timestamp`, `Date`, `Uuid`) are refused.
pub fn emit_when<T: Queryable>(plan: &LogicalPlan<T>) -> Result<Clause, CedarEmitRefusal> {
    if let Some(error) = plan.capture_error() {
        return Err(CedarEmitRefusal::Capture(error));
    }
    if !plan.is_filter_only() {
        return Err(CedarEmitRefusal::FilterPlanRequired);
    }
    let cx = Emit {
        arena: plan.arena(),
        schema: plan.schema(),
    };
    let conditions = plan.stages().iter().map(|stage| match stage {
        LogicalStage::Filter(expr) => cx.boolean(*expr),
        _ => Err(CedarEmitRefusal::FilterPlanRequired),
    });
    let condition = boolean_chain(BinaryOp::And, true, conditions)?;
    Ok(Clause::When(Arc::new(condition)))
}

struct Emit<'a> {
    arena: &'a PlanArena,
    schema: &'a Schema,
}

impl Emit<'_> {
    fn boolean(&self, id: ExprId) -> Result<Expr, CedarEmitRefusal> {
        if self.arena.ty(id) != ValueType::BOOL {
            return Err(CedarEmitRefusal::ExpectedBoolean);
        }
        self.expr(id)
    }

    fn check_endpoint_attr(&self, id: ExprId) -> Result<(), CedarEmitRefusal> {
        if let ExprNode::Field(fid) = self.arena.node(id) {
            let col = self.schema.col(*fid);
            if !supports_kind(col.value_type().kind) {
                return Err(CedarEmitRefusal::UnsupportedAttribute(col.path.join(".")));
            }
        }
        Ok(())
    }

    fn field_get(&self, fid: FieldId) -> Result<Expr, CedarEmitRefusal> {
        let column = self.schema.col(fid);
        if !supports_kind(column.value_type().kind) {
            return Err(CedarEmitRefusal::UnsupportedAttribute(
                column.path.join("."),
            ));
        }
        Ok(column
            .path
            .iter()
            .fold(Expr::Var(Var::Resource), |parent, &attr| Expr::GetAttr {
                expr: Arc::new(parent),
                attr: attr.into(),
            }))
    }

    fn field_has(&self, fid: FieldId) -> Result<Expr, CedarEmitRefusal> {
        let column = self.schema.col(fid);
        if !supports_kind(column.value_type().kind) {
            return Err(CedarEmitRefusal::UnsupportedAttribute(
                column.path.join("."),
            ));
        }
        if !column.nullable {
            return Ok(Expr::Literal(Literal::Bool(true)));
        }
        let (&leaf, prefix) = column
            .path
            .split_last()
            .ok_or(CedarEmitRefusal::UnsupportedExpression)?;
        let parent = prefix
            .iter()
            .fold(Expr::Var(Var::Resource), |parent, &attr| Expr::GetAttr {
                expr: Arc::new(parent),
                attr: attr.into(),
            });
        Ok(Expr::HasAttr {
            expr: Arc::new(parent),
            attrs: NonEmpty::new(leaf.into()),
        })
    }

    fn nullable_guard(&self, id: ExprId) -> Result<Option<Expr>, CedarEmitRefusal> {
        match self.arena.node(id) {
            ExprNode::Field(fid) => {
                let col = self.schema.col(*fid);
                if !supports_kind(col.value_type().kind) {
                    return Err(CedarEmitRefusal::UnsupportedAttribute(col.path.join(".")));
                }
                if col.nullable {
                    Ok(Some(self.field_has(*fid)?))
                } else {
                    Ok(None)
                }
            }
            _ if !self.arena.ty(id).nullable => Ok(None),
            _ => Err(CedarEmitRefusal::UnsupportedExpression),
        }
    }

    fn emit_is_null(&self, target: ExprId, expect_null: bool) -> Result<Expr, CedarEmitRefusal> {
        match self.arena.node(target) {
            ExprNode::Field(fid) => {
                let col = self.schema.col(*fid);
                if !supports_kind(col.value_type().kind) {
                    return Err(CedarEmitRefusal::UnsupportedAttribute(col.path.join(".")));
                }
                if !col.nullable {
                    return Ok(Expr::Literal(Literal::Bool(!expect_null)));
                }
                let has = self.field_has(*fid)?;
                Ok(if expect_null { not_expr(has) } else { has })
            }
            ExprNode::Param(pid) => {
                let is_null = self.arena.params()[pid.0 as usize] == Scalar::Null;
                Ok(Expr::Literal(Literal::Bool(is_null == expect_null)))
            }
            _ => Err(CedarEmitRefusal::UnsupportedExpression),
        }
    }

    fn emit_nullable_eq(
        &self,
        left: ExprId,
        right: ExprId,
        is_eq: bool,
    ) -> Result<Expr, CedarEmitRefusal> {
        self.check_endpoint_attr(left)?;
        self.check_endpoint_attr(right)?;
        let lt = self.arena.ty(left);
        let rt = self.arena.ty(right);
        if lt.kind == ValueKind::Null && rt.kind == ValueKind::Null {
            return Ok(Expr::Literal(Literal::Bool(is_eq)));
        }
        if rt.kind == ValueKind::Null {
            return self.emit_is_null(left, is_eq);
        }
        if lt.kind == ValueKind::Null {
            return self.emit_is_null(right, is_eq);
        }
        if !supports_kind_cmp(CmpOp::Eq, lt.kind, rt.kind) {
            return Err(CedarEmitRefusal::IncompatibleComparison);
        }
        match (self.nullable_guard(left)?, self.nullable_guard(right)?) {
            (None, None) => Ok(binary(
                if is_eq { BinaryOp::Eq } else { BinaryOp::NotEq },
                self.expr(left)?,
                self.expr(right)?,
            )),
            (Some(has), None) | (None, Some(has)) => {
                if is_eq {
                    Ok(binary(
                        BinaryOp::And,
                        has,
                        binary(BinaryOp::Eq, self.expr(left)?, self.expr(right)?),
                    ))
                } else {
                    Ok(binary(
                        BinaryOp::Or,
                        not_expr(has),
                        binary(BinaryOp::NotEq, self.expr(left)?, self.expr(right)?),
                    ))
                }
            }
            (Some(has_l), Some(has_r)) => {
                let both_absent = binary(
                    BinaryOp::And,
                    not_expr(has_l.clone()),
                    not_expr(has_r.clone()),
                );
                let both_present_eq = binary(
                    BinaryOp::And,
                    binary(BinaryOp::And, has_l, has_r),
                    binary(BinaryOp::Eq, self.expr(left)?, self.expr(right)?),
                );
                let eq_expr = binary(BinaryOp::Or, both_absent, both_present_eq);
                Ok(if is_eq { eq_expr } else { not_expr(eq_expr) })
            }
        }
    }

    fn expr(&self, id: ExprId) -> Result<Expr, CedarEmitRefusal> {
        Ok(match self.arena.node(id) {
            ExprNode::ConstBool(value) => Expr::Literal(Literal::Bool(*value)),
            ExprNode::Field(fid) => self.field_get(*fid)?,
            ExprNode::Param(pid) => {
                Expr::Literal(scalar_literal(&self.arena.params()[pid.0 as usize])?)
            }
            ExprNode::Not(expr) => not_expr(self.boolean(*expr)?),
            ExprNode::And(exprs) => boolean_chain(
                BinaryOp::And,
                true,
                exprs.iter().map(|&expr| self.boolean(expr)),
            )?,
            ExprNode::Or(exprs) => boolean_chain(
                BinaryOp::Or,
                false,
                exprs.iter().map(|&expr| self.boolean(expr)),
            )?,
            ExprNode::IsNull(target) => self.emit_is_null(*target, true)?,
            ExprNode::IsNotNull(target) => self.emit_is_null(*target, false)?,
            ExprNode::EqNullable(left, right) => self.emit_nullable_eq(*left, *right, true)?,
            ExprNode::NeNullable(left, right) => self.emit_nullable_eq(*left, *right, false)?,
            ExprNode::Cmp(op, left, right) => {
                self.check_endpoint_attr(*left)?;
                self.check_endpoint_attr(*right)?;
                let lt = self.arena.ty(*left);
                let rt = self.arena.ty(*right);
                if lt.kind == ValueKind::Null || rt.kind == ValueKind::Null {
                    return Ok(Expr::Literal(Literal::Bool(false)));
                }
                if !supports_kind_cmp(*op, lt.kind, rt.kind) {
                    return Err(CedarEmitRefusal::IncompatibleComparison);
                }
                let g_left = self.nullable_guard(*left)?;
                let g_right = self.nullable_guard(*right)?;
                let op = match op {
                    CmpOp::Eq => BinaryOp::Eq,
                    CmpOp::Ne => BinaryOp::NotEq,
                    CmpOp::Lt => BinaryOp::Less,
                    CmpOp::Le => BinaryOp::LessEq,
                    CmpOp::Gt => BinaryOp::Greater,
                    CmpOp::Ge => BinaryOp::GreaterEq,
                };
                let mut out = binary(op, self.expr(*left)?, self.expr(*right)?);
                if let Some(g) = g_right {
                    out = binary(BinaryOp::And, g, out);
                }
                if let Some(g) = g_left {
                    out = binary(BinaryOp::And, g, out);
                }
                out
            }
            ExprNode::Matches(..) => return Err(CedarEmitRefusal::UnsupportedExpression),
            ExprNode::Contains(target, pid) => {
                self.check_endpoint_attr(*target)?;
                let target_ty = self.arena.ty(*target);
                if target_ty.kind != ValueKind::Str {
                    return Err(CedarEmitRefusal::UnsupportedExpression);
                }
                let Scalar::Str(needle) = &self.arena.params()[pid.0 as usize] else {
                    return Err(CedarEmitRefusal::UnsupportedExpression);
                };
                let g_target = self.nullable_guard(*target)?;
                let pattern = if needle.is_empty() {
                    vec![PatternElem::Wildcard]
                } else {
                    let mut elems = Vec::with_capacity(needle.chars().count() + 2);
                    elems.push(PatternElem::Wildcard);
                    elems.extend(needle.chars().map(PatternElem::Char));
                    elems.push(PatternElem::Wildcard);
                    elems
                };
                let like = Expr::Like {
                    expr: Arc::new(self.expr(*target)?),
                    pattern,
                };
                match g_target {
                    Some(has) => binary(BinaryOp::And, has, like),
                    None => like,
                }
            }
            ExprNode::InSet(operand, pid) => {
                let ExprNode::Field(fid) = self.arena.node(*operand) else {
                    return Err(CedarEmitRefusal::UnsupportedExpression);
                };
                let col = self.schema.col(*fid);
                if !supports_kind(col.value_type().kind) {
                    return Err(CedarEmitRefusal::UnsupportedAttribute(col.path.join(".")));
                }
                let Scalar::List(items) = &self.arena.params()[pid.0 as usize] else {
                    return Err(CedarEmitRefusal::UnsupportedExpression);
                };
                let mut has_null = false;
                let mut set_items = Vec::with_capacity(items.len());
                for item in items {
                    if *item == Scalar::Null {
                        has_null = true;
                    } else {
                        set_items.push(Arc::new(Expr::Literal(scalar_literal(item)?)));
                    }
                }
                if set_items.is_empty() {
                    if has_null && col.nullable {
                        not_expr(self.field_has(*fid)?)
                    } else {
                        Expr::Literal(Literal::Bool(false))
                    }
                } else {
                    let contains = binary(
                        BinaryOp::Contains,
                        Expr::Set(set_items),
                        self.field_get(*fid)?,
                    );
                    let present_match = if col.nullable {
                        binary(BinaryOp::And, self.field_has(*fid)?, contains)
                    } else {
                        contains
                    };
                    if has_null && col.nullable {
                        binary(BinaryOp::Or, not_expr(self.field_has(*fid)?), present_match)
                    } else {
                        present_match
                    }
                }
            }
            _ => return Err(CedarEmitRefusal::UnsupportedExpression),
        })
    }
}

fn scalar_literal(scalar: &Scalar) -> Result<Literal, CedarEmitRefusal> {
    match scalar {
        Scalar::Bool(value) => Ok(Literal::Bool(*value)),
        Scalar::I64(value) => Ok(Literal::Long(*value)),
        Scalar::U64(value) => i64::try_from(*value)
            .map(Literal::Long)
            .map_err(|_| CedarEmitRefusal::IncompatibleComparison),
        Scalar::Str(value) => Ok(Literal::String(value.as_str().into())),
        Scalar::Sym(value) => Ok(Literal::String(value.name().into())),
        _ => Err(CedarEmitRefusal::UnsupportedExpression),
    }
}

fn not_expr(expr: Expr) -> Expr {
    Expr::UnaryOp {
        op: UnaryOp::Not,
        expr: Arc::new(expr),
    }
}

fn boolean_chain(
    op: BinaryOp,
    identity: bool,
    mut expressions: impl Iterator<Item = Result<Expr, CedarEmitRefusal>>,
) -> Result<Expr, CedarEmitRefusal> {
    let first = expressions
        .next()
        .transpose()?
        .unwrap_or(Expr::Literal(Literal::Bool(identity)));
    expressions.try_fold(first, |left, right| Ok(binary(op, left, right?)))
}

fn binary(op: BinaryOp, left: Expr, right: Expr) -> Expr {
    Expr::BinaryOp {
        op,
        left: Arc::new(left),
        right: Arc::new(right),
    }
}
