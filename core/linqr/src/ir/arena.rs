use super::*;

/// Hash-consed expression arena storing typed [`ExprNode`]s and bound [`Scalar`] parameters for a plan.
#[derive(Clone, Default)]
pub struct PlanArena {
    // Dynamic arguments form a prefix. Equal initial values must never intern
    // two independent variables together or alias a captured constant.
    arguments: usize,
    // Only a destination receiving fully bound expressions may reorder them.
    bound: bool,
    pub(crate) nodes: Vec<TypedNode>,
    pub(crate) params: Vec<Scalar>,
    capture_error: Option<CaptureError>,
    dedup: HashMap<ExprNode, ExprId>,
    /// The entity's schema: the source of column types. `None` only for a placeholder arena.
    schema: Option<&'static Schema>,
    /// Allocated on the first field read. Subsequent references reuse its node without hashing.
    field_ids: Vec<Option<ExprId>>,
    /// Current nesting depth of enclosing array quantifiers (`ArrayAny` / `ArrayAll`).
    array_depth: u16,
}

/// Checked operations must keep their evaluation order even over validated inputs.
pub fn expression_is_fallible(nodes: &[TypedNode], id: ExprId) -> bool {
    nodes[id.0 as usize].effects.checked
}

// A joined row shifts field numbers. A projection replaces fields with
// expressions. Both substitutions visit only fields reached by the import.
#[derive(Clone, Copy)]
pub(crate) enum FieldMap<'a> {
    Offset(u16),
    Projection(&'a [ExprId]),
}

impl PlanArena {
    pub(crate) fn predicate<E>(
        &mut self,
        build: impl for<'id> FnOnce(&mut PredicateBuilder<'id>) -> Result<PredicateExpr<'id>, E>,
    ) -> Result<ExprId, E> {
        build(&mut PredicateBuilder(self)).map(|id| id.0)
    }

    /// Creates an empty composition arena typed against `schema`.
    pub fn for_schema(schema: &'static Schema) -> Self {
        Self {
            schema: Some(schema),
            ..Self::default()
        }
    }

    /// Destination for execution, after all substitutions are known. Composition
    /// always uses `for_schema` and retains the caller's short-circuit order.
    pub fn for_execution(schema: &'static Schema) -> Self {
        Self {
            bound: true,
            ..Self::for_schema(schema)
        }
    }

    /// Returns the static [`ValueType`] of expression `id`.
    pub fn ty(&self, id: ExprId) -> ValueType {
        self.nodes[id.0 as usize].ty
    }

    pub(crate) fn accepts_field<T: ColumnType>(&self, field: FieldId) -> bool {
        self.schema
            .and_then(|s| s.columns.get(field.0 as usize))
            .is_some_and(|column| column.value_type().kind == T::COL.kind(T::VARIANTS))
    }

    pub(crate) fn enter_array_scope(&mut self) -> u16 {
        let depth = self.array_depth;
        self.array_depth = self.array_depth.saturating_add(1);
        depth
    }

    pub(crate) fn leave_array_scope(&mut self) {
        self.array_depth = self.array_depth.saturating_sub(1);
    }

    pub(crate) fn resolve<T: ColumnType>(&mut self, id: ExprId) -> ExprId {
        match self.nodes.get(id.0 as usize) {
            Some(node)
                if node.ty.kind == T::COL.kind(T::VARIANTS)
                    || (node.ty.kind == ValueKind::Null && T::NULLABLE)
                    || (matches!(node.ty.kind, ValueKind::Array(ArrayElemKind::Empty))
                        && matches!(T::COL, ColType::Array(_))) =>
            {
                id
            }
            _ => self.refuse(CaptureError::InvalidReference),
        }
    }

    /// Returns the first capture refusal in this arena, if any.
    pub fn capture_error(&self) -> Option<CaptureError> {
        self.capture_error
    }

    /// Records a capture failure. The returned placeholder keeps typed proxy operations able to
    /// finish the current Rust call. A refused arena is never evaluated as a plan.
    pub(crate) fn refuse(&mut self, error: CaptureError) -> ExprId {
        self.capture_error.get_or_insert(error);
        if self.nodes.is_empty() {
            self.intern(ExprNode::ConstBool(false));
        }
        ExprId(0)
    }

    fn type_of(&self, node: &ExprNode) -> Option<ValueType> {
        use ExprNode::*;
        use ValueKind as K;
        let scalar = |value: &Scalar| match value.kind() {
            ScalarKind::Null => ValueType::of(ValueKind::Null, true),
            ScalarKind::Bool => ValueType::of(ValueKind::Bool, false),
            ScalarKind::I64 => ValueType::of(ValueKind::I64, false),
            ScalarKind::U64 => ValueType::of(ValueKind::U64, false),
            ScalarKind::Str => ValueType::of(ValueKind::Str, false),
            ScalarKind::Bytes => ValueType::of(ValueKind::Bytes, false),
            ScalarKind::F64 => ValueType::of(ValueKind::F64, false),
            ScalarKind::Timestamp => ValueType::of(ValueKind::Timestamp, false),
            ScalarKind::Duration => ValueType::of(ValueKind::Duration, false),
            ScalarKind::Date => ValueType::of(ValueKind::Date, false),
            ScalarKind::Uuid => ValueType::of(ValueKind::Uuid, false),
            ScalarKind::Decimal => ValueType::of(ValueKind::Decimal, false),
            ScalarKind::Vector(dim) => ValueType::of(ValueKind::Vector(dim), false),
            ScalarKind::Array => {
                let elem_kind = match value {
                    Scalar::Array(items) => match items.first() {
                        None => ArrayElemKind::Empty,
                        Some(first) => match first.kind() {
                            ScalarKind::U64 => ArrayElemKind::U64,
                            ScalarKind::I64 => ArrayElemKind::I64,
                            ScalarKind::Bool => ArrayElemKind::Bool,
                            ScalarKind::Str => ArrayElemKind::Str,
                            ScalarKind::Sym(variants) => ArrayElemKind::Enum(EnumMeta { variants }),
                            ScalarKind::F64 => ArrayElemKind::F64,
                            ScalarKind::Timestamp => ArrayElemKind::Timestamp,
                            ScalarKind::Duration => ArrayElemKind::Duration,
                            ScalarKind::Date => ArrayElemKind::Date,
                            ScalarKind::Uuid => ArrayElemKind::Uuid,
                            ScalarKind::Decimal => ArrayElemKind::Decimal,
                            _ => ArrayElemKind::Empty,
                        },
                    },
                    _ => ArrayElemKind::Empty,
                };
                ValueType::of(ValueKind::Array(elem_kind), false)
            }
            ScalarKind::Sym(variants) => {
                ValueType::of(ValueKind::Enum(EnumMeta { variants }), false)
            }
            ScalarKind::List => ValueType::of(ValueKind::List, false),
            ScalarKind::Invalid => ValueType::of(ValueKind::Null, false),
        };
        let merge = |a: ValueType, b: ValueType| {
            let kind = match (a.kind, b.kind) {
                (x, y) if x == y => x,
                (K::Null, y) => y,
                (x, K::Null) => x,
                (K::Array(ArrayElemKind::Empty), K::Array(y)) => K::Array(y),
                (K::Array(x), K::Array(ArrayElemKind::Empty)) => K::Array(x),
                _ => return None,
            };
            Some(ValueType {
                kind,
                nullable: a.nullable || b.nullable,
            })
        };
        let text = |id| matches!(self.ty(id).kind, K::Str | K::Null);
        let boolean = |id| self.ty(id) == ValueType::BOOL;
        Some(match node {
            Field(f) => self.schema?.col(*f).value_type(),
            Param(p) => {
                let ty = scalar(self.param(*p));
                if ty.kind == K::List {
                    return None;
                }
                ty
            }
            Arith(op, l, r) => {
                let (lt, rt) = (self.ty(*l), self.ty(*r));
                let nullable = lt.nullable || rt.nullable;
                match (op, lt.kind, rt.kind) {
                    (ArithOp::Add | ArithOp::Sub, K::Duration, K::Duration)
                    | (ArithOp::Add | ArithOp::Sub, K::Duration, K::Null)
                    | (ArithOp::Add | ArithOp::Sub, K::Null, K::Duration) => {
                        ValueType::of(K::Duration, nullable)
                    }
                    (ArithOp::Add | ArithOp::Sub, K::Timestamp, K::Duration)
                    | (ArithOp::Add | ArithOp::Sub, K::Timestamp, K::Null)
                    | (ArithOp::Add, K::Duration, K::Timestamp) => {
                        ValueType::of(K::Timestamp, nullable)
                    }
                    (ArithOp::Sub, K::Timestamp, K::Timestamp) => {
                        ValueType::of(K::Duration, nullable)
                    }
                    _ => {
                        let ty = merge(lt, rt)?;
                        if !matches!(ty.kind, K::I64 | K::U64 | K::F64 | K::Decimal | K::Null) {
                            return None;
                        }
                        ty
                    }
                }
            }
            VectorDistance { lhs, rhs, .. } => {
                let ty = merge(self.ty(*lhs), self.ty(*rhs))?;
                if !matches!(ty.kind, K::Vector(_) | K::Null) {
                    return None;
                }
                ValueType::of(K::F64, ty.nullable)
            }
            Coalesce(l, r) => {
                let (l, r) = (self.ty(*l), self.ty(*r));
                ValueType {
                    kind: merge(l, r)?.kind,
                    nullable: l.nullable && r.nullable,
                }
            }
            Trim(x) | Lower(x) | Upper(x) if text(*x) => {
                ValueType::of(K::Str, self.ty(*x).nullable)
            }
            ByteLen(x) | CharCount(x) if text(*x) => ValueType::of(K::U64, self.ty(*x).nullable),
            CaseWhen { arms, else_expr } => {
                let mut ty = self.ty(*else_expr);
                for &(condition, value) in arms {
                    if !boolean(condition) {
                        return None;
                    }
                    ty = merge(ty, self.ty(value))?;
                }
                ty
            }
            GroupSlot { ty, .. } | ArrayElem { ty, .. } => *ty,
            ArrayLen(x) => match self.ty(*x).kind {
                K::Array(_) | K::Null => ValueType::of(K::U64, self.ty(*x).nullable),
                _ => return None,
            },
            ArrayContains(arr, elem) => {
                let arr_ty = self.ty(*arr);
                let elem_ty = self.ty(*elem);
                match arr_ty.kind {
                    K::Array(ArrayElemKind::Empty) | K::Null => ValueType::BOOL,
                    K::Array(ek) => {
                        merge(ValueType::of(ek.to_value_kind(), false), elem_ty)?;
                        ValueType::BOOL
                    }
                    _ => return None,
                }
            }
            ArrayAny { array, pred, .. } | ArrayAll { array, pred, .. } => {
                if !matches!(self.ty(*array).kind, K::Array(_) | K::Null) || !boolean(*pred) {
                    return None;
                }
                ValueType::BOOL
            }
            ConstBool(_) | IsNull(_) | IsNotNull(_) => ValueType::BOOL,
            Not(x) if boolean(*x) => ValueType::BOOL,
            And(xs) | Or(xs) if xs.iter().copied().all(boolean) => ValueType::BOOL,
            Cmp(_, a, b) | EqNullable(a, b) | NeNullable(a, b) => {
                merge(self.ty(*a), self.ty(*b))?;
                ValueType::BOOL
            }
            StartsWith(x, p) | EndsWith(x, p) | Contains(x, p) | Matches(x, p, _)
                if text(*x) && matches!(self.param(*p), Scalar::Str(_)) =>
            {
                ValueType::BOOL
            }
            InSet(x, p) => {
                let Scalar::List(values) = self.param(*p) else {
                    return None;
                };
                let mut ty = self.ty(*x);
                for v in values {
                    ty = merge(ty, scalar(v))?;
                    if ty.kind == K::List {
                        return None;
                    }
                }
                ValueType::BOOL
            }
            _ => return None,
        })
    }

    pub(super) fn existing_field(&self, field: FieldId) -> Option<ExprId> {
        self.field_ids.get(field.0 as usize).copied().flatten()
    }

    /// Returns all interned [`TypedNode`]s indexed by [`ExprId`].
    pub fn nodes(&self) -> &[TypedNode] {
        &self.nodes
    }
    /// Returns all bound parameter [`Scalar`] values indexed by [`ParamId`].
    pub fn params(&self) -> &[Scalar] {
        &self.params
    }

    /// Transfer ownership to a physical compiler after expression construction.
    pub fn into_parts(self) -> (Vec<TypedNode>, Vec<Scalar>) {
        (self.nodes, self.params)
    }

    /// Reserve an independent physical binding even if another slot has the same value.
    pub fn push_binding(&mut self, value: Scalar) -> Result<ParamId, CaptureError> {
        let index = u16::try_from(self.params.len()).map_err(|_| CaptureError::ArenaParameters)?;
        self.params.push(value);
        Ok(ParamId(index))
    }

    /// Validates, types, and hash-conses `node` into this arena, returning its [`ExprId`].
    pub fn intern(&mut self, node: ExprNode) -> ExprId {
        use ExprNode::*;
        let mut valid = match &node {
            Field(f) => self
                .schema
                .is_some_and(|s| usize::from(f.0) < s.columns.len()),
            GroupSlot { .. } => false,
            _ => true,
        };
        node.visit_params(|p| valid &= usize::from(p.0) < self.params.len());
        node.visit_children(|child| valid &= usize::from(child.0) < self.nodes.len());
        if !valid {
            return self.refuse(CaptureError::InvalidReference);
        }
        self.intern_checked(node)
    }

    // Only the grouping stage can introduce an output slot.
    pub(crate) fn intern_checked(&mut self, node: ExprNode) -> ExprId {
        if let ExprNode::Field(f) = node {
            if let Some(id) = self.existing_field(f) {
                return id;
            }
        } else if let Some(&id) = self.dedup.get(&node) {
            return id;
        }
        if self.nodes.len() >= MAX_ARENA_NODES {
            return self.refuse(CaptureError::ArenaNodes);
        }
        let id = ExprId(self.nodes.len() as u16);
        let Some(ty) = self.type_of(&node) else {
            return self.refuse(CaptureError::InvalidOperands);
        };
        let mut effects = node.effects(ty, &self.nodes);
        if let ExprNode::Field(f) = node {
            effects.validates |= self.schema.expect("field schema").col(f).validates;
            // Column references are found through `field_ids`; they stay out of the hash map.
            if self.field_ids.is_empty() {
                self.field_ids
                    .resize(self.schema.expect("field schema").columns.len(), None);
            }
            self.field_ids[f.0 as usize] = Some(id);
            self.nodes.push(TypedNode {
                ty,
                effects,
                op: node,
            });
            return id;
        }
        self.nodes.push(TypedNode {
            ty,
            effects,
            op: node.clone(),
        });
        self.dedup.insert(node, id);
        id
    }

    /// Interns `val` as a parameter slot and returns its [`ParamId`].
    pub fn alloc_param_id(&mut self, val: Scalar) -> ParamId {
        if let Some(pos) = self.params[self.arguments..].iter().position(|p| *p == val) {
            ParamId((self.arguments + pos) as u16)
        } else {
            if self.params.len() >= MAX_ARENA_NODES {
                self.refuse(CaptureError::ArenaParameters);
                return ParamId(0);
            }
            let pid = ParamId(self.params.len() as u16);
            self.params.push(val);
            pid
        }
    }

    #[doc(hidden)]
    pub fn argument<C: crate::expression::Argument>(&mut self) -> crate::expression::Ex<C> {
        if self.arguments >= MAX_ARENA_NODES {
            return crate::expression::Ex::new(self.refuse(CaptureError::ArenaParameters));
        }
        let slot = ParamId(self.arguments as u16);
        self.params.push(C::placeholder());
        self.arguments += 1;
        crate::expression::Ex::new(self.intern(ExprNode::Param(slot)))
    }

    /// Binds `val` as a parameter and returns an [`ExprNode::Param`] expression referencing it.
    pub fn bind_param(&mut self, val: Scalar) -> ExprId {
        let pid = self.alloc_param_id(val);
        self.intern(ExprNode::Param(pid))
    }

    /// Returns the [`ExprNode`] for `id`.
    pub fn node(&self, id: ExprId) -> &ExprNode {
        &self.nodes[id.0 as usize].op
    }

    /// Returns the bound [`Scalar`] value for parameter `pid`.
    pub fn param(&self, pid: ParamId) -> &Scalar {
        &self.params[pid.0 as usize]
    }

    /// Returns the 64-bit bitmask of leaf fields `< 64` referenced anywhere in `root`.
    #[inline]
    pub fn field_mask(&self, root: ExprId) -> u64 {
        self.nodes[root.0 as usize].effects.field_mask
    }

    /// Visits the field references in an expression, including membership keys.
    pub fn visit_fields(&self, id: ExprId, visit: &mut impl FnMut(FieldId)) {
        let node = self.node(id);
        if let ExprNode::Field(fid) = node {
            visit(*fid);
        }
        node.visit_children(|child| self.visit_fields(child, visit));
    }

    /// Returns `true` if `id` contains a checked operation whose evaluation order must be preserved.
    pub fn is_fallible(&self, id: ExprId) -> bool {
        expression_is_fallible(&self.nodes, id)
    }

    /// True if evaluating `id` could ever return `Err(EvalError)` (checked arithmetic, a
    /// potentially non-finite float column/parameter, or an invalid domain parameter).
    pub fn can_error(&self, id: ExprId) -> bool {
        if self.params.iter().any(|p| p.validate().is_err()) {
            return true;
        }
        let effects = self.nodes[id.0 as usize].effects;
        effects.checked || effects.validates
    }

    /// Returns the lowest-index field bit referenced by `id`, or `u16::MAX` if none.
    pub fn primary_field(&self, id: ExprId) -> u16 {
        let m = self.field_mask(id);
        if m == 0 {
            u16::MAX
        } else {
            m.trailing_zeros() as u16
        }
    }

    fn op_rank(&self, id: ExprId) -> u8 {
        match self.node(id) {
            ExprNode::IsNull(_) | ExprNode::IsNotNull(_) => 0,
            ExprNode::Field(_) | ExprNode::Not(_) => 1,
            ExprNode::InSet(_, _) => 2,
            _ => 3,
        }
    }

    /// Cheap, allocation-free prefix of the canonical order: (lowest field, operator rank, field mask).
    pub fn canonical_prefix(&self, id: ExprId) -> (u16, u8, u64) {
        (
            self.primary_field(id),
            self.op_rank(id),
            self.field_mask(id),
        )
    }

    /// Canonical total order over expressions of one arena. It depends only on the structure of the
    /// two trees and on parameter values, never on `ExprId`/`ParamId` numbering, so two closures that
    /// build the same conjuncts in a different order normalize to the same list.
    ///
    /// The two trees are walked in lockstep and nothing is allocated.
    pub fn cmp_canonical(&self, a: ExprId, b: ExprId) -> Ordering {
        if a == b {
            return Ordering::Equal; // hash-consed arena: same id <=> same tree
        }
        self.canonical_prefix(a)
            .cmp(&self.canonical_prefix(b))
            .then_with(|| self.cmp_structural(a, self, b))
    }

    fn variant_rank(n: &ExprNode) -> u8 {
        match n {
            ExprNode::ConstBool(_) => 0,
            ExprNode::Field(_) => 1,
            ExprNode::Param(_) => 2,
            ExprNode::Not(_) => 3,
            ExprNode::And(_) => 4,
            ExprNode::Or(_) => 5,
            ExprNode::Cmp(..) => 6,
            ExprNode::Arith(..) => 7,
            ExprNode::IsNull(_) => 8,
            ExprNode::IsNotNull(_) => 9,
            ExprNode::EqNullable(..) => 10,
            ExprNode::NeNullable(..) => 11,
            ExprNode::Coalesce(..) => 12,
            ExprNode::Trim(_) => 13,
            ExprNode::ByteLen(_) => 14,
            ExprNode::CharCount(_) => 15,
            ExprNode::StartsWith(..) => 16,
            ExprNode::InSet(..) => 17,
            ExprNode::CaseWhen { .. } => 18,
            ExprNode::GroupSlot { .. } => 19,
            ExprNode::Contains(..) => 20,
            ExprNode::Matches(..) => 21,
            ExprNode::EndsWith(..) => 22,
            ExprNode::Lower(_) => 23,
            ExprNode::Upper(_) => 24,
            ExprNode::VectorDistance { .. } => 25,
            ExprNode::ArrayContains(..) => 26,
            ExprNode::ArrayLen(_) => 27,
            ExprNode::ArrayAny { .. } => 28,
            ExprNode::ArrayAll { .. } => 29,
            ExprNode::ArrayElem { .. } => 30,
        }
    }

    fn cmp_list(&self, x: &[ExprId], other: &Self, y: &[ExprId]) -> Ordering {
        for (&i, &j) in x.iter().zip(y) {
            let o = self.cmp_structural(i, other, j);
            if o != Ordering::Equal {
                return o;
            }
        }
        x.len().cmp(&y.len())
    }

    /// Node and parameter IDs are local to a capture. Compare independent
    /// rules in place without importing either into the other's arena.
    pub(crate) fn cmp_structural(&self, a: ExprId, other: &Self, b: ExprId) -> Ordering {
        if a == b && std::ptr::eq(self, other) {
            return Ordering::Equal;
        }
        use ExprNode as N;
        let (na, nb) = (self.node(a), other.node(b));
        let by_variant = Self::variant_rank(na).cmp(&Self::variant_rank(nb));
        if by_variant != Ordering::Equal {
            return by_variant;
        }
        let compare = |x, y| self.cmp_structural(x, other, y);
        match (na, nb) {
            (N::ConstBool(x), N::ConstBool(y)) => x.cmp(y),
            (N::Field(x), N::Field(y)) => x.cmp(y),
            (N::Param(x), N::Param(y)) => match (
                usize::from(x.0) < self.arguments,
                usize::from(y.0) < other.arguments,
            ) {
                (true, true) => x.cmp(y),
                (false, false) => self.param(*x).cmp(other.param(*y)),
                (a, b) => b.cmp(&a),
            },
            (N::Not(x), N::Not(y))
            | (N::IsNull(x), N::IsNull(y))
            | (N::IsNotNull(x), N::IsNotNull(y))
            | (N::Trim(x), N::Trim(y))
            | (N::Lower(x), N::Lower(y))
            | (N::Upper(x), N::Upper(y))
            | (N::ByteLen(x), N::ByteLen(y))
            | (N::CharCount(x), N::CharCount(y))
            | (N::ArrayLen(x), N::ArrayLen(y)) => compare(*x, *y),
            (N::And(x), N::And(y)) | (N::Or(x), N::Or(y)) => self.cmp_list(x, other, y),
            (N::Cmp(o1, l1, r1), N::Cmp(o2, l2, r2)) => o1
                .cmp(o2)
                .then_with(|| compare(*l1, *l2))
                .then_with(|| compare(*r1, *r2)),
            (N::Arith(o1, l1, r1), N::Arith(o2, l2, r2)) => o1
                .cmp(o2)
                .then_with(|| compare(*l1, *l2))
                .then_with(|| compare(*r1, *r2)),
            (
                N::VectorDistance {
                    metric: m1,
                    lhs: l1,
                    rhs: r1,
                },
                N::VectorDistance {
                    metric: m2,
                    lhs: l2,
                    rhs: r2,
                },
            ) => m1
                .cmp(m2)
                .then_with(|| compare(*l1, *l2))
                .then_with(|| compare(*r1, *r2)),
            (N::EqNullable(l1, r1), N::EqNullable(l2, r2))
            | (N::NeNullable(l1, r1), N::NeNullable(l2, r2))
            | (N::Coalesce(l1, r1), N::Coalesce(l2, r2))
            | (N::ArrayContains(l1, r1), N::ArrayContains(l2, r2)) => {
                compare(*l1, *l2).then_with(|| compare(*r1, *r2))
            }
            (
                N::ArrayAny {
                    array: a1,
                    pred: p1,
                    ..
                },
                N::ArrayAny {
                    array: a2,
                    pred: p2,
                    ..
                },
            )
            | (
                N::ArrayAll {
                    array: a1,
                    pred: p1,
                    ..
                },
                N::ArrayAll {
                    array: a2,
                    pred: p2,
                    ..
                },
            ) => compare(*a1, *a2).then_with(|| compare(*p1, *p2)),
            (N::ArrayElem { depth: d1, .. }, N::ArrayElem { depth: d2, .. }) => d1.cmp(d2),
            (N::StartsWith(x, p), N::StartsWith(y, q))
            | (N::EndsWith(x, p), N::EndsWith(y, q))
            | (N::Contains(x, p), N::Contains(y, q)) => {
                compare(*x, *y).then_with(|| self.param(*p).cmp(other.param(*q)))
            }
            (N::Matches(x, p, a), N::Matches(y, q, b)) => a
                .cmp(b)
                .then_with(|| compare(*x, *y))
                .then_with(|| self.param(*p).cmp(other.param(*q))),
            (N::InSet(f, p), N::InSet(g, q)) => {
                compare(*f, *g).then_with(|| self.param(*p).cmp(other.param(*q)))
            }
            (
                N::CaseWhen {
                    arms: a1,
                    else_expr: e1,
                },
                N::CaseWhen {
                    arms: a2,
                    else_expr: e2,
                },
            ) => {
                for (&(c1, v1), &(c2, v2)) in a1.iter().zip(a2) {
                    let o = compare(c1, c2).then_with(|| compare(v1, v2));
                    if o != Ordering::Equal {
                        return o;
                    }
                }
                a1.len().cmp(&a2.len()).then_with(|| compare(*e1, *e2))
            }
            (
                N::GroupSlot {
                    generation: g1,
                    slot: s1,
                    ..
                },
                N::GroupSlot {
                    generation: g2,
                    slot: s2,
                    ..
                },
            ) => (g1, s1).cmp(&(g2, s2)),
            _ => unreachable!("variant ranks were equal"),
        }
    }

    /// Sorts a conjunct/disjunct list into canonical order (unless a member is fallible) and dedups it.
    pub fn canonicalize_operands(&self, flat: &mut Vec<ExprId>) {
        if !flat.iter().any(|&e| self.can_error(e)) {
            flat.sort_by(|&x, &y| self.cmp_canonical(x, y));
        }
        flat.dedup();
    }

    /// Builds the logical disjunction `a || b`, flattening and simplifying constants.
    pub fn mk_or(&mut self, a: ExprId, b: ExprId) -> ExprId {
        self.mk_connective(a, b, false)
    }

    /// Builds the two-valued logical negation `!id`, pushing negation through connectives and comparisons.
    pub fn mk_negated(&mut self, id: ExprId) -> ExprId {
        if self.ty(id) != ValueType::BOOL {
            return self.refuse(CaptureError::InvalidOperands);
        }
        match self.node(id).clone() {
            ExprNode::ConstBool(b) => self.intern(ExprNode::ConstBool(!b)),
            ExprNode::Not(inner) => inner,
            ExprNode::IsNull(x) => self.intern(ExprNode::IsNotNull(x)),
            ExprNode::IsNotNull(x) => self.intern(ExprNode::IsNull(x)),
            ExprNode::EqNullable(l, r) => self.intern(ExprNode::NeNullable(l, r)),
            ExprNode::NeNullable(l, r) => self.intern(ExprNode::EqNullable(l, r)),
            ExprNode::And(items) | ExprNode::Or(items) => {
                let was_and = matches!(self.node(id), ExprNode::And(_));
                let negated: Vec<_> = items
                    .into_iter()
                    .map(|item| self.mk_negated(item))
                    .collect();
                negated
                    .into_iter()
                    .reduce(|a, b| {
                        if was_and {
                            self.mk_or(a, b)
                        } else {
                            self.mk_and(a, b)
                        }
                    })
                    .unwrap_or_else(|| self.intern(ExprNode::ConstBool(!was_and)))
            }
            ExprNode::Cmp(op, l, r) => {
                // Infallible null tests may run before the complementary comparison.
                // For checked operands, preserve one evaluation in the original order.
                if self.is_fallible(id) {
                    return self.intern(ExprNode::Not(id));
                }
                let comp = op.complement_non_null();
                let mut result = self.intern(ExprNode::Cmp(comp, l, r));
                for operand in [r, l] {
                    if self.ty(operand).nullable {
                        let missing = self.intern(ExprNode::IsNull(operand));
                        result = self.mk_or(missing, result);
                    }
                }
                result
            }
            ExprNode::StartsWith(value, _)
            | ExprNode::EndsWith(value, _)
            | ExprNode::Contains(value, _)
            | ExprNode::Matches(value, _, _)
                if self.ty(value).nullable && !self.is_fallible(id) =>
            {
                let absent = self.intern(ExprNode::IsNull(value));
                let negated = self.intern(ExprNode::Not(id));
                self.mk_or(absent, negated)
            }
            _ => self.intern(ExprNode::Not(id)),
        }
    }

    /// Builds the logical conjunction `a && b`, flattening and simplifying constants.
    pub fn mk_and(&mut self, a: ExprId, b: ExprId) -> ExprId {
        self.mk_connective(a, b, true)
    }

    fn mk_connective(&mut self, a: ExprId, b: ExprId, and: bool) -> ExprId {
        if self.ty(a) != ValueType::BOOL || self.ty(b) != ValueType::BOOL {
            return self.refuse(CaptureError::InvalidOperands);
        }
        let mut flat = Vec::new();
        for x in [a, b] {
            match self.node(x) {
                ExprNode::ConstBool(value) if *value == and => {}
                ExprNode::And(existing) if and => flat.extend_from_slice(existing),
                ExprNode::Or(existing) if !and => flat.extend_from_slice(existing),
                _ => flat.push(x),
            }
        }
        if let Some(index) = flat
            .iter()
            .position(|&x| matches!(self.node(x), ExprNode::ConstBool(value) if *value != and))
        {
            // A constant can short-circuit what follows it, but checked expressions before it
            // still run even when their result cannot affect the final Boolean value.
            if index == 0 || (self.bound && !flat[..index].iter().any(|&x| self.can_error(x))) {
                return flat[index];
            }
            flat.truncate(index + 1);
        }
        if flat.is_empty() {
            return self.intern(ExprNode::ConstBool(and));
        }
        if self.bound {
            self.canonicalize_operands(&mut flat);
        } else {
            flat.dedup();
        }
        if flat.len() == 1 {
            flat[0]
        } else if and {
            self.intern(ExprNode::And(flat))
        } else {
            self.intern(ExprNode::Or(flat))
        }
    }

    /// Recursively imports expression `id` and its referenced parameters from `other` into `self`.
    pub fn import_expr(&mut self, other: &PlanArena, id: ExprId) -> ExprId {
        self.import_mapped(other, id, FieldMap::Offset(0))
    }

    pub(crate) fn import_mapped(
        &mut self,
        other: &PlanArena,
        id: ExprId,
        fields: FieldMap<'_>,
    ) -> ExprId {
        if let Some(error) = other.capture_error {
            return self.refuse(error);
        }
        self.import_mapped_shifted(other, id, fields, 0)
    }

    // Composition copies completed expressions even when a later stage failed.
    // The caller transfers the plan's refusal after importing that prefix.
    pub(super) fn import_mapped_shifted(
        &mut self,
        other: &PlanArena,
        id: ExprId,
        fields: FieldMap<'_>,
        gen_offset: u16,
    ) -> ExprId {
        if let Some(error) = self.capture_error {
            return self.refuse(error);
        }
        let Some(src) = other.nodes.get(id.0 as usize) else {
            return self.refuse(CaptureError::InvalidReference);
        };
        let mut node = src.op.clone();
        match &mut node {
            ExprNode::Field(fid) => match fields {
                FieldMap::Projection([]) => {}
                FieldMap::Projection(ids) => {
                    return ids
                        .get(fid.0 as usize)
                        .copied()
                        .unwrap_or_else(|| self.refuse(CaptureError::InvalidReference));
                }
                FieldMap::Offset(base) => {
                    let Some(index) = fid.0.checked_add(base) else {
                        return self.refuse(CaptureError::InvalidReference);
                    };
                    fid.0 = index;
                }
            },
            ExprNode::And(xs) | ExprNode::Or(xs)
                if self.bound
                    && matches!(fields, FieldMap::Offset(0) | FieldMap::Projection([])) =>
            {
                other.canonicalize_operands(xs);
            }
            ExprNode::GroupSlot { generation, .. } => {
                let Some(shifted) = generation.checked_add(gen_offset) else {
                    return self.refuse(CaptureError::InvalidReference);
                };
                *generation = shifted;
                return self.intern_checked(node);
            }
            _ => {}
        }
        let mapped = node.map_ids(
            self,
            |dest, child| dest.import_mapped_shifted(other, child, fields, gen_offset),
            |dest, pid| dest.alloc_param_id(other.param(pid).clone()),
        );
        self.intern(mapped)
    }
}
