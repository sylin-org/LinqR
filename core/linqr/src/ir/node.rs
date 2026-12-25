use super::*;

#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ExprNode<E = ExprId, P = ParamId> {
    ConstBool(bool),
    Field(FieldId),
    Param(P),
    Not(E),
    And(Vec<E>),
    Or(Vec<E>),
    Cmp(CmpOp, E, E),
    Arith(ArithOp, E, E),
    IsNull(E),
    IsNotNull(E),
    EqNullable(E, E),
    NeNullable(E, E),
    Coalesce(E, E),
    Trim(E),
    Lower(E),
    Upper(E),
    ByteLen(E),   // Rust `str::len()` (UTF-8 octets: "é".len() == 2)
    CharCount(E), // Rust `str::chars().count()` (Unicode scalar values: "é" == 1, "a\0b" == 3)
    StartsWith(E, P),
    EndsWith(E, P),
    Contains(E, P),
    Matches(E, P, Option<char>),
    InSet(E, P), // Single `P` holding `Scalar::List`
    CaseWhen {
        arms: Vec<(E, E)>,
        else_expr: E,
    },
    /// Exact distance or inner product between two equal-dimension vectors, yielding `f64`
    /// (or `Option<f64>` when either operand is nullable).
    VectorDistance {
        metric: VectorMetric,
        lhs: E,
        rhs: E,
    },
    /// Reference to an output slot of a preceding [`LogicalStage::Group`].
    GroupSlot {
        generation: u16,
        slot: u16,
        ty: ValueType,
    },
}

impl<E, P> ExprNode<E, P> {
    // Shared by scoped construction and substitution into a different arena.
    // Each child is visited before its parameter, in evaluation order.
    pub(super) fn map_ids<C>(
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
        }
    }
}

/// One scalar aggregate fold over a whole query or one group's members.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AggregateOp {
    Count,
    Sum { expr: ExprId, total: ValueKind },
    Min { expr: ExprId },
    Max { expr: ExprId },
    Avg { expr: ExprId },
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

    pub fn import_into(self, dst: &mut PlanArena, src: &PlanArena) -> Self {
        self.remap(&mut |id| dst.import_expr(src, id))
    }
}

/// One scalar output column produced by [`GroupSpec`]: either a group key component or an aggregate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GroupSlot {
    Key(usize),
    Aggregate(AggregateOp),
}

impl GroupSlot {
    pub fn output_type_nodes(self, nodes: &[TypedNode], keys: &[ExprId]) -> ValueType {
        match self {
            Self::Key(idx) => nodes[keys[idx].0 as usize].ty,
            Self::Aggregate(op) => op.output_type_nodes(nodes),
        }
    }

    pub fn output_type(self, arena: &PlanArena, keys: &[ExprId]) -> ValueType {
        self.output_type_nodes(&arena.nodes, keys)
    }
}

/// Stage descriptor partitioning surviving rows by `keys` and folding each partition into `slots`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GroupSpec {
    pub generation: u16,
    pub keys: Vec<ExprId>,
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
    pub keys: Vec<ExprId>,
    pub order: Vec<SortSpec>,
    pub skip: usize,
    pub take: Option<usize>,
}

impl GroupWindowSpec {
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

/// The variant table of a unit enum, in declaration order. Type information, never a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EnumMeta {
    pub variants: &'static [&'static str],
}

impl EnumMeta {
    /// Declaration position of a variant name.
    pub fn rank(&self, name: &str) -> Option<usize> {
        self.variants.iter().position(|v| *v == name)
    }
}

#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ValueKind {
    /// The type of a bare `NULL` (a `None` parameter).
    Null,
    Bool,
    I64,
    U64,
    Str,
    Enum(EnumMeta),
    /// A parameter holding a list (the right-hand side of `InSet`).
    List,
    Bytes,
    F64,
    Timestamp,
    Date,
    Uuid,
    Decimal,
    Vector(u16),
}

/// The static type of an expression: what it is, and whether it can be null.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ValueType {
    pub kind: ValueKind,
    pub nullable: bool,
}

impl ValueType {
    pub const BOOL: ValueType = ValueType {
        kind: ValueKind::Bool,
        nullable: false,
    };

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
    pub fn is_enum(&self) -> bool {
        matches!(self.kind, ValueKind::Enum(_))
    }
}

/// An expression node with its type. The type is assigned once, when the node is interned, so a
/// reader gets it in constant time and never infers it from a subtree.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TypedNode {
    pub ty: ValueType,
    pub op: ExprNode,
    pub effects: Effects,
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
    pub field: FieldId,
    pub op: CmpOp,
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
            | VectorDistance { lhs: a, rhs: b, .. } => {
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
            ConstBool(_) | Field(_) | Param(_) | GroupSlot { .. } => {}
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
            | Not(_)
            | IsNull(_)
            | IsNotNull(_)
            | Trim(_)
            | Lower(_)
            | Upper(_)
            | ByteLen(_)
            | CharCount(_)
            | And(_)
            | Or(_)
            | Cmp(_, _, _)
            | Arith(_, _, _)
            | EqNullable(_, _)
            | NeNullable(_, _)
            | Coalesce(_, _)
            | VectorDistance { .. }
            | CaseWhen { .. } => {}
        }
    }

    pub(super) fn effects(&self, ty: ValueType, nodes: &[TypedNode]) -> Effects {
        let mut effects = Effects {
            checked: matches!(self, Self::Arith(..) | Self::VectorDistance { .. }),
            validates: matches!(ty.kind, ValueKind::F64 | ValueKind::Vector(_)),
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

pub type PredicateExpr<'id> = ScopedId<'id, ExprId>;
pub type PredicateParam<'id> = ScopedId<'id, ParamId>;

/// Adapter entry point for constructing a predicate from dynamic input.
pub struct PredicateBuilder<'id>(pub(super) &'id mut PlanArena);

impl<'id> PredicateBuilder<'id> {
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

    pub fn ieq(&mut self, text: PredicateExpr<'id>, value: &str) -> PredicateExpr<'id> {
        ScopedId(self.0.ieq(text.0, value), PhantomData)
    }

    pub fn icontains(&mut self, text: PredicateExpr<'id>, value: &str) -> PredicateExpr<'id> {
        ScopedId(self.0.icontains(text.0, value), PhantomData)
    }

    pub fn istarts_with(&mut self, text: PredicateExpr<'id>, value: &str) -> PredicateExpr<'id> {
        ScopedId(self.0.istarts_with(text.0, value), PhantomData)
    }

    pub fn iends_with(&mut self, text: PredicateExpr<'id>, value: &str) -> PredicateExpr<'id> {
        ScopedId(self.0.iends_with(text.0, value), PhantomData)
    }

    pub fn bind_param(&mut self, value: Scalar) -> PredicateExpr<'id> {
        ScopedId(self.0.bind_param(value), PhantomData)
    }

    pub fn alloc_param_id(&mut self, value: Scalar) -> PredicateParam<'id> {
        ScopedId(self.0.alloc_param_id(value), PhantomData)
    }

    pub fn ty(&self, id: PredicateExpr<'id>) -> ValueType {
        self.0.ty(id.0)
    }

    pub fn mk_and(&mut self, a: PredicateExpr<'id>, b: PredicateExpr<'id>) -> PredicateExpr<'id> {
        ScopedId(self.0.mk_and(a.0, b.0), PhantomData)
    }

    pub fn mk_or(&mut self, a: PredicateExpr<'id>, b: PredicateExpr<'id>) -> PredicateExpr<'id> {
        ScopedId(self.0.mk_or(a.0, b.0), PhantomData)
    }

    pub fn mk_negated(&mut self, id: PredicateExpr<'id>) -> PredicateExpr<'id> {
        ScopedId(self.0.mk_negated(id.0), PhantomData)
    }
}
