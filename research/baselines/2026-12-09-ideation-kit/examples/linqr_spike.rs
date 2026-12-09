//! LinqR Baseline Feasibility Prototype (`examples/linqr_spike.rs`)
//!
//! Zero external dependencies — compiles on stable Rust (Edition 2021 / 2024):
//!   rustc --edition 2021 examples/linqr_spike.rs -o linqr_spike && ./linqr_spike
//!
//! Demonstrates:
//!   1. Unadorned closure capture via Concolic Multi-Valued Decision Diagrams (MDD)
//!      (`!`, `&&`, `||`, `>=`, `==`, arithmetic, and `matches!()` -> `IN (...)`).
//!   2. `.query()`, `.or()`, `.unless()`, polymorphic `.when(Option<V> | bool, ...)`,
//!      and composite optional-direction `.order_by(|p| (p.category, (p.price, Desc)))`.
//!   3. 2-byte `Copy` `Val<T>` handles supporting native Rust `match` inside `.select()`
//!      (compiling to SQL `CASE WHEN ... THEN ... ELSE ... END`) + direct `HashMap` hydration.
//!   4. Single-pass multi-metric `.aggregate(|p| (p.count(), (p.price - p.discount).sum(), p.price.max()))`.
//!   5. `O(1)` `.mentions(Product::field(|p| ...))` inspection & bottom-up `.rewrite()` AST transforms.
//!   6. Set-oriented `.update(|p| ...)` via `ProductPatchProxy` (compile-time readonly key safety).
//!   7. Destination-directed materialization (`Vec`, `Option`, `usize`, `bool`, `HashMap`)
//!      across both async `IntoFuture` (`.await?`) and sync RFC 2451 `From` (`.into()`).

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;
use std::future::{Future, IntoFuture};
use std::hash::Hash;
use std::marker::PhantomData;
use std::ops::{Add, Div, Mul, Sub};
use std::pin::Pin;
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

// ============================================================================
// 1. FLAT ARENA PLAN IR & SCALARS
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExprId(pub u16);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FieldId(pub u16);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SortDir {
    Asc,
    Desc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Scalar {
    Bool(bool),
    I64(i64),
    U64(u64),
    Str(String),
    Tier(Tier),
}

impl fmt::Display for Scalar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Scalar::Bool(b) => write!(f, "{b}"),
            Scalar::I64(n) => write!(f, "{n}"),
            Scalar::U64(n) => write!(f, "{n}"),
            Scalar::Str(s) => write!(f, "'{s}'"),
            Scalar::Tier(t) => write!(f, "'{}'", t.as_str()),
        }
    }
}

pub trait IntoScalar {
    fn into_scalar(self) -> Scalar;
}
impl IntoScalar for i64 {
    fn into_scalar(self) -> Scalar { Scalar::I64(self) }
}
impl IntoScalar for u64 {
    fn into_scalar(self) -> Scalar { Scalar::U64(self) }
}
impl IntoScalar for bool {
    fn into_scalar(self) -> Scalar { Scalar::Bool(self) }
}
impl IntoScalar for Tier {
    fn into_scalar(self) -> Scalar { Scalar::Tier(self) }
}
impl IntoScalar for &str {
    fn into_scalar(self) -> Scalar { Scalar::Str(self.to_owned()) }
}
impl IntoScalar for String {
    fn into_scalar(self) -> Scalar { Scalar::Str(self) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CmpOp { Eq, Ne, Lt, Le, Gt, Ge }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ArithOp { Add, Sub, Mul, Div }

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ExprNode {
    ConstBool(bool),
    Field(FieldId),
    Lit(Scalar),
    Not(ExprId),
    And(Vec<ExprId>),
    Or(Vec<ExprId>),
    Cmp(CmpOp, ExprId, ExprId),
    Arith(ArithOp, ExprId, ExprId),
    StartsWith(ExprId, String),
    InSet(FieldId, Vec<Scalar>),
    CaseWhen {
        arms: Vec<(ExprId, ExprId)>,
        else_expr: ExprId,
    },
}

#[derive(Clone, Debug, Default)]
pub struct PlanArena {
    pub nodes: Vec<ExprNode>,
    dedup: HashMap<ExprNode, ExprId>,
}

impl PlanArena {
    pub fn intern(&mut self, node: ExprNode) -> ExprId {
        if let Some(&id) = self.dedup.get(&node) {
            return id;
        }
        let id = ExprId(self.nodes.len() as u16);
        self.nodes.push(node.clone());
        self.dedup.insert(node, id);
        id
    }

    pub fn node(&self, id: ExprId) -> &ExprNode {
        &self.nodes[id.0 as usize]
    }

    pub fn field_mask(&self, root: ExprId) -> u64 {
        let mut mask = 0u64;
        self.collect_mask(root, &mut mask);
        mask
    }

    fn collect_mask(&self, id: ExprId, mask: &mut u64) {
        match self.node(id) {
            ExprNode::Field(fid) | ExprNode::InSet(fid, _) => *mask |= 1u64 << fid.0,
            ExprNode::Not(inner) | ExprNode::StartsWith(inner, _) => self.collect_mask(*inner, mask),
            ExprNode::And(list) | ExprNode::Or(list) => {
                for &c in list { self.collect_mask(c, mask); }
            }
            ExprNode::Cmp(_, l, r) | ExprNode::Arith(_, l, r) => {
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
            ExprNode::ConstBool(_) | ExprNode::Lit(_) => {}
        }
    }

    pub fn rewrite_bottom_up<F>(&mut self, root: ExprId, f: &mut F) -> ExprId
    where
        F: FnMut(&mut PlanArena, ExprNode) -> ExprNode,
    {
        let current = self.node(root).clone();
        let rebuilt = match current {
            ExprNode::Not(x) => ExprNode::Not(self.rewrite_bottom_up(x, f)),
            ExprNode::And(list) => {
                let mapped = list.into_iter().map(|c| self.rewrite_bottom_up(c, f)).collect();
                ExprNode::And(mapped)
            }
            ExprNode::Or(list) => {
                let mapped = list.into_iter().map(|c| self.rewrite_bottom_up(c, f)).collect();
                ExprNode::Or(mapped)
            }
            ExprNode::Cmp(op, l, r) => {
                let nl = self.rewrite_bottom_up(l, f);
                let nr = self.rewrite_bottom_up(r, f);
                ExprNode::Cmp(op, nl, nr)
            }
            ExprNode::Arith(op, l, r) => {
                let nl = self.rewrite_bottom_up(l, f);
                let nr = self.rewrite_bottom_up(r, f);
                ExprNode::Arith(op, nl, nr)
            }
            ExprNode::StartsWith(t, s) => ExprNode::StartsWith(self.rewrite_bottom_up(t, f), s),
            ExprNode::CaseWhen { arms, else_expr } => {
                let mapped_arms = arms
                    .into_iter()
                    .map(|(c, v)| (self.rewrite_bottom_up(c, f), self.rewrite_bottom_up(v, f)))
                    .collect();
                let mapped_else = self.rewrite_bottom_up(else_expr, f);
                ExprNode::CaseWhen { arms: mapped_arms, else_expr: mapped_else }
            }
            leaf => leaf,
        };
        let transformed = f(self, rebuilt);
        self.intern(transformed)
    }

    pub fn format_sql(&self, id: ExprId, field_name: fn(FieldId) -> &'static str) -> String {
        match self.node(id) {
            ExprNode::ConstBool(b) => b.to_string().to_uppercase(),
            ExprNode::Field(fid) => field_name(*fid).to_string(),
            ExprNode::Lit(s) => s.to_string(),
            ExprNode::Not(x) => match self.node(*x) {
                ExprNode::Field(fid) => format!("NOT {}", field_name(*fid)),
                _ => format!("NOT ({})", self.format_sql(*x, field_name)),
            },
            ExprNode::And(items) => items
                .iter()
                .map(|&c| {
                    let s = self.format_sql(c, field_name);
                    if matches!(self.node(c), ExprNode::Or(_)) { format!("({s})") } else { s }
                })
                .collect::<Vec<_>>()
                .join(" AND "),
            ExprNode::Or(items) => items
                .iter()
                .map(|&c| self.format_sql(c, field_name))
                .collect::<Vec<_>>()
                .join(" OR "),
            ExprNode::Cmp(op, l, r) => {
                let sym = match op {
                    CmpOp::Eq => "=", CmpOp::Ne => "!=",
                    CmpOp::Lt => "<", CmpOp::Le => "<=",
                    CmpOp::Gt => ">", CmpOp::Ge => ">=",
                };
                format!("{} {} {}", self.format_sql(*l, field_name), sym, self.format_sql(*r, field_name))
            }
            ExprNode::Arith(op, l, r) => {
                let sym = match op {
                    ArithOp::Add => "+", ArithOp::Sub => "-",
                    ArithOp::Mul => "*", ArithOp::Div => "/",
                };
                format!("({} {} {})", self.format_sql(*l, field_name), sym, self.format_sql(*r, field_name))
            }
            ExprNode::StartsWith(t, prefix) => {
                format!("{} LIKE '{}%'", self.format_sql(*t, field_name), prefix)
            }
            ExprNode::InSet(fid, vals) => {
                let list = vals.iter().map(|v| v.to_string()).collect::<Vec<_>>().join(", ");
                format!("{} IN ({})", field_name(*fid), list)
            }
            ExprNode::CaseWhen { arms, else_expr } => {
                let mut out = String::from("CASE");
                for &(cond, val) in arms {
                    out.push_str(&format!(
                        " WHEN {} THEN {}",
                        self.format_sql(cond, field_name),
                        self.format_sql(val, field_name)
                    ));
                }
                out.push_str(&format!(" ELSE {} END", self.format_sql(*else_expr, field_name)));
                out
            }
        }
    }
}

// ============================================================================
// 2. 2-BYTE `Copy` `Val<T>` HANDLE & CONCOLIC THREAD-LOCAL DRIVER
// ============================================================================

pub struct Val<T> {
    pub id: ExprId,
    _ty: PhantomData<fn() -> T>,
}

// Manual Copy + Clone so `Val<String>` is `Copy` even when `T` is not `Copy`
impl<T> Copy for Val<T> {}
impl<T> Clone for Val<T> {
    fn clone(&self) -> Self { *self }
}
impl<T> Val<T> {
    pub fn new(id: ExprId) -> Self {
        Self { id, _ty: PhantomData }
    }
}

#[derive(Default)]
struct DriverState {
    arena: PlanArena,
    choices: Vec<bool>,
    cursor: usize,
    recorded_atoms: Vec<ExprId>,
}

thread_local! {
    static DRIVER: RefCell<DriverState> = RefCell::new(DriverState::default());
}

fn driver_intern(node: ExprNode) -> ExprId {
    DRIVER.with(|d| d.borrow_mut().arena.intern(node))
}

fn driver_decide(atom: ExprId) -> bool {
    DRIVER.with(|d| {
        let mut st = d.borrow_mut();
        let idx = st.cursor;
        st.cursor += 1;
        st.recorded_atoms.push(atom);
        if idx < st.choices.len() {
            st.choices[idx]
        } else {
            false
        }
    })
}

impl Add<Val<i64>> for Val<i64> {
    type Output = Val<i64>;
    fn add(self, rhs: Val<i64>) -> Val<i64> {
        Val::new(driver_intern(ExprNode::Arith(ArithOp::Add, self.id, rhs.id)))
    }
}
impl Add<i64> for Val<i64> {
    type Output = Val<i64>;
    fn add(self, rhs: i64) -> Val<i64> {
        let r = driver_intern(ExprNode::Lit(Scalar::I64(rhs)));
        Val::new(driver_intern(ExprNode::Arith(ArithOp::Add, self.id, r)))
    }
}
impl Sub<Val<i64>> for Val<i64> {
    type Output = Val<i64>;
    fn sub(self, rhs: Val<i64>) -> Val<i64> {
        Val::new(driver_intern(ExprNode::Arith(ArithOp::Sub, self.id, rhs.id)))
    }
}
impl Sub<i64> for Val<i64> {
    type Output = Val<i64>;
    fn sub(self, rhs: i64) -> Val<i64> {
        let r = driver_intern(ExprNode::Lit(Scalar::I64(rhs)));
        Val::new(driver_intern(ExprNode::Arith(ArithOp::Sub, self.id, r)))
    }
}
impl Mul<i64> for Val<i64> {
    type Output = Val<i64>;
    fn mul(self, rhs: i64) -> Val<i64> {
        let r = driver_intern(ExprNode::Lit(Scalar::I64(rhs)));
        Val::new(driver_intern(ExprNode::Arith(ArithOp::Mul, self.id, r)))
    }
}
impl Div<i64> for Val<i64> {
    type Output = Val<i64>;
    fn div(self, rhs: i64) -> Val<i64> {
        let r = driver_intern(ExprNode::Lit(Scalar::I64(rhs)));
        Val::new(driver_intern(ExprNode::Arith(ArithOp::Div, self.id, r)))
    }
}

impl<T: IntoScalar + Clone> Val<T> {
    fn cmp_scalar(self, op: CmpOp, other: &T) -> bool {
        let rhs = driver_intern(ExprNode::Lit(other.clone().into_scalar()));
        let atom = driver_intern(ExprNode::Cmp(op, self.id, rhs));
        driver_decide(atom)
    }
}

impl<T: IntoScalar + Clone> PartialEq<T> for Val<T> {
    fn eq(&self, other: &T) -> bool { self.cmp_scalar(CmpOp::Eq, other) }
    fn ne(&self, other: &T) -> bool { self.cmp_scalar(CmpOp::Ne, other) }
}

impl<T: IntoScalar + Clone> PartialOrd<T> for Val<T> {
    fn partial_cmp(&self, other: &T) -> Option<Ordering> {
        if self.lt(other) { Some(Ordering::Less) }
        else if self.eq(other) { Some(Ordering::Equal) }
        else { Some(Ordering::Greater) }
    }
    fn lt(&self, other: &T) -> bool { self.cmp_scalar(CmpOp::Lt, other) }
    fn le(&self, other: &T) -> bool { self.cmp_scalar(CmpOp::Le, other) }
    fn gt(&self, other: &T) -> bool { self.cmp_scalar(CmpOp::Gt, other) }
    fn ge(&self, other: &T) -> bool { self.cmp_scalar(CmpOp::Ge, other) }
}

impl<T> PartialEq<Val<T>> for Val<T> {
    fn eq(&self, other: &Val<T>) -> bool {
        driver_decide(driver_intern(ExprNode::Cmp(CmpOp::Eq, self.id, other.id)))
    }
    fn ne(&self, other: &Val<T>) -> bool {
        driver_decide(driver_intern(ExprNode::Cmp(CmpOp::Ne, self.id, other.id)))
    }
}

impl<T> PartialOrd<Val<T>> for Val<T> {
    fn partial_cmp(&self, other: &Val<T>) -> Option<Ordering> {
        if self.lt(other) { Some(Ordering::Less) }
        else if self.eq(other) { Some(Ordering::Equal) }
        else { Some(Ordering::Greater) }
    }
    fn lt(&self, other: &Val<T>) -> bool {
        driver_decide(driver_intern(ExprNode::Cmp(CmpOp::Lt, self.id, other.id)))
    }
    fn le(&self, other: &Val<T>) -> bool {
        driver_decide(driver_intern(ExprNode::Cmp(CmpOp::Le, self.id, other.id)))
    }
    fn gt(&self, other: &Val<T>) -> bool {
        driver_decide(driver_intern(ExprNode::Cmp(CmpOp::Gt, self.id, other.id)))
    }
    fn ge(&self, other: &Val<T>) -> bool {
        driver_decide(driver_intern(ExprNode::Cmp(CmpOp::Ge, self.id, other.id)))
    }
}

impl PartialEq<&str> for Val<String> {
    fn eq(&self, other: &&str) -> bool {
        let rhs = driver_intern(ExprNode::Lit(Scalar::Str((*other).to_owned())));
        driver_decide(driver_intern(ExprNode::Cmp(CmpOp::Eq, self.id, rhs)))
    }
    fn ne(&self, other: &&str) -> bool {
        let rhs = driver_intern(ExprNode::Lit(Scalar::Str((*other).to_owned())));
        driver_decide(driver_intern(ExprNode::Cmp(CmpOp::Ne, self.id, rhs)))
    }
}

impl Val<String> {
    pub fn starts_with(self, prefix: &str) -> bool {
        driver_decide(driver_intern(ExprNode::StartsWith(self.id, prefix.to_owned())))
    }
}

// ============================================================================
// 3. UNIFIED MULTI-VALUED DECISION DIAGRAM (MDD) FOR `.query()` AND `.select()`
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct MddId(u32);

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
enum MddNode {
    BoolTerm(bool),
    ExprTerm(ExprId),
    Binary { cond: ExprId, low: MddId, high: MddId },
    EnumTier { field: FieldId, branches: [MddId; 3] },
}

struct MddTable {
    nodes: Vec<MddNode>,
    dedup: HashMap<MddNode, MddId>,
}

impl MddTable {
    fn new() -> Self {
        let mut t = Self { nodes: Vec::new(), dedup: HashMap::new() };
        t.intern(MddNode::BoolTerm(false)); // MddId(0)
        t.intern(MddNode::BoolTerm(true));  // MddId(1)
        t
    }

    fn false_id(&self) -> MddId { MddId(0) }
    fn true_id(&self) -> MddId { MddId(1) }

    fn intern(&mut self, node: MddNode) -> MddId {
        if let Some(&id) = self.dedup.get(&node) {
            return id;
        }
        let id = MddId(self.nodes.len() as u32);
        self.nodes.push(node.clone());
        self.dedup.insert(node, id);
        id
    }

    fn mk_binary(&mut self, cond: ExprId, low: MddId, high: MddId) -> MddId {
        if low == high { return low; }
        self.intern(MddNode::Binary { cond, low, high })
    }

    fn mk_tier(&mut self, field: FieldId, branches: [MddId; 3]) -> MddId {
        if branches[0] == branches[1] && branches[1] == branches[2] {
            return branches[0];
        }
        self.intern(MddNode::EnumTier { field, branches })
    }

    fn to_bool_expr(&self, id: MddId, arena: &mut PlanArena) -> ExprId {
        match &self.nodes[id.0 as usize] {
            MddNode::BoolTerm(b) => arena.intern(ExprNode::ConstBool(*b)),
            MddNode::ExprTerm(e) => *e,
            MddNode::Binary { cond, low, high } => {
                let f = self.false_id();
                let t = self.true_id();
                let not_cond = |a: &mut PlanArena| a.intern(ExprNode::Not(*cond));

                if *low == f && *high == t {
                    *cond
                } else if *low == t && *high == f {
                    not_cond(arena)
                } else if *low == f {
                    let h = self.to_bool_expr(*high, arena);
                    Self::mk_and(arena, *cond, h)
                } else if *high == f {
                    let nc = not_cond(arena);
                    let l = self.to_bool_expr(*low, arena);
                    Self::mk_and(arena, nc, l)
                } else if *low == t {
                    let nc = not_cond(arena);
                    let h = self.to_bool_expr(*high, arena);
                    Self::mk_or(arena, nc, h)
                } else if *high == t {
                    let l = self.to_bool_expr(*low, arena);
                    Self::mk_or(arena, *cond, l)
                } else {
                    let h = self.to_bool_expr(*high, arena);
                    let pos = Self::mk_and(arena, *cond, h);
                    let nc = not_cond(arena);
                    let l = self.to_bool_expr(*low, arena);
                    let neg = Self::mk_and(arena, nc, l);
                    Self::mk_or(arena, pos, neg)
                }
            }
            MddNode::EnumTier { field, branches } => {
                let mut groups: Vec<(MddId, Vec<Tier>)> = Vec::new();
                for (i, &child) in branches.iter().enumerate() {
                    if child == self.false_id() { continue; }
                    if let Some(g) = groups.iter_mut().find(|(c, _)| *c == child) {
                        g.1.push(Tier::ALL[i]);
                    } else {
                        groups.push((child, vec![Tier::ALL[i]]));
                    }
                }
                if groups.is_empty() {
                    return arena.intern(ExprNode::ConstBool(false));
                }
                let mut disjuncts = Vec::new();
                for (child, variants) in groups {
                    let tier_cond = if variants.len() == 1 {
                        let lhs = arena.intern(ExprNode::Field(*field));
                        let rhs = arena.intern(ExprNode::Lit(Scalar::Tier(variants[0])));
                        arena.intern(ExprNode::Cmp(CmpOp::Eq, lhs, rhs))
                    } else {
                        let scalars = variants.into_iter().map(Scalar::Tier).collect();
                        arena.intern(ExprNode::InSet(*field, scalars))
                    };
                    if child == self.true_id() {
                        disjuncts.push(tier_cond);
                    } else {
                        let sub = self.to_bool_expr(child, arena);
                        disjuncts.push(Self::mk_and(arena, tier_cond, sub));
                    }
                }
                if disjuncts.len() == 1 { disjuncts[0] } else { arena.intern(ExprNode::Or(disjuncts)) }
            }
        }
    }

    fn to_value_expr(&mut self, id: MddId, arena: &mut PlanArena) -> ExprId {
        if let MddNode::ExprTerm(e) = self.nodes[id.0 as usize] {
            return e;
        }
        let mut counts: Vec<(ExprId, usize)> = Vec::new();
        self.count_terminals(id, &mut counts);
        counts.sort_by(|a, b| b.1.cmp(&a.1));
        let else_expr = counts[0].0;

        let mut arms = Vec::new();
        for &(target_expr, _) in &counts[1..] {
            let cond_mdd = self.project_target_to_bool(id, target_expr);
            let cond_ast = self.to_bool_expr(cond_mdd, arena);
            arms.push((cond_ast, target_expr));
        }
        arms.reverse();
        arena.intern(ExprNode::CaseWhen { arms, else_expr })
    }

    fn count_terminals(&self, id: MddId, out: &mut Vec<(ExprId, usize)>) {
        match &self.nodes[id.0 as usize] {
            MddNode::ExprTerm(e) => {
                if let Some(entry) = out.iter_mut().find(|(x, _)| *x == *e) {
                    entry.1 += 1;
                } else {
                    out.push((*e, 1));
                }
            }
            MddNode::Binary { low, high, .. } => {
                self.count_terminals(*low, out);
                self.count_terminals(*high, out);
            }
            MddNode::EnumTier { branches, .. } => {
                for &b in branches { self.count_terminals(b, out); }
            }
            MddNode::BoolTerm(_) => {}
        }
    }

    fn project_target_to_bool(&mut self, id: MddId, target: ExprId) -> MddId {
        match self.nodes[id.0 as usize].clone() {
            MddNode::ExprTerm(e) => if e == target { self.true_id() } else { self.false_id() },
            MddNode::BoolTerm(b) => if b { self.true_id() } else { self.false_id() },
            MddNode::Binary { cond, low, high } => {
                let l = self.project_target_to_bool(low, target);
                let h = self.project_target_to_bool(high, target);
                self.mk_binary(cond, l, h)
            }
            MddNode::EnumTier { field, branches } => {
                let b0 = self.project_target_to_bool(branches[0], target);
                let b1 = self.project_target_to_bool(branches[1], target);
                let b2 = self.project_target_to_bool(branches[2], target);
                self.mk_tier(field, [b0, b1, b2])
            }
        }
    }

    fn mk_and(arena: &mut PlanArena, a: ExprId, b: ExprId) -> ExprId {
        let mut flat = Vec::new();
        for x in [a, b] {
            if let ExprNode::And(existing) = arena.node(x).clone() {
                flat.extend(existing);
            } else {
                flat.push(x);
            }
        }
        arena.intern(ExprNode::And(flat))
    }

    fn mk_or(arena: &mut PlanArena, a: ExprId, b: ExprId) -> ExprId {
        let mut flat = Vec::new();
        for x in [a, b] {
            if let ExprNode::Or(existing) = arena.node(x).clone() {
                flat.extend(existing);
            } else {
                flat.push(x);
            }
        }
        arena.intern(ExprNode::Or(flat))
    }
}

// ============================================================================
// 4. DOMAIN ENTITY & GENERATED PROXIES (`#[derive(Queryable)]` EQUIVALENT)
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Product {
    pub id: u64, // #[linq(readonly)]
    pub name: String,
    pub category: String,
    pub available: bool,
    pub featured: bool,
    pub adult_only: bool,
    pub tier: Tier,
    pub price: i64,
    pub discount: i64,
}

pub struct ProductProxy {
    pub id: Val<u64>,
    pub name: Val<String>,
    pub category: Val<String>,
    pub available: bool,
    pub featured: bool,
    pub adult_only: bool,
    pub tier: Tier,
    pub price: Val<i64>,
    pub discount: Val<i64>,
}

// Mutation PatchProxy: `id` is omitted at compile time via `#[linq(readonly)]`!
pub struct ProductPatchProxy {
    pub featured: PatchField<bool>,
    pub price: Val<i64>,
    pub discount: PatchField<i64>,
}

pub struct PatchField<T>(pub FieldId, PhantomData<fn(T)>);

#[derive(Clone, Debug)]
pub struct Assignment {
    pub field: FieldId,
    pub value: ExprId,
}

impl PatchField<bool> {
    pub fn set(&self, v: bool) -> Assignment {
        Assignment { field: self.0, value: driver_intern(ExprNode::Lit(Scalar::Bool(v))) }
    }
}
impl PatchField<i64> {
    pub fn set(&self, v: Val<i64>) -> Assignment {
        Assignment { field: self.0, value: v.id }
    }
}

impl Product {
    pub const F_ID: FieldId = FieldId(0);
    pub const F_NAME: FieldId = FieldId(1);
    pub const F_CATEGORY: FieldId = FieldId(2);
    pub const F_AVAILABLE: FieldId = FieldId(3);
    pub const F_FEATURED: FieldId = FieldId(4);
    pub const F_ADULT_ONLY: FieldId = FieldId(5);
    pub const F_TIER: FieldId = FieldId(6);
    pub const F_PRICE: FieldId = FieldId(7);
    pub const F_DISCOUNT: FieldId = FieldId(8);

    pub fn field_name(fid: FieldId) -> &'static str {
        match fid.0 {
            0 => "id",
            1 => "name",
            2 => "category",
            3 => "available",
            4 => "featured",
            5 => "adult_only",
            6 => "tier",
            7 => "price",
            8 => "discount",
            _ => "unknown",
        }
    }

    pub fn eval_field(&self, fid: FieldId) -> Scalar {
        match fid.0 {
            0 => Scalar::U64(self.id),
            1 => Scalar::Str(self.name.clone()),
            2 => Scalar::Str(self.category.clone()),
            3 => Scalar::Bool(self.available),
            4 => Scalar::Bool(self.featured),
            5 => Scalar::Bool(self.adult_only),
            6 => Scalar::Tier(self.tier),
            7 => Scalar::I64(self.price),
            8 => Scalar::I64(self.discount),
            _ => unreachable!(),
        }
    }

    pub fn apply_assignment(&mut self, fid: FieldId, val: Scalar) {
        match (fid.0, val) {
            (4, Scalar::Bool(b)) => self.featured = b,
            (8, Scalar::I64(n)) => self.discount = n,
            _ => panic!("unsupported assignment target"),
        }
    }

    pub fn field<R: FieldSelector, F: Fn(&ProductProxy) -> R>(f: F) -> FieldId {
        R::extract_field(f)
    }

    pub fn plan() -> QueryPlan {
        QueryPlan::default()
    }
}

fn make_proxy(arena: &mut PlanArena, bools: [bool; 3], tier: Tier) -> ProductProxy {
    ProductProxy {
        id: Val::new(arena.intern(ExprNode::Field(Product::F_ID))),
        name: Val::new(arena.intern(ExprNode::Field(Product::F_NAME))),
        category: Val::new(arena.intern(ExprNode::Field(Product::F_CATEGORY))),
        available: bools[0],
        featured: bools[1],
        adult_only: bools[2],
        tier,
        price: Val::new(arena.intern(ExprNode::Field(Product::F_PRICE))),
        discount: Val::new(arena.intern(ExprNode::Field(Product::F_DISCOUNT))),
    }
}

pub trait FieldSelector: Sized {
    fn extract_field<F: Fn(&ProductProxy) -> Self>(f: F) -> FieldId;
}

impl<T> FieldSelector for Val<T> {
    fn extract_field<F: Fn(&ProductProxy) -> Self>(f: F) -> FieldId {
        let mut arena = PlanArena::default();
        let proxy = make_proxy(&mut arena, [false; 3], Tier::Standard);
        let v = f(&proxy);
        match arena.node(v.id) {
            ExprNode::Field(fid) => *fid,
            _ => panic!("Product::field closure must select a direct struct field"),
        }
    }
}

impl FieldSelector for bool {
    fn extract_field<F: Fn(&ProductProxy) -> Self>(f: F) -> FieldId {
        let mut arena = PlanArena::default();
        let base = f(&make_proxy(&mut arena, [false; 3], Tier::Standard));
        let map = [Product::F_AVAILABLE, Product::F_FEATURED, Product::F_ADULT_ONLY];
        for i in 0..3 {
            let mut b = [false; 3];
            b[i] = true;
            if f(&make_proxy(&mut arena, b, Tier::Standard)) != base {
                return map[i];
            }
        }
        panic!("Boolean closure did not depend on a single bool field")
    }
}

impl FieldSelector for Tier {
    fn extract_field<F: Fn(&ProductProxy) -> Self>(f: F) -> FieldId {
        let mut arena = PlanArena::default();
        let a = f(&make_proxy(&mut arena, [false; 3], Tier::Clearance));
        let b = f(&make_proxy(&mut arena, [false; 3], Tier::Vip));
        assert_ne!(a, b, "Enum closure must inspect enum field");
        Product::F_TIER
    }
}

// ============================================================================
// 5. CONCOLIC TRACER ENTRYPOINTS
// ============================================================================

fn trace_closure_to_mdds<Out, F, MapOut>(
    arena: &mut PlanArena,
    mdd: &mut MddTable,
    arity: usize,
    f: &F,
    map_out: &MapOut,
) -> Vec<MddId>
where
    F: Fn(&ProductProxy) -> Out,
    MapOut: Fn(&Out, &mut MddTable) -> Vec<MddId>,
{
    DRIVER.with(|d| {
        let mut st = d.borrow_mut();
        st.arena = arena.clone();
        st.choices.clear();
    });

    let bool_fields = [
        DRIVER.with(|d| d.borrow_mut().arena.intern(ExprNode::Field(Product::F_AVAILABLE))),
        DRIVER.with(|d| d.borrow_mut().arena.intern(ExprNode::Field(Product::F_FEATURED))),
        DRIVER.with(|d| d.borrow_mut().arena.intern(ExprNode::Field(Product::F_ADULT_ONLY))),
    ];

    fn step_bools<Out, F, MapOut>(
        idx: usize,
        bools: &mut [bool; 3],
        bool_exprs: &[ExprId; 3],
        arity: usize,
        mdd: &mut MddTable,
        f: &F,
        map_out: &MapOut,
    ) -> Vec<MddId>
    where
        F: Fn(&ProductProxy) -> Out,
        MapOut: Fn(&Out, &mut MddTable) -> Vec<MddId>,
    {
        if idx < 3 {
            bools[idx] = false;
            let low = step_bools(idx + 1, bools, bool_exprs, arity, mdd, f, map_out);
            bools[idx] = true;
            let high = step_bools(idx + 1, bools, bool_exprs, arity, mdd, f, map_out);
            (0..arity).map(|c| mdd.mk_binary(bool_exprs[idx], low[c], high[c])).collect()
        } else {
            let mut tier_cols: Vec<[MddId; 3]> = vec![[MddId(0); 3]; arity];
            for (t_idx, &tier) in Tier::ALL.iter().enumerate() {
                let proxy = DRIVER.with(|d| make_proxy(&mut d.borrow_mut().arena, *bools, tier));
                let mut choices = Vec::new();
                let dyn_res = step_dynamic(0, &proxy, &mut choices, arity, mdd, f, map_out);
                for c in 0..arity {
                    tier_cols[c][t_idx] = dyn_res[c];
                }
            }
            (0..arity).map(|c| mdd.mk_tier(Product::F_TIER, tier_cols[c])).collect()
        }
    }

    fn step_dynamic<Out, F, MapOut>(
        depth: usize,
        proxy: &ProductProxy,
        choices: &mut Vec<bool>,
        arity: usize,
        mdd: &mut MddTable,
        f: &F,
        map_out: &MapOut,
    ) -> Vec<MddId>
    where
        F: Fn(&ProductProxy) -> Out,
        MapOut: Fn(&Out, &mut MddTable) -> Vec<MddId>,
    {
        DRIVER.with(|d| {
            let mut st = d.borrow_mut();
            st.choices.clear();
            st.choices.extend_from_slice(choices);
            st.cursor = 0;
            st.recorded_atoms.clear();
        });

        let out = f(proxy);

        let recorded = DRIVER.with(|d| d.borrow().recorded_atoms.clone());
        if recorded.len() <= depth {
            return map_out(&out, mdd);
        }

        let split_atom = recorded[depth];
        let low = if recorded.len() == depth + 1 {
            map_out(&out, mdd)
        } else {
            choices.push(false);
            let r = step_dynamic(depth + 1, proxy, choices, arity, mdd, f, map_out);
            choices.pop();
            r
        };

        choices.push(true);
        let high = step_dynamic(depth + 1, proxy, choices, arity, mdd, f, map_out);
        choices.pop();

        (0..arity).map(|c| mdd.mk_binary(split_atom, low[c], high[c])).collect()
    }

    let mut bools = [false; 3];
    let roots = step_bools(0, &mut bools, &bool_fields, arity, mdd, f, map_out);
    *arena = DRIVER.with(|d| d.borrow().arena.clone());
    roots
}

fn trace_predicate<F: Fn(&ProductProxy) -> bool>(arena: &mut PlanArena, f: F) -> ExprId {
    let mut mdd = MddTable::new();
    let roots = trace_closure_to_mdds(arena, &mut mdd, 1, &f, &|&b, tbl| {
        vec![if b { tbl.true_id() } else { tbl.false_id() }]
    });
    mdd.to_bool_expr(roots[0], arena)
}

// ============================================================================
// 6. `.order_by()`, `.when()`, `.select()`, `.aggregate()`, AND `.update()` TRAITS
// ============================================================================

#[derive(Clone, Copy, Debug)]
pub struct SortSpec {
    pub expr: ExprId,
    pub dir: SortDir,
}

impl<T> Val<T> {
    pub fn asc(self) -> SortSpec { SortSpec { expr: self.id, dir: SortDir::Asc } }
    pub fn desc(self) -> SortSpec { SortSpec { expr: self.id, dir: SortDir::Desc } }
}

pub trait SingleSortKey {
    fn into_spec(self) -> SortSpec;
}
impl<T> SingleSortKey for Val<T> {
    fn into_spec(self) -> SortSpec { SortSpec { expr: self.id, dir: SortDir::Asc } }
}
impl<T> SingleSortKey for (Val<T>, SortDir) {
    fn into_spec(self) -> SortSpec { SortSpec { expr: self.0.id, dir: self.1 } }
}
impl SingleSortKey for SortSpec {
    fn into_spec(self) -> SortSpec { self }
}

pub trait IntoSortKeys {
    fn collect_sorts(self, out: &mut Vec<SortSpec>);
}
impl<T> IntoSortKeys for Val<T> {
    fn collect_sorts(self, out: &mut Vec<SortSpec>) { out.push(self.into_spec()); }
}
impl<T> IntoSortKeys for (Val<T>, SortDir) {
    fn collect_sorts(self, out: &mut Vec<SortSpec>) { out.push(self.into_spec()); }
}
impl IntoSortKeys for SortSpec {
    fn collect_sorts(self, out: &mut Vec<SortSpec>) { out.push(self); }
}
impl<K1: SingleSortKey, K2: SingleSortKey> IntoSortKeys for (K1, K2) {
    fn collect_sorts(self, out: &mut Vec<SortSpec>) {
        out.push(self.0.into_spec());
        out.push(self.1.into_spec());
    }
}
impl<K1: SingleSortKey, K2: SingleSortKey, K3: SingleSortKey> IntoSortKeys for (K1, K2, K3) {
    fn collect_sorts(self, out: &mut Vec<SortSpec>) {
        out.push(self.0.into_spec());
        out.push(self.1.into_spec());
        out.push(self.2.into_spec());
    }
}

pub trait WhenFilter<F> {
    fn apply_when(self, arena: &mut PlanArena, current: Option<ExprId>, f: F) -> Option<ExprId>;
}
impl<V: Clone, F: Fn(&ProductProxy, V) -> bool> WhenFilter<F> for Option<V> {
    fn apply_when(self, arena: &mut PlanArena, current: Option<ExprId>, f: F) -> Option<ExprId> {
        match self {
            Some(val) => {
                let rhs = trace_predicate(arena, |p| f(p, val.clone()));
                Some(combine_and(arena, current, rhs))
            }
            None => current,
        }
    }
}
impl<F: Fn(&ProductProxy) -> bool> WhenFilter<F> for bool {
    fn apply_when(self, arena: &mut PlanArena, current: Option<ExprId>, f: F) -> Option<ExprId> {
        if self {
            let rhs = trace_predicate(arena, f);
            Some(combine_and(arena, current, rhs))
        } else {
            current
        }
    }
}

fn combine_and(arena: &mut PlanArena, lhs: Option<ExprId>, rhs: ExprId) -> ExprId {
    match lhs {
        None => rhs,
        Some(l) => MddTable::mk_and(arena, l, rhs),
    }
}

pub trait FromScalar: Sized {
    fn from_scalar(s: &Scalar) -> Self;
}
impl FromScalar for u64 {
    fn from_scalar(s: &Scalar) -> Self { match s { Scalar::U64(v) => *v, _ => panic!() } }
}
impl FromScalar for i64 {
    fn from_scalar(s: &Scalar) -> Self { match s { Scalar::I64(v) => *v, _ => panic!() } }
}
impl FromScalar for String {
    fn from_scalar(s: &Scalar) -> Self { match s { Scalar::Str(v) => v.clone(), _ => panic!() } }
}

pub trait SelectTuple {
    const ARITY: usize;
    type Row;
    fn expr_ids(&self) -> Vec<ExprId>;
    fn hydrate(cols: &[Scalar]) -> Self::Row;
}

impl<A: FromScalar> SelectTuple for Val<A> {
    const ARITY: usize = 1;
    type Row = A;
    fn expr_ids(&self) -> Vec<ExprId> { vec![self.id] }
    fn hydrate(cols: &[Scalar]) -> A { A::from_scalar(&cols[0]) }
}

impl<A: FromScalar, B: FromScalar> SelectTuple for (Val<A>, Val<B>) {
    const ARITY: usize = 2;
    type Row = (A, B);
    fn expr_ids(&self) -> Vec<ExprId> { vec![self.0.id, self.1.id] }
    fn hydrate(cols: &[Scalar]) -> (A, B) {
        (A::from_scalar(&cols[0]), B::from_scalar(&cols[1]))
    }
}

#[derive(Clone, Copy, Debug)]
pub enum AggKind {
    Count,
    Sum(ExprId),
    Min(ExprId),
    Max(ExprId),
}

pub struct Agg<T>(pub AggKind, PhantomData<fn() -> T>);

impl ProductProxy {
    pub fn count(&self) -> Agg<usize> { Agg(AggKind::Count, PhantomData) }
}
impl Val<i64> {
    pub fn sum(self) -> Agg<i64> { Agg(AggKind::Sum(self.id), PhantomData) }
    pub fn min(self) -> Agg<Option<i64>> { Agg(AggKind::Min(self.id), PhantomData) }
    pub fn max(self) -> Agg<Option<i64>> { Agg(AggKind::Max(self.id), PhantomData) }
}

pub trait AggMetric {
    type Out;
    fn kind(&self) -> AggKind;
    fn finish(kind: AggKind, arena: &PlanArena, rows: &[&Product]) -> Self::Out;
}

impl AggMetric for Agg<usize> {
    type Out = usize;
    fn kind(&self) -> AggKind { self.0 }
    fn finish(_: AggKind, _: &PlanArena, rows: &[&Product]) -> usize { rows.len() }
}
impl AggMetric for Agg<i64> {
    type Out = i64;
    fn kind(&self) -> AggKind { self.0 }
    fn finish(kind: AggKind, arena: &PlanArena, rows: &[&Product]) -> i64 {
        let AggKind::Sum(eid) = kind else { unreachable!() };
        rows.iter().map(|r| i64::from_scalar(&eval_expr(arena, eid, r))).sum()
    }
}
impl AggMetric for Agg<Option<i64>> {
    type Out = Option<i64>;
    fn kind(&self) -> AggKind { self.0 }
    fn finish(kind: AggKind, arena: &PlanArena, rows: &[&Product]) -> Option<i64> {
        match kind {
            AggKind::Min(eid) => rows.iter().map(|r| i64::from_scalar(&eval_expr(arena, eid, r))).min(),
            AggKind::Max(eid) => rows.iter().map(|r| i64::from_scalar(&eval_expr(arena, eid, r))).max(),
            _ => unreachable!(),
        }
    }
}

pub trait AggSpecTuple {
    type Out;
    fn kinds(&self) -> Vec<AggKind>;
    fn eval_all(kinds: &[AggKind], arena: &PlanArena, rows: &[&Product]) -> Self::Out;
}

impl<M1: AggMetric, M2: AggMetric, M3: AggMetric> AggSpecTuple for (M1, M2, M3) {
    type Out = (M1::Out, M2::Out, M3::Out);
    fn kinds(&self) -> Vec<AggKind> { vec![self.0.kind(), self.1.kind(), self.2.kind()] }
    fn eval_all(k: &[AggKind], arena: &PlanArena, rows: &[&Product]) -> Self::Out {
        (M1::finish(k[0], arena, rows), M2::finish(k[1], arena, rows), M3::finish(k[2], arena, rows))
    }
}

pub trait IntoAssignments {
    fn collect_assignments(self) -> Vec<Assignment>;
}
impl IntoAssignments for Assignment {
    fn collect_assignments(self) -> Vec<Assignment> { vec![self] }
}
impl IntoAssignments for (Assignment, Assignment) {
    fn collect_assignments(self) -> Vec<Assignment> { vec![self.0, self.1] }
}

// ============================================================================
// 7. QUERY PLAN, IN-MEMORY EVALUATOR & SQL RENDERER
// ============================================================================

#[derive(Clone, Debug, Default)]
pub struct QueryPlan {
    pub arena: PlanArena,
    pub filter: Option<ExprId>,
    pub sorts: Vec<SortSpec>,
    pub projections: Vec<ExprId>,
    pub aggs: Vec<AggKind>,
    pub updates: Vec<Assignment>,
    pub skip: usize,
    pub take: Option<usize>,
    pub mask: u64,
}

impl QueryPlan {
    fn refresh_mask(&mut self) {
        let mut m = 0u64;
        if let Some(f) = self.filter { m |= self.arena.field_mask(f); }
        for s in &self.sorts { m |= self.arena.field_mask(s.expr); }
        for &p in &self.projections { m |= self.arena.field_mask(p); }
        for u in &self.updates {
            m |= 1u64 << u.field.0;
            m |= self.arena.field_mask(u.value);
        }
        self.mask = m;
    }

    pub fn mentions(&self, field: FieldId) -> bool {
        (self.mask & (1u64 << field.0)) != 0
    }

    pub fn query<F: Fn(&ProductProxy) -> bool>(mut self, f: F) -> Self {
        let e = trace_predicate(&mut self.arena, f);
        self.filter = Some(combine_and(&mut self.arena, self.filter, e));
        self.refresh_mask();
        self
    }

    pub fn rewrite<F: FnMut(&mut PlanArena, ExprNode) -> ExprNode>(mut self, mut f: F) -> Self {
        if let Some(root) = self.filter {
            self.filter = Some(self.arena.rewrite_bottom_up(root, &mut f));
            self.refresh_mask();
        }
        self
    }

    pub fn to_sql(&self) -> String {
        if !self.updates.is_empty() {
            let sets = self
                .updates
                .iter()
                .map(|u| format!("{} = {}", Product::field_name(u.field), self.arena.format_sql(u.value, Product::field_name)))
                .collect::<Vec<_>>()
                .join(", ");
            let mut sql = format!("UPDATE products SET {sets}");
            if let Some(f) = self.filter {
                sql.push_str(&format!(" WHERE {}", self.arena.format_sql(f, Product::field_name)));
            }
            return sql;
        }

        let cols = if !self.aggs.is_empty() {
            self.aggs
                .iter()
                .map(|a| match a {
                    AggKind::Count => "COUNT(*)".to_string(),
                    AggKind::Sum(e) => format!("COALESCE(SUM({}), 0)", self.arena.format_sql(*e, Product::field_name)),
                    AggKind::Min(e) => format!("MIN({})", self.arena.format_sql(*e, Product::field_name)),
                    AggKind::Max(e) => format!("MAX({})", self.arena.format_sql(*e, Product::field_name)),
                })
                .collect::<Vec<_>>()
                .join(", ")
        } else if self.projections.is_empty() {
            "*".to_string()
        } else {
            self.projections
                .iter()
                .map(|&e| self.arena.format_sql(e, Product::field_name))
                .collect::<Vec<_>>()
                .join(", ")
        };

        let mut sql = format!("SELECT {cols} FROM products");
        if let Some(f) = self.filter {
            sql.push_str(&format!(" WHERE {}", self.arena.format_sql(f, Product::field_name)));
        }
        if !self.sorts.is_empty() {
            let order = self
                .sorts
                .iter()
                .map(|s| {
                    let d = match s.dir { SortDir::Asc => "ASC", SortDir::Desc => "DESC" };
                    format!("{} {}", self.arena.format_sql(s.expr, Product::field_name), d)
                })
                .collect::<Vec<_>>()
                .join(", ");
            sql.push_str(&format!(" ORDER BY {order}"));
        }
        if let Some(t) = self.take {
            sql.push_str(&format!(" LIMIT {t}"));
        }
        if self.skip > 0 {
            sql.push_str(&format!(" OFFSET {}", self.skip));
        }
        sql
    }
}

fn eval_expr(arena: &PlanArena, id: ExprId, row: &Product) -> Scalar {
    match arena.node(id) {
        ExprNode::ConstBool(b) => Scalar::Bool(*b),
        ExprNode::Field(fid) => row.eval_field(*fid),
        ExprNode::Lit(s) => s.clone(),
        ExprNode::Not(x) => match eval_expr(arena, *x, row) {
            Scalar::Bool(b) => Scalar::Bool(!b),
            _ => unreachable!(),
        },
        ExprNode::And(items) => Scalar::Bool(items.iter().all(|&c| eval_expr(arena, c, row) == Scalar::Bool(true))),
        ExprNode::Or(items) => Scalar::Bool(items.iter().any(|&c| eval_expr(arena, c, row) == Scalar::Bool(true))),
        ExprNode::Cmp(op, l, r) => {
            let lv = eval_expr(arena, *l, row);
            let rv = eval_expr(arena, *r, row);
            let ord = cmp_scalars(&lv, &rv);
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
            let (Scalar::I64(a), Scalar::I64(b)) = (eval_expr(arena, *l, row), eval_expr(arena, *r, row)) else {
                unreachable!()
            };
            let v = match op {
                ArithOp::Add => a + b, ArithOp::Sub => a - b,
                ArithOp::Mul => a * b, ArithOp::Div => a / b,
            };
            Scalar::I64(v)
        }
        ExprNode::StartsWith(t, prefix) => match eval_expr(arena, *t, row) {
            Scalar::Str(s) => Scalar::Bool(s.starts_with(prefix)),
            _ => unreachable!(),
        },
        ExprNode::InSet(fid, set) => Scalar::Bool(set.contains(&row.eval_field(*fid))),
        ExprNode::CaseWhen { arms, else_expr } => {
            for &(cond, val) in arms {
                if eval_expr(arena, cond, row) == Scalar::Bool(true) {
                    return eval_expr(arena, val, row);
                }
            }
            eval_expr(arena, *else_expr, row)
        }
    }
}

fn cmp_scalars(a: &Scalar, b: &Scalar) -> Option<Ordering> {
    match (a, b) {
        (Scalar::I64(x), Scalar::I64(y)) => x.partial_cmp(y),
        (Scalar::U64(x), Scalar::U64(y)) => x.partial_cmp(y),
        (Scalar::Str(x), Scalar::Str(y)) => x.partial_cmp(y),
        (Scalar::Bool(x), Scalar::Bool(y)) => x.partial_cmp(y),
        _ => None,
    }
}

fn eval_matching<'a>(plan: &QueryPlan, items: &'a [Product]) -> Vec<&'a Product> {
    let mut matched: Vec<&Product> = items
        .iter()
        .filter(|row| match plan.filter {
            Some(f) => eval_expr(&plan.arena, f, row) == Scalar::Bool(true),
            None => true,
        })
        .collect();

    if !plan.sorts.is_empty() {
        matched.sort_by(|a, b| {
            for s in &plan.sorts {
                let va = eval_expr(&plan.arena, s.expr, a);
                let vb = eval_expr(&plan.arena, s.expr, b);
                if let Some(ord) = cmp_scalars(&va, &vb) {
                    if ord != Ordering::Equal {
                        return match s.dir {
                            SortDir::Asc => ord,
                            SortDir::Desc => ord.reverse(),
                        };
                    }
                }
            }
            Ordering::Equal
        });
    }

    let skipped = matched.into_iter().skip(plan.skip);
    match plan.take {
        Some(n) => skipped.take(n).collect(),
        None => skipped.collect(),
    }
}

// ============================================================================
// 8. BOUND QUERIES & DESTINATION-DIRECTED MATERIALIZATION (`From` + `IntoFuture`)
// ============================================================================

pub struct BoundQuery<S, Dest> {
    source: S,
    pub plan: QueryPlan,
    _dest: PhantomData<fn() -> Dest>,
}

pub struct ProjectedQuery<S, Tup, Dest> {
    source: S,
    pub plan: QueryPlan,
    _tup: PhantomData<fn() -> (Tup, Dest)>,
}

pub struct AggQuery<S, Spec> {
    source: S,
    pub plan: QueryPlan,
    _spec: PhantomData<fn() -> Spec>,
}

pub trait LinqSource: Sized {
    fn query<Dest, F: Fn(&ProductProxy) -> bool>(self, f: F) -> BoundQuery<Self, Dest> {
        let mut plan = QueryPlan::default();
        let e = trace_predicate(&mut plan.arena, f);
        plan.filter = Some(e);
        plan.refresh_mask();
        BoundQuery { source: self, plan, _dest: PhantomData }
    }
}

impl LinqSource for &[Product] {}
impl LinqSource for &Vec<Product> {}
impl LinqSource for &mut Vec<Product> {}

#[derive(Clone, Copy)]
pub struct AsyncDb<'a>(pub &'a [Product]);
impl<'a> LinqSource for AsyncDb<'a> {}

impl<S, Dest> BoundQuery<S, Dest> {
    pub fn and<F: Fn(&ProductProxy) -> bool>(mut self, f: F) -> Self {
        let e = trace_predicate(&mut self.plan.arena, f);
        self.plan.filter = Some(combine_and(&mut self.plan.arena, self.plan.filter, e));
        self.plan.refresh_mask();
        self
    }

    pub fn or<F: Fn(&ProductProxy) -> bool>(mut self, f: F) -> Self {
        let e = trace_predicate(&mut self.plan.arena, f);
        self.plan.filter = Some(match self.plan.filter {
            Some(l) => MddTable::mk_or(&mut self.plan.arena, l, e),
            None => e,
        });
        self.plan.refresh_mask();
        self
    }

    pub fn unless<F: Fn(&ProductProxy) -> bool>(mut self, f: F) -> Self {
        let e = trace_predicate(&mut self.plan.arena, f);
        let neg = self.plan.arena.intern(ExprNode::Not(e));
        self.plan.filter = Some(combine_and(&mut self.plan.arena, self.plan.filter, neg));
        self.plan.refresh_mask();
        self
    }

    pub fn when<W: WhenFilter<F>, F>(mut self, cond: W, f: F) -> Self {
        self.plan.filter = cond.apply_when(&mut self.plan.arena, self.plan.filter, f);
        self.plan.refresh_mask();
        self
    }

    pub fn order_by<K: IntoSortKeys, F: Fn(&ProductProxy) -> K>(mut self, f: F) -> Self {
        DRIVER.with(|d| d.borrow_mut().arena = self.plan.arena.clone());
        let proxy = DRIVER.with(|d| make_proxy(&mut d.borrow_mut().arena, [false; 3], Tier::Standard));
        let keys = f(&proxy);
        self.plan.arena = DRIVER.with(|d| d.borrow().arena.clone());
        keys.collect_sorts(&mut self.plan.sorts);
        self.plan.refresh_mask();
        self
    }

    pub fn skip(mut self, n: usize) -> Self {
        self.plan.skip = n;
        self
    }

    pub fn take(mut self, n: usize) -> Self {
        self.plan.take = Some(n);
        self
    }

    pub fn select<Tup: SelectTuple, NextDest, F: Fn(&ProductProxy) -> Tup>(
        mut self,
        f: F,
    ) -> ProjectedQuery<S, Tup, NextDest> {
        let mut mdd = MddTable::new();
        let roots = trace_closure_to_mdds(&mut self.plan.arena, &mut mdd, Tup::ARITY, &f, &|out, tbl| {
            out.expr_ids().into_iter().map(|eid| tbl.intern(MddNode::ExprTerm(eid))).collect()
        });
        self.plan.projections = roots
            .into_iter()
            .map(|r| mdd.to_value_expr(r, &mut self.plan.arena))
            .collect();
        self.plan.refresh_mask();
        ProjectedQuery { source: self.source, plan: self.plan, _tup: PhantomData }
    }

    pub fn aggregate<Spec: AggSpecTuple, F: Fn(&ProductProxy) -> Spec>(
        mut self,
        f: F,
    ) -> AggQuery<S, Spec> {
        DRIVER.with(|d| d.borrow_mut().arena = self.plan.arena.clone());
        let proxy = DRIVER.with(|d| make_proxy(&mut d.borrow_mut().arena, [false; 3], Tier::Standard));
        let spec = f(&proxy);
        self.plan.arena = DRIVER.with(|d| d.borrow().arena.clone());
        self.plan.aggs = spec.kinds();
        self.plan.refresh_mask();
        AggQuery { source: self.source, plan: self.plan, _spec: PhantomData }
    }
}

// Set-oriented in-place mutation on `&mut Vec<Product>`
impl<Dest> BoundQuery<&mut Vec<Product>, Dest> {
    pub fn update<A: IntoAssignments, F: Fn(&ProductPatchProxy) -> A>(mut self, f: F) -> (usize, String) {
        DRIVER.with(|d| d.borrow_mut().arena = self.plan.arena.clone());
        let patch = DRIVER.with(|d| {
            let mut st = d.borrow_mut();
            ProductPatchProxy {
                featured: PatchField(Product::F_FEATURED, PhantomData),
                price: Val::new(st.arena.intern(ExprNode::Field(Product::F_PRICE))),
                discount: PatchField(Product::F_DISCOUNT, PhantomData),
            }
        });
        let assigns = f(&patch).collect_assignments();
        self.plan.arena = DRIVER.with(|d| d.borrow().arena.clone());
        self.plan.updates = assigns;
        self.plan.refresh_mask();

        let sql = self.plan.to_sql();
        let mut updated = 0usize;
        for row in self.source.iter_mut() {
            let matches = match self.plan.filter {
                Some(fid) => eval_expr(&self.plan.arena, fid, row) == Scalar::Bool(true),
                None => true,
            };
            if matches {
                let vals: Vec<(FieldId, Scalar)> = self
                    .plan
                    .updates
                    .iter()
                    .map(|u| (u.field, eval_expr(&self.plan.arena, u.value, row)))
                    .collect();
                for (fid, val) in vals {
                    row.apply_assignment(fid, val);
                }
                updated += 1;
            }
        }
        (updated, sql)
    }
}

// --- Sync Materialization via RFC 2451 `From` ---
pub trait SyncRows {
    fn rows(&self) -> &[Product];
}
impl SyncRows for &[Product] {
    fn rows(&self) -> &[Product] { self }
}
impl SyncRows for &Vec<Product> {
    fn rows(&self) -> &[Product] { self.as_slice() }
}

impl<S: SyncRows> From<BoundQuery<S, Vec<Product>>> for Vec<Product> {
    fn from(q: BoundQuery<S, Vec<Product>>) -> Vec<Product> {
        eval_matching(&q.plan, q.source.rows()).into_iter().cloned().collect()
    }
}
impl<S: SyncRows> From<BoundQuery<S, Option<Product>>> for Option<Product> {
    fn from(mut q: BoundQuery<S, Option<Product>>) -> Option<Product> {
        q.plan.take = Some(1);
        eval_matching(&q.plan, q.source.rows()).into_iter().next().cloned()
    }
}
impl<S: SyncRows> From<BoundQuery<S, usize>> for usize {
    fn from(q: BoundQuery<S, usize>) -> usize {
        eval_matching(&q.plan, q.source.rows()).len()
    }
}
impl<S: SyncRows> From<BoundQuery<S, bool>> for bool {
    fn from(mut q: BoundQuery<S, bool>) -> bool {
        q.plan.take = Some(1);
        !eval_matching(&q.plan, q.source.rows()).is_empty()
    }
}

// --- Async Materialization via single `IntoFuture` impl (`Output = Result<Dest, String>`) ---
pub struct ReadyFuture<T>(Option<T>);
impl<T> Unpin for ReadyFuture<T> {}
impl<T> Future for ReadyFuture<T> {
    type Output = T;
    fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<T> {
        Poll::Ready(self.0.take().unwrap())
    }
}

pub trait AsyncMaterialize<Dest> {
    fn exec_async(plan: QueryPlan, rows: &[Product]) -> Result<Dest, String>;
}

impl AsyncMaterialize<Vec<Product>> for AsyncDb<'_> {
    fn exec_async(plan: QueryPlan, rows: &[Product]) -> Result<Vec<Product>, String> {
        Ok(eval_matching(&plan, rows).into_iter().cloned().collect())
    }
}
impl AsyncMaterialize<Option<Product>> for AsyncDb<'_> {
    fn exec_async(mut plan: QueryPlan, rows: &[Product]) -> Result<Option<Product>, String> {
        plan.take = Some(1);
        Ok(eval_matching(&plan, rows).into_iter().next().cloned())
    }
}
impl AsyncMaterialize<usize> for AsyncDb<'_> {
    fn exec_async(plan: QueryPlan, rows: &[Product]) -> Result<usize, String> {
        Ok(eval_matching(&plan, rows).len())
    }
}
impl AsyncMaterialize<bool> for AsyncDb<'_> {
    fn exec_async(mut plan: QueryPlan, rows: &[Product]) -> Result<bool, String> {
        plan.take = Some(1);
        Ok(!eval_matching(&plan, rows).is_empty())
    }
}

impl<'a, Dest> IntoFuture for BoundQuery<AsyncDb<'a>, Dest>
where
    AsyncDb<'a>: AsyncMaterialize<Dest>,
{
    type Output = Result<Dest, String>;
    type IntoFuture = ReadyFuture<Result<Dest, String>>;
    fn into_future(self) -> Self::IntoFuture {
        ReadyFuture(Some(AsyncDb::exec_async(self.plan, self.source.0)))
    }
}

pub trait AsyncProject<Tup, Dest> {
    fn exec_project(plan: QueryPlan, rows: &[Product]) -> Result<Dest, String>;
}

impl<Tup: SelectTuple> AsyncProject<Tup, Vec<Tup::Row>> for AsyncDb<'_> {
    fn exec_project(plan: QueryPlan, rows: &[Product]) -> Result<Vec<Tup::Row>, String> {
        let out = eval_matching(&plan, rows)
            .into_iter()
            .map(|row| {
                let cols: Vec<Scalar> = plan.projections.iter().map(|&e| eval_expr(&plan.arena, e, row)).collect();
                Tup::hydrate(&cols)
            })
            .collect();
        Ok(out)
    }
}

impl<K: FromScalar + Eq + Hash, V: FromScalar> AsyncProject<(Val<K>, Val<V>), HashMap<K, V>>
    for AsyncDb<'_>
{
    fn exec_project(plan: QueryPlan, rows: &[Product]) -> Result<HashMap<K, V>, String> {
        let map = eval_matching(&plan, rows)
            .into_iter()
            .map(|row| {
                let k = K::from_scalar(&eval_expr(&plan.arena, plan.projections[0], row));
                let v = V::from_scalar(&eval_expr(&plan.arena, plan.projections[1], row));
                (k, v)
            })
            .collect();
        Ok(map)
    }
}

impl<'a, Tup, Dest> IntoFuture for ProjectedQuery<AsyncDb<'a>, Tup, Dest>
where
    AsyncDb<'a>: AsyncProject<Tup, Dest>,
{
    type Output = Result<Dest, String>;
    type IntoFuture = ReadyFuture<Result<Dest, String>>;
    fn into_future(self) -> Self::IntoFuture {
        ReadyFuture(Some(AsyncDb::exec_project(self.plan, self.source.0)))
    }
}

impl<'a, Spec: AggSpecTuple> IntoFuture for AggQuery<AsyncDb<'a>, Spec> {
    type Output = Result<Spec::Out, String>;
    type IntoFuture = ReadyFuture<Result<Spec::Out, String>>;
    fn into_future(self) -> Self::IntoFuture {
        let matched = eval_matching(&self.plan, self.source.0);
        ReadyFuture(Some(Ok(Spec::eval_all(&self.plan.aggs, &self.plan.arena, &matched))))
    }
}

fn block_on<F: Future>(mut fut: F) -> F::Output {
    unsafe fn clone(_: *const ()) -> RawWaker { RawWaker::new(std::ptr::null(), &VTABLE) }
    unsafe fn noop(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
    let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
    let mut ctx = Context::from_waker(&waker);
    let mut pin = unsafe { Pin::new_unchecked(&mut fut) };
    match pin.as_mut().poll(&mut ctx) {
        Poll::Ready(v) => v,
        Poll::Pending => unreachable!(),
    }
}

// ============================================================================
// 9. END-TO-END PROOF SUITE
// ============================================================================

async fn run_demo(catalog: &mut Vec<Product>) -> Result<(), String> {
    use SortDir::Desc;
    let db = AsyncDb(catalog.as_slice());
    let min_budget: Option<i64> = Some(350);
    let safe_search = true;

    // 1. `.query()` + `matches!()` (`IN (...)`) + `.or()` + `.when()` + composite `.order_by()`
    let q = db
        .query(|p| p.available && matches!(p.tier, Tier::Clearance | Tier::Vip))
        .or(|p| p.featured && p.name.starts_with("RX"))
        .when(min_budget, |p, min| p.price - p.discount >= min)
        .when(safe_search, |p| !p.adult_only)
        .order_by(|p| (p.category, (p.price, Desc)))
        .take(5);

    println!("[1] Synthesized SQL:\n    {}\n", q.plan.to_sql());
    let top_picks: Vec<Product> = q.await?;
    assert_eq!(top_picks.len(), 3);
    assert_eq!(top_picks[0].name, "RX 7900 XTX");
    assert_eq!(top_picks[1].name, "RX 7800 XT");
    assert_eq!(top_picks[2].name, "RTX 3060 Ti");

    // 2. Destination-directed materialization (`usize`, `bool`, `Option<Product>`)
    let active_count: usize         = db.query(|p| p.available).await?;
    let has_clearance: bool         = db.query(|p| p.tier == Tier::Clearance).await?;
    let exact_item: Option<Product> = db.query(|p| p.id == 2).await?;
    assert_eq!(active_count, 4);
    assert!(has_clearance);
    assert_eq!(exact_item.unwrap().name, "RX 7900 XTX");

    // 3. `Copy` `Val<T>` handles + native Rust `match` inside `.select()` -> SQL `CASE WHEN` + `HashMap`
    let repriced_query = db
        .query(|p| p.available)
        .select(|p| {
            let final_price = match p.tier {
                Tier::Clearance => p.price / 2,
                Tier::Vip if p.featured => p.price - p.discount - 50,
                _ => p.price - p.discount,
            };
            (p.id, final_price)
        });

    println!("[2] `.select()` with Rust `match` -> CASE WHEN SQL:\n    {}\n", repriced_query.plan.to_sql());
    let price_book: HashMap<u64, i64> = repriced_query.await?;
    assert_eq!(price_book[&1], 380); // Vip (not featured): 400 - 20
    assert_eq!(price_book[&2], 800); // Vip + featured: 950 - 100 - 50
    assert_eq!(price_book[&4], 150); // Clearance: 300 / 2

    // 4. Single-pass `.aggregate()` tuple (COUNT, SUM of expression, MAX)
    let agg_q = db
        .query(|p| p.available)
        .aggregate(|p| (p.count(), (p.price - p.discount).sum(), p.price.max()));

    println!("[3] Single-pass `.aggregate()` SQL:\n    {}\n", agg_q.plan.to_sql());
    let (cnt, net_sum, max_price): (usize, i64, Option<i64>) = agg_q.await?;
    assert_eq!((cnt, net_sum, max_price), (4, 2120, Some(950)));

    // 5. O(1) `.mentions()` inspection & bottom-up `.rewrite()` AST transform
    let detached = Product::plan().query(|p| p.available && p.price >= 500);
    assert!(detached.mentions(Product::field(|p| p.price)));
    assert!(!detached.mentions(Product::field(|p| p.adult_only)));

    let policy_applied = if !detached.mentions(Product::field(|p| p.adult_only)) {
        detached.query(|p| !p.adult_only)
    } else {
        detached
    };
    let scrubbed = policy_applied.rewrite(|_, node| match node {
        ExprNode::Lit(Scalar::I64(_)) => ExprNode::Lit(Scalar::Str("$PARAM".into())),
        other => other,
    });
    println!("[4] Middleware-enriched & PII-scrubbed AST:\n    {}\n", scrubbed.to_sql());

    // 6. Sync in-memory `.into()` materialization over a plain Rust slice `&[Product]`
    let local_gpus: Vec<Product> = catalog
        .as_slice()
        .query(|p| p.category == "GPU" && p.available)
        .order_by(|p| p.price.desc())
        .into();
    assert_eq!(local_gpus.len(), 3);
    assert_eq!(local_gpus[0].name, "RX 7900 XTX");

    // 7. Set-oriented `.update()` via `ProductPatchProxy` (`p.id` is readonly at compile time!)
    let (updated_rows, update_sql) = catalog
        .query(|p| p.available && p.tier == Tier::Clearance)
        .update(|p| (
            p.discount.set(p.price / 5),
            p.featured.set(true),
        ));
    println!("[5] Set-oriented `.update()` SQL:\n    {}\n", update_sql);
    assert_eq!(updated_rows, 1);
    assert_eq!(catalog[3].discount, 60);
    assert!(catalog[3].featured);

    println!("All LinqR feasibility assertions passed!");
    Ok(())
}

fn main() {
    let mut catalog = vec![
        Product {
            id: 1, name: "RTX 3060 Ti".into(), category: "GPU".into(),
            available: true, featured: false, adult_only: false,
            tier: Tier::Vip, price: 400, discount: 20,
        },
        Product {
            id: 2, name: "RX 7900 XTX".into(), category: "GPU".into(),
            available: true, featured: true, adult_only: false,
            tier: Tier::Vip, price: 950, discount: 100,
        },
        Product {
            id: 3, name: "Archive Poster".into(), category: "Art".into(),
            available: true, featured: false, adult_only: true,
            tier: Tier::Vip, price: 600, discount: 0,
        },
        Product {
            id: 4, name: "RTX 3050".into(), category: "GPU".into(),
            available: true, featured: false, adult_only: false,
            tier: Tier::Clearance, price: 300, discount: 10,
        },
        Product {
            id: 5, name: "Legacy Thin Client".into(), category: "Node".into(),
            available: false, featured: false, adult_only: false,
            tier: Tier::Clearance, price: 80, discount: 0,
        },
        Product {
            id: 6, name: "RX 7800 XT".into(), category: "GPU".into(),
            available: false, featured: true, adult_only: false,
            tier: Tier::Standard, price: 500, discount: 25,
        },
    ];

    block_on(run_demo(&mut catalog)).expect("demo succeeded");
}
