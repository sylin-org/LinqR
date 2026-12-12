//! Concolic capture of unadorned closures: the `Val<T>` proxy values that mirror `std`
//! operators and methods, the path tracer that replays a closure over every decision, and the
//! multi-valued decision diagram (MDD) that reduces the recorded outcomes to one expression.

use crate::expression::{self, ops, Cap, Ex, NumSem, OrdSem};
use crate::ir::*;
use std::cell::{Cell, RefCell};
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
impl LinqField for i64 {
    type Proxy = Val<i64>;
    const BRANCH_STATES: usize = 1;
}
impl LinqField for u64 {
    type Proxy = Val<u64>;
    const BRANCH_STATES: usize = 1;
}
impl LinqField for usize {
    type Proxy = Val<usize>;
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

    fn expr(self) -> Ex<T> { Ex::new(self.id) }
}

impl<T: OrdSem> Val<T> {
    pub fn between(self, lo: T, hi: T) -> bool {
        probe(|a| self.expr().between(a, lo, hi))
    }
}

impl<T: ColumnType> Val<T> {
    /// Match a member of a supplied list on a direct column.
    pub fn is_in(self, values: impl AsRef<[T]>) -> bool {
        let values = values.as_ref().iter().map(T::to_scalar).collect();
        probe(|a| Ex::new(expression::in_set(a, self.id, values)))
    }
}

/// Mirror for `p.name.chars().count()`, distinct from `p.name.len()` (UTF-8 octets).
#[derive(Clone, Copy)]
pub struct CharsVal {
    pub str_id: ExprId,
}

impl CharsVal {
    pub fn count(self) -> Val<usize> {
        build(|a| Ex::<String>::new(self.str_id).chars(a).count(a))
    }
}

#[derive(Default)]
struct DriverCtx {
    arena: PlanArena,
    /// Decisions forced by the current replay path, checked as the closure reaches them.
    prefix: Vec<(ExprId, bool)>,
    cursor: usize,
    /// The next fork to explore. Later decisions in this probe take their default false path.
    next_atom: Option<ExprId>,
    total_decisions: usize,
}

/// Installs a fresh `DriverCtx` for one capture call and restores any enclosing capture on exit,
/// including during unwinds.
struct DriverScope<'a> {
    arena: &'a mut PlanArena,
    saved: DriverCtx,
}

impl<'a> DriverScope<'a> {
    fn enter(arena: &'a mut PlanArena) -> Self {
        let fresh = DriverCtx {
            arena: std::mem::take(arena),
            ..DriverCtx::default()
        };
        let saved = DRIVER.with_borrow_mut(|ctx| std::mem::replace(ctx, fresh));
        Self { arena, saved }
    }
}

impl Drop for DriverScope<'_> {
    fn drop(&mut self) {
        let finished = DRIVER.with_borrow_mut(|ctx| {
            std::mem::replace(ctx, std::mem::take(&mut self.saved))
        });
        *self.arena = finished.arena;
    }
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

fn build<T>(make: impl FnOnce(&mut PlanArena) -> Ex<T>) -> Val<T> {
    Val::new(DRIVER.with_borrow_mut(|ctx| make(&mut ctx.arena).id))
}

fn probe(make: impl FnOnce(&mut PlanArena) -> Ex<bool>) -> bool {
    build(make).is_true()
}

pub(crate) fn driver_decide(atom: ExprId) -> bool {
    DRIVER.with_borrow_mut(|ctx| {
        let idx = ctx.cursor;
        ctx.cursor = ctx.cursor.saturating_add(1);
        ctx.total_decisions = ctx.total_decisions.saturating_add(1);
        // A probe must return normally in every panic profile. Even after a refusal, keep
        // its scheduled choices and the usual false default for all unscheduled decisions.
        if ctx.total_decisions > MAX_TOTAL_DECISIONS {
            ctx.arena.refuse(CaptureError::TotalDecisions);
        } else if idx >= MAX_DECISIONS_PER_PROBE {
            ctx.arena.refuse(CaptureError::DecisionsPerProbe);
        }
        if let Some(&(expected, choice)) = ctx.prefix.get(idx) {
            if expected != atom { ctx.arena.refuse(CaptureError::ReplayDrift); }
            choice
        } else {
            if idx == ctx.prefix.len() { ctx.next_atom = Some(atom); }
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
impl std::ops::Not for Val<bool> {
    type Output = bool;
    fn not(self) -> bool {
        self.is_false()
    }
}

// Operator overloads recover typed operands. Both capture modes build the same operations.
macro_rules! arithmetic {
    ($trait:ident, $op:ident) => {
        impl<T: NumSem> $trait for Val<T> {
            type Output = Self;
            fn $op(self, rhs: Self) -> Self {
                build(|a| ops::$op(a, self.expr(), rhs.expr()))
            }
        }
        impl<T: NumSem> $trait<T> for Val<T> {
            type Output = Self;
            fn $op(self, rhs: T) -> Self {
                build(|a| ops::$op(a, self.expr(), Cap(&rhs)))
            }
        }
    };
}
arithmetic!(Add, add);
arithmetic!(Sub, sub);
arithmetic!(Mul, mul);
arithmetic!(Div, div);

// A foreign operator with the literal on the left needs a concrete Rust type.
macro_rules! literal_arithmetic {
    ($t:ty, $($trait:ident $op:ident),+) => {$(
        impl $trait<Val<$t>> for $t {
            type Output = Val<$t>;
            fn $op(self, rhs: Val<$t>) -> Self::Output {
                build(|a| ops::$op(a, Cap(&self), rhs.expr()))
            }
        }
    )+};
}
literal_arithmetic!(i64, Div div);
literal_arithmetic!(crate::value::Decimal, Add add, Sub sub, Mul mul, Div div);
#[cfg(feature = "rust_decimal")]
literal_arithmetic!(rust_decimal::Decimal, Add add, Sub sub, Mul mul);

macro_rules! proxy_comparison {
    ($bound:ident, $rhs:ty, $other:ident, $operand:expr) => {
        impl<T: $bound> PartialEq<$rhs> for Val<T> {
            fn eq(&self, $other: &$rhs) -> bool {
                probe(|a| ops::eq(a, self.expr(), $operand))
            }
        }
        impl<T: OrdSem> PartialOrd<$rhs> for Val<T> {
            fn partial_cmp(&self, other: &$rhs) -> Option<Ordering> {
                if self.lt(other) { Some(Ordering::Less) }
                else if self.eq(other) { Some(Ordering::Equal) }
                else { Some(Ordering::Greater) }
            }
            fn lt(&self, $other: &$rhs) -> bool { probe(|a| ops::lt(a, self.expr(), $operand)) }
            fn le(&self, $other: &$rhs) -> bool { probe(|a| ops::le(a, self.expr(), $operand)) }
            fn gt(&self, $other: &$rhs) -> bool { probe(|a| ops::gt(a, self.expr(), $operand)) }
            fn ge(&self, $other: &$rhs) -> bool { probe(|a| ops::ge(a, self.expr(), $operand)) }
        }
    };
}
proxy_comparison!(OrdSem, T, other, Cap(other));
proxy_comparison!(ColumnType, Val<T>, other, other.expr());

macro_rules! reversed_comparison {
    ($($t:ty),+) => {$(
        impl PartialEq<crate::capture::Val<$t>> for $t {
            fn eq(&self, other: &crate::capture::Val<$t>) -> bool { other.eq(self) }
        }
        impl PartialOrd<crate::capture::Val<$t>> for $t {
            fn partial_cmp(&self, other: &crate::capture::Val<$t>) -> Option<std::cmp::Ordering> {
                other.partial_cmp(self).map(std::cmp::Ordering::reverse)
            }
            fn lt(&self, other: &crate::capture::Val<$t>) -> bool { other.gt(self) }
            fn le(&self, other: &crate::capture::Val<$t>) -> bool { other.ge(self) }
            fn gt(&self, other: &crate::capture::Val<$t>) -> bool { other.lt(self) }
            fn ge(&self, other: &crate::capture::Val<$t>) -> bool { other.le(self) }
        }
    )+};
}
pub(crate) use reversed_comparison;
reversed_comparison!(i64, i8, i16, i32, u8, u16, u32, f32, f64);

macro_rules! scalar_proxy {
    ($($t:ty),+) => {$(
        impl LinqField for $t {
            type Proxy = Val<$t>;
            const BRANCH_STATES: usize = 1;
        }
        impl IntoScalar for $t {
            fn into_scalar(self) -> Scalar { self.to_scalar() }
        }
    )+};
}
scalar_proxy!(i8, i16, i32, u8, u16, u32, f32, f64, char, Vec<u8>);

// Offer exactly one optional literal per column so bare None remains inferable.
// Text literals are borrowed, including Some("text").
impl<T: OrdSem> PartialEq<Option<T>> for Val<Option<T>> {
    fn eq(&self, other: &Option<T>) -> bool {
        probe(|a| ops::eq(a, self.expr(), Cap(other)))
    }
}
macro_rules! literal_equality {
    ($($col:ty => $rhs:ty),+ $(,)?) => {$(
        impl PartialEq<$rhs> for Val<$col> {
            fn eq(&self, other: &$rhs) -> bool { probe(|a| ops::eq(a, self.expr(), Cap(other))) }
        }
    )+};
}
literal_equality!(
    String => &str, String => String, Option<String> => Option<&str>,
    char => char, Option<char> => Option<char>,
    bool => bool, Option<bool> => Option<bool>,
    Vec<u8> => &[u8], Vec<u8> => Vec<u8>, Option<Vec<u8>> => Option<Vec<u8>>,
);
impl<const N: usize> PartialEq<&[u8; N]> for Val<Vec<u8>> {
    fn eq(&self, other: &&[u8; N]) -> bool { probe(|a| ops::eq(a, self.expr(), Cap(other))) }
}

impl Val<String> {
    /// Whole-text, case-sensitive wildcard match. A separator confines * and ? to
    /// one component, and a complete ** component spans zero or more components.
    pub fn matches_pattern(self, pattern: &str, separator: Option<char>) -> bool {
        probe(|a| self.expr().matches_pattern(a, pattern, separator))
    }
    pub fn starts_with(self, prefix: &str) -> bool {
        probe(|a| self.expr().starts_with(a, prefix))
    }
    pub fn contains(self, needle: &str) -> bool {
        probe(|a| self.expr().contains(a, needle))
    }
    /// Tests whether at least `minimum` entries in `needles` occur in this text.
    /// Like `str::contains`, this is case sensitive and an empty needle always matches.
    /// Repeated needles contribute once per occurrence in the input.
    pub fn contains_at_least<N: AsRef<str>>(
        self,
        needles: impl IntoIterator<Item = N>,
        minimum: usize,
    ) -> bool {
        let terms = expression::capture_needles(needles);
        probe(|a| Ex::new(expression::contains_at_least(a, self.id, terms, minimum)))
    }
    pub fn trim(self) -> Val<String> {
        build(|a| self.expr().trim(a))
    }
    /// Rust `str::len()` semantics: UTF-8 byte length (`"é".len() == 2`).
    pub fn len(self) -> Val<usize> {
        build(|a| self.expr().len(a))
    }
    pub fn is_empty(self) -> bool {
        probe(|a| self.expr().is_empty(a))
    }
    /// Rust `str::chars()` iterator proxy (`p.name.chars().count()`).
    pub fn chars(self) -> CharsVal {
        CharsVal { str_id: self.id }
    }
    pub fn as_str(self) -> Val<String> {
        self
    }
    pub fn to_string(self) -> Val<String> {
        self
    }
    pub fn to_owned(self) -> Val<String> {
        self
    }
}

impl<T> Val<Option<T>> {
    pub fn is_none(self) -> bool {
        probe(|a| self.expr().is_none(a))
    }
    pub fn is_some(self) -> bool {
        !self.is_none()
    }
    pub fn is_some_and<F: Fn(Val<T>) -> bool>(self, f: F) -> bool {
        self.is_some() && f(Val::new(self.id))
    }
}
impl<T: ColumnType> Val<Option<T>> {
    pub fn unwrap_or(self, fallback: T) -> Val<T> {
        build(|a| self.expr().unwrap_or(a, fallback))
    }
}

// ============================================================================
// Multi-valued decision diagram (MDD) and canonicalizer
// ============================================================================
//
// The tracer is generic over the entity: the static dimensions come from
// `Queryable::STATIC_DIMS`, and an enum node has one branch per variant of its enum.
// The `<= 64` static-state cap is asserted at compile time by `#[derive(Queryable)]`.

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct MddId(u32);

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
enum MddNode {
    BoolTerm(bool),
    ExprTerm(ExprId),
    Binary { cond: ExprId, low: MddId, high: MddId },
    Multi { field: FieldId, variants: &'static [&'static str], branches: Vec<MddId> },
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum CanonicalVar {
    Binary(ExprId),
    Multi(FieldId, &'static [&'static str]),
}

struct MddTable {
    nodes: Vec<MddNode>,
    dedup: HashMap<MddNode, MddId>,
    work_left: Cell<usize>,
    has_fallible_conditions: bool,
}

impl MddTable {
    fn new() -> Self {
        Self {
            nodes: vec![MddNode::BoolTerm(false), MddNode::BoolTerm(true)],
            dedup: HashMap::new(),
            work_left: Cell::new(MAX_TOTAL_DECISIONS * MAX_DECISIONS_PER_PROBE),
            has_fallible_conditions: false,
        }
    }
    fn exhausted(&self) -> bool { self.work_left.get() == 0 }
    fn step(&self) -> bool {
        let remaining = self.work_left.get();
        self.work_left.set(remaining.saturating_sub(1));
        remaining != 0
    }
    fn false_id(&self) -> MddId { MddId(0) }
    fn true_id(&self) -> MddId { MddId(1) }

    fn intern(&mut self, node: MddNode) -> MddId {
        // Small diagrams already have all their keys in the node vector. Only build the
        // second index when the diagram grows, preserving IDs across the transition.
        const LINEAR_LIMIT: usize = 8;
        if self.dedup.is_empty() {
            if let Some(i) = self.nodes.iter().position(|n| n == &node) { return MddId(i as u32); }
            if self.nodes.len() < LINEAR_LIMIT {
                let id = MddId(self.nodes.len() as u32);
                self.nodes.push(node);
                return id;
            }
            self.dedup.extend(self.nodes.iter().cloned().enumerate().map(|(i, n)| (n, MddId(i as u32))));
        }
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

    // Native flags are probed outside symbolic decisions. If both traces start with
    // the same decision, that test is unconditional. Emit it once before the flag.
    fn join_traces(&mut self, flag: ExprId, low: MddId, high: MddId) -> MddId {
        if self.has_fallible_conditions && low != high {
            if let (
                MddNode::Binary { cond, low: ll, high: lh },
                MddNode::Binary { cond: other, low: hl, high: hh },
            ) = (&self.nodes[low.0 as usize], &self.nodes[high.0 as usize]) {
                if cond == other {
                    let (cond, ll, lh, hl, hh) = (*cond, *ll, *lh, *hl, *hh);
                    let low = self.mk_binary(flag, ll, hl);
                    let high = self.mk_binary(flag, lh, hh);
                    return self.intern(MddNode::Binary { cond, low, high });
                }
            }
        }
        self.mk_binary(flag, low, high)
    }

    fn mk_multi(&mut self, field: FieldId, variants: &'static [&'static str], branches: Vec<MddId>) -> MddId {
        if branches.iter().all(|b| *b == branches[0]) { return branches[0]; }
        self.intern(MddNode::Multi { field, variants, branches })
    }

    fn collect_vars(&self, id: MddId, out: &mut Vec<CanonicalVar>) {
        if !self.step() { return; }
        match &self.nodes[id.0 as usize] {
            MddNode::BoolTerm(_) | MddNode::ExprTerm(_) => {}
            MddNode::Binary { cond, low, high } => {
                let v = CanonicalVar::Binary(*cond);
                if !out.contains(&v) { out.push(v); }
                self.collect_vars(*low, out);
                self.collect_vars(*high, out);
            }
            MddNode::Multi { field, variants, branches } => {
                let v = CanonicalVar::Multi(*field, variants);
                if !out.contains(&v) { out.push(v); }
                for &b in branches { self.collect_vars(b, out); }
            }
        }
    }

    fn cofactor_binary(&mut self, id: MddId, target: ExprId, val: bool) -> MddId {
        if !self.step() { return self.false_id(); }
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
            MddNode::Multi { field, variants, branches } => {
                let bs = branches.into_iter().map(|b| self.cofactor_binary(b, target, val)).collect();
                self.mk_multi(field, variants, bs)
            }
        }
    }

    fn cofactor_multi(&mut self, id: MddId, target: FieldId, idx: usize) -> MddId {
        if !self.step() { return self.false_id(); }
        match self.nodes[id.0 as usize].clone() {
            MddNode::BoolTerm(_) | MddNode::ExprTerm(_) => id,
            MddNode::Binary { cond, low, high } => {
                let l = self.cofactor_multi(low, target, idx);
                let h = self.cofactor_multi(high, target, idx);
                self.mk_binary(cond, l, h)
            }
            MddNode::Multi { field, variants, branches } => {
                if field == target {
                    branches[idx]
                } else {
                    let bs = branches.into_iter().map(|b| self.cofactor_multi(b, target, idx)).collect();
                    self.mk_multi(field, variants, bs)
                }
            }
        }
    }

    fn canonicalize_order(&mut self, root: MddId, arena: &PlanArena) -> MddId {
        // Rebuilding by cofactors can move a guard or a checked condition ahead of the
        // branch that originally reached it, even when variables are in discovery order.
        if self.has_fallible_conditions { return root; }
        let terminal = |id: MddId| matches!(self.nodes[id.0 as usize], MddNode::BoolTerm(_) | MddNode::ExprTerm(_));
        let already_ordered = match &self.nodes[root.0 as usize] {
            MddNode::Binary { low, high, .. } => terminal(*low) && terminal(*high),
            MddNode::Multi { branches, .. } => branches.iter().copied().all(terminal),
            _ => true,
        };
        if already_ordered { return root; }
        let mut vars = Vec::new();
        self.collect_vars(root, &mut vars);
        // Allocation-free canonical variable order.
        let prefix = |v: &CanonicalVar| match *v {
            CanonicalVar::Binary(eid) => arena.canonical_prefix(eid),
            CanonicalVar::Multi(fid, _) => (fid.0, 2u8, 1u64.checked_shl(u32::from(fid.0)).unwrap_or(0)),
        };
        vars.sort_by(|x, y| {
            prefix(x).cmp(&prefix(y)).then_with(|| match (x, y) {
                (CanonicalVar::Binary(a), CanonicalVar::Binary(b)) => arena.cmp_structural(*a, *b),
                (CanonicalVar::Multi(..), CanonicalVar::Binary(_)) => Ordering::Less,
                (CanonicalVar::Binary(_), CanonicalVar::Multi(..)) => Ordering::Greater,
                (CanonicalVar::Multi(a, _), CanonicalVar::Multi(b, _)) => a.cmp(b),
            })
        });

        fn rebuild(
            idx: usize,
            cur: MddId,
            vars: &[CanonicalVar],
            tbl: &mut MddTable,
            memo: &mut HashMap<(usize, MddId), MddId>,
        ) -> MddId {
            if !tbl.step() { return tbl.false_id(); }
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
                CanonicalVar::Multi(fid, variants) => {
                    let mut bs = Vec::with_capacity(variants.len());
                    for i in 0..variants.len() {
                        let sub = tbl.cofactor_multi(cur, fid, i);
                        bs.push(rebuild(idx + 1, sub, vars, tbl, memo));
                    }
                    tbl.mk_multi(fid, variants, bs)
                }
            };
            memo.insert((idx, cur), res);
            res
        }

        let mut memo = HashMap::new();
        rebuild(0, root, &vars, self, &mut memo)
    }

    fn to_bool_expr(&self, id: MddId, arena: &mut PlanArena) -> ExprId {
        if let Some(error) = arena.capture_error() { return arena.refuse(error); }
        if !self.step() { return arena.refuse(CaptureError::DecisionDiagram); }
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
                } else if low == high {
                    let value = self.to_bool_expr(*low, arena);
                    arena.intern(ExprNode::CaseWhen { arms: vec![(*cond, value)], else_expr: value })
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
                    arena.mk_or(nc, h)
                } else if *high == t {
                    let l = self.to_bool_expr(*low, arena);
                    arena.mk_or(*cond, l)
                } else if self.has_fallible_conditions {
                    let h = self.to_bool_expr(*high, arena);
                    let l = self.to_bool_expr(*low, arena);
                    arena.intern(ExprNode::CaseWhen { arms: vec![(*cond, h)], else_expr: l })
                } else {
                    let h = self.to_bool_expr(*high, arena);
                    let pos = arena.mk_and(*cond, h);
                    let nc = arena.mk_negated(*cond);
                    let l = self.to_bool_expr(*low, arena);
                    let neg = arena.mk_and(nc, l);
                    arena.mk_or(pos, neg)
                }
            }
            MddNode::Multi { field, variants, branches } => {
                // Group variants (kept in declaration order) by the sub-diagram they lead to.
                let sym = |i: usize| Scalar::Sym(SymVal { ord: i as u16, variants });
                let mut groups: Vec<(MddId, Vec<usize>)> = Vec::new();
                for (i, &child) in branches.iter().enumerate() {
                    if child == self.false_id() { continue; }
                    if let Some(g) = groups.iter_mut().find(|(c, _)| *c == child) {
                        g.1.push(i);
                    } else {
                        groups.push((child, vec![i]));
                    }
                }
                if groups.is_empty() {
                    return arena.intern(ExprNode::ConstBool(false));
                }
                let mut disjuncts = Vec::new();
                for (child, names) in groups {
                    let lhs = arena.intern(ExprNode::Field(*field));
                    let enum_cond = if names.len() == 1 {
                        let rhs = arena.bind_param(sym(names[0]));
                        arena.compare(CmpOp::Eq, lhs, rhs)
                    } else {
                        expression::in_set(arena, lhs, names.into_iter().map(sym).collect())
                    };
                    if child == self.true_id() {
                        disjuncts.push(enum_cond);
                    } else {
                        let sub = self.to_bool_expr(child, arena);
                        disjuncts.push(arena.mk_and(enum_cond, sub));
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
        // A slot whose every outcome is a native `bool` is a
        // predicate, so `|p| p.available` reduces to the column and `|p| p.price > 10` to the
        // comparison, not to `CASE WHEN .. THEN TRUE ELSE FALSE`.
        if !self.has_expr_term(canon) {
            return self.to_bool_expr(canon, arena);
        }
        if self.has_fallible_conditions {
            return self.to_ordered_value_expr(canon, arena);
        }
        // A native enum field returned as is: every branch of its node yields that branch's own
        // variant, which is the column itself.
        if let MddNode::Multi { field, variants, branches } = &self.nodes[canon.0 as usize] {
            let identity = branches.iter().enumerate().all(|(i, b)| match self.nodes[b.0 as usize] {
                MddNode::ExprTerm(e) => matches!(
                    arena.node(e),
                    ExprNode::Param(p) if *arena.param(*p) == Scalar::Sym(SymVal { ord: i as u16, variants })
                ),
                _ => false,
            });
            if identity {
                return arena.intern(ExprNode::Field(*field));
            }
        }
        // Mixed constant-bool and expression outcomes (a `Val<bool>` column in one branch only).
        let canon = self.bool_terms_to_exprs(canon, arena);
        let mut counts: Vec<(ExprId, usize)> = Vec::new();
        self.count_terminals(canon, &mut counts);
        if self.exhausted() { return arena.refuse(CaptureError::DecisionDiagram); }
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

    fn to_ordered_value_expr(&self, id: MddId, arena: &mut PlanArena) -> ExprId {
        if let Some(error) = arena.capture_error() { return arena.refuse(error); }
        if !self.step() { return arena.refuse(CaptureError::DecisionDiagram); }
        match &self.nodes[id.0 as usize] {
            MddNode::ExprTerm(e) => *e,
            MddNode::BoolTerm(b) => arena.intern(ExprNode::ConstBool(*b)),
            MddNode::Binary { cond, low, high } => {
                let value = self.to_ordered_value_expr(*high, arena);
                let else_expr = if low == high { value } else { self.to_ordered_value_expr(*low, arena) };
                arena.intern(ExprNode::CaseWhen { arms: vec![(*cond, value)], else_expr })
            }
            MddNode::Multi { field, variants, branches } => {
                let lhs = arena.intern(ExprNode::Field(*field));
                let (last, others) = branches.split_last().expect("a queryable enum has at least one variant");
                let arms = others.iter().enumerate().map(|(i, &child)| {
                    let rhs = arena.bind_param(Scalar::Sym(SymVal { ord: i as u16, variants }));
                    let cond = arena.compare(CmpOp::Eq, lhs, rhs);
                    (cond, self.to_ordered_value_expr(child, arena))
                }).collect();
                let else_expr = self.to_ordered_value_expr(*last, arena);
                arena.intern(ExprNode::CaseWhen { arms, else_expr })
            }
        }
    }

    fn has_expr_term(&self, id: MddId) -> bool {
        if !self.step() { return false; }
        match &self.nodes[id.0 as usize] {
            MddNode::ExprTerm(_) => true,
            MddNode::BoolTerm(_) => false,
            MddNode::Binary { low, high, .. } => self.has_expr_term(*low) || self.has_expr_term(*high),
            MddNode::Multi { branches, .. } => branches.iter().any(|b| self.has_expr_term(*b)),
        }
    }

    fn bool_terms_to_exprs(&mut self, id: MddId, arena: &mut PlanArena) -> MddId {
        if !self.step() { return self.false_id(); }
        match self.nodes[id.0 as usize].clone() {
            MddNode::ExprTerm(_) => id,
            MddNode::BoolTerm(b) => {
                let e = arena.intern(ExprNode::ConstBool(b));
                self.intern(MddNode::ExprTerm(e))
            }
            MddNode::Binary { cond, low, high } => {
                let (l, h) = (self.bool_terms_to_exprs(low, arena), self.bool_terms_to_exprs(high, arena));
                self.mk_binary(cond, l, h)
            }
            MddNode::Multi { field, variants, branches } => {
                let bs = branches.into_iter().map(|b| self.bool_terms_to_exprs(b, arena)).collect();
                self.mk_multi(field, variants, bs)
            }
        }
    }

    fn count_terminals(&self, id: MddId, out: &mut Vec<(ExprId, usize)>) {
        if !self.step() { return; }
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
            MddNode::Multi { branches, .. } => {
                for &b in branches { self.count_terminals(b, out); }
            }
            MddNode::BoolTerm(_) => {}
        }
    }

    fn project_target_to_bool(&mut self, id: MddId, target: ExprId) -> MddId {
        if !self.step() { return self.false_id(); }
        match self.nodes[id.0 as usize].clone() {
            MddNode::ExprTerm(e) => if e == target { self.true_id() } else { self.false_id() },
            MddNode::BoolTerm(b) => if b { self.true_id() } else { self.false_id() },
            MddNode::Binary { cond, low, high } => {
                let l = self.project_target_to_bool(low, target);
                let h = self.project_target_to_bool(high, target);
                self.mk_binary(cond, l, h)
            }
            MddNode::Multi { field, variants, branches } => {
                let bs = branches.into_iter().map(|b| self.project_target_to_bool(b, target)).collect();
                self.mk_multi(field, variants, bs)
            }
        }
    }
}

struct Trace<'t, T: Queryable, F, MapOut> {
    f: &'t F,
    map_out: &'t MapOut,
    /// `Field` expression per static dimension (used as the MDD variable of a native bool).
    dim_exprs: Vec<ExprId>,
    _entity: PhantomData<fn() -> T>,
}

impl<T, Out, F, MapOut, Roots> Trace<'_, T, F, MapOut>
where
    T: Queryable,
    F: Fn(&T::Proxy) -> Out,
    MapOut: Fn(&Out, &mut MddTable) -> Roots,
    Roots: AsRef<[MddId]> + AsMut<[MddId]>,
{
    // A predicate has one root on the stack. A projection carries one per output slot.
    fn join_binary(mdd: &mut MddTable, cond: ExprId, mut low: Roots, high: Roots, fallible: bool) -> Roots {
        mdd.has_fallible_conditions |= fallible;
        for (low, &high) in low.as_mut().iter_mut().zip(high.as_ref()) {
            *low = if fallible {
                // Equal outcomes still depend on this decision completing successfully.
                mdd.intern(MddNode::Binary { cond, low: *low, high })
            } else {
                mdd.join_traces(cond, *low, high)
            };
        }
        low
    }

    /// Enumerates every combination of the native (`bool` / enum) fields.
    fn step_static(&self, idx: usize, picks: &mut [usize], mdd: &mut MddTable) -> Result<Roots, CaptureError> {
        let dims = T::static_dims();
        let Some(&dim) = dims.get(idx) else {
            let proxy = DRIVER.with(|d| T::make_proxy(&mut d.borrow_mut().arena, picks));
            return self.step_dynamic(&proxy, mdd);
        };
        match dim {
            StaticDim::Bool(_) => {
                picks[idx] = 0;
                let low = self.step_static(idx + 1, picks, mdd)?;
                picks[idx] = 1;
                let high = self.step_static(idx + 1, picks, mdd)?;
                picks[idx] = 0;
                Ok(Self::join_binary(mdd, self.dim_exprs[idx], low, high, false))
            }
            StaticDim::Enum(field, variants) => {
                let mut per_state = (0..variants.len()).map(|state| {
                    picks[idx] = state;
                    self.step_static(idx + 1, picks, mdd)
                }).collect::<Result<Vec<_>, _>>()?;
                picks[idx] = 0;
                let mut roots = per_state.pop().expect("a queryable enum has at least one variant");
                for (slot, last) in roots.as_mut().iter_mut().enumerate() {
                    let branches = per_state.iter().map(|r| r.as_ref()[slot]).chain(std::iter::once(*last));
                    *last = mdd.mk_multi(field, variants, branches.collect());
                }
                Ok(roots)
            }
        }
    }

    /// Replays the closure, forcing each prefix until every path is explored.
    fn step_dynamic(&self, proxy: &T::Proxy, mdd: &mut MddTable) -> Result<Roots, CaptureError> {
        DRIVER.with_borrow_mut(|ctx| ctx.arena.capture_error().map_or(Ok(()), Err))?;
        DRIVER.with_borrow_mut(|ctx| {
            ctx.cursor = 0;
            ctx.next_atom = None;
        });
        let out = (self.f)(proxy);
        let (next, longer_path) = DRIVER.with_borrow(|ctx| {
            if let Some(error) = ctx.arena.capture_error() { return Err(error); }
            if ctx.cursor < ctx.prefix.len() { return Err(CaptureError::ReplayDrift); }
            let next = ctx.next_atom.map(|atom| (atom, ctx.arena.is_fallible(atom)));
            Ok((next, ctx.cursor > ctx.prefix.len() + 1))
        })?;
        let Some((atom, fallible)) = next else { return Ok((self.map_out)(&out, mdd)); };

        let low = if longer_path {
            DRIVER.with_borrow_mut(|ctx| ctx.prefix.push((atom, false)));
            let low = self.step_dynamic(proxy, mdd)?;
            DRIVER.with_borrow_mut(|ctx| ctx.prefix.pop());
            low
        } else {
            (self.map_out)(&out, mdd)
        };
        DRIVER.with_borrow_mut(|ctx| ctx.prefix.push((atom, true)));
        let high = self.step_dynamic(proxy, mdd)?;
        DRIVER.with_borrow_mut(|ctx| ctx.prefix.pop());
        Ok(Self::join_binary(mdd, atom, low, high, fallible))
    }
}

fn trace_mdds<T, Out, F, MapOut, Roots>(
    arena: &mut PlanArena,
    mdd: &mut MddTable,
    f: &F,
    map_out: &MapOut,
) -> Result<Roots, CaptureError>
where
    T: Queryable,
    F: Fn(&T::Proxy) -> Out,
    MapOut: Fn(&Out, &mut MddTable) -> Roots,
    Roots: AsRef<[MddId]> + AsMut<[MddId]>,
{
    let _scope = DriverScope::enter(arena);

    let dim_exprs = T::static_dims()
        .iter()
        .map(|d| match *d {
            StaticDim::Bool(f) | StaticDim::Enum(f, _) => driver_intern(ExprNode::Field(f)),
        })
        .collect();
    let trace = Trace::<T, F, MapOut> { f, map_out, dim_exprs, _entity: PhantomData };
    let mut picks = vec![0usize; T::static_dims().len()];
    trace.step_static(0, &mut picks, mdd)
}

pub fn capture_predicate<T: Queryable, F: Fn(&T::Proxy) -> bool>(arena: &mut PlanArena, f: F) -> ExprId {
    let mut mdd = MddTable::new();
    let roots = trace_mdds::<T, _, _, _, _>(arena, &mut mdd, &f, &|&b, tbl: &mut MddTable| {
        [if b { tbl.true_id() } else { tbl.false_id() }]
    });
    let roots = match roots {
        Ok(roots) => roots,
        Err(error) => return arena.refuse(error),
    };
    let canon = mdd.canonicalize_order(roots[0], arena);
    let expr = mdd.to_bool_expr(canon, arena);
    if mdd.exhausted() { arena.refuse(CaptureError::DecisionDiagram) } else { expr }
}

/// What one output slot of an unadorned closure is on one
/// probe. A `Val` is an expression; a native `bool` / enum field is a concrete value for that
/// probe, and the MDD reducer turns the per-probe values back into one expression.
#[derive(Clone, Copy)]
pub enum LeafTerm {
    Bool(bool),
    Expr(ExprId),
}

/// A value an unadorned closure may return in a sort-key or projection slot.
pub trait Leaf {
    type Out;
    fn term(&self) -> LeafTerm;
}
impl<T> Leaf for Val<T> {
    type Out = T;
    fn term(&self) -> LeafTerm { LeafTerm::Expr(self.id) }
}
impl Leaf for bool {
    type Out = bool;
    fn term(&self) -> LeafTerm { LeafTerm::Bool(*self) }
}
impl<E: QueryableEnum> Leaf for E {
    type Out = E;
    fn term(&self) -> LeafTerm { LeafTerm::Expr(driver_bind_param(Scalar::Sym(self.to_sym()))) }
}

/// Fast path for sort keys and projections that do not branch: `|p| (p.category, p.id)`.
///
/// The closure is still run once per combination of the entity's native fields, because a closure
/// can branch on a native `bool` without leaving any trace in its result type
/// (`|p| if p.featured { p.price } else { p.id }`), so one run cannot prove independence. Each run
/// is only a proxy build and a call, though: when every run returns the same column expressions
/// and makes no comparison, those expressions are the answer and no decision diagram is built.
/// Returns `None` as soon as a run yields a native value, a comparison, or a different result.
fn capture_uniform<T, Out, F, Extract>(arena: &mut PlanArena, arity: usize, f: &F, extract: &Extract) -> Option<Vec<ExprId>>
where
    T: Queryable,
    F: Fn(&T::Proxy) -> Out,
    Extract: Fn(&Out, &mut dyn FnMut(LeafTerm)),
{
    let dims = T::static_dims();
    let _scope = DriverScope::enter(arena);
    let mut picks = vec![0usize; dims.len()];
    let mut first: Vec<ExprId> = Vec::with_capacity(arity);
    let mut seeded = false;
    let uniform = 'probe: loop {
        let proxy = DRIVER.with(|d| {
            let mut ctx = d.borrow_mut();
            ctx.cursor = 0;
            ctx.next_atom = None;
            T::make_proxy(&mut ctx.arena, &picks)
        });
        if DRIVER.with_borrow(|ctx| ctx.arena.capture_error().is_some()) { return None; }
        let out = f(&proxy);
        if DRIVER.with_borrow(|ctx| ctx.cursor != 0 || ctx.arena.capture_error().is_some()) {
            break false;
        }
        // The first run fills `first`; later runs are compared against it in place.
        let (mut same, mut at) = (true, 0);
        extract(&out, &mut |term| {
            match term {
                LeafTerm::Expr(e) if !seeded => first.push(e),
                LeafTerm::Expr(e) => same &= first.get(at) == Some(&e),
                LeafTerm::Bool(_) => same = false,
            }
            at += 1;
        });
        if !same {
            break false;
        }
        seeded = true;
        // Next combination, odometer style.
        let mut i = dims.len();
        loop {
            if i == 0 {
                break 'probe true;
            }
            i -= 1;
            picks[i] += 1;
            if picks[i] < dims[i].states() {
                break;
            }
            picks[i] = 0;
        }
    };
    if uniform { Some(first) } else { None }
}

/// Probes `f` over every path and reduces each of its `arity` output slots to one expression.
pub fn capture_values<T, Out, F, Extract>(arena: &mut PlanArena, arity: usize, f: F, extract: Extract) -> Vec<ExprId>
where
    T: Queryable,
    F: Fn(&T::Proxy) -> Out,
    Extract: Fn(&Out, &mut dyn FnMut(LeafTerm)),
{
    if let Some(uniform) = capture_uniform::<T, _, _, _>(arena, arity, &f, &extract) {
        return uniform;
    }
    let mut mdd = MddTable::new();
    let roots = trace_mdds::<T, _, _, _, _>(arena, &mut mdd, &f, &|out: &Out, tbl: &mut MddTable| {
        let mut ids = Vec::with_capacity(arity);
        extract(out, &mut |t| {
            ids.push(match t {
                LeafTerm::Bool(b) => if b { tbl.true_id() } else { tbl.false_id() },
                LeafTerm::Expr(e) => tbl.intern(MddNode::ExprTerm(e)),
            })
        });
        assert_eq!(ids.len(), arity, "a captured result must supply its declared number of slots");
        ids
    });
    let roots = match roots {
        Ok(roots) => roots,
        Err(error) => return vec![arena.refuse(error); arity],
    };
    let exprs = roots.into_iter().map(|r| mdd.to_value_expr(r, arena)).collect();
    if mdd.exhausted() { vec![arena.refuse(CaptureError::DecisionDiagram); arity] } else { exprs }
}

/// A literal as a `Val`, for a branch that has to have the same type as a column:
/// `if p.featured { 0.into() } else { p.price }`.
impl<T: IntoScalar> From<T> for Val<T> {
    fn from(v: T) -> Self { Val::new(driver_bind_param(v.into_scalar())) }
}
impl<T: IntoScalar> Val<T> {
    pub fn lit(v: T) -> Self { v.into() }
}

// Conversion of a Rust literal into a bound `Scalar` (`Val::from`, `Val<Option<T>>::unwrap_or`).
pub trait IntoScalar { fn into_scalar(self) -> Scalar; }
impl IntoScalar for i64 { fn into_scalar(self) -> Scalar { Scalar::I64(self) } }
impl IntoScalar for u64 { fn into_scalar(self) -> Scalar { Scalar::U64(self) } }
impl IntoScalar for usize { fn into_scalar(self) -> Scalar { Scalar::U64(self as u64) } }
impl IntoScalar for String { fn into_scalar(self) -> Scalar { Scalar::Str(self) } }
impl<T: IntoScalar> IntoScalar for Option<T> {
    fn into_scalar(self) -> Scalar { self.map_or(Scalar::Null, T::into_scalar) }
}

/// Return conversion for single-pass `#[rules]` proxy methods lowered via `q!`.
#[doc(hidden)]
pub trait RuleOutput: Sized {
    type Proxy;
    fn from_expr(id: ExprId) -> Self::Proxy;
}

impl RuleOutput for bool {
    type Proxy = bool;
    fn from_expr(id: ExprId) -> bool {
        driver_decide(id)
    }
}

macro_rules! val_rule_output {
    ($($t:ty),+) => {$(
        impl RuleOutput for $t {
            type Proxy = Val<$t>;
            fn from_expr(id: ExprId) -> Val<$t> {
                Val::new(id)
            }
        }
    )+};
}

val_rule_output!(
    u64, u32, u16, u8, usize,
    i64, i32, i16, i8, isize,
    f64, f32, char, String, Vec<u8>
);

impl<T> RuleOutput for Option<T> {
    type Proxy = Val<Option<T>>;
    fn from_expr(id: ExprId) -> Val<Option<T>> {
        Val::new(id)
    }
}

/// Evaluates an explicit `q!`-lowered domain rule method once and imports its expression node
/// directly into the active concolic capture arena.
#[doc(hidden)]
pub fn eval_explicit_rule<T, Col, F>(caller_proxy: &T::Proxy, f: F) -> Col::Proxy
where
    T: crate::entity::Queryable,
    Col: RuleOutput,
    F: FnOnce(&T::Proxy) -> crate::explicit::Q<crate::explicit::Ex<Col>>,
{
    use crate::entity::QProxy;
    let base = caller_proxy.with_ctx(|ctx| ctx.field_base());
    let mut tmp = PlanArena::for_schema(T::schema());
    let ex = crate::explicit::run_explicit::<T, _>(&mut tmp, f);
    let id = DRIVER.with_borrow_mut(|ctx| {
        if base == 0 {
            ctx.arena.import_expr(&tmp, ex.id)
        } else {
            let fields: Vec<ExprId> = (0..T::LEAVES)
                .map(|i| ctx.arena.intern(ExprNode::Field(FieldId(base + i as u16))))
                .collect();
            ctx.arena.import_mapped(&tmp, ex.id, &fields)
        }
    });
    Col::from_expr(id)
}
