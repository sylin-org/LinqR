//! The intermediate representation: scalars and the hash-consed, parameterized expression
//! arena, the ordered logical stages of a `Plan`, the stage fuser that lowers a plan to a
//! value-free `PhysicalTemplate`, the two reference evaluators, and the driver contract
//! (`PlanCompiler`, `ArtifactCache`).

pub use crate::entity::*;
use std::cmp::Ordering;
use std::marker::PhantomData;
use std::collections::HashMap;
use std::fmt;
use std::num::NonZeroUsize;

pub const MAX_STATIC_BRANCH_STATES: usize = 64;
pub const MAX_ARENA_NODES: usize = 1_024;
pub const MAX_DECISIONS_PER_PROBE: usize = 64;
pub const MAX_TOTAL_DECISIONS: usize = 2_048;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvalError {
    DivisionByZero,
    ArithmeticOverflow,
    /// A float that is NaN or infinite was read. Neither is a value of a float column.
    NonFiniteFloat,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unsupported {
    Operator(&'static str),
    MultiBlockBarrier,
    OffsetWindow,
    Utf8ByteLen,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DataDomainError {
    EmbeddedNul { param_index: usize },
    /// A float that is NaN or infinite. Neither is a value of a float column.
    NonFiniteFloat,
    /// A timestamp finer than the engine can store.
    TimestampPrecision { micros: i64 },
    UnsignedOverflow { value: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DriverError {
    Unsupported(Unsupported),
    DataDomain(DataDomainError),
    Eval(EvalError),
    Engine(String),
}

impl From<Unsupported> for DriverError {
    fn from(u: Unsupported) -> Self { DriverError::Unsupported(u) }
}
impl From<DataDomainError> for DriverError {
    fn from(d: DataDomainError) -> Self { DriverError::DataDomain(d) }
}
impl From<EvalError> for DriverError {
    fn from(e: EvalError) -> Self { DriverError::Eval(e) }
}

impl fmt::Display for DriverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for DriverError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExprId(pub u16);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FieldId(pub u16);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ParamId(pub u16);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SortDir {
    Asc,
    Desc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScalarKind {
    Null,
    Bool,
    I64,
    U64,
    Str,
    /// A unit enum; carries the variant table (type information, not a value).
    Sym(&'static [&'static str]),
    List,
    Bytes,
    F64,
    Timestamp,
    Date,
    Uuid,
}

/// A float as the engine compares it: by numeric value, with `-0.0` equal to `0.0`. NaN and the
/// infinities are not values of a float column; reading one is an error, so their place in this
/// order is never observed by a query.
#[derive(Clone, Copy, Debug)]
pub struct Real(pub f64);
impl Real {
    pub fn is_finite(self) -> bool {
        self.0.is_finite()
    }
}
impl PartialEq for Real {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}
impl Eq for Real {}
impl PartialOrd for Real {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Real {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.partial_cmp(&other.0).unwrap_or_else(|| self.0.total_cmp(&other.0))
    }
}
impl std::hash::Hash for Real {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // `-0.0 == 0.0`, so both hash as `0.0`.
        (if self.0 == 0.0 { 0.0f64 } else { self.0 }).to_bits().hash(state)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scalar {
    Null,
    Bool(bool),
    I64(i64),
    U64(u64),
    Str(String),
    /// A unit-enum value. Ordered by declaration
    /// position, like the Rust enum's derived `Ord`; providers store the variant name.
    Sym(SymVal),
    List(Vec<Scalar>),
    /// A byte string. Ordered byte-wise; a prefix sorts before a longer string.
    Bytes(Vec<u8>),
    /// A 64-bit float. `f32` columns are widened to it exactly.
    F64(Real),
    /// An instant: microseconds since 1970-01-01T00:00:00Z.
    Timestamp(i64),
    /// A calendar day: days since 1970-01-01.
    Date(i32),
    /// A UUID, as the big-endian value of its 16 bytes.
    Uuid(u128),
}

impl Scalar {
    pub fn kind(&self) -> ScalarKind {
        match self {
            Scalar::Null => ScalarKind::Null,
            Scalar::Bool(_) => ScalarKind::Bool,
            Scalar::I64(_) => ScalarKind::I64,
            Scalar::U64(_) => ScalarKind::U64,
            Scalar::Str(_) => ScalarKind::Str,
            Scalar::Sym(v) => ScalarKind::Sym(v.variants),
            Scalar::List(_) => ScalarKind::List,
            Scalar::Bytes(_) => ScalarKind::Bytes,
            Scalar::F64(_) => ScalarKind::F64,
            Scalar::Timestamp(_) => ScalarKind::Timestamp,
            Scalar::Date(_) => ScalarKind::Date,
            Scalar::Uuid(_) => ScalarKind::Uuid,
        }
    }

    /// True for a NaN or infinite float, directly or inside a list.
    pub fn non_finite(&self) -> bool {
        match self {
            Scalar::F64(v) => !v.is_finite(),
            Scalar::List(items) => items.iter().any(|x| x.non_finite()),
            _ => false,
        }
    }

    fn finite(self) -> Result<Scalar, EvalError> {
        if self.non_finite() {
            Err(EvalError::NonFiniteFloat)
        } else {
            Ok(self)
        }
    }

    pub fn contains_nul(&self) -> bool {
        match self {
            Scalar::Str(s) => s.contains('\0'),
            Scalar::List(items) => items.iter().any(|x| x.contains_nul()),
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CmpOp { Eq, Ne, Lt, Le, Gt, Ge }

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ArithOp { Add, Sub, Mul, Div }

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ExprNode {
    ConstBool(bool),
    Field(FieldId),
    Param(ParamId),
    Not(ExprId),
    And(Vec<ExprId>),
    Or(Vec<ExprId>),
    Cmp(CmpOp, ExprId, ExprId),
    Arith(ArithOp, ExprId, ExprId),
    IsNull(ExprId),
    IsNotNull(ExprId),
    EqNullable(ExprId, ExprId),
    NeNullable(ExprId, ExprId),
    Coalesce(ExprId, ExprId),
    Trim(ExprId),
    ByteLen(ExprId),   // Rust `str::len()` (UTF-8 octets: "é".len() == 2)
    CharCount(ExprId), // Rust `str::chars().count()` (Unicode scalar values: "é" == 1, "a\0b" == 3)
    StartsWith(ExprId, ParamId),
    InSet(FieldId, ParamId), // Single `ParamId` holding `Scalar::List`
    CaseWhen {
        arms: Vec<(ExprId, ExprId)>,
        else_expr: ExprId,
    },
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
}

/// The static type of an expression: what it is, and whether it can be null.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ValueType {
    pub kind: ValueKind,
    pub nullable: bool,
}

impl ValueType {
    pub const BOOL: ValueType = ValueType { kind: ValueKind::Bool, nullable: false };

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
/// driver reads it in constant time and never infers it from a subtree.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TypedNode {
    pub ty: ValueType,
    pub op: ExprNode,
}

#[derive(Clone, Default)]
pub struct PlanArena {
    pub nodes: Vec<TypedNode>,
    pub params: Vec<Scalar>,
    dedup: HashMap<ExprNode, ExprId>,
    /// The entity's schema: the source of column types. `None` only for a placeholder arena.
    schema: Option<&'static Schema>,
    /// `Field(i)` -> its node, so that building a proxy interns column handles without hashing.
    field_ids: Vec<Option<ExprId>>,
}

impl PlanArena {
    pub fn for_schema(schema: &'static Schema) -> Self {
        Self { schema: Some(schema), field_ids: vec![None; schema.columns.len()], ..Self::default() }
    }

    pub fn ty(&self, id: ExprId) -> ValueType {
        self.nodes[id.0 as usize].ty
    }

    fn type_of(&self, node: &ExprNode) -> ValueType {
        let merge = |a: ValueType, b: ValueType| ValueType {
            kind: if a.kind == ValueKind::Null { b.kind } else { a.kind },
            nullable: a.nullable || b.nullable,
        };
        match node {
            ExprNode::Field(f) => {
                let schema = self.schema.expect("an arena that holds column references has a schema");
                schema.col(*f).value_type()
            }
            ExprNode::Param(p) => match self.params[p.0 as usize].kind() {
                ScalarKind::Null => ValueType::of(ValueKind::Null, true),
                ScalarKind::Bool => ValueType::of(ValueKind::Bool, false),
                ScalarKind::I64 => ValueType::of(ValueKind::I64, false),
                ScalarKind::U64 => ValueType::of(ValueKind::U64, false),
                ScalarKind::Str => ValueType::of(ValueKind::Str, false),
                ScalarKind::Bytes => ValueType::of(ValueKind::Bytes, false),
                ScalarKind::F64 => ValueType::of(ValueKind::F64, false),
                ScalarKind::Timestamp => ValueType::of(ValueKind::Timestamp, false),
                ScalarKind::Date => ValueType::of(ValueKind::Date, false),
                ScalarKind::Uuid => ValueType::of(ValueKind::Uuid, false),
                ScalarKind::Sym(variants) => ValueType::of(ValueKind::Enum(EnumMeta { variants }), false),
                ScalarKind::List => ValueType::of(ValueKind::List, false),
            },
            ExprNode::Arith(_, l, r) => merge(self.ty(*l), self.ty(*r)),
            ExprNode::Coalesce(l, r) => {
                let (l, r) = (self.ty(*l), self.ty(*r));
                ValueType { kind: merge(l, r).kind, nullable: l.nullable && r.nullable }
            }
            ExprNode::Trim(x) => ValueType::of(ValueKind::Str, self.ty(*x).nullable),
            ExprNode::ByteLen(x) | ExprNode::CharCount(x) => ValueType::of(ValueKind::U64, self.ty(*x).nullable),
            ExprNode::CaseWhen { arms, else_expr } => {
                arms.iter().fold(self.ty(*else_expr), |acc, &(_, v)| merge(self.ty(v), acc))
            }
            ExprNode::ConstBool(_)
            | ExprNode::Not(_)
            | ExprNode::And(_)
            | ExprNode::Or(_)
            | ExprNode::Cmp(..)
            | ExprNode::IsNull(_)
            | ExprNode::IsNotNull(_)
            | ExprNode::EqNullable(..)
            | ExprNode::NeNullable(..)
            | ExprNode::StartsWith(..)
            | ExprNode::InSet(..) => ValueType::BOOL,
        }
    }

    pub fn intern(&mut self, node: ExprNode) -> ExprId {
        if let ExprNode::Field(f) = node {
            if let Some(Some(id)) = self.field_ids.get(f.0 as usize) {
                return *id;
            }
        } else if let Some(&id) = self.dedup.get(&node) {
            return id;
        }
        assert!(
            self.nodes.len() < MAX_ARENA_NODES,
            "MAX_ARENA_NODES ({MAX_ARENA_NODES}) exceeded — intra-probe expression ceiling tripped"
        );
        let id = ExprId(self.nodes.len() as u16);
        let ty = self.type_of(&node);
        if let ExprNode::Field(f) = node {
            // Column references are found through `field_ids`; they stay out of the hash map.
            self.field_ids[f.0 as usize] = Some(id);
            self.nodes.push(TypedNode { ty, op: node });
            return id;
        }
        self.nodes.push(TypedNode { ty, op: node.clone() });
        self.dedup.insert(node, id);
        id
    }

    pub fn alloc_param_id(&mut self, val: Scalar) -> ParamId {
        if let Some(pos) = self.params.iter().position(|p| *p == val) {
            ParamId(pos as u16)
        } else {
            let pid = ParamId(self.params.len() as u16);
            self.params.push(val);
            pid
        }
    }

    pub fn bind_param(&mut self, val: Scalar) -> ExprId {
        let pid = self.alloc_param_id(val);
        self.intern(ExprNode::Param(pid))
    }

    pub fn node(&self, id: ExprId) -> &ExprNode {
        &self.nodes[id.0 as usize].op
    }

    pub fn param(&self, pid: ParamId) -> &Scalar {
        &self.params[pid.0 as usize]
    }

    pub fn field_mask(&self, root: ExprId) -> u64 {
        let mut m = 0u64;
        self.collect_mask(root, &mut m);
        m
    }

    fn collect_mask(&self, id: ExprId, mask: &mut u64) {
        match self.node(id) {
            ExprNode::Field(fid) | ExprNode::InSet(fid, _) => *mask |= 1u64 << fid.0,
            ExprNode::Not(x)
            | ExprNode::IsNull(x)
            | ExprNode::IsNotNull(x)
            | ExprNode::Trim(x)
            | ExprNode::ByteLen(x)
            | ExprNode::CharCount(x)
            | ExprNode::StartsWith(x, _) => self.collect_mask(*x, mask),
            ExprNode::And(v) | ExprNode::Or(v) => {
                for &c in v { self.collect_mask(c, mask); }
            }
            ExprNode::Cmp(_, l, r)
            | ExprNode::Arith(_, l, r)
            | ExprNode::EqNullable(l, r)
            | ExprNode::NeNullable(l, r)
            | ExprNode::Coalesce(l, r) => {
                self.collect_mask(*l, mask);
                self.collect_mask(*r, mask);
            }
            ExprNode::CaseWhen { arms, else_expr } => {
                for &(c, v) in arms {
                    self.collect_mask(c, mask);
                    self.collect_mask(v, mask);
                }
                self.collect_mask(*else_expr, mask);
            }
            ExprNode::ConstBool(_) | ExprNode::Param(_) => {}
        }
    }

    pub fn is_fallible(&self, id: ExprId) -> bool {
        match self.node(id) {
            ExprNode::Arith(_, _, _) => true, // Checked i64 add/sub/mul/div can overflow or div-by-zero
            ExprNode::Not(x)
            | ExprNode::IsNull(x)
            | ExprNode::IsNotNull(x)
            | ExprNode::Trim(x)
            | ExprNode::ByteLen(x)
            | ExprNode::CharCount(x)
            | ExprNode::StartsWith(x, _) => self.is_fallible(*x),
            ExprNode::And(v) | ExprNode::Or(v) => v.iter().any(|&c| self.is_fallible(c)),
            ExprNode::Cmp(_, l, r)
            | ExprNode::EqNullable(l, r)
            | ExprNode::NeNullable(l, r)
            | ExprNode::Coalesce(l, r) => self.is_fallible(*l) || self.is_fallible(*r),
            ExprNode::CaseWhen { arms, else_expr } => {
                arms.iter().any(|&(c, v)| self.is_fallible(c) || self.is_fallible(v))
                    || self.is_fallible(*else_expr)
            }
            _ => false,
        }
    }

    pub fn primary_field(&self, id: ExprId) -> u16 {
        let m = self.field_mask(id);
        if m == 0 { u16::MAX } else { m.trailing_zeros() as u16 }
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
        (self.primary_field(id), self.op_rank(id), self.field_mask(id))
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
            .then_with(|| self.cmp_structural(a, b))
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
        }
    }

    fn cmp_list(&self, x: &[ExprId], y: &[ExprId]) -> Ordering {
        for (&i, &j) in x.iter().zip(y) {
            let o = self.cmp_structural(i, j);
            if o != Ordering::Equal {
                return o;
            }
        }
        x.len().cmp(&y.len())
    }

    pub fn cmp_structural(&self, a: ExprId, b: ExprId) -> Ordering {
        if a == b {
            return Ordering::Equal;
        }
        use ExprNode as N;
        let (na, nb) = (self.node(a), self.node(b));
        let by_variant = Self::variant_rank(na).cmp(&Self::variant_rank(nb));
        if by_variant != Ordering::Equal {
            return by_variant;
        }
        match (na, nb) {
            (N::ConstBool(x), N::ConstBool(y)) => x.cmp(y),
            (N::Field(x), N::Field(y)) => x.cmp(y),
            (N::Param(x), N::Param(y)) => self.param(*x).cmp(self.param(*y)),
            (N::Not(x), N::Not(y))
            | (N::IsNull(x), N::IsNull(y))
            | (N::IsNotNull(x), N::IsNotNull(y))
            | (N::Trim(x), N::Trim(y))
            | (N::ByteLen(x), N::ByteLen(y))
            | (N::CharCount(x), N::CharCount(y)) => self.cmp_structural(*x, *y),
            (N::And(x), N::And(y)) | (N::Or(x), N::Or(y)) => self.cmp_list(x, y),
            (N::Cmp(o1, l1, r1), N::Cmp(o2, l2, r2)) => o1
                .cmp(o2)
                .then_with(|| self.cmp_structural(*l1, *l2))
                .then_with(|| self.cmp_structural(*r1, *r2)),
            (N::Arith(o1, l1, r1), N::Arith(o2, l2, r2)) => o1
                .cmp(o2)
                .then_with(|| self.cmp_structural(*l1, *l2))
                .then_with(|| self.cmp_structural(*r1, *r2)),
            (N::EqNullable(l1, r1), N::EqNullable(l2, r2))
            | (N::NeNullable(l1, r1), N::NeNullable(l2, r2))
            | (N::Coalesce(l1, r1), N::Coalesce(l2, r2)) => {
                self.cmp_structural(*l1, *l2).then_with(|| self.cmp_structural(*r1, *r2))
            }
            (N::StartsWith(x, p), N::StartsWith(y, q)) => {
                self.cmp_structural(*x, *y).then_with(|| self.param(*p).cmp(self.param(*q)))
            }
            (N::InSet(f, p), N::InSet(g, q)) => f.cmp(g).then_with(|| self.param(*p).cmp(self.param(*q))),
            (N::CaseWhen { arms: a1, else_expr: e1 }, N::CaseWhen { arms: a2, else_expr: e2 }) => {
                for (&(c1, v1), &(c2, v2)) in a1.iter().zip(a2) {
                    let o = self.cmp_structural(c1, c2).then_with(|| self.cmp_structural(v1, v2));
                    if o != Ordering::Equal {
                        return o;
                    }
                }
                a1.len().cmp(&a2.len()).then_with(|| self.cmp_structural(*e1, *e2))
            }
            _ => unreachable!("variant ranks were equal"),
        }
    }

    /// Sorts a conjunct/disjunct list into canonical order (unless a member is fallible) and dedups it.
    pub fn canonicalize_operands(&self, flat: &mut Vec<ExprId>) {
        if !flat.iter().any(|&e| self.is_fallible(e)) {
            flat.sort_by(|&x, &y| self.cmp_canonical(x, y));
        }
        flat.dedup();
    }

    pub fn mk_or(&mut self, a: ExprId, b: ExprId) -> ExprId {
        let mut flat = Vec::new();
        for x in [a, b] {
            match self.node(x) {
                ExprNode::ConstBool(true) => return self.intern(ExprNode::ConstBool(true)),
                ExprNode::ConstBool(false) => {}
                ExprNode::Or(existing) => flat.extend_from_slice(existing),
                _ => flat.push(x),
            }
        }
        if flat.is_empty() {
            return self.intern(ExprNode::ConstBool(false));
        }
        self.canonicalize_operands(&mut flat);
        if flat.len() == 1 { flat[0] } else { self.intern(ExprNode::Or(flat)) }
    }

    pub fn mk_negated(&mut self, id: ExprId) -> ExprId {
        match self.node(id).clone() {
            ExprNode::ConstBool(b) => self.intern(ExprNode::ConstBool(!b)),
            ExprNode::Not(inner) => inner,
            ExprNode::IsNull(x) => self.intern(ExprNode::IsNotNull(x)),
            ExprNode::IsNotNull(x) => self.intern(ExprNode::IsNull(x)),
            ExprNode::EqNullable(l, r) => self.intern(ExprNode::NeNullable(l, r)),
            ExprNode::NeNullable(l, r) => self.intern(ExprNode::EqNullable(l, r)),
            ExprNode::Cmp(op, l, r) => {
                let comp = match op {
                    CmpOp::Eq => CmpOp::Ne,
                    CmpOp::Ne => CmpOp::Eq,
                    CmpOp::Ge => CmpOp::Lt,
                    CmpOp::Lt => CmpOp::Ge,
                    CmpOp::Gt => CmpOp::Le,
                    CmpOp::Le => CmpOp::Gt,
                };
                self.intern(ExprNode::Cmp(comp, l, r))
            }
            _ => self.intern(ExprNode::Not(id)),
        }
    }

    pub fn mk_and(&mut self, a: ExprId, b: ExprId) -> ExprId {
        let mut flat = Vec::new();
        for x in [a, b] {
            match self.node(x) {
                ExprNode::ConstBool(false) => return self.intern(ExprNode::ConstBool(false)),
                ExprNode::ConstBool(true) => {}
                ExprNode::And(existing) => flat.extend_from_slice(existing),
                _ => flat.push(x),
            }
        }
        if flat.is_empty() {
            return self.intern(ExprNode::ConstBool(true));
        }
        // Conjuncts are reordered only if none is fallible, so a division or overflow stays behind its guard.
        self.canonicalize_operands(&mut flat);
        if flat.len() == 1 { flat[0] } else { self.intern(ExprNode::And(flat)) }
    }

    pub fn import_expr(&mut self, other: &PlanArena, id: ExprId) -> ExprId {
        match other.node(id).clone() {
            ExprNode::ConstBool(b) => self.intern(ExprNode::ConstBool(b)),
            ExprNode::Field(fid) => self.intern(ExprNode::Field(fid)),
            ExprNode::Param(pid) => self.bind_param(other.param(pid).clone()),
            ExprNode::Not(x) => {
                let nx = self.import_expr(other, x);
                self.intern(ExprNode::Not(nx))
            }
            ExprNode::And(list) => {
                let nl = list.into_iter().map(|c| self.import_expr(other, c)).collect();
                self.intern(ExprNode::And(nl))
            }
            ExprNode::Or(list) => {
                let nl = list.into_iter().map(|c| self.import_expr(other, c)).collect();
                self.intern(ExprNode::Or(nl))
            }
            ExprNode::Cmp(op, l, r) => {
                let nl = self.import_expr(other, l);
                let nr = self.import_expr(other, r);
                self.intern(ExprNode::Cmp(op, nl, nr))
            }
            ExprNode::Arith(op, l, r) => {
                let nl = self.import_expr(other, l);
                let nr = self.import_expr(other, r);
                self.intern(ExprNode::Arith(op, nl, nr))
            }
            ExprNode::IsNull(x) => {
                let nx = self.import_expr(other, x);
                self.intern(ExprNode::IsNull(nx))
            }
            ExprNode::IsNotNull(x) => {
                let nx = self.import_expr(other, x);
                self.intern(ExprNode::IsNotNull(nx))
            }
            ExprNode::EqNullable(l, r) => {
                let nl = self.import_expr(other, l);
                let nr = self.import_expr(other, r);
                self.intern(ExprNode::EqNullable(nl, nr))
            }
            ExprNode::NeNullable(l, r) => {
                let nl = self.import_expr(other, l);
                let nr = self.import_expr(other, r);
                self.intern(ExprNode::NeNullable(nl, nr))
            }
            ExprNode::Coalesce(l, r) => {
                let nl = self.import_expr(other, l);
                let nr = self.import_expr(other, r);
                self.intern(ExprNode::Coalesce(nl, nr))
            }
            ExprNode::Trim(x) => {
                let nx = self.import_expr(other, x);
                self.intern(ExprNode::Trim(nx))
            }
            ExprNode::ByteLen(x) => {
                let nx = self.import_expr(other, x);
                self.intern(ExprNode::ByteLen(nx))
            }
            ExprNode::CharCount(x) => {
                let nx = self.import_expr(other, x);
                self.intern(ExprNode::CharCount(nx))
            }
            ExprNode::StartsWith(t, pid) => {
                let nt = self.import_expr(other, t);
                let npid = self.alloc_param_id(other.param(pid).clone());
                self.intern(ExprNode::StartsWith(nt, npid))
            }
            ExprNode::InSet(fid, pid) => {
                let npid = self.alloc_param_id(other.param(pid).clone());
                self.intern(ExprNode::InSet(fid, npid))
            }
            ExprNode::CaseWhen { arms, else_expr } => {
                let narms = arms
                    .into_iter()
                    .map(|(c, v)| (self.import_expr(other, c), self.import_expr(other, v)))
                    .collect();
                let nelse = self.import_expr(other, else_expr);
                self.intern(ExprNode::CaseWhen { arms: narms, else_expr: nelse })
            }
        }
    }
}

// ============================================================================
// Ordered logical stages, `OrderState` and `Plan`
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SortSpec {
    pub expr: ExprId,
    pub dir: SortDir,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogicalStage {
    Filter(ExprId),
    Sort(Vec<SortSpec>),
    Skip(usize),
    Take(usize),
}

/// First-class semantic ordering state of a pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderState {
    /// Unordered multiset (e.g., SQL table with no `ORDER BY`).
    UnorderedBag,
    /// Sorted by non-unique columns; the relative order of ties is unspecified across engines.
    PartialOrder,
    /// Sorted by keys including a unique key (`Schema::key`), or single-engine sequence.
    TotalOrder,
}

/// Ordered logical pipeline. Its fields are private, so callers cannot mutate or strip scopes.
/// It is typed by its entity, so `.query(|p| ..)` knows which proxy the closure takes.
pub struct Plan<T: Queryable> {
    pub(crate) arena: PlanArena,
    pub(crate) stages: Vec<LogicalStage>,
    pub(crate) projections: Vec<ExprId>,
    pub(crate) mask: u64,
    pub(crate) _entity: PhantomData<fn() -> T>,
}

impl<T: Queryable> Clone for Plan<T> {
    fn clone(&self) -> Self {
        Self {
            arena: self.arena.clone(),
            stages: self.stages.clone(),
            projections: self.projections.clone(),
            mask: self.mask,
            _entity: PhantomData,
        }
    }
}

// `fmt::Debug` is redacted by construction: it never prints parameter values, which may hold PII.
impl<T: Queryable> fmt::Debug for Plan<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Plan")
            .field("stages", &self.stages.len())
            .field("field_mask", &format!("0x{:04x}", self.mask))
            .field("params", &format!("[REDACTED; {} bound]", self.arena.params.len()))
            .finish()
    }
}

impl<T: Queryable> Default for Plan<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Queryable> Plan<T> {
    pub fn new() -> Self {
        Self {
            arena: PlanArena::for_schema(T::schema()),
            stages: Vec::new(),
            projections: Vec::new(),
            mask: 0,
            _entity: PhantomData,
        }
    }

    pub fn schema(&self) -> &'static Schema {
        T::schema()
    }

    /// The expression arena the stages and projections refer to.
    pub fn arena(&self) -> &PlanArena {
        &self.arena
    }

    /// Projected expressions; empty for a query that yields its entity.
    pub fn projections(&self) -> &[ExprId] {
        &self.projections
    }

    pub fn stages(&self) -> &[LogicalStage] {
        &self.stages
    }

    pub fn params_unredacted(&self) -> &[Scalar] {
        &self.arena.params
    }

    pub fn mentions(&self, fid: FieldId) -> bool {
        (self.mask & (1u64 << fid.0)) != 0
    }

    pub(crate) fn refresh_mask(&mut self) {
        let mut m = 0u64;
        for st in &self.stages {
            match st {
                LogicalStage::Filter(e) => m |= self.arena.field_mask(*e),
                LogicalStage::Sort(keys) => {
                    for k in keys { m |= self.arena.field_mask(k.expr); }
                }
                LogicalStage::Skip(_) | LogicalStage::Take(_) => {}
            }
        }
        for &p in &self.projections {
            m |= self.arena.field_mask(p);
        }
        self.mask = m;
    }

    /// Computes semantic `OrderState` starting from `initial` (`UnorderedBag` for SQL, `TotalOrder` for slice).
    pub fn order_state(&self, initial: OrderState) -> OrderState {
        let mut state = initial;
        for st in &self.stages {
            if let LogicalStage::Sort(keys) = st {
                if keys.is_empty() {
                    continue;
                }
                let includes_pk = keys.iter().any(|k| {
                    matches!(self.arena.node(k.expr), ExprNode::Field(fid) if Some(*fid) == T::KEY)
                });
                if includes_pk || state == OrderState::TotalOrder {
                    state = OrderState::TotalOrder;
                } else {
                    state = OrderState::PartialOrder;
                }
            }
        }
        state
    }

    /// True if `Skip` or `Take` is applied while ordering is not `TotalOrder` (non-deterministic row selection).
    pub fn has_nondeterministic_window(&self, initial: OrderState) -> bool {
        let mut state = initial;
        for st in &self.stages {
            match st {
                LogicalStage::Sort(keys) if !keys.is_empty() => {
                    let includes_pk = keys.iter().any(|k| {
                        matches!(self.arena.node(k.expr), ExprNode::Field(fid) if Some(*fid) == T::KEY)
                    });
                    state = if includes_pk || state == OrderState::TotalOrder {
                        OrderState::TotalOrder
                    } else {
                        OrderState::PartialOrder
                    };
                }
                LogicalStage::Skip(n) if *n > 0 && state != OrderState::TotalOrder => return true,
                LogicalStage::Take(n) if *n > 0 && state != OrderState::TotalOrder => return true,
                _ => {}
            }
        }
        false
    }
}

// ============================================================================
// Physical template (holds no parameter values) and stage fuser
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PhysicalOrdering {
    Unordered,
    By(Vec<SortSpec>), // Guaranteed non-empty when `By`
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PhysicalWindow {
    Unbounded,
    Empty, // `take(0)` or `take(a).skip(b)` where `b >= a`
    Take(NonZeroUsize),
    Offset {
        skip: NonZeroUsize,
        take: Option<NonZeroUsize>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct QueryBlock {
    pub filter: Option<ExprId>,
    pub ordering: PhysicalOrdering,
    pub window: PhysicalWindow,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ProjectionShape {
    AllEntityColumns,
    Exprs(Vec<ExprId>),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TerminalDemand {
    Rows(ProjectionShape),
    First(ProjectionShape),
    Count,
    Exists,
}

/// Pure structural compilation input: AST nodes and `ParamKind`s, never runtime `Scalar` values.
/// An artifact compiled from a `PhysicalTemplate` therefore cannot retain stale parameter values.
#[derive(Clone, PartialEq, Eq, Hash)] // comparable, so it can key the artifact cache
pub struct PhysicalTemplate {
    pub schema: &'static Schema,
    pub nodes: Vec<TypedNode>,
    pub param_kinds: Vec<ScalarKind>,
    pub blocks: Vec<QueryBlock>, // Ordered inner-to-outer pipeline blocks (len >= 1)
    pub demand: TerminalDemand,
}

impl PhysicalTemplate {
    pub fn node(&self, id: ExprId) -> &ExprNode {
        &self.nodes[id.0 as usize].op
    }

    /// The type of an expression, as recorded when it was built.
    pub fn ty(&self, id: ExprId) -> ValueType {
        self.nodes[id.0 as usize].ty
    }
}

#[derive(Default)]
struct BlockBuilder {
    filter: Option<ExprId>,
    sorts: Vec<SortSpec>,
    skip: usize,
    take: Option<usize>,
}

impl BlockBuilder {
    fn has_window(&self) -> bool {
        self.skip > 0 || self.take.is_some()
    }

    fn is_noop(&self) -> bool {
        self.filter.is_none() && self.sorts.is_empty() && !self.has_window()
    }

    fn build(self) -> QueryBlock {
        let ordering = if self.sorts.is_empty() {
            PhysicalOrdering::Unordered
        } else {
            PhysicalOrdering::By(self.sorts)
        };

        let window = match (self.skip, self.take) {
            (_, Some(0)) => PhysicalWindow::Empty,
            (0, None) => PhysicalWindow::Unbounded,
            (0, Some(t)) => PhysicalWindow::Take(NonZeroUsize::new(t).unwrap()),
            (s, None) => PhysicalWindow::Offset {
                skip: NonZeroUsize::new(s).unwrap(),
                take: None,
            },
            (s, Some(t)) => PhysicalWindow::Offset {
                skip: NonZeroUsize::new(s).unwrap(),
                take: NonZeroUsize::new(t),
            },
        };

        QueryBlock {
            filter: self.filter,
            ordering,
            window,
        }
    }
}

/// Drops sort keys that cannot change the order: a repeated expression (rows tied on its first
/// occurrence are tied on every later one), and everything after the entity's unique key (no ties
/// are left to break). Fallible keys are kept, so an evaluation error is never optimized away.
fn normalize_sort_keys(arena: &PlanArena, keys: Vec<SortSpec>, unique_key: Option<FieldId>) -> Vec<SortSpec> {
    let mut out: Vec<SortSpec> = Vec::with_capacity(keys.len());
    let mut total = false;
    for k in keys {
        let fallible = arena.is_fallible(k.expr);
        if (total || out.iter().any(|o| o.expr == k.expr)) && !fallible {
            continue;
        }
        if matches!(arena.node(k.expr), ExprNode::Field(f) if Some(*f) == unique_key) {
            total = true;
        }
        out.push(k);
    }
    out
}

/// Lowers `(optional mandatory row scope + ordered user Plan + Demand)` into `(PhysicalTemplate, Vec<Scalar>)`.
pub fn lower_to_physical<T: Queryable>(
    mandatory_scope: Option<&Plan<T>>,
    user_plan: &Plan<T>,
    demand: TerminalDemand,
) -> (PhysicalTemplate, Vec<Scalar>) {
    let mut arena = PlanArena::for_schema(T::schema());
    let mut ordered_stages: Vec<LogicalStage> = Vec::new();
    let unique_key = T::KEY;

    // 1. The mandatory row-authorization scope always runs before stage 0, so `take`/`skip` cannot leak tenant counts.
    if let Some(scope_plan) = mandatory_scope {
        for st in &scope_plan.stages {
            if let LogicalStage::Filter(fid) = st {
                let imported = arena.import_expr(&scope_plan.arena, *fid);
                ordered_stages.push(LogicalStage::Filter(imported));
            }
        }
    }

    // 2. Append user stages in exact call order
    for st in &user_plan.stages {
        match st {
            LogicalStage::Filter(e) => {
                ordered_stages.push(LogicalStage::Filter(arena.import_expr(&user_plan.arena, *e)));
            }
            LogicalStage::Sort(keys) => {
                let mapped = keys
                    .iter()
                    .map(|k| SortSpec {
                        expr: arena.import_expr(&user_plan.arena, k.expr),
                        dir: k.dir,
                    })
                    .collect();
                ordered_stages.push(LogicalStage::Sort(mapped));
            }
            LogicalStage::Skip(n) => ordered_stages.push(LogicalStage::Skip(*n)),
            LogicalStage::Take(n) => ordered_stages.push(LogicalStage::Take(*n)),
        }
    }

    let mapped_demand = match demand {
        TerminalDemand::Rows(ProjectionShape::AllEntityColumns) => {
            if user_plan.projections.is_empty() {
                TerminalDemand::Rows(ProjectionShape::AllEntityColumns)
            } else {
                let p = user_plan.projections.iter().map(|&e| arena.import_expr(&user_plan.arena, e)).collect();
                TerminalDemand::Rows(ProjectionShape::Exprs(p))
            }
        }
        TerminalDemand::First(ProjectionShape::AllEntityColumns) => {
            if user_plan.projections.is_empty() {
                TerminalDemand::First(ProjectionShape::AllEntityColumns)
            } else {
                let p = user_plan.projections.iter().map(|&e| arena.import_expr(&user_plan.arena, e)).collect();
                TerminalDemand::First(ProjectionShape::Exprs(p))
            }
        }
        other => other,
    };

    // If `First`, append a monotonic `Take(1)` stage at the very end of the pipeline
    if matches!(mapped_demand, TerminalDemand::First(_)) {
        ordered_stages.push(LogicalStage::Take(1));
    }

    // 3. Stage fusion into `Vec<QueryBlock>`
    let mut blocks: Vec<QueryBlock> = Vec::new();
    let mut cur = BlockBuilder::default();

    for stage in ordered_stages {
        match stage {
            LogicalStage::Filter(f) => {
                // Barrier 1: a filter cannot be pushed ahead of an active `Skip` or `Take`.
                // Barrier 2: if `cur.sorts` has a fallible sort key, sorting before filtering could error
                //            on rows the filter would have eliminated, so it does not commute past a fallible sort.
                let sort_is_fallible = cur.sorts.iter().any(|s| arena.is_fallible(s.expr));
                if cur.has_window() || sort_is_fallible {
                    blocks.push(cur.build());
                    cur = BlockBuilder::default();
                }
                cur.filter = Some(match cur.filter {
                    Some(prev) => arena.mk_and(prev, f),
                    None => f,
                });
            }
            LogicalStage::Sort(new_keys) => {
                if new_keys.is_empty() {
                    continue;
                }
                // Barrier: sorting after `Take` or `Skip` sorts the truncated window, not the whole table.
                if cur.has_window() {
                    blocks.push(cur.build());
                    cur = BlockBuilder::default();
                }
                // Order law (stable stream precedence): `.order_by(A).order_by(B)` is a stable sort by B of
                // a sequence already ordered by A, so B is the primary key and A breaks its ties.
                // Inside one block that is `ORDER BY B.., A..`.
                let mut merged = new_keys;
                merged.extend(cur.sorts.drain(..));
                cur.sorts = normalize_sort_keys(&arena, merged, unique_key);
            }
            LogicalStage::Skip(n) => {
                if n == 0 {
                    continue;
                }
                match cur.take {
                    None => {
                        cur.skip = cur.skip.saturating_add(n);
                    }
                    Some(rem) => {
                        // `Take(rem)` followed by `Skip(n)`:
                        // From `[skip .. skip + rem)`, skipping `n` leaves `[skip + n .. skip + rem)`
                        // of length `rem.saturating_sub(n)`.
                        let new_rem = rem.saturating_sub(n);
                        if new_rem == 0 {
                            cur.take = Some(0);
                        } else {
                            cur.skip = cur.skip.saturating_add(n);
                            cur.take = Some(new_rem);
                        }
                    }
                }
            }
            LogicalStage::Take(n) => {
                cur.take = Some(cur.take.map_or(n, |rem| rem.min(n)));
            }
        }
    }

    if !cur.is_noop() || blocks.is_empty() {
        blocks.push(cur.build());
    }

    // Make inherited order explicit. Under the stable-precedence
    // law every block's row order is "own keys, then the order the rows arrived in". SQL guarantees
    // neither a stable sort nor the row order of a derived table, so each block that windows (or is
    // last) carries its full effective ordering: own keys first, then the keys inherited from the
    // inner blocks. `Sort(A) -> Take(k) -> Sort(B)` becomes inner `ORDER BY A LIMIT k`, outer
    // `ORDER BY B, A`.
    let mut inherited: Vec<SortSpec> = Vec::new();
    let last = blocks.len() - 1;
    for (i, b) in blocks.iter_mut().enumerate() {
        let mut effective: Vec<SortSpec> = match &b.ordering {
            PhysicalOrdering::By(keys) => keys.clone(),
            PhysicalOrdering::Unordered => Vec::new(),
        };
        effective.extend(inherited.iter().copied());
        let effective = normalize_sort_keys(&arena, effective, unique_key);
        if !effective.is_empty() && (b.window != PhysicalWindow::Unbounded || i == last) {
            b.ordering = PhysicalOrdering::By(effective.clone());
        }
        inherited = effective;
    }

    let param_kinds = arena.params.iter().map(|s| s.kind()).collect();
    let params = arena.params;
    let template = PhysicalTemplate {
        schema: T::schema(),
        nodes: arena.nodes,
        param_kinds,
        blocks,
        demand: mapped_demand,
    };
    (template, params)
}

// ============================================================================
// Expression evaluator, oracle A (`eval_unfused`) and oracle B (`eval_fused`)
// ============================================================================

pub fn eval_expr<R: Queryable>(nodes: &[TypedNode], params: &[Scalar], id: ExprId, row: &R) -> Result<Scalar, EvalError> {
    Ok(match &nodes[id.0 as usize].op {
        ExprNode::ConstBool(b) => Scalar::Bool(*b),
        ExprNode::Field(fid) => row.field_scalar(*fid).finite()?,
        ExprNode::Param(pid) => params[pid.0 as usize].clone().finite()?,
        ExprNode::Not(x) => match eval_expr(nodes, params, *x, row)? {
            Scalar::Bool(b) => Scalar::Bool(!b),
            _ => unreachable!(),
        },
        ExprNode::And(items) => {
            for &c in items {
                if eval_expr(nodes, params, c, row)? == Scalar::Bool(false) {
                    return Ok(Scalar::Bool(false));
                }
            }
            Scalar::Bool(true)
        }
        ExprNode::Or(items) => {
            for &c in items {
                if eval_expr(nodes, params, c, row)? == Scalar::Bool(true) {
                    return Ok(Scalar::Bool(true));
                }
            }
            Scalar::Bool(false)
        }
        ExprNode::Cmp(op, l, r) => {
            let lv = eval_expr(nodes, params, *l, row)?;
            let rv = eval_expr(nodes, params, *r, row)?;
            if lv == Scalar::Null || rv == Scalar::Null {
                return Ok(Scalar::Bool(false));
            }
            let ord = cmp_non_null(&lv, &rv);
            let res = match op {
                CmpOp::Eq => lv == rv,
                CmpOp::Ne => lv != rv,
                CmpOp::Lt => ord == Some(Ordering::Less),
                CmpOp::Le => matches!(ord, Some(Ordering::Less | Ordering::Equal)),
                CmpOp::Gt => ord == Some(Ordering::Greater),
                CmpOp::Ge => matches!(ord, Some(Ordering::Greater | Ordering::Equal)),
            };
            Scalar::Bool(res)
        }
        ExprNode::Arith(op, l, r) => {
            let lv = eval_expr(nodes, params, *l, row)?;
            let rv = eval_expr(nodes, params, *r, row)?;
            match (lv, rv) {
                (Scalar::Null, _) | (_, Scalar::Null) => Scalar::Null,
                (Scalar::I64(a), Scalar::I64(b)) => {
                    let v = match op {
                        ArithOp::Add => a.checked_add(b).ok_or(EvalError::ArithmeticOverflow)?,
                        ArithOp::Sub => a.checked_sub(b).ok_or(EvalError::ArithmeticOverflow)?,
                        ArithOp::Mul => a.checked_mul(b).ok_or(EvalError::ArithmeticOverflow)?,
                        ArithOp::Div => {
                            if b == 0 {
                                return Err(EvalError::DivisionByZero);
                            }
                            a.checked_div(b).ok_or(EvalError::ArithmeticOverflow)?
                        }
                    };
                    Scalar::I64(v)
                }
                _ => unreachable!(),
            }
        }
        ExprNode::IsNull(x) => Scalar::Bool(eval_expr(nodes, params, *x, row)? == Scalar::Null),
        ExprNode::IsNotNull(x) => Scalar::Bool(eval_expr(nodes, params, *x, row)? != Scalar::Null),
        ExprNode::EqNullable(l, r) => {
            Scalar::Bool(eval_expr(nodes, params, *l, row)? == eval_expr(nodes, params, *r, row)?)
        }
        ExprNode::NeNullable(l, r) => {
            Scalar::Bool(eval_expr(nodes, params, *l, row)? != eval_expr(nodes, params, *r, row)?)
        }
        ExprNode::Coalesce(l, r) => {
            let v = eval_expr(nodes, params, *l, row)?;
            if v == Scalar::Null { eval_expr(nodes, params, *r, row)? } else { v }
        }
        ExprNode::Trim(x) => match eval_expr(nodes, params, *x, row)? {
            Scalar::Str(s) => Scalar::Str(s.trim_matches(' ').to_owned()), // SQL TRIM(x) trims ASCII space ' '
            Scalar::Null => Scalar::Null,
            _ => unreachable!(),
        },
        ExprNode::ByteLen(x) => match eval_expr(nodes, params, *x, row)? {
            Scalar::Str(s) => Scalar::U64(s.len() as u64), // Rust UTF-8 byte length
            Scalar::Null => Scalar::Null,
            _ => unreachable!(),
        },
        ExprNode::CharCount(x) => match eval_expr(nodes, params, *x, row)? {
            Scalar::Str(s) => Scalar::U64(s.chars().count() as u64), // Unicode scalar count (including '\0')
            Scalar::Null => Scalar::Null,
            _ => unreachable!(),
        },
        ExprNode::StartsWith(t, pid) => match (eval_expr(nodes, params, *t, row)?, &params[pid.0 as usize]) {
            (Scalar::Str(s), Scalar::Str(prefix)) => Scalar::Bool(s.starts_with(prefix)),
            _ => Scalar::Bool(false),
        },
        ExprNode::InSet(fid, pid) => {
            let actual = row.field_scalar(*fid);
            let Scalar::List(items) = &params[pid.0 as usize] else { unreachable!() };
            Scalar::Bool(items.contains(&actual))
        }
        ExprNode::CaseWhen { arms, else_expr } => {
            for &(c, v) in arms {
                if eval_expr(nodes, params, c, row)? == Scalar::Bool(true) {
                    return eval_expr(nodes, params, v, row);
                }
            }
            eval_expr(nodes, params, *else_expr, row)?
        }
    })
}

fn cmp_non_null(a: &Scalar, b: &Scalar) -> Option<Ordering> {
    match (a, b) {
        (Scalar::I64(x), Scalar::I64(y)) => x.partial_cmp(y),
        (Scalar::U64(x), Scalar::U64(y)) => x.partial_cmp(y),
        (Scalar::Str(x), Scalar::Str(y)) => x.partial_cmp(y),
        (Scalar::Bool(x), Scalar::Bool(y)) => x.partial_cmp(y),
        (Scalar::Sym(x), Scalar::Sym(y)) => x.ord.partial_cmp(&y.ord), // declaration order, as Rust `Ord`
        (Scalar::Bytes(x), Scalar::Bytes(y)) => x.partial_cmp(y), // byte-wise; a prefix sorts first
        (Scalar::F64(x), Scalar::F64(y)) => x.partial_cmp(y),
        (Scalar::Timestamp(x), Scalar::Timestamp(y)) => x.partial_cmp(y),
        (Scalar::Date(x), Scalar::Date(y)) => x.partial_cmp(y),
        (Scalar::Uuid(x), Scalar::Uuid(y)) => x.partial_cmp(y),
        _ => None,
    }
}

fn cmp_for_sort(a: &Scalar, b: &Scalar) -> Ordering {
    match (a, b) {
        (Scalar::Null, Scalar::Null) => Ordering::Equal,
        (Scalar::Null, _) => Ordering::Less, // `NULLS FIRST` in Asc, `NULLS LAST` in Desc (reversed)
        (_, Scalar::Null) => Ordering::Greater,
        _ => cmp_non_null(a, b).unwrap_or(Ordering::Equal),
    }
}

fn sort_rows_by_keys<R: Queryable, I: std::borrow::Borrow<R>>(
    rows: &mut Vec<I>,
    nodes: &[TypedNode],
    params: &[Scalar],
    keys: &[SortSpec],
) -> Result<(), EvalError> {
    if keys.is_empty() {
        return Ok(());
    }
    let mut keyed: Vec<(Vec<Scalar>, I)> = Vec::with_capacity(rows.len());
    for r in rows.drain(..) {
        let mut vals = Vec::with_capacity(keys.len());
        for k in keys {
            vals.push(eval_expr(nodes, params, k.expr, r.borrow())?);
        }
        keyed.push((vals, r));
    }
    keyed.sort_by(|(va, _), (vb, _)| {
        for (i, k) in keys.iter().enumerate() {
            let ord = cmp_for_sort(&va[i], &vb[i]);
            if ord != Ordering::Equal {
                return match k.dir {
                    SortDir::Asc => ord,
                    SortDir::Desc => ord.reverse(),
                };
            }
        }
        Ordering::Equal
    });
    *rows = keyed.into_iter().map(|(_, r)| r).collect();
    Ok(())
}

/// The reference meaning of a plan: each `LogicalStage` applied in sequence, with no fusion.
/// Clones every surviving row; see `eval_unfused_items` for the form that does not.
pub fn eval_unfused_rows<T: Queryable>(
    mandatory_scope: Option<&Plan<T>>,
    plan: &Plan<T>,
    dataset: &[T],
) -> Result<Vec<T>, EvalError> {
    let kept = eval_unfused_items(mandatory_scope, plan, dataset.iter().collect::<Vec<&T>>())?;
    Ok(kept.into_iter().map(T::duplicate).collect())
}

/// `eval_unfused_rows` over items that are, or borrow, the entity: `&T` for a borrowed collection,
/// `T` for an owned one. Items are filtered, reordered and windowed by move; none is cloned.
pub fn eval_unfused_items<T: Queryable, I: std::borrow::Borrow<T>>(
    mandatory_scope: Option<&Plan<T>>,
    plan: &Plan<T>,
    items: Vec<I>,
) -> Result<Vec<I>, EvalError> {
    let mut rows = items;
    let keep = |arena: &PlanArena, fid: ExprId, rows: Vec<I>| -> Result<Vec<I>, EvalError> {
        let mut next = Vec::with_capacity(rows.len());
        for r in rows {
            if eval_expr(&arena.nodes, &arena.params, fid, r.borrow())? == Scalar::Bool(true) {
                next.push(r);
            }
        }
        Ok(next)
    };

    if let Some(scope) = mandatory_scope {
        for st in &scope.stages {
            if let LogicalStage::Filter(fid) = st {
                rows = keep(&scope.arena, *fid, rows)?;
            }
        }
    }

    for stage in &plan.stages {
        match stage {
            LogicalStage::Filter(fid) => rows = keep(&plan.arena, *fid, rows)?,
            // Order law: a sort stage is one stable sort of the current sequence, nothing more.
            // No state is kept between stages, so `skip(0)` is an identity by construction.
            LogicalStage::Sort(keys) => {
                sort_rows_by_keys(&mut rows, &plan.arena.nodes, &plan.arena.params, keys)?;
            }
            LogicalStage::Skip(n) => {
                rows.drain(..(*n).min(rows.len()));
            }
            LogicalStage::Take(n) => rows.truncate(*n),
        }
    }

    Ok(rows)
}

/// Oracle B: evaluates the fused `PhysicalTemplate` + `&[Scalar]` block by block.
pub fn eval_fused_rows<T: Queryable>(
    template: &PhysicalTemplate,
    params: &[Scalar],
    dataset: &[T],
) -> Result<Vec<T>, EvalError> {
    let mut rows: Vec<T> = dataset.iter().map(T::duplicate).collect();

    for block in &template.blocks {
        if let Some(fid) = block.filter {
            let mut next = Vec::new();
            for r in rows {
                if eval_expr(&template.nodes, params, fid, &r)? == Scalar::Bool(true) {
                    next.push(r);
                }
            }
            rows = next;
        }

        if let PhysicalOrdering::By(keys) = &block.ordering {
            sort_rows_by_keys(&mut rows, &template.nodes, params, keys)?;
        }

        rows = match block.window {
            PhysicalWindow::Unbounded => rows,
            PhysicalWindow::Empty => Vec::new(),
            PhysicalWindow::Take(n) => rows.into_iter().take(n.get()).collect(),
            PhysicalWindow::Offset { skip, take: None } => rows.into_iter().skip(skip.get()).collect(),
            PhysicalWindow::Offset { skip, take: Some(t) } => {
                rows.into_iter().skip(skip.get()).take(t.get()).collect()
            }
        };
    }

    Ok(rows)
}

// ============================================================================
// Driver contract: template -> artifact, and the artifact cache
// ============================================================================

/// Compiles a value-free template into a provider artifact (SQL text, a document pipeline, ..).
pub trait PlanCompiler {
    type Artifact: Send + Sync + 'static;
    /// Pure structural compilation: the template holds no parameter value.
    fn compile(template: &PhysicalTemplate) -> Result<Self::Artifact, Unsupported>;
}

/// Compiled artifacts keyed on the template itself. The template is `Eq + Hash` and holds the
/// schema, expression nodes, parameter kinds, blocks and demand, and no parameter value, so a hit
/// is correct by construction and a cached artifact cannot retain a binding.
pub struct ArtifactCache<A>(std::sync::OnceLock<std::sync::Mutex<HashMap<PhysicalTemplate, std::sync::Arc<A>>>>);

impl<A> ArtifactCache<A> {
    pub const fn new() -> Self {
        Self(std::sync::OnceLock::new())
    }

    /// Returns the artifact and whether it was a cache hit.
    pub fn get_or_compile<C: PlanCompiler<Artifact = A>>(
        &self,
        tpl: &PhysicalTemplate,
    ) -> Result<(std::sync::Arc<A>, bool), Unsupported> {
        let cache = self.0.get_or_init(Default::default);
        if let Some(hit) = cache.lock().unwrap().get(tpl) {
            return Ok((hit.clone(), true));
        }
        let compiled = std::sync::Arc::new(C::compile(tpl)?);
        cache.lock().unwrap().insert(tpl.clone(), compiled.clone());
        Ok((compiled, false))
    }
}

impl<A> Default for ArtifactCache<A> {
    fn default() -> Self {
        Self::new()
    }
}
