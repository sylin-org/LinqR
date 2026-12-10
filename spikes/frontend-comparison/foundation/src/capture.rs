//! Concolic MDD Tracer, `Val<T>` `std` Mirrors (`ByteLen` vs `CharCount`), and Amplification Ceilings.

use crate::ir::*;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::ops::{Add, Div, Mul, Sub};

pub trait LinqField {
    type Proxy;
    const BRANCH_STATES: usize;
}

impl LinqField for bool {
    type Proxy = bool;
    const BRANCH_STATES: usize = 2;
}
impl LinqField for Tier {
    type Proxy = Tier;
    const BRANCH_STATES: usize = 3;
}
impl LinqField for i64 {
    type Proxy = Val<i64>;
    const BRANCH_STATES: usize = 1;
}
impl LinqField for u64 {
    type Proxy = Val<u64>;
    const BRANCH_STATES: usize = 1;
}
impl LinqField for String {
    type Proxy = Val<String>;
    const BRANCH_STATES: usize = 1;
}
impl<T> LinqField for Option<T> {
    type Proxy = Val<Option<T>>;
    const BRANCH_STATES: usize = 1;
}

pub struct Val<T> {
    pub id: ExprId,
    _ty: PhantomData<fn() -> T>,
}

impl<T> Copy for Val<T> {}
impl<T> Clone for Val<T> {
    fn clone(&self) -> Self { *self }
}
impl<T> Val<T> {
    pub fn new(id: ExprId) -> Self {
        Self { id, _ty: PhantomData }
    }
}

/// Mirror for `p.name.chars().count()` — distinct from `p.name.len()` (UTF-8 octets)!
#[derive(Clone, Copy)]
pub struct CharsVal {
    pub str_id: ExprId,
}

impl CharsVal {
    pub fn count(self) -> Val<usize> {
        Val::new(driver_intern(ExprNode::CharCount(self.str_id)))
    }
}

#[derive(Default)]
struct DriverCtx {
    arena: PlanArena,
    choices: Vec<bool>,
    prefix_atoms: Vec<ExprId>,
    cursor: usize,
    recorded_atoms: Vec<ExprId>,
    total_decisions: usize,
}

thread_local! {
    static DRIVER: RefCell<DriverCtx> = RefCell::new(DriverCtx::default());
}

pub(crate) fn driver_intern(node: ExprNode) -> ExprId {
    DRIVER.with(|d| d.borrow_mut().arena.intern(node))
}

pub(crate) fn driver_bind_param(val: Scalar) -> ExprId {
    DRIVER.with(|d| d.borrow_mut().arena.bind_param(val))
}

pub(crate) fn driver_alloc_param_id(val: Scalar) -> ParamId {
    DRIVER.with(|d| d.borrow_mut().arena.alloc_param_id(val))
}

fn driver_decide(atom: ExprId) -> bool {
    DRIVER.with(|d| {
        let mut ctx = d.borrow_mut();
        ctx.total_decisions += 1;
        assert!(
            ctx.total_decisions <= MAX_TOTAL_DECISIONS,
            "MAX_TOTAL_DECISIONS ({MAX_TOTAL_DECISIONS}) exceeded — concolic amplification ceiling tripped"
        );
        assert!(
            ctx.cursor < MAX_DECISIONS_PER_PROBE,
            "MAX_DECISIONS_PER_PROBE ({MAX_DECISIONS_PER_PROBE}) exceeded — intra-probe decision ceiling tripped"
        );
        let idx = ctx.cursor;
        ctx.cursor += 1;
        ctx.recorded_atoms.push(atom);
        if idx < ctx.choices.len() {
            assert_eq!(
                ctx.prefix_atoms[idx], atom,
                "Nondeterministic inline closure drift detected across replay probes"
            );
            ctx.choices[idx]
        } else {
            false
        }
    })
}

impl Val<bool> {
    pub fn is_true(self) -> bool {
        driver_decide(self.id)
    }
    pub fn is_false(self) -> bool {
        !self.is_true()
    }
}

// Arithmetic on `Val<i64>`
impl Add<Val<i64>> for Val<i64> {
    type Output = Val<i64>;
    fn add(self, rhs: Val<i64>) -> Val<i64> {
        let (a, b) = if self.id <= rhs.id { (self.id, rhs.id) } else { (rhs.id, self.id) };
        Val::new(driver_intern(ExprNode::Arith(ArithOp::Add, a, b)))
    }
}
impl Add<i64> for Val<i64> {
    type Output = Val<i64>;
    fn add(self, rhs: i64) -> Val<i64> {
        let r = driver_bind_param(Scalar::I64(rhs));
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
        let r = driver_bind_param(Scalar::I64(rhs));
        Val::new(driver_intern(ExprNode::Arith(ArithOp::Sub, self.id, r)))
    }
}
impl Mul<i64> for Val<i64> {
    type Output = Val<i64>;
    fn mul(self, rhs: i64) -> Val<i64> {
        let r = driver_bind_param(Scalar::I64(rhs));
        Val::new(driver_intern(ExprNode::Arith(ArithOp::Mul, self.id, r)))
    }
}
impl Div<i64> for Val<i64> {
    type Output = Val<i64>;
    fn div(self, rhs: i64) -> Val<i64> {
        let r = driver_bind_param(Scalar::I64(rhs));
        Val::new(driver_intern(ExprNode::Arith(ArithOp::Div, self.id, r)))
    }
}

impl Val<i64> {
    fn cmp_i64(self, op: CmpOp, k: i64) -> bool {
        let (basis_op, norm_k, invert) = match op {
            CmpOp::Eq => (CmpOp::Eq, k, false),
            CmpOp::Ne => (CmpOp::Eq, k, true),
            CmpOp::Ge => (CmpOp::Ge, k, false),
            CmpOp::Gt => {
                if k == i64::MAX { return false; }
                (CmpOp::Ge, k + 1, false)
            }
            CmpOp::Lt => (CmpOp::Ge, k, true),
            CmpOp::Le => {
                if k == i64::MAX { return true; }
                (CmpOp::Ge, k + 1, true)
            }
        };
        let rhs = driver_bind_param(Scalar::I64(norm_k));
        let atom = driver_intern(ExprNode::Cmp(basis_op, self.id, rhs));
        let bit = driver_decide(atom);
        if invert { !bit } else { bit }
    }
}

impl PartialEq<i64> for Val<i64> {
    fn eq(&self, other: &i64) -> bool { self.cmp_i64(CmpOp::Eq, *other) }
    fn ne(&self, other: &i64) -> bool { self.cmp_i64(CmpOp::Ne, *other) }
}
impl PartialOrd<i64> for Val<i64> {
    fn partial_cmp(&self, other: &i64) -> Option<Ordering> {
        if self.lt(other) { Some(Ordering::Less) }
        else if self.eq(other) { Some(Ordering::Equal) }
        else { Some(Ordering::Greater) }
    }
    fn lt(&self, other: &i64) -> bool { self.cmp_i64(CmpOp::Lt, *other) }
    fn le(&self, other: &i64) -> bool { self.cmp_i64(CmpOp::Le, *other) }
    fn gt(&self, other: &i64) -> bool { self.cmp_i64(CmpOp::Gt, *other) }
    fn ge(&self, other: &i64) -> bool { self.cmp_i64(CmpOp::Ge, *other) }
}

// Reversed literal comparisons (`(100..=500).contains(&p.price)`)
impl PartialEq<Val<i64>> for i64 {
    fn eq(&self, other: &Val<i64>) -> bool { other.cmp_i64(CmpOp::Eq, *self) }
    fn ne(&self, other: &Val<i64>) -> bool { other.cmp_i64(CmpOp::Ne, *self) }
}
impl PartialOrd<Val<i64>> for i64 {
    fn partial_cmp(&self, other: &Val<i64>) -> Option<Ordering> {
        if self.lt(other) { Some(Ordering::Less) }
        else if self.eq(other) { Some(Ordering::Equal) }
        else { Some(Ordering::Greater) }
    }
    fn lt(&self, other: &Val<i64>) -> bool { other.cmp_i64(CmpOp::Gt, *self) }
    fn le(&self, other: &Val<i64>) -> bool { other.cmp_i64(CmpOp::Ge, *self) }
    fn gt(&self, other: &Val<i64>) -> bool { other.cmp_i64(CmpOp::Lt, *self) }
    fn ge(&self, other: &Val<i64>) -> bool { other.cmp_i64(CmpOp::Le, *self) }
}

impl<T> PartialEq<Val<T>> for Val<T> {
    fn eq(&self, other: &Val<T>) -> bool {
        driver_decide(driver_intern(ExprNode::Cmp(CmpOp::Eq, self.id, other.id)))
    }
    fn ne(&self, other: &Val<T>) -> bool { !self.eq(other) }
}
impl<T> PartialOrd<Val<T>> for Val<T> {
    fn partial_cmp(&self, other: &Val<T>) -> Option<Ordering> {
        if self.lt(other) { Some(Ordering::Less) }
        else if self.eq(other) { Some(Ordering::Equal) }
        else { Some(Ordering::Greater) }
    }
    fn ge(&self, other: &Val<T>) -> bool {
        driver_decide(driver_intern(ExprNode::Cmp(CmpOp::Ge, self.id, other.id)))
    }
    fn lt(&self, other: &Val<T>) -> bool { !self.ge(other) }
    fn gt(&self, other: &Val<T>) -> bool {
        driver_decide(driver_intern(ExprNode::Cmp(CmpOp::Gt, self.id, other.id)))
    }
    fn le(&self, other: &Val<T>) -> bool { !self.gt(other) }
}

impl Val<usize> {
    fn cmp_usize(self, op: CmpOp, k: usize) -> bool {
        let ku = k as u64;
        let (basis_op, norm_k, invert) = match op {
            CmpOp::Eq => (CmpOp::Eq, ku, false),
            CmpOp::Ne => (CmpOp::Eq, ku, true),
            CmpOp::Ge => (CmpOp::Ge, ku, false),
            CmpOp::Gt => {
                if ku == u64::MAX { return false; }
                (CmpOp::Ge, ku + 1, false)
            }
            CmpOp::Lt => {
                if ku == 0 { return false; }
                (CmpOp::Ge, ku, true)
            }
            CmpOp::Le => {
                if ku == u64::MAX { return true; }
                (CmpOp::Ge, ku + 1, true)
            }
        };
        let rhs = driver_bind_param(Scalar::U64(norm_k));
        let atom = driver_intern(ExprNode::Cmp(basis_op, self.id, rhs));
        let bit = driver_decide(atom);
        if invert { !bit } else { bit }
    }
}
impl PartialEq<usize> for Val<usize> {
    fn eq(&self, other: &usize) -> bool { self.cmp_usize(CmpOp::Eq, *other) }
    fn ne(&self, other: &usize) -> bool { self.cmp_usize(CmpOp::Ne, *other) }
}
impl PartialOrd<usize> for Val<usize> {
    fn partial_cmp(&self, other: &usize) -> Option<Ordering> {
        if self.lt(other) { Some(Ordering::Less) }
        else if self.eq(other) { Some(Ordering::Equal) }
        else { Some(Ordering::Greater) }
    }
    fn lt(&self, other: &usize) -> bool { self.cmp_usize(CmpOp::Lt, *other) }
    fn le(&self, other: &usize) -> bool { self.cmp_usize(CmpOp::Le, *other) }
    fn gt(&self, other: &usize) -> bool { self.cmp_usize(CmpOp::Gt, *other) }
    fn ge(&self, other: &usize) -> bool { self.cmp_usize(CmpOp::Ge, *other) }
}

impl PartialEq<u64> for Val<u64> {
    fn eq(&self, other: &u64) -> bool {
        let rhs = driver_bind_param(Scalar::U64(*other));
        driver_decide(driver_intern(ExprNode::Cmp(CmpOp::Eq, self.id, rhs)))
    }
    fn ne(&self, other: &u64) -> bool { !self.eq(other) }
}
impl PartialOrd<u64> for Val<u64> {
    fn partial_cmp(&self, other: &u64) -> Option<Ordering> {
        if self.lt(other) { Some(Ordering::Less) }
        else if self.eq(other) { Some(Ordering::Equal) }
        else { Some(Ordering::Greater) }
    }
    fn ge(&self, other: &u64) -> bool {
        let rhs = driver_bind_param(Scalar::U64(*other));
        driver_decide(driver_intern(ExprNode::Cmp(CmpOp::Ge, self.id, rhs)))
    }
    fn lt(&self, other: &u64) -> bool { !self.ge(other) }
    fn gt(&self, other: &u64) -> bool {
        if *other == u64::MAX { return false; }
        self.ge(&(other + 1))
    }
    fn le(&self, other: &u64) -> bool { !self.gt(other) }
}

// `Val<String>`: exact Rust `std` semantics — `.len()` is UTF-8 byte length; `.chars().count()` is scalar count!
impl PartialEq<&str> for Val<String> {
    fn eq(&self, other: &&str) -> bool {
        let rhs = driver_bind_param(Scalar::Str((*other).to_owned()));
        driver_decide(driver_intern(ExprNode::Cmp(CmpOp::Eq, self.id, rhs)))
    }
    fn ne(&self, other: &&str) -> bool { !self.eq(other) }
}
impl Val<String> {
    pub fn starts_with(self, prefix: &str) -> bool {
        let pid = driver_alloc_param_id(Scalar::Str(prefix.to_owned()));
        driver_decide(driver_intern(ExprNode::StartsWith(self.id, pid)))
    }
    pub fn trim(self) -> Val<String> {
        Val::new(driver_intern(ExprNode::Trim(self.id)))
    }
    /// Exact Rust `str::len()` semantics: UTF-8 byte length (`"é".len() == 2`).
    pub fn len(self) -> Val<usize> {
        Val::new(driver_intern(ExprNode::ByteLen(self.id)))
    }
    pub fn is_empty(self) -> bool {
        self.len() == 0usize
    }
    /// Exact Rust `str::chars()` iterator proxy (`p.name.chars().count()`).
    pub fn chars(self) -> CharsVal {
        CharsVal { str_id: self.id }
    }
}

// Null-safe `Val<Option<T>>`
impl<T> Val<Option<T>> {
    pub fn is_none(self) -> bool {
        driver_decide(driver_intern(ExprNode::IsNull(self.id)))
    }
    pub fn is_some(self) -> bool {
        !self.is_none()
    }
    pub fn is_some_and<F: Fn(Val<T>) -> bool>(self, f: F) -> bool {
        self.is_some() && f(Val::new(self.id))
    }
}
impl<T: IntoScalar> Val<Option<T>> {
    pub fn unwrap_or(self, fallback: T) -> Val<T> {
        let fb = driver_bind_param(fallback.into_scalar());
        Val::new(driver_intern(ExprNode::Coalesce(self.id, fb)))
    }
}
impl PartialEq<Option<i64>> for Val<Option<i64>> {
    fn eq(&self, other: &Option<i64>) -> bool {
        match other {
            None => self.is_none(),
            Some(v) => {
                let rhs = driver_bind_param(Scalar::I64(*v));
                driver_decide(driver_intern(ExprNode::EqNullable(self.id, rhs)))
            }
        }
    }
    fn ne(&self, other: &Option<i64>) -> bool { !self.eq(other) }
}
impl PartialEq<Option<&str>> for Val<Option<String>> {
    fn eq(&self, other: &Option<&str>) -> bool {
        match other {
            None => self.is_none(),
            Some(s) => {
                let rhs = driver_bind_param(Scalar::Str((*s).to_owned()));
                driver_decide(driver_intern(ExprNode::EqNullable(self.id, rhs)))
            }
        }
    }
    fn ne(&self, other: &Option<&str>) -> bool { !self.eq(other) }
}

// ============================================================================
// PRODUCT PROXY & COMPILE-TIME BRANCH CAP (`<= 64`)
// ============================================================================

pub struct ProductProxy {
    pub id: Val<u64>,
    pub tenant_id: Val<u64>,
    pub name: Val<String>,
    pub category: Val<String>,
    pub available: bool,
    pub featured: bool,
    pub adult_only: Val<bool>, // #[linq(val)] cold boolean flag
    pub tier: Tier,
    pub price: Val<i64>,
    pub discount: Val<Option<i64>>,
    pub tag: Val<Option<String>>,
}

pub const PRODUCT_STATIC_BRANCH_STATES: usize =
    <bool as LinqField>::BRANCH_STATES
    * <bool as LinqField>::BRANCH_STATES
    * 1 // #[linq(val)] adult_only
    * <Tier as LinqField>::BRANCH_STATES; // 2 * 2 * 1 * 3 = 12 <= 64

const _: () = assert!(PRODUCT_STATIC_BRANCH_STATES <= MAX_STATIC_BRANCH_STATES);

pub(crate) fn make_product_proxy(arena: &mut PlanArena, bools: [bool; 2], tier: Tier) -> ProductProxy {
    ProductProxy {
        id: Val::new(arena.intern(ExprNode::Field(Product::F_ID))),
        tenant_id: Val::new(arena.intern(ExprNode::Field(Product::F_TENANT_ID))),
        name: Val::new(arena.intern(ExprNode::Field(Product::F_NAME))),
        category: Val::new(arena.intern(ExprNode::Field(Product::F_CATEGORY))),
        available: bools[0],
        featured: bools[1],
        adult_only: Val::new(arena.intern(ExprNode::Field(Product::F_ADULT_ONLY))),
        tier,
        price: Val::new(arena.intern(ExprNode::Field(Product::F_PRICE))),
        discount: Val::new(arena.intern(ExprNode::Field(Product::F_DISCOUNT))),
        tag: Val::new(arena.intern(ExprNode::Field(Product::F_TAG))),
    }
}

// ============================================================================
// MULTI-VALUED DECISION DIAGRAM (MDD) & CANONICALIZER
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

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum CanonicalVar {
    Binary(ExprId),
    Tier(FieldId),
}

struct MddTable {
    nodes: Vec<MddNode>,
    dedup: HashMap<MddNode, MddId>,
}

impl MddTable {
    fn new() -> Self {
        let mut t = Self { nodes: Vec::new(), dedup: HashMap::new() };
        t.intern(MddNode::BoolTerm(false));
        t.intern(MddNode::BoolTerm(true));
        t
    }
    fn false_id(&self) -> MddId { MddId(0) }
    fn true_id(&self) -> MddId { MddId(1) }

    fn intern(&mut self, node: MddNode) -> MddId {
        if let Some(&id) = self.dedup.get(&node) { return id; }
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
        if branches[0] == branches[1] && branches[1] == branches[2] { return branches[0]; }
        self.intern(MddNode::EnumTier { field, branches })
    }

    fn collect_vars(&self, id: MddId, out: &mut Vec<CanonicalVar>) {
        match &self.nodes[id.0 as usize] {
            MddNode::BoolTerm(_) | MddNode::ExprTerm(_) => {}
            MddNode::Binary { cond, low, high } => {
                let v = CanonicalVar::Binary(*cond);
                if !out.contains(&v) { out.push(v); }
                self.collect_vars(*low, out);
                self.collect_vars(*high, out);
            }
            MddNode::EnumTier { field, branches } => {
                let v = CanonicalVar::Tier(*field);
                if !out.contains(&v) { out.push(v); }
                for &b in branches { self.collect_vars(b, out); }
            }
        }
    }

    fn cofactor_binary(&mut self, id: MddId, target: ExprId, val: bool) -> MddId {
        match self.nodes[id.0 as usize].clone() {
            MddNode::BoolTerm(_) | MddNode::ExprTerm(_) => id,
            MddNode::Binary { cond, low, high } => {
                if cond == target {
                    if val { high } else { low }
                } else {
                    let l = self.cofactor_binary(low, target, val);
                    let h = self.cofactor_binary(high, target, val);
                    self.mk_binary(cond, l, h)
                }
            }
            MddNode::EnumTier { field, branches } => {
                let b0 = self.cofactor_binary(branches[0], target, val);
                let b1 = self.cofactor_binary(branches[1], target, val);
                let b2 = self.cofactor_binary(branches[2], target, val);
                self.mk_tier(field, [b0, b1, b2])
            }
        }
    }

    fn cofactor_tier(&mut self, id: MddId, target: FieldId, idx: usize) -> MddId {
        match self.nodes[id.0 as usize].clone() {
            MddNode::BoolTerm(_) | MddNode::ExprTerm(_) => id,
            MddNode::Binary { cond, low, high } => {
                let l = self.cofactor_tier(low, target, idx);
                let h = self.cofactor_tier(high, target, idx);
                self.mk_binary(cond, l, h)
            }
            MddNode::EnumTier { field, branches } => {
                if field == target {
                    branches[idx]
                } else {
                    let b0 = self.cofactor_tier(branches[0], target, idx);
                    let b1 = self.cofactor_tier(branches[1], target, idx);
                    let b2 = self.cofactor_tier(branches[2], target, idx);
                    self.mk_tier(field, [b0, b1, b2])
                }
            }
        }
    }

    fn canonicalize_order(&mut self, root: MddId, arena: &PlanArena) -> MddId {
        let mut vars = Vec::new();
        self.collect_vars(root, &mut vars);
        // Do NOT reorder across fallible arithmetic predicates (preserves guard-before-div short-circuiting!)
        let has_fallible = vars.iter().any(|v| matches!(v, CanonicalVar::Binary(e) if arena.is_fallible(*e)));
        if !has_fallible {
            vars.sort_by_key(|v| match *v {
                CanonicalVar::Binary(eid) => arena.canonical_sort_key(eid),
                CanonicalVar::Tier(fid) => (fid.0, 2u8, 1u64 << fid.0, String::new()),
            });
        }

        fn rebuild(
            idx: usize,
            cur: MddId,
            vars: &[CanonicalVar],
            tbl: &mut MddTable,
            memo: &mut HashMap<(usize, MddId), MddId>,
        ) -> MddId {
            if idx == vars.len()
                || matches!(tbl.nodes[cur.0 as usize], MddNode::BoolTerm(_) | MddNode::ExprTerm(_))
            {
                return cur;
            }
            if let Some(&c) = memo.get(&(idx, cur)) {
                return c;
            }
            let res = match vars[idx] {
                CanonicalVar::Binary(cond) => {
                    let l_sub = tbl.cofactor_binary(cur, cond, false);
                    let h_sub = tbl.cofactor_binary(cur, cond, true);
                    let l = rebuild(idx + 1, l_sub, vars, tbl, memo);
                    let h = rebuild(idx + 1, h_sub, vars, tbl, memo);
                    tbl.mk_binary(cond, l, h)
                }
                CanonicalVar::Tier(fid) => {
                    let b0 = tbl.cofactor_tier(cur, fid, 0);
                    let b1 = tbl.cofactor_tier(cur, fid, 1);
                    let b2 = tbl.cofactor_tier(cur, fid, 2);
                    let r0 = rebuild(idx + 1, b0, vars, tbl, memo);
                    let r1 = rebuild(idx + 1, b1, vars, tbl, memo);
                    let r2 = rebuild(idx + 1, b2, vars, tbl, memo);
                    tbl.mk_tier(fid, [r0, r1, r2])
                }
            };
            memo.insert((idx, cur), res);
            res
        }

        let mut memo = HashMap::new();
        rebuild(0, root, &vars, self, &mut memo)
    }

    fn to_bool_expr(&self, id: MddId, arena: &mut PlanArena) -> ExprId {
        match &self.nodes[id.0 as usize] {
            MddNode::BoolTerm(b) => arena.intern(ExprNode::ConstBool(*b)),
            MddNode::ExprTerm(e) => *e,
            MddNode::Binary { cond, low, high } => {
                let f = self.false_id();
                let t = self.true_id();
                if *low == f && *high == t {
                    *cond
                } else if *low == t && *high == f {
                    arena.mk_negated(*cond)
                } else if *low == f {
                    let h = self.to_bool_expr(*high, arena);
                    arena.mk_and(*cond, h)
                } else if *high == f {
                    let nc = arena.mk_negated(*cond);
                    let l = self.to_bool_expr(*low, arena);
                    arena.mk_and(nc, l)
                } else if *low == t {
                    let nc = arena.mk_negated(*cond);
                    let h = self.to_bool_expr(*high, arena);
                    Self::mk_or(arena, nc, h)
                } else if *high == t {
                    let l = self.to_bool_expr(*low, arena);
                    Self::mk_or(arena, *cond, l)
                } else {
                    let h = self.to_bool_expr(*high, arena);
                    let pos = arena.mk_and(*cond, h);
                    let nc = arena.mk_negated(*cond);
                    let l = self.to_bool_expr(*low, arena);
                    let neg = arena.mk_and(nc, l);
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
                for (child, mut variants) in groups {
                    variants.sort();
                    let tier_cond = if variants.len() == 1 {
                        let lhs = arena.intern(ExprNode::Field(*field));
                        let rhs = arena.bind_param(Scalar::Tier(variants[0]));
                        arena.intern(ExprNode::Cmp(CmpOp::Eq, lhs, rhs))
                    } else {
                        let list = Scalar::List(variants.into_iter().map(Scalar::Tier).collect());
                        let pid = arena.alloc_param_id(list);
                        arena.intern(ExprNode::InSet(*field, pid))
                    };
                    if child == self.true_id() {
                        disjuncts.push(tier_cond);
                    } else {
                        let sub = self.to_bool_expr(child, arena);
                        disjuncts.push(arena.mk_and(tier_cond, sub));
                    }
                }
                if disjuncts.len() == 1 { disjuncts[0] } else { arena.intern(ExprNode::Or(disjuncts)) }
            }
        }
    }

    fn to_value_expr(&mut self, id: MddId, arena: &mut PlanArena) -> ExprId {
        let canon = self.canonicalize_order(id, arena);
        if let MddNode::ExprTerm(e) = self.nodes[canon.0 as usize] {
            return e;
        }
        let mut counts: Vec<(ExprId, usize)> = Vec::new();
        self.count_terminals(canon, &mut counts);
        counts.sort_by(|a, b| b.1.cmp(&a.1));
        let else_expr = counts[0].0;

        let mut arms = Vec::new();
        for &(target_expr, _) in &counts[1..] {
            let cond_mdd = self.project_target_to_bool(canon, target_expr);
            let canon_cond = self.canonicalize_order(cond_mdd, arena);
            let cond_ast = self.to_bool_expr(canon_cond, arena);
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

    fn mk_or(arena: &mut PlanArena, a: ExprId, b: ExprId) -> ExprId {
        let mut flat = Vec::new();
        for x in [a, b] {
            match arena.node(x).clone() {
                ExprNode::ConstBool(true) => return arena.intern(ExprNode::ConstBool(true)),
                ExprNode::ConstBool(false) => {}
                ExprNode::Or(existing) => flat.extend(existing),
                _ => flat.push(x),
            }
        }
        if flat.is_empty() {
            return arena.intern(ExprNode::ConstBool(false));
        }
        if !flat.iter().any(|&e| arena.is_fallible(e)) {
            flat.sort_by_key(|&eid| arena.canonical_sort_key(eid));
        }
        flat.dedup();
        if flat.len() == 1 { flat[0] } else { arena.intern(ExprNode::Or(flat)) }
    }
}

fn trace_product_mdds<Out, F, MapOut>(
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
        let mut ctx = d.borrow_mut();
        ctx.arena = arena.clone();
        ctx.choices.clear();
        ctx.prefix_atoms.clear();
        ctx.cursor = 0;
        ctx.recorded_atoms.clear();
        ctx.total_decisions = 0;
    });

    let bool_exprs = [
        driver_intern(ExprNode::Field(Product::F_AVAILABLE)),
        driver_intern(ExprNode::Field(Product::F_FEATURED)),
    ];

    fn step_static<Out, F, MapOut>(
        idx: usize,
        bools: &mut [bool; 2],
        bool_exprs: &[ExprId; 2],
        arity: usize,
        mdd: &mut MddTable,
        f: &F,
        map_out: &MapOut,
    ) -> Vec<MddId>
    where
        F: Fn(&ProductProxy) -> Out,
        MapOut: Fn(&Out, &mut MddTable) -> Vec<MddId>,
    {
        if idx < 2 {
            bools[idx] = false;
            let low = step_static(idx + 1, bools, bool_exprs, arity, mdd, f, map_out);
            bools[idx] = true;
            let high = step_static(idx + 1, bools, bool_exprs, arity, mdd, f, map_out);
            (0..arity).map(|c| mdd.mk_binary(bool_exprs[idx], low[c], high[c])).collect()
        } else {
            let mut tier_cols = vec![[MddId(0); 3]; arity];
            for (t_idx, &tier) in Tier::ALL.iter().enumerate() {
                let proxy = DRIVER.with(|d| make_product_proxy(&mut d.borrow_mut().arena, *bools, tier));
                let mut choices = Vec::new();
                let mut prefix_atoms = Vec::new();
                let res = step_dynamic(0, &proxy, &mut choices, &mut prefix_atoms, arity, mdd, f, map_out);
                for c in 0..arity {
                    tier_cols[c][t_idx] = res[c];
                }
            }
            (0..arity).map(|c| mdd.mk_tier(Product::F_TIER, tier_cols[c])).collect()
        }
    }

    fn step_dynamic<Out, F, MapOut>(
        depth: usize,
        proxy: &ProductProxy,
        choices: &mut Vec<bool>,
        prefix_atoms: &mut Vec<ExprId>,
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
            let mut ctx = d.borrow_mut();
            ctx.choices.clear();
            ctx.choices.extend_from_slice(choices);
            ctx.prefix_atoms.clear();
            ctx.prefix_atoms.extend_from_slice(prefix_atoms);
            ctx.cursor = 0;
            ctx.recorded_atoms.clear();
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
            prefix_atoms.push(split_atom);
            let r = step_dynamic(depth + 1, proxy, choices, prefix_atoms, arity, mdd, f, map_out);
            prefix_atoms.pop();
            choices.pop();
            r
        };

        choices.push(true);
        prefix_atoms.push(split_atom);
        let high = step_dynamic(depth + 1, proxy, choices, prefix_atoms, arity, mdd, f, map_out);
        prefix_atoms.pop();
        choices.pop();

        (0..arity).map(|c| mdd.mk_binary(split_atom, low[c], high[c])).collect()
    }

    let mut bools = [false; 2];
    let roots = step_static(0, &mut bools, &bool_exprs, arity, mdd, f, map_out);
    *arena = DRIVER.with(|d| d.borrow().arena.clone());
    roots
}

pub fn capture_predicate<F: Fn(&ProductProxy) -> bool>(arena: &mut PlanArena, f: F) -> ExprId {
    let mut mdd = MddTable::new();
    let roots = trace_product_mdds(arena, &mut mdd, 1, &f, &|&b, tbl| {
        vec![if b { tbl.true_id() } else { tbl.false_id() }]
    });
    let canon = mdd.canonicalize_order(roots[0], arena);
    mdd.to_bool_expr(canon, arena)
}

pub fn capture_projections<Out, F, Extract>(
    arena: &mut PlanArena,
    arity: usize,
    f: F,
    extract: Extract,
) -> Vec<ExprId>
where
    F: Fn(&ProductProxy) -> Out,
    Extract: Fn(&Out) -> Vec<ExprId>,
{
    let mut mdd = MddTable::new();
    let roots = trace_product_mdds(arena, &mut mdd, arity, &f, &|out, tbl| {
        extract(out).into_iter().map(|eid| tbl.intern(MddNode::ExprTerm(eid))).collect()
    });
    roots.into_iter().map(|r| mdd.to_value_expr(r, arena)).collect()
}

pub fn capture_sort_specs<K, F, Collect>(arena: &mut PlanArena, f: F, collect: Collect) -> Vec<SortSpec>
where
    F: Fn(&ProductProxy) -> K,
    Collect: FnOnce(K) -> Vec<SortSpec>,
{
    DRIVER.with(|d| d.borrow_mut().arena = arena.clone());
    let proxy = DRIVER.with(|d| make_product_proxy(&mut d.borrow_mut().arena, [false; 2], Tier::Standard));
    let keys = f(&proxy);
    *arena = DRIVER.with(|d| d.borrow().arena.clone());
    collect(keys)
}

// SPIKE PATCH 1: `IntoScalar` is used by `Val<Option<T>>::unwrap_or` but was not defined in the archive.
pub trait IntoScalar { fn into_scalar(self) -> Scalar; }
impl IntoScalar for i64 { fn into_scalar(self) -> Scalar { Scalar::I64(self) } }
impl IntoScalar for u64 { fn into_scalar(self) -> Scalar { Scalar::U64(self) } }
impl IntoScalar for String { fn into_scalar(self) -> Scalar { Scalar::Str(self) } }
