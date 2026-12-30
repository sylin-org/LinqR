use super::*;

/// Logical expression AST node stored inside a [`PlanArena`].
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ExprNode<E = ExprId, P = ParamId> {
    /// Constant boolean literal.
    ConstBool(bool),
    /// Reference to a flattened leaf column of the input entity.
    Field(FieldId),
    /// Reference to a bound scalar parameter slot.
    Param(P),
    /// Two-valued logical negation.
    Not(E),
    /// Short-circuit logical conjunction of two or more boolean expressions.
    And(Vec<E>),
    /// Short-circuit logical disjunction of two or more boolean expressions.
    Or(Vec<E>),
    /// Two-valued comparison (returns `false` when either operand is null).
    Cmp(CmpOp, E, E),
    /// Checked binary arithmetic operation (propagates null).
    Arith(ArithOp, E, E),
    /// Null check (`true` when the operand is null).
    IsNull(E),
    /// Non-null check (`true` when the operand is not null).
    IsNotNull(E),
    /// Null-safe equality (`None == None` is `true`).
    EqNullable(E, E),
    /// Null-safe inequality (`None != Some(x)` is `true`).
    NeNullable(E, E),
    /// Returns the first operand if non-null, otherwise evaluates and returns the second.
    Coalesce(E, E),
    /// Strips leading and trailing Unicode whitespace from a string.
    Trim(E),
    /// Converts a string to lowercase using Unicode case mapping.
    Lower(E),
    /// Converts a string to uppercase using Unicode case mapping.
    Upper(E),
    /// UTF-8 byte length of a string (`str::len`).
    ByteLen(E),
    /// Unicode scalar value count of a string (`str::chars().count`).
    CharCount(E),
    /// Prefix check against a string parameter (`false` on null).
    StartsWith(E, P),
    /// Suffix check against a string parameter (`false` on null).
    EndsWith(E, P),
    /// Substring check against a string parameter (`false` on null).
    Contains(E, P),
    /// Glob/wildcard match against a string parameter with optional path separator (`false` on null).
    Matches(E, P, Option<char>),
    /// Membership test against a parameter holding [`Scalar::List`].
    InSet(E, P),
    /// Multi-branch conditional expression evaluating `(condition, value)` arms in order.
    CaseWhen {
        /// Ordered `(condition, result)` pairs evaluated until the first `true` condition.
        arms: Vec<(E, E)>,
        /// Fallback expression evaluated when no arm condition matches.
        else_expr: E,
    },
    /// Exact distance or inner product between two equal-dimension vectors, yielding `f64`
    /// (or `Option<f64>` when either operand is nullable).
    VectorDistance {
        /// Distance or similarity metric to evaluate.
        metric: VectorMetric,
        /// Left-hand vector expression.
        lhs: E,
        /// Right-hand vector expression.
        rhs: E,
    },
    /// Reference to an output slot of a preceding [`LogicalStage::Group`].
    GroupSlot {
        /// Grouping stage generation number that produced this slot.
        generation: u16,
        /// Zero-based slot index within the group's output layout.
        slot: u16,
        /// Static value type of the referenced group slot.
        ty: ValueType,
    },
    /// Element-membership check on an array column (`array.contains(elem)`).
    ArrayContains(E, E),
    /// Element count of an array column (`array.len()`), yielding `u64` (or `Option<u64>`).
    ArrayLen(E),
    /// Existential quantifier over array elements (`array.any(|el| pred)`).
    ArrayAny {
        /// Array expression to iterate over.
        array: E,
        /// Static non-null element type bound at the quantifier's depth.
        elem: ValueType,
        /// Boolean predicate evaluated per element with [`ExprNode::ArrayElem`].
        pred: E,
    },
    /// Universal quantifier over array elements (`array.all(|el| pred)`).
    ArrayAll {
        /// Array expression to iterate over.
        array: E,
        /// Static non-null element type bound at the quantifier's depth.
        elem: ValueType,
        /// Boolean predicate evaluated per element with [`ExprNode::ArrayElem`].
        pred: E,
    },
    /// Reference to the current element bound by an enclosing [`ExprNode::ArrayAny`] or [`ExprNode::ArrayAll`].
    ArrayElem {
        /// Nesting depth of the enclosing quantifier (0 for outermost).
        depth: u16,
        /// Static value type of the bound element.
        ty: ValueType,
    },
}

impl<E, P> ExprNode<E, P> {
    /// Substitute child and parameter IDs when copying into another arena.
    /// Each child is visited before its parameter, in evaluation order.
    pub fn map_ids<C>(
        self,
        cx: &mut C,
        expr: impl Fn(&mut C, E) -> ExprId,
        param: impl Fn(&mut C, P) -> ParamId,
    ) -> ExprNode {
        use ExprNode::*;
        match self {
            Field(f) => Field(f),
            ConstBool(b) => ConstBool(b),
            Param(p) => Param(param(cx, p)),
            Not(a) => Not(expr(cx, a)),
            And(xs) => And(xs.into_iter().map(|x| expr(cx, x)).collect()),
            Or(xs) => Or(xs.into_iter().map(|x| expr(cx, x)).collect()),
            Cmp(op, a, b) => Cmp(op, expr(cx, a), expr(cx, b)),
            Arith(op, a, b) => Arith(op, expr(cx, a), expr(cx, b)),
            IsNull(a) => IsNull(expr(cx, a)),
            IsNotNull(a) => IsNotNull(expr(cx, a)),
            EqNullable(a, b) => EqNullable(expr(cx, a), expr(cx, b)),
            NeNullable(a, b) => NeNullable(expr(cx, a), expr(cx, b)),
            Coalesce(a, b) => Coalesce(expr(cx, a), expr(cx, b)),
            Trim(a) => Trim(expr(cx, a)),
            Lower(a) => Lower(expr(cx, a)),
            Upper(a) => Upper(expr(cx, a)),
            ByteLen(a) => ByteLen(expr(cx, a)),
            CharCount(a) => CharCount(expr(cx, a)),
            StartsWith(a, p) => StartsWith(expr(cx, a), param(cx, p)),
            EndsWith(a, p) => EndsWith(expr(cx, a), param(cx, p)),
            Contains(a, p) => Contains(expr(cx, a), param(cx, p)),
            Matches(a, p, sep) => Matches(expr(cx, a), param(cx, p), sep),
            InSet(a, p) => InSet(expr(cx, a), param(cx, p)),
            CaseWhen { arms, else_expr } => CaseWhen {
                arms: arms
                    .into_iter()
                    .map(|(a, b)| (expr(cx, a), expr(cx, b)))
                    .collect(),
                else_expr: expr(cx, else_expr),
            },
            VectorDistance { metric, lhs, rhs } => VectorDistance {
                metric,
                lhs: expr(cx, lhs),
                rhs: expr(cx, rhs),
            },
            GroupSlot {
                generation,
                slot,
                ty,
            } => GroupSlot {
                generation,
                slot,
                ty,
            },
            ArrayContains(a, b) => ArrayContains(expr(cx, a), expr(cx, b)),
            ArrayLen(a) => ArrayLen(expr(cx, a)),
            ArrayAny { array, elem, pred } => ArrayAny {
                array: expr(cx, array),
                elem,
                pred: expr(cx, pred),
            },
            ArrayAll { array, elem, pred } => ArrayAll {
                array: expr(cx, array),
                elem,
                pred: expr(cx, pred),
            },
            ArrayElem { depth, ty } => ArrayElem { depth, ty },
        }
    }
}

/// One scalar aggregate fold over a whole query or one group's members.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AggregateOp {
    /// Counts all surviving rows in the partition (`u64`).
    Count,
    /// Sums non-null values of `expr` into numeric kind `total`.
    Sum {
        /// Numeric expression to sum.
        expr: ExprId,
        /// Target numeric [`ValueKind`] of the accumulated total.
        total: ValueKind,
    },
    /// Minimum non-null value of `expr`, or null if no non-null values exist.
    Min {
        /// Ordered expression to minimize.
        expr: ExprId,
    },
    /// Maximum non-null value of `expr`, or null if no non-null values exist.
    Max {
        /// Ordered expression to maximize.
        expr: ExprId,
    },
    /// Arithmetic mean of non-null values of `expr` as `Option<f64>`.
    Avg {
        /// Numeric expression to average.
        expr: ExprId,
    },
}

impl AggregateOp {
    /// A checked total can fail even when its selector is a plain field.
    pub fn can_error(self, arena: &PlanArena) -> bool {
        matches!(self, Self::Sum { .. } | Self::Avg { .. })
            || self.expr().is_some_and(|x| arena.can_error(x))
    }

    /// Whether measure state can fail independently of reading a valid operand.
    pub fn checks_accumulator(self) -> bool {
        matches!(
            self,
            Self::Sum {
                total: ValueKind::F64,
                ..
            }
        )
    }

    /// Returns the operand expression folded by this aggregate, or `None` for [`Self::Count`].
    #[inline]
    pub fn expr(self) -> Option<ExprId> {
        match self {
            Self::Count => None,
            Self::Sum { expr, .. }
            | Self::Min { expr }
            | Self::Max { expr }
            | Self::Avg { expr } => Some(expr),
        }
    }

    /// Computes the output [`ValueType`] of this aggregate using raw arena `nodes`.
    pub fn output_type_nodes(self, nodes: &[TypedNode]) -> ValueType {
        match self {
            Self::Count => ValueType::of(ValueKind::U64, false),
            Self::Sum { total, .. } => ValueType::of(total, false),
            Self::Min { expr } | Self::Max { expr } => {
                ValueType::of(nodes[expr.0 as usize].ty.kind, true)
            }
            Self::Avg { .. } => ValueType::of(ValueKind::F64, true),
        }
    }

    /// Computes the output [`ValueType`] of this aggregate in `arena`.
    pub fn output_type(self, arena: &PlanArena) -> ValueType {
        self.output_type_nodes(&arena.nodes)
    }

    /// The same result as finishing an accumulator without stepping it.
    pub fn empty_scalar(self) -> Result<Scalar, EvalError> {
        AggregateAcc::from_op(self).finish()
    }

    pub(crate) fn remap(self, map: &mut impl FnMut(ExprId) -> ExprId) -> Self {
        match self {
            Self::Count => Self::Count,
            Self::Sum { expr, total } => Self::Sum {
                expr: map(expr),
                total,
            },
            Self::Min { expr } => Self::Min { expr: map(expr) },
            Self::Max { expr } => Self::Max { expr: map(expr) },
            Self::Avg { expr } => Self::Avg { expr: map(expr) },
        }
    }

    /// Imports this aggregate's operand expression from `src` into `dst`.
    pub fn import_into(self, dst: &mut PlanArena, src: &PlanArena) -> Self {
        self.remap(&mut |id| dst.import_expr(src, id))
    }
}

/// One scalar output column produced by [`GroupSpec`]: either a group key component or an aggregate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GroupSlot {
    /// Emits the `usize`-th grouping key from [`GroupSpec::keys`].
    Key(usize),
    /// Emits the finalized result of the given [`AggregateOp`].
    Aggregate(AggregateOp),
}

impl GroupSlot {
    /// Computes the output [`ValueType`] of this slot using raw arena `nodes` and group `keys`.
    pub fn output_type_nodes(self, nodes: &[TypedNode], keys: &[ExprId]) -> ValueType {
        match self {
            Self::Key(idx) => nodes[keys[idx].0 as usize].ty,
            Self::Aggregate(op) => op.output_type_nodes(nodes),
        }
    }

    /// Computes the output [`ValueType`] of this slot in `arena` given group `keys`.
    pub fn output_type(self, arena: &PlanArena, keys: &[ExprId]) -> ValueType {
        self.output_type_nodes(&arena.nodes, keys)
    }
}

/// Stage descriptor partitioning surviving rows by `keys` and folding each partition into `slots`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GroupSpec {
    /// Monotonic grouping generation referenced by downstream [`ExprNode::GroupSlot`] nodes.
    pub generation: u16,
    /// Expressions forming the composite partition key.
    pub keys: Vec<ExprId>,
    /// Output columns produced per group, combining keys and aggregates.
    pub slots: Vec<GroupSlot>,
    /// True when lowered from `.distinct()` (all slots are `GroupSlot::Key(0..keys.len())`).
    pub distinct: bool,
}

impl GroupSpec {
    /// Member operations the group evaluates before it can deliver any output.
    /// Consumers of group rows can discard slots only after this fold.
    pub fn aggregates(&self) -> impl Iterator<Item = AggregateOp> + '_ {
        self.slots.iter().filter_map(|slot| match slot {
            GroupSlot::Key(_) => None,
            GroupSlot::Aggregate(op) => Some(*op),
        })
    }

    /// Partitioning and folding consume the entire stage, even for a single output.
    /// This also covers distinct, which partitions by its projected keys.
    pub fn can_error(&self, arena: &PlanArena) -> bool {
        self.keys.iter().any(|&k| arena.can_error(k))
            || self.aggregates().any(|op| op.can_error(arena))
    }

    pub(super) fn remap(&self, offset: u16, map: &mut impl FnMut(ExprId) -> ExprId) -> Self {
        let keys = self.keys.iter().copied().map(&mut *map).collect();
        let slots = self
            .slots
            .iter()
            .map(|&slot| match slot {
                GroupSlot::Key(i) => GroupSlot::Key(i),
                GroupSlot::Aggregate(op) => GroupSlot::Aggregate(op.remap(map)),
            })
            .collect();
        Self {
            generation: self.generation + offset,
            keys,
            slots,
            distinct: self.distinct,
        }
    }
}

/// Partitioned per-group ordering and window (`group_by(..).order_by(..).skip(..).take(..)` / `top` / `bottom`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GroupWindowSpec {
    /// Partition key expressions grouping input rows into buckets.
    pub keys: Vec<ExprId>,
    /// Ordering applied within each partition before slicing.
    pub order: Vec<SortSpec>,
    /// Number of leading rows skipped in each partition.
    pub skip: usize,
    /// Optional maximum number of rows kept from each partition after `skip`.
    pub take: Option<usize>,
}

impl GroupWindowSpec {
    /// Returns `true` if any partition key or order expression can return an evaluation error.
    pub fn can_error(&self, arena: &PlanArena) -> bool {
        self.keys.iter().any(|&k| arena.can_error(k))
            || self.order.iter().any(|s| arena.can_error(s.expr))
    }

    pub(super) fn remap(&self, map: &mut impl FnMut(ExprId) -> ExprId) -> Self {
        let keys = self.keys.iter().copied().map(&mut *map).collect();
        let order = self
            .order
            .iter()
            .map(|k| SortSpec {
                expr: map(k.expr),
                dir: k.dir,
            })
            .collect();
        Self {
            keys,
            order,
            skip: self.skip,
            take: self.take,
        }
    }
}

/// Inclusive row boundary for an analytic [`WindowFrame`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FrameBound {
    /// Start of the partition (`UNBOUNDED PRECEDING`).
    UnboundedPreceding,
    /// Fixed number of rows before the current row (`N PRECEDING`).
    Preceding(u64),
    /// The current row (`CURRENT ROW`).
    CurrentRow,
    /// Fixed number of rows after the current row (`N FOLLOWING`).
    Following(u64),
    /// End of the partition (`UNBOUNDED FOLLOWING`).
    UnboundedFollowing,
}

/// Explicit row-based window frame (`ROWS BETWEEN start AND end`) for analytic aggregates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WindowFrame {
    /// Inclusive lower bound of the frame relative to the current row.
    pub start: FrameBound,
    /// Inclusive upper bound of the frame relative to the current row.
    pub end: FrameBound,
}

impl WindowFrame {
    /// Running frame from the start of the partition through the current row.
    pub const RUNNING: Self = Self {
        start: FrameBound::UnboundedPreceding,
        end: FrameBound::CurrentRow,
    };

    /// Full partition frame from the first row through the last row.
    pub const PARTITION: Self = Self {
        start: FrameBound::UnboundedPreceding,
        end: FrameBound::UnboundedFollowing,
    };

    /// Constructs a row-based window frame between `start` and `end` (inclusive).
    pub const fn rows(start: FrameBound, end: FrameBound) -> Self {
        Self { start, end }
    }
}

/// Analytic window function evaluated per row over its ordered partition.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WindowOp {
    /// 1-based ordinal row number within the partition (`u64`).
    RowNumber,
    /// 1-based rank with gaps on equal sort keys (`u64`).
    Rank,
    /// 1-based rank without gaps on equal sort keys (`u64`).
    DenseRank,
    /// Value of `expr` from `offset` rows earlier in the partition (`Option<T>`).
    Lag {
        /// Expression evaluated on the earlier row.
        expr: ExprId,
        /// Number of rows to look back.
        offset: u64,
    },
    /// Value of `expr` from `offset` rows later in the partition (`Option<T>`).
    Lead {
        /// Expression evaluated on the later row.
        expr: ExprId,
        /// Number of rows to look ahead.
        offset: u64,
    },
    /// Number of rows inside `frame` (`u64`).
    Count(WindowFrame),
    /// Checked sum of non-null `expr` values inside `frame`.
    Sum {
        /// Numeric or duration operand expression.
        expr: ExprId,
        /// Widened total kind (`I64`, `U64`, `F64`, `Decimal`, or `Duration`).
        total: ValueKind,
        /// Row frame bounds.
        frame: WindowFrame,
    },
    /// Minimum non-null `expr` value inside `frame` (`Option<T>`).
    Min {
        /// Ordered operand expression.
        expr: ExprId,
        /// Row frame bounds.
        frame: WindowFrame,
    },
    /// Maximum non-null `expr` value inside `frame` (`Option<T>`).
    Max {
        /// Ordered operand expression.
        expr: ExprId,
        /// Row frame bounds.
        frame: WindowFrame,
    },
    /// Arithmetic mean of non-null `expr` values inside `frame` (`Option<f64>`).
    Avg {
        /// Numeric operand expression.
        expr: ExprId,
        /// Row frame bounds.
        frame: WindowFrame,
    },
}

impl WindowOp {
    /// Returns the operand expression referenced by this window function, if any.
    pub const fn expr(self) -> Option<ExprId> {
        match self {
            Self::RowNumber | Self::Rank | Self::DenseRank | Self::Count(_) => None,
            Self::Lag { expr, .. }
            | Self::Lead { expr, .. }
            | Self::Sum { expr, .. }
            | Self::Min { expr, .. }
            | Self::Max { expr, .. }
            | Self::Avg { expr, .. } => Some(expr),
        }
    }

    /// Computes the static output [`ValueType`] of this window function using `nodes`.
    pub fn output_type_nodes(self, nodes: &[TypedNode]) -> ValueType {
        match self {
            Self::RowNumber | Self::Rank | Self::DenseRank | Self::Count(_) => {
                ValueType::of(ValueKind::U64, false)
            }
            Self::Lag { expr, .. }
            | Self::Lead { expr, .. }
            | Self::Min { expr, .. }
            | Self::Max { expr, .. } => ValueType::of(nodes[expr.0 as usize].ty.kind, true),
            Self::Sum { total, .. } => ValueType::of(total, false),
            Self::Avg { .. } => ValueType::of(ValueKind::F64, true),
        }
    }

    /// Returns `true` if evaluating this window function can produce an [`EvalError`].
    pub fn can_error(self, arena: &PlanArena) -> bool {
        matches!(self, Self::Sum { .. } | Self::Avg { .. })
            || self.expr().is_some_and(|e| arena.can_error(e))
    }

    pub(crate) fn remap(self, map: &mut impl FnMut(ExprId) -> ExprId) -> Self {
        match self {
            Self::RowNumber => Self::RowNumber,
            Self::Rank => Self::Rank,
            Self::DenseRank => Self::DenseRank,
            Self::Lag { expr, offset } => Self::Lag {
                expr: map(expr),
                offset,
            },
            Self::Lead { expr, offset } => Self::Lead {
                expr: map(expr),
                offset,
            },
            Self::Count(frame) => Self::Count(frame),
            Self::Sum { expr, total, frame } => Self::Sum {
                expr: map(expr),
                total,
                frame,
            },
            Self::Min { expr, frame } => Self::Min {
                expr: map(expr),
                frame,
            },
            Self::Max { expr, frame } => Self::Max {
                expr: map(expr),
                frame,
            },
            Self::Avg { expr, frame } => Self::Avg {
                expr: map(expr),
                frame,
            },
        }
    }
}

/// One output column of an [`AnalyticSpec`]: either a per-row expression or a [`WindowOp`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AnalyticSlot {
    /// Ordinary per-row expression evaluated on the current row.
    Row(ExprId),
    /// Analytic window function evaluated over the current row's partition and frame.
    Window(WindowOp),
}

impl AnalyticSlot {
    /// Returns the operand expression referenced by this slot, if any.
    pub const fn expr(self) -> Option<ExprId> {
        match self {
            Self::Row(e) => Some(e),
            Self::Window(op) => op.expr(),
        }
    }

    /// Computes the static output [`ValueType`] of this slot using `nodes`.
    pub fn output_type_nodes(self, nodes: &[TypedNode]) -> ValueType {
        match self {
            Self::Row(e) => nodes[e.0 as usize].ty,
            Self::Window(op) => op.output_type_nodes(nodes),
        }
    }

    /// Computes the static output [`ValueType`] of this slot in `arena`.
    pub fn output_type(self, arena: &PlanArena) -> ValueType {
        self.output_type_nodes(&arena.nodes)
    }

    pub(crate) fn remap(self, map: &mut impl FnMut(ExprId) -> ExprId) -> Self {
        match self {
            Self::Row(e) => Self::Row(map(e)),
            Self::Window(op) => Self::Window(op.remap(map)),
        }
    }
}

/// Stage descriptor enriching every surviving row with analytic window outputs (`OVER (...)`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AnalyticSpec {
    /// Monotonic slot generation referenced by downstream [`ExprNode::GroupSlot`] nodes.
    pub generation: u16,
    /// Partition key expressions (empty for unpartitioned `.window()`).
    pub partition_by: Vec<ExprId>,
    /// Intra-partition ordering keys.
    pub order_by: Vec<SortSpec>,
    /// Output columns produced for each surviving row.
    pub slots: Vec<AnalyticSlot>,
}

impl AnalyticSpec {
    /// Returns `true` if any partition key, order key, or slot evaluation can return an error.
    pub fn can_error(&self, arena: &PlanArena) -> bool {
        self.partition_by.iter().any(|&k| arena.can_error(k))
            || self.order_by.iter().any(|s| arena.can_error(s.expr))
            || self.slots.iter().any(|slot| match *slot {
                AnalyticSlot::Row(e) => arena.can_error(e),
                AnalyticSlot::Window(op) => op.can_error(arena),
            })
    }

    pub(super) fn remap(&self, offset: u16, map: &mut impl FnMut(ExprId) -> ExprId) -> Self {
        let partition_by = self.partition_by.iter().copied().map(&mut *map).collect();
        let order_by = self
            .order_by
            .iter()
            .map(|k| SortSpec {
                expr: map(k.expr),
                dir: k.dir,
            })
            .collect();
        let slots = self.slots.iter().map(|s| s.remap(map)).collect();
        Self {
            generation: self.generation + offset,
            partition_by,
            order_by,
            slots,
        }
    }
}

/// The variant table of a unit enum, in declaration order. Type information, never a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EnumMeta {
    /// Declared variant names in declaration order.
    pub variants: &'static [&'static str],
}

impl EnumMeta {
    /// Declaration position of a variant name.
    pub fn rank(&self, name: &str) -> Option<usize> {
        self.variants.iter().position(|v| *v == name)
    }
}

/// Static non-null element category of a [`ValueKind::Array`] expression.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ArrayElemKind {
    /// Empty array literal parameter (`[]`), compatible with any array element kind.
    Empty,
    /// Unsigned 64-bit integer element.
    U64,
    /// Signed 64-bit integer element.
    I64,
    /// Boolean element.
    Bool,
    /// UTF-8 string element.
    Str,
    /// Unit enum element carrying its declared variant table.
    Enum(EnumMeta),
    /// 64-bit float element.
    F64,
    /// UTC microsecond timestamp element.
    Timestamp,
    /// Signed microsecond duration element.
    Duration,
    /// Calendar date element.
    Date,
    /// 128-bit UUID element.
    Uuid,
    /// Exact base-10 fixed-point decimal element.
    Decimal,
}

impl ArrayElemKind {
    /// Converts a schema [`ArrayElemType`] and optional enum variant table into an [`ArrayElemKind`].
    pub const fn from_col(
        elem: crate::entity::ArrayElemType,
        variants: Option<&'static [&'static str]>,
    ) -> Self {
        use crate::entity::ArrayElemType as E;
        match elem {
            E::U64 => Self::U64,
            E::I64 => Self::I64,
            E::Bool => Self::Bool,
            E::Text => Self::Str,
            E::Sym => Self::Enum(EnumMeta {
                variants: match variants {
                    Some(v) => v,
                    None => &[],
                },
            }),
            E::F64 => Self::F64,
            E::Timestamp => Self::Timestamp,
            E::Duration => Self::Duration,
            E::Date => Self::Date,
            E::Uuid => Self::Uuid,
            E::Decimal => Self::Decimal,
        }
    }

    /// Converts this element kind into its corresponding scalar [`ValueKind`].
    pub const fn to_value_kind(self) -> ValueKind {
        match self {
            Self::Empty => ValueKind::Null,
            Self::U64 => ValueKind::U64,
            Self::I64 => ValueKind::I64,
            Self::Bool => ValueKind::Bool,
            Self::Str => ValueKind::Str,
            Self::Enum(m) => ValueKind::Enum(m),
            Self::F64 => ValueKind::F64,
            Self::Timestamp => ValueKind::Timestamp,
            Self::Duration => ValueKind::Duration,
            Self::Date => ValueKind::Date,
            Self::Uuid => ValueKind::Uuid,
            Self::Decimal => ValueKind::Decimal,
        }
    }

    /// Returns the schema [`ArrayElemType`], or `None` for an untyped empty array literal.
    pub const fn elem_type(self) -> Option<crate::entity::ArrayElemType> {
        use crate::entity::ArrayElemType as E;
        match self {
            Self::Empty => None,
            Self::U64 => Some(E::U64),
            Self::I64 => Some(E::I64),
            Self::Bool => Some(E::Bool),
            Self::Str => Some(E::Text),
            Self::Enum(_) => Some(E::Sym),
            Self::F64 => Some(E::F64),
            Self::Timestamp => Some(E::Timestamp),
            Self::Duration => Some(E::Duration),
            Self::Date => Some(E::Date),
            Self::Uuid => Some(E::Uuid),
            Self::Decimal => Some(E::Decimal),
        }
    }
}

/// Static non-null type category of an IR expression node.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ValueKind {
    /// The type of a bare `NULL` (a `None` parameter).
    Null,
    /// Boolean (`bool`).
    Bool,
    /// Signed 64-bit integer (`i64` and narrower integers).
    I64,
    /// Unsigned 64-bit integer (`u64`, `usize`).
    U64,
    /// UTF-8 string (`String`, `char`).
    Str,
    /// Unit enum carrying its declared variant table.
    Enum(EnumMeta),
    /// A parameter holding a list (the right-hand side of `InSet`).
    List,
    /// Byte string (`Vec<u8>`).
    Bytes,
    /// 64-bit IEEE 754 float (`f64`, widened `f32`).
    F64,
    /// UTC timestamp in microseconds since the Unix epoch.
    Timestamp,
    /// Signed duration in microseconds.
    Duration,
    /// Calendar date in days since 1970-01-01.
    Date,
    /// 128-bit UUID.
    Uuid,
    /// Exact base-10 fixed-point [`Decimal`](crate::value::Decimal).
    Decimal,
    /// Fixed-dimension `f32` embedding vector (`1..=65535`).
    Vector(u16),
    /// Homogeneous array column value (`Vec<T>`).
    Array(ArrayElemKind),
}

/// The static type of an expression: what it is, and whether it can be null.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ValueType {
    /// Underlying non-null value category.
    pub kind: ValueKind,
    /// Whether this expression may evaluate to [`Scalar::Null`].
    pub nullable: bool,
}

impl ValueType {
    /// Non-nullable boolean type (`ValueKind::Bool`, `nullable = false`).
    pub const BOOL: ValueType = ValueType {
        kind: ValueKind::Bool,
        nullable: false,
    };

    /// Constructs a [`ValueType`] with the given `kind` and `nullable` flag.
    pub const fn of(kind: ValueKind, nullable: bool) -> Self {
        Self { kind, nullable }
    }
    /// The enum's variant table, when this is an enum-typed expression.
    pub fn enum_meta(&self) -> Option<EnumMeta> {
        match self.kind {
            ValueKind::Enum(m) => Some(m),
            _ => None,
        }
    }
    /// Returns `true` if `self.kind` is [`ValueKind::Enum`].
    pub fn is_enum(&self) -> bool {
        matches!(self.kind, ValueKind::Enum(_))
    }
}

/// An expression node with its type. The type is assigned once, when the node is interned, so a
/// reader gets it in constant time and never infers it from a subtree.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TypedNode {
    /// Static type assigned when this node was interned.
    pub ty: ValueType,
    /// Expression operator and child references.
    pub op: ExprNode,
    /// Static evaluation effects (fallibility, validation, field mask).
    pub effects: Effects,
}

impl TypedNode {
    /// Combine already typed predicates in evaluation order, preserving their
    /// checked operations and field dependencies without reordering them.
    pub fn conjunction(nodes: &[Self], operands: Vec<ExprId>) -> Self {
        let op = ExprNode::And(operands);
        Self {
            effects: op.effects(ValueType::BOOL, nodes),
            ty: ValueType::BOOL,
            op,
        }
    }

    /// Whether a checked operation or a field validation can fail with valid parameters.
    pub fn can_error(&self) -> bool {
        self.effects.checked || self.effects.validates
    }
}

/// Static properties only. A cached template never depends on the current parameter values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Effects {
    pub(super) checked: bool,
    pub(super) validates: bool,
    pub(super) field_mask: u64,
}

/// A direct comparison viewed with the field on the left. The original
/// expression, evaluation order and parameter slots stay unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldComparison {
    /// Leaf column being compared.
    pub field: FieldId,
    /// Comparison operator oriented with `field` on the left-hand side.
    pub op: CmpOp,
    /// Bound parameter compared against `field`.
    pub param: ParamId,
    /// Nullable equality and inequality compare nulls as values.
    /// Ordinary comparisons return false if either operand is null.
    pub null_safe: bool,
}

impl ExprNode {
    /// Recognizes only a bare field and a parameter, in either order.
    pub fn field_comparison(&self, nodes: &[TypedNode]) -> Option<FieldComparison> {
        let (op, a, b, null_safe) = match *self {
            Self::Cmp(op, a, b) => (op, a, b, false),
            Self::EqNullable(a, b) => (CmpOp::Eq, a, b, true),
            Self::NeNullable(a, b) => (CmpOp::Ne, a, b, true),
            _ => return None,
        };
        let (field, op, param) = match (&nodes[a.0 as usize].op, &nodes[b.0 as usize].op) {
            (Self::Field(f), Self::Param(p)) => (*f, op, *p),
            (Self::Param(p), Self::Field(f)) => (*f, op.reversed(), *p),
            _ => return None,
        };
        Some(FieldComparison {
            field,
            op,
            param,
            null_safe,
        })
    }

    /// The single definition of operand edges, shared by binding and field discovery.
    pub fn visit_children(&self, mut visit: impl FnMut(ExprId)) {
        use ExprNode::*;
        match self {
            Not(x)
            | IsNull(x)
            | IsNotNull(x)
            | Trim(x)
            | Lower(x)
            | Upper(x)
            | ByteLen(x)
            | CharCount(x)
            | ArrayLen(x)
            | StartsWith(x, _)
            | EndsWith(x, _)
            | Contains(x, _)
            | Matches(x, _, _)
            | InSet(x, _) => visit(*x),
            And(items) | Or(items) => items.iter().copied().for_each(visit),
            Cmp(_, a, b)
            | Arith(_, a, b)
            | EqNullable(a, b)
            | NeNullable(a, b)
            | Coalesce(a, b)
            | ArrayContains(a, b)
            | VectorDistance { lhs: a, rhs: b, .. }
            | ArrayAny {
                array: a, pred: b, ..
            }
            | ArrayAll {
                array: a, pred: b, ..
            } => {
                visit(*a);
                visit(*b);
            }
            CaseWhen { arms, else_expr } => {
                for &(cond, value) in arms {
                    visit(cond);
                    visit(value);
                }
                visit(*else_expr);
            }
            ConstBool(_) | Field(_) | Param(_) | GroupSlot { .. } | ArrayElem { .. } => {}
        }
    }

    /// The single definition of parameter references, shared by interning and validation.
    pub fn visit_params(&self, mut visit: impl FnMut(ParamId)) {
        use ExprNode::*;
        match self {
            Param(p)
            | StartsWith(_, p)
            | EndsWith(_, p)
            | Contains(_, p)
            | Matches(_, p, _)
            | InSet(_, p) => visit(*p),
            ConstBool(_)
            | Field(_)
            | GroupSlot { .. }
            | ArrayElem { .. }
            | Not(_)
            | IsNull(_)
            | IsNotNull(_)
            | Trim(_)
            | Lower(_)
            | Upper(_)
            | ByteLen(_)
            | CharCount(_)
            | ArrayLen(_)
            | And(_)
            | Or(_)
            | Cmp(_, _, _)
            | Arith(_, _, _)
            | EqNullable(_, _)
            | NeNullable(_, _)
            | Coalesce(_, _)
            | ArrayContains(_, _)
            | ArrayAny { .. }
            | ArrayAll { .. }
            | VectorDistance { .. }
            | CaseWhen { .. } => {}
        }
    }

    pub(super) fn effects(&self, ty: ValueType, nodes: &[TypedNode]) -> Effects {
        let mut effects = Effects {
            checked: matches!(self, Self::Arith(..) | Self::VectorDistance { .. }),
            validates: matches!(
                ty.kind,
                ValueKind::F64 | ValueKind::Vector(_) | ValueKind::Array(ArrayElemKind::F64)
            ),
            field_mask: match self {
                Self::Field(fid) if fid.0 < 64 => 1u64 << fid.0,
                _ => 0,
            },
        };
        self.visit_children(|id| {
            let child = nodes[id.0 as usize].effects;
            effects.checked |= child.checked;
            effects.validates |= child.validates;
            effects.field_mask |= child.field_mask;
        });
        effects
    }
}

/// A handle valid only inside one predicate builder. Invariance prevents
/// nested builds from borrowing each other's slots, even for identical types.
#[derive(Debug, Clone, Copy)]
pub struct ScopedId<'id, I>(pub(super) I, PhantomData<fn(&'id ()) -> &'id ()>);

/// Expression identifier scoped to a single [`PredicateBuilder`] session.
pub type PredicateExpr<'id> = ScopedId<'id, ExprId>;
/// Parameter identifier scoped to a single [`PredicateBuilder`] session.
pub type PredicateParam<'id> = ScopedId<'id, ParamId>;

/// Adapter entry point for constructing a predicate from dynamic input.
pub struct PredicateBuilder<'id>(pub(super) &'id mut PlanArena);

impl<'id> PredicateBuilder<'id> {
    /// Interns an [`ExprNode`] using handles scoped to this builder.
    pub fn intern(
        &mut self,
        node: ExprNode<PredicateExpr<'id>, PredicateParam<'id>>,
    ) -> PredicateExpr<'id> {
        let node = node.map_ids(&mut (), |_, e| e.0, |_, p| p.0);
        ScopedId(self.0.intern(node), PhantomData)
    }

    /// Apply the same nullable equality and threshold rules as a typed comparison.
    pub fn compare_literal(
        &mut self,
        op: CmpOp,
        left: PredicateExpr<'id>,
        value: Scalar,
    ) -> PredicateExpr<'id> {
        ScopedId(self.0.compare_literal(op, left.0, value), PhantomData)
    }

    /// Builds a case-insensitive equality check (`lower(text) == value.to_lowercase()`).
    pub fn ieq(&mut self, text: PredicateExpr<'id>, value: &str) -> PredicateExpr<'id> {
        ScopedId(self.0.ieq(text.0, value), PhantomData)
    }

    /// Builds a case-insensitive substring check.
    pub fn icontains(&mut self, text: PredicateExpr<'id>, value: &str) -> PredicateExpr<'id> {
        ScopedId(self.0.icontains(text.0, value), PhantomData)
    }

    /// Builds a case-insensitive prefix check.
    pub fn istarts_with(&mut self, text: PredicateExpr<'id>, value: &str) -> PredicateExpr<'id> {
        ScopedId(self.0.istarts_with(text.0, value), PhantomData)
    }

    /// Builds a case-insensitive suffix check.
    pub fn iends_with(&mut self, text: PredicateExpr<'id>, value: &str) -> PredicateExpr<'id> {
        ScopedId(self.0.iends_with(text.0, value), PhantomData)
    }

    /// Binds `value` as a parameter and returns an expression referencing it.
    pub fn bind_param(&mut self, value: Scalar) -> PredicateExpr<'id> {
        ScopedId(self.0.bind_param(value), PhantomData)
    }

    /// Interns `value` as a parameter slot and returns its scoped parameter handle.
    pub fn alloc_param_id(&mut self, value: Scalar) -> PredicateParam<'id> {
        ScopedId(self.0.alloc_param_id(value), PhantomData)
    }

    /// Returns the static [`ValueType`] of expression `id`.
    pub fn ty(&self, id: PredicateExpr<'id>) -> ValueType {
        self.0.ty(id.0)
    }

    /// Builds the logical conjunction `a && b`.
    pub fn mk_and(&mut self, a: PredicateExpr<'id>, b: PredicateExpr<'id>) -> PredicateExpr<'id> {
        ScopedId(self.0.mk_and(a.0, b.0), PhantomData)
    }

    /// Builds the logical disjunction `a || b`.
    pub fn mk_or(&mut self, a: PredicateExpr<'id>, b: PredicateExpr<'id>) -> PredicateExpr<'id> {
        ScopedId(self.0.mk_or(a.0, b.0), PhantomData)
    }

    /// Builds the two-valued logical negation `!id`.
    pub fn mk_negated(&mut self, id: PredicateExpr<'id>) -> PredicateExpr<'id> {
        ScopedId(self.0.mk_negated(id.0), PhantomData)
    }
}
