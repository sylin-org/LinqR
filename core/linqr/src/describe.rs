use crate::entity::{ColumnDef, Queryable};
use crate::ir::{ExprId, ExprNode, FieldId, LogicalPlan, LogicalStage, ParamId, Plan, Scalar};
use std::fmt::{self, Write};

/// Controls how plan and expression diagnostics display fields and scalar values.
pub trait ScalarPresenter {
    /// Formats a column reference for display.
    fn field(&self, column: &ColumnDef) -> String {
        column.path.join(".")
    }
    /// A replacement is explicit even when its text matches the original value.
    fn replacement(&self, _column: Option<&ColumnDef>, _value: &Scalar) -> Option<String> {
        Some("[REDACTED]".into())
    }
    /// Formats a scalar value, applying [`Self::replacement`] when present.
    fn scalar(&self, column: Option<&ColumnDef>, value: &Scalar) -> String {
        self.replacement(column, value)
            .unwrap_or_else(|| value.display_human())
    }
}

fn format_arena_expr(
    arena: &crate::ir::PlanArena,
    schema: &crate::entity::Schema,
    root: ExprId,
    field: &impl Fn(&ColumnDef) -> String,
    parameter: &impl Fn(ParamId, Option<&ColumnDef>, &Scalar) -> String,
) -> String {
    let column = |id: FieldId| schema.col(id);
    let mut first = None;
    let mut multiple = false;
    arena.visit_fields(root, &mut |id| {
        multiple |= first.is_some_and(|prior| prior != id);
        first = first.or(Some(id));
    });
    let related = if multiple { None } else { first.map(column) };
    let mut text = String::new();
    format_expression(&mut text, arena, root, &|id| field(column(id)), &|id| {
        parameter(id, related, arena.param(id))
    });
    text
}

impl crate::ir::PlanArena {
    /// Formats one expression node from this arena against `schema` using `presenter`.
    pub fn describe_expression(
        &self,
        schema: &crate::entity::Schema,
        id: ExprId,
        presenter: &impl ScalarPresenter,
    ) -> String {
        format_arena_expr(
            self,
            schema,
            id,
            &|column| presenter.field(column),
            &|_, column, value| presenter.scalar(column, value),
        )
    }
}

impl<T: Queryable> LogicalPlan<T> {
    /// Describes the stages in execution order with captured values redacted.
    pub fn describe(&self) -> String {
        self.describe_from(self.schema().entity.to_owned())
    }

    /// Formats the plan using a caller-owned presentation policy.
    pub fn describe_presented(&self, presenter: &impl ScalarPresenter) -> String {
        self.describe_with(
            |column| presenter.field(column),
            |_, column, value| presenter.scalar(column, value),
        )
    }

    /// Describes one expression from this plan using the supplied presenter.
    pub fn describe_expression(&self, id: ExprId, presenter: &impl ScalarPresenter) -> String {
        self.arena()
            .describe_expression(self.schema(), id, presenter)
    }

    fn format_expr(
        &self,
        root: ExprId,
        field: &impl Fn(&ColumnDef) -> String,
        parameter: &impl Fn(ParamId, Option<&ColumnDef>, &Scalar) -> String,
    ) -> String {
        format_arena_expr(self.arena(), self.schema(), root, field, parameter)
    }

    /// Formats the plan using custom field and parameter formatters.
    pub fn describe_with(
        &self,
        field: impl Fn(&ColumnDef) -> String,
        parameter: impl Fn(ParamId, Option<&ColumnDef>, &Scalar) -> String,
    ) -> String {
        self.describe_stages(self.schema().entity.to_owned(), field, parameter)
    }

    pub(crate) fn describe_from(&self, input: String) -> String {
        self.describe_stages(
            input,
            |column| column.path.join("."),
            |id, _, _| format!("p{} [REDACTED]", id.0),
        )
    }

    fn describe_stages(
        &self,
        mut result: String,
        field: impl Fn(&ColumnDef) -> String,
        parameter: impl Fn(ParamId, Option<&ColumnDef>, &Scalar) -> String,
    ) -> String {
        if let Some(error) = self.capture_error() {
            return format!("{result} | capture failed ({error})");
        }
        let expr = |root| self.format_expr(root, &field, &parameter);
        for stage in self.stages() {
            match stage {
                LogicalStage::Filter(id) => {
                    write!(result, " | filter {}", expr(*id)).unwrap();
                }
                LogicalStage::Sort(keys) => {
                    result.push_str(" | sort ");
                    for (index, key) in keys.iter().enumerate() {
                        if index > 0 {
                            result.push_str(", ");
                        }
                        write!(result, "{} {:?}", expr(key.expr), key.dir).unwrap();
                    }
                }
                LogicalStage::Skip(count) => {
                    write!(result, " | skip {count}").unwrap();
                }
                LogicalStage::Take(count) => {
                    write!(result, " | take {count}").unwrap();
                }
                LogicalStage::GroupWindow(spec) => {
                    result.push_str(" | group_window [");
                    for (index, key) in spec.keys.iter().enumerate() {
                        if index > 0 {
                            result.push_str(", ");
                        }
                        result.push_str(&expr(*key));
                    }
                    result.push(']');
                    if !spec.order.is_empty() {
                        result.push_str(" order ");
                        for (index, key) in spec.order.iter().enumerate() {
                            if index > 0 {
                                result.push_str(", ");
                            }
                            write!(result, "{} {:?}", expr(key.expr), key.dir).unwrap();
                        }
                    }
                    if spec.skip > 0 {
                        write!(result, " skip {}", spec.skip).unwrap();
                    }
                    if let Some(take) = spec.take {
                        write!(result, " take {take}").unwrap();
                    }
                }
                LogicalStage::Analytic(spec) => {
                    result.push_str(" | window [");
                    for (index, key) in spec.partition_by.iter().enumerate() {
                        if index > 0 {
                            result.push_str(", ");
                        }
                        result.push_str(&expr(*key));
                    }
                    result.push(']');
                    if !spec.order_by.is_empty() {
                        result.push_str(" order ");
                        for (index, key) in spec.order_by.iter().enumerate() {
                            if index > 0 {
                                result.push_str(", ");
                            }
                            result.push_str(&expr(key.expr));
                            if key.dir == crate::ir::SortDir::Desc {
                                result.push_str(" desc");
                            }
                        }
                    }
                    result.push_str(" => (");
                    for (index, slot) in spec.slots.iter().enumerate() {
                        if index > 0 {
                            result.push_str(", ");
                        }
                        match slot {
                            crate::ir::AnalyticSlot::Row(e) => result.push_str(&expr(*e)),
                            crate::ir::AnalyticSlot::Window(op) => match op {
                                crate::ir::WindowOp::RowNumber => result.push_str("row_number()"),
                                crate::ir::WindowOp::Rank => result.push_str("rank()"),
                                crate::ir::WindowOp::DenseRank => result.push_str("dense_rank()"),
                                crate::ir::WindowOp::Lag { expr: e, offset } => {
                                    write!(result, "lag({}, {offset})", expr(*e)).unwrap();
                                }
                                crate::ir::WindowOp::Lead { expr: e, offset } => {
                                    write!(result, "lead({}, {offset})", expr(*e)).unwrap();
                                }
                                crate::ir::WindowOp::Count(_) => result.push_str("wcount()"),
                                crate::ir::WindowOp::Sum { expr: e, .. } => {
                                    write!(result, "wsum({})", expr(*e)).unwrap();
                                }
                                crate::ir::WindowOp::Min { expr: e, .. } => {
                                    write!(result, "wmin({})", expr(*e)).unwrap();
                                }
                                crate::ir::WindowOp::Max { expr: e, .. } => {
                                    write!(result, "wmax({})", expr(*e)).unwrap();
                                }
                                crate::ir::WindowOp::Avg { expr: e, .. } => {
                                    write!(result, "wavg({})", expr(*e)).unwrap();
                                }
                            },
                        }
                    }
                    result.push(')');
                }
                LogicalStage::Group(spec) => {
                    if spec.distinct {
                        result.push_str(" | distinct [");
                        for (index, key) in spec.keys.iter().enumerate() {
                            if index > 0 {
                                result.push_str(", ");
                            }
                            result.push_str(&expr(*key));
                        }
                        result.push(']');
                    } else {
                        result.push_str(" | group [");
                        for (index, key) in spec.keys.iter().enumerate() {
                            if index > 0 {
                                result.push_str(", ");
                            }
                            result.push_str(&expr(*key));
                        }
                        result.push_str("] => (");
                        for (index, slot) in spec.slots.iter().enumerate() {
                            if index > 0 {
                                result.push_str(", ");
                            }
                            match slot {
                                crate::ir::GroupSlot::Key(k) => {
                                    write!(result, "key[{k}]").unwrap();
                                }
                                crate::ir::GroupSlot::Aggregate(op) => match op {
                                    crate::ir::AggregateOp::Count => result.push_str("count()"),
                                    crate::ir::AggregateOp::Sum { expr: e, .. } => {
                                        write!(result, "sum({})", expr(*e)).unwrap();
                                    }
                                    crate::ir::AggregateOp::Min { expr: e } => {
                                        write!(result, "min({})", expr(*e)).unwrap();
                                    }
                                    crate::ir::AggregateOp::Max { expr: e } => {
                                        write!(result, "max({})", expr(*e)).unwrap();
                                    }
                                    crate::ir::AggregateOp::Avg { expr: e } => {
                                        write!(result, "avg({})", expr(*e)).unwrap();
                                    }
                                },
                            }
                        }
                        result.push(')');
                    }
                }
            }
        }
        if !self.projections().is_empty() {
            result.push_str(" | select ");
            for (index, id) in self.projections().iter().enumerate() {
                if index > 0 {
                    result.push_str(", ");
                }
                result.push_str(&expr(*id));
            }
        }
        result
    }
}

fn format_expression(
    out: &mut String,
    arena: &crate::ir::PlanArena,
    id: ExprId,
    field: &impl Fn(FieldId) -> String,
    parameter: &impl Fn(ParamId) -> String,
) {
    let write_expr = |out: &mut String, id| format_expression(out, arena, id, field, parameter);
    match arena.node(id) {
        ExprNode::Field(id) => out.push_str(&field(*id)),
        ExprNode::GroupSlot {
            generation, slot, ..
        } => write!(out, "$g{generation}_{slot}").unwrap(),
        ExprNode::Param(id) => out.push_str(&parameter(*id)),
        ExprNode::ConstBool(value) => write!(out, "{value}").unwrap(),
        ExprNode::InSet(id, param) => {
            write_expr(out, *id);
            write!(out, " in {}", parameter(*param)).unwrap()
        }
        ExprNode::StartsWith(id, param) => {
            out.push_str("starts_with(");
            write_expr(out, *id);
            write!(out, ", {})", parameter(*param)).unwrap();
        }
        ExprNode::EndsWith(id, param) => {
            out.push_str("ends_with(");
            write_expr(out, *id);
            write!(out, ", {})", parameter(*param)).unwrap();
        }
        ExprNode::Matches(id, param, separator) => {
            out.push_str("matches(");
            write_expr(out, *id);
            write!(out, ", {}", parameter(*param)).unwrap();
            if let Some(sep) = separator {
                write!(out, ", {sep:?}").unwrap();
            }
            out.push(')');
        }
        ExprNode::Contains(id, param) => {
            out.push_str("contains(");
            write_expr(out, *id);
            write!(out, ", {})", parameter(*param)).unwrap();
        }
        ExprNode::Not(operand)
        | ExprNode::IsNull(operand)
        | ExprNode::IsNotNull(operand)
        | ExprNode::Trim(operand)
        | ExprNode::Lower(operand)
        | ExprNode::Upper(operand)
        | ExprNode::ByteLen(operand)
        | ExprNode::CharCount(operand) => {
            let name = match arena.node(id) {
                ExprNode::Not(_) => "not",
                ExprNode::IsNull(_) => "is_null",
                ExprNode::IsNotNull(_) => "is_not_null",
                ExprNode::Trim(_) => "trim",
                ExprNode::Lower(_) => "lower",
                ExprNode::Upper(_) => "upper",
                ExprNode::ByteLen(_) => "byte_len",
                _ => "char_count",
            };
            write!(out, "{name}(").unwrap();
            write_expr(out, *operand);
            out.push(')');
        }
        ExprNode::And(items) | ExprNode::Or(items) => {
            let separator = if matches!(arena.node(id), ExprNode::And(_)) {
                " && "
            } else {
                " || "
            };
            out.push('(');
            let mut items = items.clone();
            arena.canonicalize_operands(&mut items);
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(separator);
                }
                write_expr(out, *item);
            }
            out.push(')');
        }
        ExprNode::Cmp(_, left, right)
        | ExprNode::Arith(_, left, right)
        | ExprNode::EqNullable(left, right)
        | ExprNode::NeNullable(left, right)
        | ExprNode::Coalesce(left, right) => {
            let op = match arena.node(id) {
                ExprNode::Cmp(op, _, _) => format!("{op:?}"),
                ExprNode::Arith(op, _, _) => format!("{op:?}"),
                ExprNode::EqNullable(..) => "=".into(),
                ExprNode::NeNullable(..) => "!=".into(),
                _ => "coalesce".into(),
            };
            out.push('(');
            write_expr(out, *left);
            write!(out, " {op} ").unwrap();
            write_expr(out, *right);
            out.push(')');
        }
        ExprNode::CaseWhen { arms, else_expr } => {
            out.push_str("case");
            for (condition, value) in arms {
                out.push_str(" when ");
                write_expr(out, *condition);
                out.push_str(" then ");
                write_expr(out, *value);
            }
            out.push_str(" else ");
            write_expr(out, *else_expr);
            out.push_str(" end");
        }
        ExprNode::VectorDistance { metric, lhs, rhs } => {
            let name = match metric {
                crate::ir::VectorMetric::L2 => "l2_distance",
                crate::ir::VectorMetric::Cosine => "cosine_distance",
                crate::ir::VectorMetric::InnerProduct => "inner_product",
            };
            write!(out, "{name}(").unwrap();
            write_expr(out, *lhs);
            out.push_str(", ");
            write_expr(out, *rhs);
            out.push(')');
        }
        ExprNode::ArrayContains(arr, elem) => {
            out.push_str("array_contains(");
            write_expr(out, *arr);
            out.push_str(", ");
            write_expr(out, *elem);
            out.push(')');
        }
        ExprNode::ArrayLen(arr) => {
            out.push_str("array_len(");
            write_expr(out, *arr);
            out.push(')');
        }
        ExprNode::ArrayAny { array, pred, .. } => {
            out.push_str("array_any(");
            write_expr(out, *array);
            out.push_str(", ");
            write_expr(out, *pred);
            out.push(')');
        }
        ExprNode::ArrayAll { array, pred, .. } => {
            out.push_str("array_all(");
            write_expr(out, *array);
            out.push_str(", ");
            write_expr(out, *pred);
            out.push(')');
        }
        ExprNode::ArrayElem { depth, .. } => {
            write!(out, "$el{depth}").unwrap();
        }
    }
}

impl<T: Queryable> fmt::Display for LogicalPlan<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.describe())
    }
}

impl<T: Queryable, O, M> fmt::Display for Plan<T, O, M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.logical, f)
    }
}
