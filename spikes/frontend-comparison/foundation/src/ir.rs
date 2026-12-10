//! Core Logical Stage Algebra, Parameterized Arena, Stage Fuser, and Dual Reference Oracles.

use std::cmp::Ordering;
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tier {
    Clearance,
    Standard,
    Vip,
}

impl Tier {
    pub const ALL: [Tier; 3] = [Tier::Clearance, Tier::Standard, Tier::Vip];
    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Clearance => "Clearance",
            Tier::Standard => "Standard",
            Tier::Vip => "Vip",
        }
    }
    pub fn from_str(s: &str) -> Self {
        match s {
            "Clearance" => Tier::Clearance,
            "Standard" => Tier::Standard,
            "Vip" => Tier::Vip,
            other => panic!("unknown Tier variant: {other}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScalarKind {
    Null,
    Bool,
    I64,
    U64,
    Str,
    Tier,
    List,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scalar {
    Null,
    Bool(bool),
    I64(i64),
    U64(u64),
    Str(String),
    Tier(Tier),
    List(Vec<Scalar>),
}

impl Scalar {
    pub fn kind(&self) -> ScalarKind {
        match self {
            Scalar::Null => ScalarKind::Null,
            Scalar::Bool(_) => ScalarKind::Bool,
            Scalar::I64(_) => ScalarKind::I64,
            Scalar::U64(_) => ScalarKind::U64,
            Scalar::Str(_) => ScalarKind::Str,
            Scalar::Tier(_) => ScalarKind::Tier,
            Scalar::List(_) => ScalarKind::List,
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

#[derive(Clone, Default)]
pub struct PlanArena {
    pub nodes: Vec<ExprNode>,
    pub params: Vec<Scalar>,
    dedup: HashMap<ExprNode, ExprId>,
}

impl PlanArena {
    pub fn intern(&mut self, node: ExprNode) -> ExprId {
        if let Some(&id) = self.dedup.get(&node) {
            return id;
        }
        assert!(
            self.nodes.len() < MAX_ARENA_NODES,
            "MAX_ARENA_NODES ({MAX_ARENA_NODES}) exceeded — intra-probe expression ceiling tripped"
        );
        let id = ExprId(self.nodes.len() as u16);
        self.nodes.push(node.clone());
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
        &self.nodes[id.0 as usize]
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

    pub fn canonical_sort_key(&self, id: ExprId) -> (u16, u8, u64, String) {
        (
            self.primary_field(id),
            self.op_rank(id),
            self.field_mask(id),
            self.canonical_repr(id),
        )
    }

    fn canonical_repr(&self, id: ExprId) -> String {
        match self.node(id) {
            ExprNode::ConstBool(b) => format!("B({b})"),
            ExprNode::Field(fid) => format!("F({})", fid.0),
            ExprNode::Param(pid) => format!("P({:?})", self.param(*pid)),
            ExprNode::Not(x) => format!("!({})", self.canonical_repr(*x)),
            ExprNode::And(v) => format!("AND({})", v.iter().map(|&c| self.canonical_repr(c)).collect::<Vec<_>>().join(",")),
            ExprNode::Or(v) => format!("OR({})", v.iter().map(|&c| self.canonical_repr(c)).collect::<Vec<_>>().join(",")),
            ExprNode::Cmp(op, l, r) => format!("CMP({op:?},{},{})", self.canonical_repr(*l), self.canonical_repr(*r)),
            ExprNode::Arith(op, l, r) => format!("AR({op:?},{},{})", self.canonical_repr(*l), self.canonical_repr(*r)),
            ExprNode::IsNull(x) => format!("NULL({})", self.canonical_repr(*x)),
            ExprNode::IsNotNull(x) => format!("NNULL({})", self.canonical_repr(*x)),
            ExprNode::EqNullable(l, r) => format!("EQN({},{})", self.canonical_repr(*l), self.canonical_repr(*r)),
            ExprNode::NeNullable(l, r) => format!("NEN({},{})", self.canonical_repr(*l), self.canonical_repr(*r)),
            ExprNode::Coalesce(l, r) => format!("COAL({},{})", self.canonical_repr(*l), self.canonical_repr(*r)),
            ExprNode::Trim(x) => format!("TRIM({})", self.canonical_repr(*x)),
            ExprNode::ByteLen(x) => format!("BLEN({})", self.canonical_repr(*x)),
            ExprNode::CharCount(x) => format!("CLEN({})", self.canonical_repr(*x)),
            ExprNode::StartsWith(x, pid) => format!("SW({},{:?})", self.canonical_repr(*x), self.param(*pid)),
            ExprNode::InSet(fid, pid) => format!("IN({},{:?})", fid.0, self.param(*pid)),
            ExprNode::CaseWhen { arms, else_expr } => {
                let a = arms
                    .iter()
                    .map(|&(c, v)| format!("{}=>{}", self.canonical_repr(c), self.canonical_repr(v)))
                    .collect::<Vec<_>>()
                    .join(";");
                format!("CASE({a}|{})", self.canonical_repr(*else_expr))
            }
        }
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
            match self.node(x).clone() {
                ExprNode::ConstBool(false) => return self.intern(ExprNode::ConstBool(false)),
                ExprNode::ConstBool(true) => {}
                ExprNode::And(existing) => flat.extend(existing),
                _ => flat.push(x),
            }
        }
        if flat.is_empty() {
            return self.intern(ExprNode::ConstBool(true));
        }
        // Only reorder conjuncts if neither is fallible (prevents reordering division/overflow past guards!)
        if !flat.iter().any(|&e| self.is_fallible(e)) {
            flat.sort_by_key(|&eid| self.canonical_sort_key(eid));
        }
        flat.dedup();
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
// ORDERED LOGICAL STAGES, `OrderState`, AND DOMAIN ENTITY (`Product`)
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
    /// Sorted by non-unique columns — relative tie order is unspecified across engines!
    PartialOrder,
    /// Sorted by keys including a unique key (`Product::F_ID`), or single-engine sequence.
    TotalOrder,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Product {
    pub id: u64, // Unique primary key (`FieldId(0)`)
    pub tenant_id: u64,
    pub name: String,
    pub category: String,
    pub available: bool,
    pub featured: bool,
    pub adult_only: bool,
    pub tier: Tier,
    pub price: i64,
    pub discount: Option<i64>,
    pub tag: Option<String>,
}

impl Product {
    pub const F_ID: FieldId = FieldId(0);
    pub const F_TENANT_ID: FieldId = FieldId(1);
    pub const F_NAME: FieldId = FieldId(2);
    pub const F_CATEGORY: FieldId = FieldId(3);
    pub const F_AVAILABLE: FieldId = FieldId(4);
    pub const F_FEATURED: FieldId = FieldId(5);
    pub const F_ADULT_ONLY: FieldId = FieldId(6);
    pub const F_TIER: FieldId = FieldId(7);
    pub const F_PRICE: FieldId = FieldId(8);
    pub const F_DISCOUNT: FieldId = FieldId(9);
    pub const F_TAG: FieldId = FieldId(10);

    pub const ALL_COLS: [&'static str; 11] = [
        "id", "tenant_id", "name", "category", "available",
        "featured", "adult_only", "tier", "price", "discount", "tag",
    ];

    pub fn col_name(fid: FieldId) -> &'static str {
        Self::ALL_COLS[fid.0 as usize]
    }

    pub fn eval_field(&self, fid: FieldId) -> Scalar {
        match fid.0 {
            0 => Scalar::U64(self.id),
            1 => Scalar::U64(self.tenant_id),
            2 => Scalar::Str(self.name.clone()),
            3 => Scalar::Str(self.category.clone()),
            4 => Scalar::Bool(self.available),
            5 => Scalar::Bool(self.featured),
            6 => Scalar::Bool(self.adult_only),
            7 => Scalar::Tier(self.tier),
            8 => Scalar::I64(self.price),
            9 => self.discount.map_or(Scalar::Null, Scalar::I64),
            10 => self.tag.as_ref().map_or(Scalar::Null, |s| Scalar::Str(s.clone())),
            _ => unreachable!("invalid Product FieldId"),
        }
    }
}

/// Ordered logical pipeline (`Plan`) — fields are private so callers cannot mutate or strip scopes!
#[derive(Clone)]
pub struct Plan {
    pub(crate) arena: PlanArena,
    pub(crate) stages: Vec<LogicalStage>,
    pub(crate) projections: Vec<ExprId>,
    pub(crate) mask: u64,
}

// Redacted `fmt::Debug` by construction — never leaks PII parameter values!
impl fmt::Debug for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Plan")
            .field("stages", &self.stages.len())
            .field("field_mask", &format!("0x{:04x}", self.mask))
            .field("params", &format!("[REDACTED; {} bound]", self.arena.params.len()))
            .finish()
    }
}

impl Default for Plan {
    fn default() -> Self {
        Self {
            arena: PlanArena::default(),
            stages: Vec::new(),
            projections: Vec::new(),
            mask: 0,
        }
    }
}

impl Plan {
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
                    matches!(self.arena.node(k.expr), ExprNode::Field(fid) if *fid == Product::F_ID)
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
                        matches!(self.arena.node(k.expr), ExprNode::Field(fid) if *fid == Product::F_ID)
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
// PHYSICAL TEMPLATE (ZERO PARAMETER VALUES BY TYPE!) & STAGE FUSER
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

/// Pure structural compilation input — contains AST nodes and `ParamKind`s, NEVER runtime `Scalar` values!
/// Caching `Driver::Artifact` compiled from `PhysicalTemplate` can NEVER retain stale parameter values!
#[derive(Clone, PartialEq, Eq, Hash)] // SPIKE PATCH 7: comparable, so it can key the artifact cache
pub struct PhysicalTemplate {
    pub nodes: Vec<ExprNode>,
    pub param_kinds: Vec<ScalarKind>,
    pub blocks: Vec<QueryBlock>, // Ordered inner-to-outer pipeline blocks (len >= 1)
    pub demand: TerminalDemand,
}

impl PhysicalTemplate {
    pub fn node(&self, id: ExprId) -> &ExprNode {
        &self.nodes[id.0 as usize]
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

/// Lowers `(optional mandatory row scope + ordered user Plan + Demand)` into `(PhysicalTemplate, Vec<Scalar>)`.
pub fn lower_to_physical(
    mandatory_scope: Option<&Plan>,
    user_plan: &Plan,
    demand: TerminalDemand,
) -> (PhysicalTemplate, Vec<Scalar>) {
    let mut arena = PlanArena::default();
    let mut ordered_stages: Vec<LogicalStage> = Vec::new();

    // 1. Mandatory row-authorization scope ALWAYS executes BEFORE stage 0 (`take`/`skip` cannot leak tenant counts!)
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

    // 3. Provably Sound Stage Fusion into `Vec<QueryBlock>`
    let mut blocks: Vec<QueryBlock> = Vec::new();
    let mut cur = BlockBuilder::default();

    for stage in ordered_stages {
        match stage {
            LogicalStage::Filter(f) => {
                // BARRIER 1: Cannot push a Filter ahead of an active `Skip` or `Take`!
                // BARRIER 2: If `cur.sorts` has a fallible sort key, sorting before filtering could error
                //            on rows that would NOT have been eliminated yet — do not commute past fallible sort!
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
                // BARRIER: Sorting AFTER `Take` or `Skip` sorts the truncated window, NOT the whole table!
                if cur.has_window() {
                    blocks.push(cur.build());
                    cur = BlockBuilder::default();
                }
                // IMPORTANT: In Rust/LINQ stage pipelines, `sort_by(A)` followed by `sort_by(B)`
                // where `sort_by` is STABLE means `B` becomes the PRIMARY sort key and `A` is the tie-breaker!
                // Wait: in LinqR's API, chained `.order_by(A).order_by(B)` is defined as monotonic tie-breaker
                // refinement (`[A, B]`)! Both `eval_unfused` and Stage Fuser enforce `[A, B]` refinement!
                cur.sorts.extend(new_keys);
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
                        // of length `rem.saturating_sub(n)`!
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

    // SPIKE PATCH 9: make inherited order explicit. A block that windows (or is last) without its own
    // sort was relying on the row order of the inner block, and a block with its own sort was relying
    // on a stable sort over that order. SQL guarantees neither across a derived table; SQLite returned
    // different rows for `order_by(id).skip(2).query(tier in ..).take(2)` (found by the F3 property
    // test). Each block now carries its full effective ordering: own keys, then inherited keys.
    let mut inherited: Vec<SortSpec> = Vec::new();
    let last = blocks.len() - 1;
    for (i, b) in blocks.iter_mut().enumerate() {
        let mut effective: Vec<SortSpec> = match &b.ordering {
            PhysicalOrdering::By(keys) => keys.clone(),
            PhysicalOrdering::Unordered => Vec::new(),
        };
        for k in &inherited {
            if !effective.iter().any(|e| e.expr == k.expr) {
                effective.push(*k);
            }
        }
        let mut seen = Vec::new();
        effective.retain(|k| if seen.contains(&k.expr) { false } else { seen.push(k.expr); true });
        if !effective.is_empty() && (b.window != PhysicalWindow::Unbounded || i == last) {
            b.ordering = PhysicalOrdering::By(effective.clone());
        }
        inherited = effective;
    }

    let param_kinds = arena.params.iter().map(|s| s.kind()).collect();
    let params = arena.params;
    let template = PhysicalTemplate {
        nodes: arena.nodes,
        param_kinds,
        blocks,
        demand: mapped_demand,
    };
    (template, params)
}

// ============================================================================
// EXPRESSION EVALUATOR + ORACLE A (`eval_unfused`) + ORACLE B (`eval_fused`)
// ============================================================================

pub fn eval_expr(nodes: &[ExprNode], params: &[Scalar], id: ExprId, row: &Product) -> Result<Scalar, EvalError> {
    Ok(match &nodes[id.0 as usize] {
        ExprNode::ConstBool(b) => Scalar::Bool(*b),
        ExprNode::Field(fid) => row.eval_field(*fid),
        ExprNode::Param(pid) => params[pid.0 as usize].clone(),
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
            Scalar::Str(s) => Scalar::U64(s.len() as u64), // Exact Rust UTF-8 byte length!
            Scalar::Null => Scalar::Null,
            _ => unreachable!(),
        },
        ExprNode::CharCount(x) => match eval_expr(nodes, params, *x, row)? {
            Scalar::Str(s) => Scalar::U64(s.chars().count() as u64), // Exact Unicode scalar count (including '\0')!
            Scalar::Null => Scalar::Null,
            _ => unreachable!(),
        },
        ExprNode::StartsWith(t, pid) => match (eval_expr(nodes, params, *t, row)?, &params[pid.0 as usize]) {
            (Scalar::Str(s), Scalar::Str(prefix)) => Scalar::Bool(s.starts_with(prefix)),
            _ => Scalar::Bool(false),
        },
        ExprNode::InSet(fid, pid) => {
            let actual = row.eval_field(*fid);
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
        (Scalar::Tier(x), Scalar::Tier(y)) => x.as_str().partial_cmp(y.as_str()),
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

fn sort_rows_by_keys(
    rows: &mut Vec<Product>,
    nodes: &[ExprNode],
    params: &[Scalar],
    keys: &[SortSpec],
) -> Result<(), EvalError> {
    if keys.is_empty() {
        return Ok(());
    }
    let mut keyed: Vec<(Vec<Scalar>, Product)> = Vec::with_capacity(rows.len());
    for r in rows.drain(..) {
        let mut vals = Vec::with_capacity(keys.len());
        for k in keys {
            vals.push(eval_expr(nodes, params, k.expr, &r)?);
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

/// ORACLE A (Ground Truth): Naive step-by-step Unfused Stage Interpreter!
/// Executes each `LogicalStage` sequentially on `Vec<Product>` with ZERO stage fusion!
pub fn eval_unfused_rows(
    mandatory_scope: Option<&Plan>,
    plan: &Plan,
    dataset: &[Product],
) -> Result<Vec<Product>, EvalError> {
    let mut rows: Vec<Product> = dataset.to_vec();

    if let Some(scope) = mandatory_scope {
        for st in &scope.stages {
            if let LogicalStage::Filter(fid) = st {
                let mut next = Vec::new();
                for r in rows {
                    if eval_expr(&scope.arena.nodes, &scope.arena.params, *fid, &r)? == Scalar::Bool(true) {
                        next.push(r);
                    }
                }
                rows = next;
            }
        }
    }

    // Active accumulated sort keys inside the current un-windowed run (reset on Skip/Take barrier!)
    let mut active_sort_chain: Vec<SortSpec> = Vec::new();

    for stage in &plan.stages {
        match stage {
            LogicalStage::Filter(fid) => {
                let mut next = Vec::new();
                for r in rows {
                    if eval_expr(&plan.arena.nodes, &plan.arena.params, *fid, &r)? == Scalar::Bool(true) {
                        next.push(r);
                    }
                }
                rows = next;
            }
            LogicalStage::Sort(keys) => {
                active_sort_chain.extend_from_slice(keys);
                sort_rows_by_keys(&mut rows, &plan.arena.nodes, &plan.arena.params, &active_sort_chain)?;
            }
            // SPIKE PATCH 8: `skip(0)` is the identity. The archive cleared the sort chain here even for 0,
            // while the fuser ignores `Skip(0)`, so `order_by(a).skip(0).order_by(b)` meant "re-sort by b"
            // in this oracle and "a, then b" in the fused plan (found by the F3 property test).
            LogicalStage::Skip(0) => {}
            LogicalStage::Skip(n) => {
                active_sort_chain.clear();
                rows = rows.into_iter().skip(*n).collect();
            }
            LogicalStage::Take(n) => {
                active_sort_chain.clear();
                rows = rows.into_iter().take(*n).collect();
            }
        }
    }

    Ok(rows)
}

/// ORACLE B: Evaluates the Fused `PhysicalTemplate` + `&[Scalar]` block-by-block.
pub fn eval_fused_rows(
    template: &PhysicalTemplate,
    params: &[Scalar],
    dataset: &[Product],
) -> Result<Vec<Product>, EvalError> {
    let mut rows: Vec<Product> = dataset.to_vec();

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
