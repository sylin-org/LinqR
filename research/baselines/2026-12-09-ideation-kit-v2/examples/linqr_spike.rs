//! LinqR Baseline Feasibility Prototype v2 (`examples/linqr_spike.rs`)
//!
//! Zero external dependencies — compiles on stable Rust (Edition 2021 / 2024):
//!   rustc --edition 2021 examples/linqr_spike.rs -o linqr_spike && ./linqr_spike
//!
//! Demonstrates all core & v2-hardened mechanisms:
//!   1. Unadorned closure capture via Concolic Multi-Valued Decision Diagrams (MDD)
//!      (`!`, `&&`, `||`, `>=`, `==`, arithmetic, and `matches!()` -> `IN (...)`).
//!   2. Four-Stage Canonicalization: discrete bound normalization (`price > 99` -> `price >= 100`),
//!      2VL negation pushdown (`!(price < 100)` -> `price >= 100`), and **Global Lexicographic
//!      MDD Variable Reordering** (proving `A && B` and `B && !(!A)` emit byte-identical SQL/AST).
//!   3. Concolic **Determinism Canary** catching impure (`Cell`-mutating) closures at capture time.
//!   4. **`Strict`-by-default Capability Negotiation** + opt-in **`ResidualBudget`** (enforcing
//!      `max_scanned_rows` and automatically deferring `take(n)` until after residual filtering).
//!   5. 2-byte `Copy` `Val<T>` handles supporting native Rust `match` inside `.select()`
//!      (compiling to SQL `CASE WHEN ... THEN ... ELSE ... END`) + direct `HashMap` hydration.
//!   6. 2VL Null-Safe SQL lowering (`Option<String>` `!=` -> `IS DISTINCT FROM`).
//!   7. Single-pass `.aggregate()`, `O(1)` `.mentions()`, bottom-up `.rewrite()`, set-oriented
//!      `.update()` with readonly key safety, and destination materialization (`Vec`, `Option`,
//!      `usize`, `bool`, `HashMap`) across async `IntoFuture` (`.await?`) and sync `From` (`.into()`).

use std::cell::{Cell, RefCell};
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
// 1. ERRORS, CAPABILITY PROFILES & RESIDUAL BUDGETS
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureError {
    NonDeterministicClosure,
    ProbeBudgetExceeded { max_probes: usize },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinqError {
    Capture(CaptureError),
    PushdownUnsupported { operator: &'static str, field: &'static str },
    ResidualBudgetExceeded { scanned_rows: usize, max_scanned_rows: usize },
}

impl fmt::Display for LinqError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LinqError::Capture(c) => write!(f, "CaptureError: {c:?}"),
            LinqError::PushdownUnsupported { operator, field } => write!(
                f,
                "PushdownError (Strict mode): operator '{operator}' on field '{field}' is not supported by provider"
            ),
            LinqError::ResidualBudgetExceeded { scanned_rows, max_scanned_rows } => write!(
                f,
                "ResidualBudgetExceeded: scanned {scanned_rows} rows (budget max_scanned_rows = {max_scanned_rows})"
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResidualBudget {
    pub max_scanned_rows: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushdownMode {
    Strict,
    BoundedResidual(ResidualBudget),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapabilityProfile {
    pub supports_starts_with: bool,
}

impl CapabilityProfile {
    pub const FULL: Self = Self { supports_starts_with: true };
    pub const INDEXED_ONLY: Self = Self { supports_starts_with: false };
}

// ============================================================================
// 2. FLAT ARENA PLAN IR, SCALARS & THEORY-ATOM NORMALIZATION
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
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scalar {
    Null,
    Bool(bool),
    I64(i64),
    U64(u64),
    Str(String),
    Tier(Tier),
}

impl fmt::Display for Scalar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Scalar::Null => write!(f, "NULL"),
            Scalar::Bool(b) => write!(f, "{}", if *b { "TRUE" } else { "FALSE" }),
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
impl<T: IntoScalar> IntoScalar for Option<T> {
    fn into_scalar(self) -> Scalar {
        match self {
            Some(v) => v.into_scalar(),
            None => Scalar::Null,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CmpOp { Eq, Ne, Lt, Le, Gt, Ge }

impl CmpOp {
    pub fn complement(self) -> Self {
        match self {
            CmpOp::Eq => CmpOp::Ne,
            CmpOp::Ne => CmpOp::Eq,
            CmpOp::Lt => CmpOp::Ge,
            CmpOp::Le => CmpOp::Gt,
            CmpOp::Gt => CmpOp::Le,
            CmpOp::Ge => CmpOp::Lt,
        }
    }
    pub fn flipped(self) -> Self {
        match self {
            CmpOp::Eq => CmpOp::Eq,
            CmpOp::Ne => CmpOp::Ne,
            CmpOp::Lt => CmpOp::Gt,
            CmpOp::Le => CmpOp::Ge,
            CmpOp::Gt => CmpOp::Lt,
            CmpOp::Ge => CmpOp::Le,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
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

    // Canonical positive-polarity theory-atom interning:
    // Returns `(canonical_positive_atom_id, is_inverted)`.
    // Ensures `price >= 100`, `price > 99`, `!(price < 100)`, and `!(price <= 99)`
    // ALL resolve to the exact same `ExprId` (`Cmp(Ge, price, 100)`)!
    pub fn intern_canonical_cmp(&mut self, mut op: CmpOp, mut lhs: ExprId, mut rhs: ExprId) -> (ExprId, bool) {
        // 1. Orient literals to RHS and lower FieldId to LHS
        let should_swap = match (self.node(lhs), self.node(rhs)) {
            (ExprNode::Lit(_), ExprNode::Field(_) | ExprNode::Arith(_, _, _)) => true,
            (ExprNode::Field(fa), ExprNode::Field(fb)) => fa > fb,
            _ => false,
        };
        if should_swap {
            std::mem::swap(&mut lhs, &mut rhs);
            op = op.flipped();
        }

        // 2. Fold complementary operators into positive canonical half-space (`Eq`, `Ge`, `Gt`)
        let mut inverted = false;
        match op {
            CmpOp::Ne => {
                op = CmpOp::Eq;
                inverted = true;
            }
            CmpOp::Lt => {
                op = CmpOp::Ge;
                inverted = true;
            }
            CmpOp::Le => {
                // On discrete i64 literals, `x <= n` is `!(x >= n + 1)`
                if let ExprNode::Lit(Scalar::I64(n)) = *self.node(rhs) {
                    if n < i64::MAX {
                        rhs = self.intern(ExprNode::Lit(Scalar::I64(n + 1)));
                        op = CmpOp::Ge;
                        inverted = true;
                    } else {
                        return (self.intern(ExprNode::ConstBool(true)), false);
                    }
                } else {
                    op = CmpOp::Gt;
                    inverted = true;
                }
            }
            CmpOp::Gt => {
                // On discrete i64 literals, `x > n` is `x >= n + 1`
                if let ExprNode::Lit(Scalar::I64(n)) = *self.node(rhs) {
                    if n < i64::MAX {
                        rhs = self.intern(ExprNode::Lit(Scalar::I64(n + 1)));
                        op = CmpOp::Ge;
                    } else {
                        return (self.intern(ExprNode::ConstBool(false)), false);
                    }
                }
            }
            CmpOp::Eq | CmpOp::Ge => {}
        }

        let id = self.intern(ExprNode::Cmp(op, lhs, rhs));
        (id, inverted)
    }

    // 2VL negation folding: pushes `Not` directly into comparison complements!
    pub fn intern_not(&mut self, inner: ExprId) -> ExprId {
        match self.node(inner).clone() {
            ExprNode::ConstBool(b) => self.intern(ExprNode::ConstBool(!b)),
            ExprNode::Not(x) => x,
            ExprNode::Cmp(op, l, r) => {
                let mut comp = op.complement();
                let mut nr = r;
                // Keep discrete integer bounds tidy when rendering negated Ge (`!(x >= 100)` -> `x < 100`)
                if comp == CmpOp::Lt {
                    if let ExprNode::Lit(Scalar::I64(n)) = *self.node(r) {
                        comp = CmpOp::Lt;
                        nr = self.intern(ExprNode::Lit(Scalar::I64(n)));
                    }
                }
                self.intern(ExprNode::Cmp(comp, l, nr))
            }
            _ => self.intern(ExprNode::Not(inner)),
        }
    }

    // Global lexicographic sort key for canonical variable & conjunct ordering
    pub fn canonical_sort_key(&self, id: ExprId) -> (u16, u8, String) {
        let min_fid = self.min_field_id(id).unwrap_or(u16::MAX);
        let rank = match self.node(id) {
            ExprNode::Field(_) => 1,
            ExprNode::Not(_) => 2,
            ExprNode::InSet(_, _) => 3,
            ExprNode::Cmp(_, _, _) => 4,
            ExprNode::StartsWith(_, _) => 5,
            ExprNode::And(_) => 6,
            ExprNode::Or(_) => 7,
            _ => 8,
        };
        let repr = self.format_sql(id, Product::field_name, Product::is_nullable);
        (min_fid, rank, repr)
    }

    pub fn min_field_id(&self, id: ExprId) -> Option<u16> {
        let mask = self.field_mask(id);
        if mask == 0 { None } else { Some(mask.trailing_zeros() as u16) }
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

    // Renders 2VL-compliant SQL (using `IS NULL`, `IS NOT NULL`, and `IS DISTINCT FROM` on nullable fields!)
    pub fn format_sql(
        &self,
        id: ExprId,
        field_name: fn(FieldId) -> &'static str,
        is_nullable: fn(FieldId) -> bool,
    ) -> String {
        match self.node(id) {
            ExprNode::ConstBool(b) => if *b { "TRUE".into() } else { "FALSE".into() },
            ExprNode::Field(fid) => field_name(*fid).to_string(),
            ExprNode::Lit(s) => s.to_string(),
            ExprNode::Not(x) => match self.node(*x) {
                ExprNode::Field(fid) => format!("NOT {}", field_name(*fid)),
                _ => format!("NOT ({})", self.format_sql(*x, field_name, is_nullable)),
            },
            ExprNode::And(items) => items
                .iter()
                .map(|&c| {
                    let s = self.format_sql(c, field_name, is_nullable);
                    if matches!(self.node(c), ExprNode::Or(_)) { format!("({s})") } else { s }
                })
                .collect::<Vec<_>>()
                .join(" AND "),
            ExprNode::Or(items) => items
                .iter()
                .map(|&c| self.format_sql(c, field_name, is_nullable))
                .collect::<Vec<_>>()
                .join(" OR "),
            ExprNode::Cmp(op, l, r) => {
                // Enforce 2-Valued Null Logic (2VL) in SQL!
                if matches!(self.node(*r), ExprNode::Lit(Scalar::Null)) {
                    let lhs_s = self.format_sql(*l, field_name, is_nullable);
                    return match op {
                        CmpOp::Eq => format!("{lhs_s} IS NULL"),
                        CmpOp::Ne => format!("{lhs_s} IS NOT NULL"),
                        _ => format!("{lhs_s} IS NULL"),
                    };
                }
                let lhs_nullable = matches!(self.node(*l), ExprNode::Field(fid) if is_nullable(*fid));
                if lhs_nullable && *op == CmpOp::Ne {
                    return format!(
                        "{} IS DISTINCT FROM {}",
                        self.format_sql(*l, field_name, is_nullable),
                        self.format_sql(*r, field_name, is_nullable)
                    );
                }
                let sym = match op {
                    CmpOp::Eq => "=", CmpOp::Ne => "!=",
                    CmpOp::Lt => "<", CmpOp::Le => "<=",
                    CmpOp::Gt => ">", CmpOp::Ge => ">=",
                };
                format!(
                    "{} {} {}",
                    self.format_sql(*l, field_name, is_nullable),
                    sym,
                    self.format_sql(*r, field_name, is_nullable)
                )
            }
            ExprNode::Arith(op, l, r) => {
                let sym = match op {
                    ArithOp::Add => "+", ArithOp::Sub => "-",
                    ArithOp::Mul => "*", ArithOp::Div => "/",
                };
                format!(
                    "({} {} {})",
                    self.format_sql(*l, field_name, is_nullable),
                    sym,
                    self.format_sql(*r, field_name, is_nullable)
                )
            }
            ExprNode::StartsWith(t, prefix) => {
                format!("{} LIKE '{}%'", self.format_sql(*t, field_name, is_nullable), prefix)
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
                        self.format_sql(cond, field_name, is_nullable),
                        self.format_sql(val, field_name, is_nullable)
                    ));
                }
                out.push_str(&format!(
                    " ELSE {} END",
                    self.format_sql(*else_expr, field_name, is_nullable)
                ));
                out
            }
        }
    }
}

// ============================================================================
// 3. 2-BYTE `Copy` `Val<T>` HANDLE & CONCOLIC THREAD-LOCAL DRIVER
// ============================================================================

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

#[derive(Default)]
struct DriverState {
    arena: PlanArena,
    choices: Vec<bool>,
    cursor: usize,
    recorded_atoms: Vec<ExprId>,
    probe_count: usize,
}

thread_local! {
    static DRIVER: RefCell<DriverState> = RefCell::new(DriverState::default());
}

fn driver_intern(node: ExprNode) -> ExprId {
    DRIVER.with(|d| d.borrow_mut().arena.intern(node))
}

fn driver_decide_cmp(op: CmpOp, lhs: ExprId, rhs: ExprId) -> bool {
    let (atom, inverted) = DRIVER.with(|d| d.borrow_mut().arena.intern_canonical_cmp(op, lhs, rhs));
    let raw = driver_decide(atom);
    if inverted { !raw } else { raw }
}

fn driver_decide(atom: ExprId) -> bool {
    DRIVER.with(|d| {
        let mut st = d.borrow_mut();
        if let ExprNode::ConstBool(b) = *st.arena.node(atom) {
            return b;
        }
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
        driver_decide_cmp(op, self.id, rhs)
    }
}

impl<T: IntoScalar + Clone> PartialEq<T> for Val<T> {
    fn eq(&self, other: &T) -> bool { self.cmp_scalar(CmpOp::Eq, other) }
    fn ne(&self, other: &T) -> bool { self.cmp_scalar(CmpOp::Ne, other) }
}

// Reverse comparison support (`100 <= p.price` or `0 == p.discount`) via RFC 2451 coherence!
impl PartialEq<Val<i64>> for i64 {
    fn eq(&self, other: &Val<i64>) -> bool { other.cmp_scalar(CmpOp::Eq, self) }
    fn ne(&self, other: &Val<i64>) -> bool { other.cmp_scalar(CmpOp::Ne, self) }
}
impl PartialOrd<Val<i64>> for i64 {
    fn partial_cmp(&self, other: &Val<i64>) -> Option<Ordering> {
        if self.lt(other) { Some(Ordering::Less) }
        else if self.eq(other) { Some(Ordering::Equal) }
        else { Some(Ordering::Greater) }
    }
    fn lt(&self, other: &Val<i64>) -> bool {
        let lhs = driver_intern(ExprNode::Lit(Scalar::I64(*self)));
        driver_decide_cmp(CmpOp::Lt, lhs, other.id)
    }
    fn le(&self, other: &Val<i64>) -> bool {
        let lhs = driver_intern(ExprNode::Lit(Scalar::I64(*self)));
        driver_decide_cmp(CmpOp::Le, lhs, other.id)
    }
    fn gt(&self, other: &Val<i64>) -> bool {
        let lhs = driver_intern(ExprNode::Lit(Scalar::I64(*self)));
        driver_decide_cmp(CmpOp::Gt, lhs, other.id)
    }
    fn ge(&self, other: &Val<i64>) -> bool {
        let lhs = driver_intern(ExprNode::Lit(Scalar::I64(*self)));
        driver_decide_cmp(CmpOp::Ge, lhs, other.id)
    }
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
    fn eq(&self, other: &Val<T>) -> bool { driver_decide_cmp(CmpOp::Eq, self.id, other.id) }
    fn ne(&self, other: &Val<T>) -> bool { driver_decide_cmp(CmpOp::Ne, self.id, other.id) }
}

impl<T> PartialOrd<Val<T>> for Val<T> {
    fn partial_cmp(&self, other: &Val<T>) -> Option<Ordering> {
        if self.lt(other) { Some(Ordering::Less) }
        else if self.eq(other) { Some(Ordering::Equal) }
        else { Some(Ordering::Greater) }
    }
    fn lt(&self, other: &Val<T>) -> bool { driver_decide_cmp(CmpOp::Lt, self.id, other.id) }
    fn le(&self, other: &Val<T>) -> bool { driver_decide_cmp(CmpOp::Le, self.id, other.id) }
    fn gt(&self, other: &Val<T>) -> bool { driver_decide_cmp(CmpOp::Gt, self.id, other.id) }
    fn ge(&self, other: &Val<T>) -> bool { driver_decide_cmp(CmpOp::Ge, self.id, other.id) }
}

impl PartialEq<&str> for Val<String> {
    fn eq(&self, other: &&str) -> bool {
        let rhs = driver_intern(ExprNode::Lit(Scalar::Str((*other).to_owned())));
        driver_decide_cmp(CmpOp::Eq, self.id, rhs)
    }
    fn ne(&self, other: &&str) -> bool {
        let rhs = driver_intern(ExprNode::Lit(Scalar::Str((*other).to_owned())));
        driver_decide_cmp(CmpOp::Ne, self.id, rhs)
    }
}

impl Val<String> {
    pub fn starts_with(self, prefix: &str) -> bool {
        driver_decide(driver_intern(ExprNode::StartsWith(self.id, prefix.to_owned())))
    }
}

// 2VL `Option<String>` operations on `Val<Option<String>>`
impl Val<Option<String>> {
    pub fn is_none(self) -> bool {
        let null = driver_intern(ExprNode::Lit(Scalar::Null));
        driver_decide_cmp(CmpOp::Eq, self.id, null)
    }
    pub fn is_some(self) -> bool {
        let null = driver_intern(ExprNode::Lit(Scalar::Null));
        driver_decide_cmp(CmpOp::Ne, self.id, null)
    }
}
impl PartialEq<Option<&str>> for Val<Option<String>> {
    fn eq(&self, other: &Option<&str>) -> bool {
        let sc = match other {
            Some(s) => Scalar::Str((*s).to_owned()),
            None => Scalar::Null,
        };
        let rhs = driver_intern(ExprNode::Lit(sc));
        driver_decide_cmp(CmpOp::Eq, self.id, rhs)
    }
    fn ne(&self, other: &Option<&str>) -> bool {
        let sc = match other {
            Some(s) => Scalar::Str((*s).to_owned()),
            None => Scalar::Null,
        };
        let rhs = driver_intern(ExprNode::Lit(sc));
        driver_decide_cmp(CmpOp::Ne, self.id, rhs)
    }
}

// ============================================================================
// 4. CANONICAL MULTI-VALUED DECISION DIAGRAM (MDD) WITH GLOBAL VAR REORDERING
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct MddId(u32);

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum MddVar {
    Binary(ExprId),
    EnumTier(FieldId),
}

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

    // Collects all decision variables reachable from `root`
    fn collect_vars(&self, id: MddId, out: &mut Vec<MddVar>) {
        match &self.nodes[id.0 as usize] {
            MddNode::Binary { cond, low, high } => {
                let v = MddVar::Binary(*cond);
                if !out.contains(&v) { out.push(v); }
                self.collect_vars(*low, out);
                self.collect_vars(*high, out);
            }
            MddNode::EnumTier { field, branches } => {
                let v = MddVar::EnumTier(*field);
                if !out.contains(&v) { out.push(v); }
                for &b in branches { self.collect_vars(b, out); }
            }
            MddNode::BoolTerm(_) | MddNode::ExprTerm(_) => {}
        }
    }

    // Shannon cofactor restriction: evaluates/simplifies `id` under `var = choice`
    fn restrict_binary(&mut self, id: MddId, target: ExprId, val: bool) -> MddId {
        match self.nodes[id.0 as usize].clone() {
            MddNode::BoolTerm(_) | MddNode::ExprTerm(_) => id,
            MddNode::Binary { cond, low, high } => {
                if cond == target {
                    if val { self.restrict_binary(high, target, val) }
                    else { self.restrict_binary(low, target, val) }
                } else {
                    let nl = self.restrict_binary(low, target, val);
                    let nh = self.restrict_binary(high, target, val);
                    self.mk_binary(cond, nl, nh)
                }
            }
            MddNode::EnumTier { field, branches } => {
                let b0 = self.restrict_binary(branches[0], target, val);
                let b1 = self.restrict_binary(branches[1], target, val);
                let b2 = self.restrict_binary(branches[2], target, val);
                self.mk_tier(field, [b0, b1, b2])
            }
        }
    }

    fn restrict_tier(&mut self, id: MddId, target: FieldId, variant_idx: usize) -> MddId {
        match self.nodes[id.0 as usize].clone() {
            MddNode::BoolTerm(_) | MddNode::ExprTerm(_) => id,
            MddNode::Binary { cond, low, high } => {
                let nl = self.restrict_tier(low, target, variant_idx);
                let nh = self.restrict_tier(high, target, variant_idx);
                self.mk_binary(cond, nl, nh)
            }
            MddNode::EnumTier { field, branches } => {
                if field == target {
                    self.restrict_tier(branches[variant_idx], target, variant_idx)
                } else {
                    let b0 = self.restrict_tier(branches[0], target, variant_idx);
                    let b1 = self.restrict_tier(branches[1], target, variant_idx);
                    let b2 = self.restrict_tier(branches[2], target, variant_idx);
                    self.mk_tier(field, [b0, b1, b2])
                }
            }
        }
    }

    // Rebuilds any raw MDD under a strict GLOBAL lexicographic variable ordering!
    // Eliminates closure discovery-order sensitivity completely.
    fn canonicalize_order(&mut self, root: MddId, arena: &PlanArena) -> MddId {
        let mut vars = Vec::new();
        self.collect_vars(root, &mut vars);
        vars.sort_by_key(|v| match *v {
            MddVar::Binary(eid) => arena.canonical_sort_key(eid),
            MddVar::EnumTier(fid) => (fid.0, 0, Product::field_name(fid).to_string()),
        });
        self.rebuild_ordered(root, &vars)
    }

    fn rebuild_ordered(&mut self, current: MddId, ordered_vars: &[MddVar]) -> MddId {
        if ordered_vars.is_empty() {
            return current;
        }
        match self.nodes[current.0 as usize] {
            MddNode::BoolTerm(_) | MddNode::ExprTerm(_) => return current,
            _ => {}
        }
        let rest = &ordered_vars[1..];
        match ordered_vars[0] {
            MddVar::Binary(cond) => {
                let low_sub = self.restrict_binary(current, cond, false);
                let high_sub = self.restrict_binary(current, cond, true);
                let low = self.rebuild_ordered(low_sub, rest);
                let high = self.rebuild_ordered(high_sub, rest);
                self.mk_binary(cond, low, high)
            }
            MddVar::EnumTier(field) => {
                let s0 = self.restrict_tier(current, field, 0);
                let s1 = self.restrict_tier(current, field, 1);
                let s2 = self.restrict_tier(current, field, 2);
                let b0 = self.rebuild_ordered(s0, rest);
                let b1 = self.rebuild_ordered(s1, rest);
                let b2 = self.rebuild_ordered(s2, rest);
                self.mk_tier(field, [b0, b1, b2])
            }
        }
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
                    arena.intern_not(*cond)
                } else if *low == f {
                    let h = self.to_bool_expr(*high, arena);
                    Self::mk_and(arena, *cond, h)
                } else if *high == f {
                    let nc = arena.intern_not(*cond);
                    let l = self.to_bool_expr(*low, arena);
                    Self::mk_and(arena, nc, l)
                } else if *low == t {
                    let nc = arena.intern_not(*cond);
                    let h = self.to_bool_expr(*high, arena);
                    Self::mk_or(arena, nc, h)
                } else if *high == t {
                    let l = self.to_bool_expr(*low, arena);
                    Self::mk_or(arena, *cond, l)
                } else {
                    let h = self.to_bool_expr(*high, arena);
                    let pos = Self::mk_and(arena, *cond, h);
                    let nc = arena.intern_not(*cond);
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
                for (child, mut variants) in groups {
                    variants.sort();
                    variants.dedup();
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
                if disjuncts.len() == 1 {
                    disjuncts[0]
                } else {
                    disjuncts.sort_by_key(|&e| arena.canonical_sort_key(e));
                    disjuncts.dedup();
                    arena.intern(ExprNode::Or(disjuncts))
                }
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
            let raw_cond = self.project_target_to_bool(id, target_expr);
            let canon_cond = self.canonicalize_order(raw_cond, arena);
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

    fn mk_and(arena: &mut PlanArena, a: ExprId, b: ExprId) -> ExprId {
        let mut flat = Vec::new();
        for x in [a, b] {
            if let ExprNode::And(existing) = arena.node(x).clone() {
                flat.extend(existing);
            } else {
                flat.push(x);
            }
        }
        flat.sort_by_key(|&e| arena.canonical_sort_key(e));
        flat.dedup();
        if flat.len() == 1 { flat[0] } else { arena.intern(ExprNode::And(flat)) }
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
        flat.sort_by_key(|&e| arena.canonical_sort_key(e));
        flat.dedup();
        if flat.len() == 1 { flat[0] } else { arena.intern(ExprNode::Or(flat)) }
    }
}

// ============================================================================
// 5. DOMAIN ENTITY & GENERATED PROXIES (`#[derive(Queryable)]` EQUIVALENT)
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
    pub promo_tag: Option<String>, // Nullable field demonstrating 2VL SQL lowering!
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
    pub promo_tag: Val<Option<String>>,
}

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
    pub const F_PROMO_TAG: FieldId = FieldId(9);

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
            9 => "promo_tag",
            _ => "unknown",
        }
    }

    pub fn is_nullable(fid: FieldId) -> bool {
        fid == Self::F_PROMO_TAG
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
            9 => match &self.promo_tag {
                Some(s) => Scalar::Str(s.clone()),
                None => Scalar::Null,
            },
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
        promo_tag: Val::new(arena.intern(ExprNode::Field(Product::F_PROMO_TAG))),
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
// 6. CONCOLIC TRACER WITH DETERMINISM CANARY & PROBE BUDGET
// ============================================================================

const MAX_PROBES: usize = 256;

fn trace_closure_to_mdds<Out: PartialEq, F, MapOut>(
    arena: &mut PlanArena,
    mdd: &mut MddTable,
    arity: usize,
    f: &F,
    map_out: &MapOut,
) -> Result<Vec<MddId>, CaptureError>
where
    F: Fn(&ProductProxy) -> Out,
    MapOut: Fn(&Out, &mut MddTable) -> Vec<MddId>,
{
    DRIVER.with(|d| {
        let mut st = d.borrow_mut();
        st.arena = arena.clone();
        st.choices.clear();
        st.probe_count = 0;
    });

    // Baseline Probe 0 (recorded for Determinism Canary verification!)
    let baseline_proxy = DRIVER.with(|d| make_proxy(&mut d.borrow_mut().arena, [false; 3], Tier::Clearance));
    DRIVER.with(|d| {
        let mut st = d.borrow_mut();
        st.choices.clear();
        st.cursor = 0;
        st.recorded_atoms.clear();
    });
    let baseline_out = f(&baseline_proxy);
    let baseline_atoms = DRIVER.with(|d| d.borrow().recorded_atoms.clone());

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
    ) -> Result<Vec<MddId>, CaptureError>
    where
        F: Fn(&ProductProxy) -> Out,
        MapOut: Fn(&Out, &mut MddTable) -> Vec<MddId>,
    {
        if idx < 3 {
            bools[idx] = false;
            let low = step_bools(idx + 1, bools, bool_exprs, arity, mdd, f, map_out)?;
            bools[idx] = true;
            let high = step_bools(idx + 1, bools, bool_exprs, arity, mdd, f, map_out)?;
            Ok((0..arity).map(|c| mdd.mk_binary(bool_exprs[idx], low[c], high[c])).collect())
        } else {
            let mut tier_cols: Vec<[MddId; 3]> = vec![[MddId(0); 3]; arity];
            for (t_idx, &tier) in Tier::ALL.iter().enumerate() {
                let proxy = DRIVER.with(|d| make_proxy(&mut d.borrow_mut().arena, *bools, tier));
                let mut choices = Vec::new();
                let dyn_res = step_dynamic(0, &proxy, &mut choices, arity, mdd, f, map_out)?;
                for c in 0..arity {
                    tier_cols[c][t_idx] = dyn_res[c];
                }
            }
            Ok((0..arity).map(|c| mdd.mk_tier(Product::F_TIER, tier_cols[c])).collect())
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
    ) -> Result<Vec<MddId>, CaptureError>
    where
        F: Fn(&ProductProxy) -> Out,
        MapOut: Fn(&Out, &mut MddTable) -> Vec<MddId>,
    {
        let exceeded = DRIVER.with(|d| {
            let mut st = d.borrow_mut();
            st.probe_count += 1;
            if st.probe_count > MAX_PROBES {
                return true;
            }
            st.choices.clear();
            st.choices.extend_from_slice(choices);
            st.cursor = 0;
            st.recorded_atoms.clear();
            false
        });
        if exceeded {
            return Err(CaptureError::ProbeBudgetExceeded { max_probes: MAX_PROBES });
        }

        let out = f(proxy);

        let recorded = DRIVER.with(|d| d.borrow().recorded_atoms.clone());
        if recorded.len() <= depth {
            return Ok(map_out(&out, mdd));
        }

        let split_atom = recorded[depth];
        let low = if recorded.len() == depth + 1 {
            map_out(&out, mdd)
        } else {
            choices.push(false);
            let r = step_dynamic(depth + 1, proxy, choices, arity, mdd, f, map_out)?;
            choices.pop();
            r
        };

        choices.push(true);
        let high = step_dynamic(depth + 1, proxy, choices, arity, mdd, f, map_out)?;
        choices.pop();

        Ok((0..arity).map(|c| mdd.mk_binary(split_atom, low[c], high[c])).collect())
    }

    let mut bools = [false; 3];
    let roots = step_bools(0, &mut bools, &bool_fields, arity, mdd, f, map_out)?;

    // DETERMINISM CANARY: replay Baseline Probe 0 and assert identical trace & output!
    DRIVER.with(|d| {
        let mut st = d.borrow_mut();
        st.choices.clear();
        st.cursor = 0;
        st.recorded_atoms.clear();
    });
    let canary_out = f(&baseline_proxy);
    let canary_atoms = DRIVER.with(|d| d.borrow().recorded_atoms.clone());
    if canary_out != baseline_out || canary_atoms != baseline_atoms {
        return Err(CaptureError::NonDeterministicClosure);
    }

    *arena = DRIVER.with(|d| d.borrow().arena.clone());
    Ok(roots)
}

fn try_trace_predicate<F: Fn(&ProductProxy) -> bool>(
    arena: &mut PlanArena,
    f: F,
) -> Result<ExprId, CaptureError> {
    let mut mdd = MddTable::new();
    let roots = trace_closure_to_mdds(arena, &mut mdd, 1, &f, &|&b, tbl| {
        vec![if b { tbl.true_id() } else { tbl.false_id() }]
    })?;
    // Global Lexicographic Variable Reordering before AST emission!
    let canon_root = mdd.canonicalize_order(roots[0], arena);
    Ok(mdd.to_bool_expr(canon_root, arena))
}

fn trace_predicate<F: Fn(&ProductProxy) -> bool>(arena: &mut PlanArena, f: F) -> ExprId {
    try_trace_predicate(arena, f).expect("LinqR closure capture failed (impure or over probe budget)")
}

// ============================================================================
// 7. `.order_by()`, `.when()`, `.select()`, `.aggregate()`, AND `.update()` TRAITS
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

pub trait SelectTuple: PartialEq {
    const ARITY: usize;
    type Row;
    fn expr_ids(&self) -> Vec<ExprId>;
    fn hydrate(cols: &[Scalar]) -> Self::Row;
}

impl<T> PartialEq for Val<T> {
    fn eq(&self, other: &Self) -> bool {
        driver_decide_cmp(CmpOp::Eq, self.id, other.id)
    }
}

// Wrapper comparator for SelectTuple output equality check in Canary without triggering driver_decide!
#[derive(PartialEq, Eq)]
struct RawIds(Vec<ExprId>);

impl<A: FromScalar> SelectTuple for Val<A> {
    const ARITY: usize = 1;
    type Row = A;
    fn expr_ids(&self) -> Vec<ExprId> { vec![self.id] }
    fn hydrate(cols: &[Scalar]) -> A { A::from_scalar(&cols[0]) }
}

pub trait SelectProjection {
    const ARITY: usize;
    type Row;
    fn expr_ids(&self) -> Vec<ExprId>;
    fn hydrate(cols: &[Scalar]) -> Self::Row;
}

impl<A: FromScalar> SelectProjection for Val<A> {
    const ARITY: usize = 1;
    type Row = A;
    fn expr_ids(&self) -> Vec<ExprId> { vec![self.id] }
    fn hydrate(cols: &[Scalar]) -> A { A::from_scalar(&cols[0]) }
}

impl<A: FromScalar, B: FromScalar> SelectProjection for (Val<A>, Val<B>) {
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
// 8. QUERY PLAN, CAPABILITY SPLITTER, 2VL EVALUATOR & SQL RENDERER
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

    pub fn try_query<F: Fn(&ProductProxy) -> bool>(mut self, f: F) -> Result<Self, CaptureError> {
        let e = try_trace_predicate(&mut self.arena, f)?;
        self.filter = Some(combine_and(&mut self.arena, self.filter, e));
        self.refresh_mask();
        Ok(self)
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

    // Splits filter conjuncts into `(pushed_filter, residual_filter)` against `CapabilityProfile`
    pub fn split_for_capabilities(
        &self,
        caps: CapabilityProfile,
    ) -> Result<(Option<ExprId>, Option<ExprId>), (&'static str, &'static str)> {
        let Some(root) = self.filter else {
            return Ok((None, None));
        };
        let conjuncts = match self.arena.node(root) {
            ExprNode::And(items) => items.clone(),
            _ => vec![root],
        };

        let mut pushed = Vec::new();
        let mut residual = Vec::new();
        let mut first_unsupported = None;

        for c in conjuncts {
            if let Some(bad) = self.find_unsupported(c, caps) {
                if first_unsupported.is_none() {
                    first_unsupported = Some(bad);
                }
                residual.push(c);
            } else {
                pushed.push(c);
            }
        }

        let mut arena_clone = self.arena.clone();
        let p_id = Self::fold_conjuncts(&mut arena_clone, pushed);
        let r_id = Self::fold_conjuncts(&mut arena_clone, residual);
        if r_id.is_some() && !caps.supports_starts_with {
            // Return both split plans; caller checks Strict vs BoundedResidual
        }
        let _ = first_unsupported;
        Ok((p_id, r_id))
    }

    fn find_unsupported(&self, id: ExprId, caps: CapabilityProfile) -> Option<(&'static str, &'static str)> {
        match self.arena.node(id) {
            ExprNode::StartsWith(target, _) if !caps.supports_starts_with => {
                let fid = self.arena.min_field_id(*target).unwrap_or(0);
                Some(("StartsWith", Product::field_name(FieldId(fid))))
            }
            ExprNode::Not(x) => self.find_unsupported(*x, caps),
            ExprNode::And(list) | ExprNode::Or(list) => {
                list.iter().find_map(|&c| self.find_unsupported(c, caps))
            }
            ExprNode::Cmp(_, l, r) | ExprNode::Arith(_, l, r) => {
                self.find_unsupported(*l, caps).or_else(|| self.find_unsupported(*r, caps))
            }
            _ => None,
        }
    }

    fn fold_conjuncts(arena: &mut PlanArena, list: Vec<ExprId>) -> Option<ExprId> {
        match list.len() {
            0 => None,
            1 => Some(list[0]),
            _ => Some(arena.intern(ExprNode::And(list))),
        }
    }

    pub fn to_sql(&self) -> String {
        if !self.updates.is_empty() {
            let sets = self
                .updates
                .iter()
                .map(|u| {
                    format!(
                        "{} = {}",
                        Product::field_name(u.field),
                        self.arena.format_sql(u.value, Product::field_name, Product::is_nullable)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            let mut sql = format!("UPDATE products SET {sets}");
            if let Some(f) = self.filter {
                sql.push_str(&format!(
                    " WHERE {}",
                    self.arena.format_sql(f, Product::field_name, Product::is_nullable)
                ));
            }
            return sql;
        }

        let cols = if !self.aggs.is_empty() {
            self.aggs
                .iter()
                .map(|a| match a {
                    AggKind::Count => "COUNT(*)".to_string(),
                    AggKind::Sum(e) => format!(
                        "COALESCE(SUM({}), 0)",
                        self.arena.format_sql(*e, Product::field_name, Product::is_nullable)
                    ),
                    AggKind::Min(e) => format!(
                        "MIN({})",
                        self.arena.format_sql(*e, Product::field_name, Product::is_nullable)
                    ),
                    AggKind::Max(e) => format!(
                        "MAX({})",
                        self.arena.format_sql(*e, Product::field_name, Product::is_nullable)
                    ),
                })
                .collect::<Vec<_>>()
                .join(", ")
        } else if self.projections.is_empty() {
            "*".to_string()
        } else {
            self.projections
                .iter()
                .map(|&e| self.arena.format_sql(e, Product::field_name, Product::is_nullable))
                .collect::<Vec<_>>()
                .join(", ")
        };

        let mut sql = format!("SELECT {cols} FROM products");
        if let Some(f) = self.filter {
            sql.push_str(&format!(
                " WHERE {}",
                self.arena.format_sql(f, Product::field_name, Product::is_nullable)
            ));
        }
        if !self.sorts.is_empty() {
            let order = self
                .sorts
                .iter()
                .map(|s| {
                    let d = match s.dir { SortDir::Asc => "ASC", SortDir::Desc => "DESC" };
                    format!(
                        "{} {}",
                        self.arena.format_sql(s.expr, Product::field_name, Product::is_nullable),
                        d
                    )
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

// Authoritative 2VL In-Memory Evaluator (`Scalar::Null != Scalar::Str("VIP")` is `true`!)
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
            let res = match op {
                CmpOp::Eq => lv == rv, // 2VL: Null == Null is true, Null == Str is false
                CmpOp::Ne => lv != rv, // 2VL: Null != Str is TRUE!
                _ => {
                    let ord = cmp_scalars(&lv, &rv);
                    match op {
                        CmpOp::Lt => ord == Some(Ordering::Less),
                        CmpOp::Le => matches!(ord, Some(Ordering::Less | Ordering::Equal)),
                        CmpOp::Gt => ord == Some(Ordering::Greater),
                        CmpOp::Ge => matches!(ord, Some(Ordering::Greater | Ordering::Equal)),
                        _ => unreachable!(),
                    }
                }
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
            Scalar::Null => Scalar::Bool(false),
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
        (Scalar::Null, Scalar::Null) => Some(Ordering::Equal),
        (Scalar::Null, _) => Some(Ordering::Less), // 2VL: None orders before Some(_)
        (_, Scalar::Null) => Some(Ordering::Greater),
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

    sort_and_window(&mut matched, plan);
    matched
}

fn sort_and_window<'a>(matched: &mut Vec<&'a Product>, plan: &QueryPlan) {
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
    if plan.skip > 0 {
        *matched = matched.iter().copied().skip(plan.skip).collect();
    }
    if let Some(n) = plan.take {
        matched.truncate(n);
    }
}

//Capability-negotiated remote execution (`Strict` by default; `BoundedResidual` on opt-in!)
fn execute_provider<'a>(
    plan: &QueryPlan,
    db: AsyncDb<'a>,
    mode: PushdownMode,
) -> Result<Vec<&'a Product>, LinqError> {
    if let Some(root) = plan.filter {
        if let Some((op, field)) = plan.find_unsupported(root, db.caps) {
            match mode {
                PushdownMode::Strict => {
                    return Err(LinqError::PushdownUnsupported { operator: op, field });
                }
                PushdownMode::BoundedResidual(budget) => {
                    // Split into pushed conjuncts vs residual conjuncts!
                    let conjuncts = match plan.arena.node(root) {
                        ExprNode::And(items) => items.clone(),
                        _ => vec![root],
                    };
                    let mut pushed = Vec::new();
                    let mut residual = Vec::new();
                    for c in conjuncts {
                        if plan.find_unsupported(c, db.caps).is_some() {
                            residual.push(c);
                        } else {
                            pushed.push(c);
                        }
                    }

                    // 1. Remote DB executes ONLY pushed predicates (NO premature skip/take!)
                    let pushed_stream = db.rows.iter().filter(|row| {
                        pushed.iter().all(|&p| eval_expr(&plan.arena, p, row) == Scalar::Bool(true))
                    });

                    // 2. Enforce `ResidualBudget::max_scanned_rows` while streaming into residual filter
                    let mut scanned = 0usize;
                    let mut surviving = Vec::new();
                    for row in pushed_stream {
                        scanned += 1;
                        if scanned > budget.max_scanned_rows {
                            return Err(LinqError::ResidualBudgetExceeded {
                                scanned_rows: scanned,
                                max_scanned_rows: budget.max_scanned_rows,
                            });
                        }
                        if residual.iter().all(|&r| eval_expr(&plan.arena, r, row) == Scalar::Bool(true)) {
                            surviving.push(row);
                        }
                    }

                    // 3. Apply deferred sort + skip + take AFTER residual filtering!
                    sort_and_window(&mut surviving, plan);
                    return Ok(surviving);
                }
            }
        }
    }
    Ok(eval_matching(plan, db.rows))
}

// ============================================================================
// 9. BOUND QUERIES & DESTINATION-DIRECTED MATERIALIZATION (`From` + `IntoFuture`)
// ============================================================================

pub struct BoundQuery<S, Dest> {
    source: S,
    pub plan: QueryPlan,
    pub mode: PushdownMode,
    _dest: PhantomData<fn() -> Dest>,
}

pub struct ProjectedQuery<S, Tup, Dest> {
    source: S,
    pub plan: QueryPlan,
    pub mode: PushdownMode,
    _tup: PhantomData<fn() -> (Tup, Dest)>,
}

pub struct AggQuery<S, Spec> {
    source: S,
    pub plan: QueryPlan,
    pub mode: PushdownMode,
    _spec: PhantomData<fn() -> Spec>,
}

pub trait LinqSource: Sized {
    fn query<Dest, F: Fn(&ProductProxy) -> bool>(self, f: F) -> BoundQuery<Self, Dest> {
        let mut plan = QueryPlan::default();
        let e = trace_predicate(&mut plan.arena, f);
        plan.filter = Some(e);
        plan.refresh_mask();
        BoundQuery {
            source: self,
            plan,
            mode: PushdownMode::Strict, // Strict by default!
            _dest: PhantomData,
        }
    }
}

impl LinqSource for &[Product] {}
impl LinqSource for &Vec<Product> {}
impl LinqSource for &mut Vec<Product> {}

#[derive(Clone, Copy)]
pub struct AsyncDb<'a> {
    pub rows: &'a [Product],
    pub caps: CapabilityProfile,
}

impl<'a> AsyncDb<'a> {
    pub fn full(rows: &'a [Product]) -> Self {
        Self { rows, caps: CapabilityProfile::FULL }
    }
    pub fn indexed_only(rows: &'a [Product]) -> Self {
        Self { rows, caps: CapabilityProfile::INDEXED_ONLY }
    }
}

impl<'a> LinqSource for AsyncDb<'a> {}

impl<S, Dest> BoundQuery<S, Dest> {
    pub fn allow_residual(mut self, budget: ResidualBudget) -> Self {
        self.mode = PushdownMode::BoundedResidual(budget);
        self
    }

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
        let neg = self.plan.arena.intern_not(e);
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

    pub fn select<Tup: SelectProjection, NextDest, F: Fn(&ProductProxy) -> Tup>(
        mut self,
        f: F,
    ) -> ProjectedQuery<S, Tup, NextDest> {
        let mut mdd = MddTable::new();
        let wrapped = |p: &ProductProxy| RawIds(f(p).expr_ids());
        let roots = trace_closure_to_mdds(&mut self.plan.arena, &mut mdd, Tup::ARITY, &wrapped, &|out, tbl| {
            out.0.iter().map(|&eid| tbl.intern(MddNode::ExprTerm(eid))).collect()
        })
        .expect("LinqR .select() closure capture failed");
        self.plan.projections = roots
            .into_iter()
            .map(|r| mdd.to_value_expr(r, &mut self.plan.arena))
            .collect();
        self.plan.refresh_mask();
        ProjectedQuery { source: self.source, plan: self.plan, mode: self.mode, _tup: PhantomData }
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
        AggQuery { source: self.source, plan: self.plan, mode: self.mode, _spec: PhantomData }
    }
}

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

// --- Async Materialization via `core::future::IntoFuture` ---
pub struct ReadyFuture<T>(Option<T>);
impl<T> Unpin for ReadyFuture<T> {}
impl<T> Future for ReadyFuture<T> {
    type Output = T;
    fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<T> {
        Poll::Ready(self.0.take().unwrap())
    }
}

pub trait AsyncMaterialize<Dest> {
    fn exec_async(plan: QueryPlan, db: AsyncDb<'_>, mode: PushdownMode) -> Result<Dest, LinqError>;
}

impl AsyncMaterialize<Vec<Product>> for AsyncDb<'_> {
    fn exec_async(plan: QueryPlan, db: AsyncDb<'_>, mode: PushdownMode) -> Result<Vec<Product>, LinqError> {
        Ok(execute_provider(&plan, db, mode)?.into_iter().cloned().collect())
    }
}
impl AsyncMaterialize<Option<Product>> for AsyncDb<'_> {
    fn exec_async(mut plan: QueryPlan, db: AsyncDb<'_>, mode: PushdownMode) -> Result<Option<Product>, LinqError> {
        plan.take = Some(1); // Demand::First!
        Ok(execute_provider(&plan, db, mode)?.into_iter().next().cloned())
    }
}
impl AsyncMaterialize<usize> for AsyncDb<'_> {
    fn exec_async(plan: QueryPlan, db: AsyncDb<'_>, mode: PushdownMode) -> Result<usize, LinqError> {
        Ok(execute_provider(&plan, db, mode)?.len())
    }
}
impl AsyncMaterialize<bool> for AsyncDb<'_> {
    fn exec_async(mut plan: QueryPlan, db: AsyncDb<'_>, mode: PushdownMode) -> Result<bool, LinqError> {
        plan.take = Some(1); // Demand::Exists!
        Ok(!execute_provider(&plan, db, mode)?.is_empty())
    }
}

impl<'a, Dest> IntoFuture for BoundQuery<AsyncDb<'a>, Dest>
where
    AsyncDb<'a>: AsyncMaterialize<Dest>,
{
    type Output = Result<Dest, LinqError>;
    type IntoFuture = ReadyFuture<Result<Dest, LinqError>>;
    fn into_future(self) -> Self::IntoFuture {
        ReadyFuture(Some(AsyncDb::exec_async(self.plan, self.source, self.mode)))
    }
}

pub trait AsyncProject<Tup, Dest> {
    fn exec_project(plan: QueryPlan, db: AsyncDb<'_>, mode: PushdownMode) -> Result<Dest, LinqError>;
}

impl<Tup: SelectProjection> AsyncProject<Tup, Vec<Tup::Row>> for AsyncDb<'_> {
    fn exec_project(plan: QueryPlan, db: AsyncDb<'_>, mode: PushdownMode) -> Result<Vec<Tup::Row>, LinqError> {
        let out = execute_provider(&plan, db, mode)?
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
    fn exec_project(plan: QueryPlan, db: AsyncDb<'_>, mode: PushdownMode) -> Result<HashMap<K, V>, LinqError> {
        let map = execute_provider(&plan, db, mode)?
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
    type Output = Result<Dest, LinqError>;
    type IntoFuture = ReadyFuture<Result<Dest, LinqError>>;
    fn into_future(self) -> Self::IntoFuture {
        ReadyFuture(Some(AsyncDb::exec_project(self.plan, self.source, self.mode)))
    }
}

impl<'a, Spec: AggSpecTuple> IntoFuture for AggQuery<AsyncDb<'a>, Spec> {
    type Output = Result<Spec::Out, LinqError>;
    type IntoFuture = ReadyFuture<Result<Spec::Out, LinqError>>;
    fn into_future(self) -> Self::IntoFuture {
        let matched = execute_provider(&self.plan, self.source, self.mode);
        ReadyFuture(Some(matched.map(|rows| Spec::eval_all(&self.plan.aggs, &self.plan.arena, &rows))))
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
// 10. END-TO-END PROOF SUITE (INCLUDING V2 HARDENED GUARANTEES)
// ============================================================================

async fn run_demo(catalog: &mut Vec<Product>) -> Result<(), LinqError> {
    use SortDir::Desc;
    let db = AsyncDb::full(catalog.as_slice());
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

    // 2. V2 CANONICALIZATION PROOF: Different clause orders, De Morgan negation, reversed
    //    operands (`0 == p.discount`), and discrete integer bounds (`p.price > 99` vs `!(p.price < 100)`)
    //    produce CHARACTER-FOR-CHARACTER IDENTICAL canonical SQL!
    let plan_a = Product::plan().query(|p| p.price > 99 && p.discount == 0 && p.available);
    let plan_b = Product::plan().query(|p| 0 == p.discount && !(p.price < 100) && p.available);
    assert_eq!(plan_a.to_sql(), plan_b.to_sql());
    println!("[2] Order-Independent Canonical PlanIR:\n    plan_a == plan_b => {}\n", plan_a.to_sql());

    // 3. V2 DETERMINISM CANARY PROOF: Impure closure using interior mutability (`Cell`) is caught!
    let flip = Cell::new(false);
    let impure_attempt = Product::plan().try_query(|p| {
        flip.set(!flip.get());
        flip.get() && p.available
    });
    assert_eq!(impure_attempt.unwrap_err(), CaptureError::NonDeterministicClosure);
    println!("[3] Determinism Canary caught impure closure: Err(NonDeterministicClosure)\n");

    // 4. V2 STRICT-BY-DEFAULT PUSHDOWN & BOUNDED RESIDUAL BUDGET PROOF:
    let limited_db = AsyncDb::indexed_only(catalog.as_slice());

    // 4a. Default `Strict` mode rejects unpushable `starts_with` before scanning!
    let strict_err: Result<Vec<Product>, LinqError> = limited_db
        .query(|p| p.available && p.name.starts_with("RTX"))
        .await;
    assert_eq!(
        strict_err.unwrap_err(),
        LinqError::PushdownUnsupported { operator: "StartsWith", field: "name" }
    );

    // 4b. Opt-in `ResidualBudget` with too-small row cap (max 2, while 4 rows are `available`) aborts safely!
    let over_budget: Result<Vec<Product>, LinqError> = limited_db
        .query(|p| p.available && p.name.starts_with("RTX"))
        .allow_residual(ResidualBudget { max_scanned_rows: 2 })
        .await;
    assert_eq!(
        over_budget.unwrap_err(),
        LinqError::ResidualBudgetExceeded { scanned_rows: 3, max_scanned_rows: 2 }
    );

    // 4c. Opt-in `ResidualBudget` within cap succeeds and defers `.take(1)` until AFTER residual filter!
    let budgeted_ok: Vec<Product> = limited_db
        .query(|p| p.available && p.name.starts_with("RTX"))
        .order_by(|p| p.price.asc())
        .take(1)
        .allow_residual(ResidualBudget { max_scanned_rows: 10 })
        .await?;
    assert_eq!(budgeted_ok.len(), 1);
    assert_eq!(budgeted_ok[0].name, "RTX 3050");
    println!("[4] Strict pushdown + ResidualBudget verified (deferred LIMIT 1 -> '{}')\n", budgeted_ok[0].name);

    // 5. V2 2VL NULLABLE SEMANTICS PROOF (`promo_tag != Some("LEGACY")` includes `None` via `IS DISTINCT FROM`)!
    let null_safe_q = db.query(|p| p.available && p.promo_tag != Some("LEGACY"));
    println!("[5] 2VL Null-Safe SQL (`IS DISTINCT FROM`):\n    {}\n", null_safe_q.plan.to_sql());
    let non_legacy: Vec<Product> = null_safe_q.await?;
    assert_eq!(non_legacy.len(), 3); // Includes items where `promo_tag` is `None`!

    // 6. `Copy` `Val<T>` handles + native Rust `match` inside `.select()` -> SQL `CASE WHEN` + `HashMap`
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

    println!("[6] `.select()` with Rust `match` -> CASE WHEN SQL:\n    {}\n", repriced_query.plan.to_sql());
    let price_book: HashMap<u64, i64> = repriced_query.await?;
    assert_eq!(price_book[&1], 380);
    assert_eq!(price_book[&2], 800);
    assert_eq!(price_book[&4], 150);

    // 7. Single-pass `.aggregate()` + Destination-directed `usize` / `bool` / `Option<Product>`
    let (cnt, net_sum, max_price): (usize, i64, Option<i64>) = db
        .query(|p| p.available)
        .aggregate(|p| (p.count(), (p.price - p.discount).sum(), p.price.max()))
        .await?;
    assert_eq!((cnt, net_sum, max_price), (4, 2120, Some(950)));

    let active_count: usize         = db.query(|p| p.available).await?;
    let has_clearance: bool         = db.query(|p| p.tier == Tier::Clearance).await?;
    let exact_item: Option<Product> = db.query(|p| p.id == 2).await?;
    assert_eq!(active_count, 4);
    assert!(has_clearance);
    assert_eq!(exact_item.unwrap().name, "RX 7900 XTX");

    // 8. O(1) `.mentions()`, `.rewrite()`, sync `.into()`, and set-oriented `.update()`
    let detached = Product::plan().query(|p| p.available && p.price >= 500);
    assert!(detached.mentions(Product::field(|p| p.price)));
    assert!(!detached.mentions(Product::field(|p| p.adult_only)));

    let local_gpus: Vec<Product> = catalog
        .as_slice()
        .query(|p| p.category == "GPU" && p.available)
        .order_by(|p| p.price.desc())
        .into();
    assert_eq!(local_gpus.len(), 3);

    let (updated_rows, update_sql) = catalog
        .query(|p| p.available && p.tier == Tier::Clearance)
        .update(|p| (
            p.discount.set(p.price / 5),
            p.featured.set(true),
        ));
    println!("[7] Set-oriented `.update()` SQL:\n    {}\n", update_sql);
    assert_eq!(updated_rows, 1);
    assert_eq!(catalog[3].discount, 60);

    println!("All LinqR v2 feasibility & hardening assertions passed!");
    Ok(())
}

fn main() {
    let mut catalog = vec![
        Product {
            id: 1, name: "RTX 3060 Ti".into(), category: "GPU".into(),
            available: true, featured: false, adult_only: false,
            tier: Tier::Vip, price: 400, discount: 20, promo_tag: None,
        },
        Product {
            id: 2, name: "RX 7900 XTX".into(), category: "GPU".into(),
            available: true, featured: true, adult_only: false,
            tier: Tier::Vip, price: 950, discount: 100, promo_tag: Some("LAUNCH".into()),
        },
        Product {
            id: 3, name: "Archive Poster".into(), category: "Art".into(),
            available: true, featured: false, adult_only: true,
            tier: Tier::Vip, price: 600, discount: 0, promo_tag: Some("LEGACY".into()),
        },
        Product {
            id: 4, name: "RTX 3050".into(), category: "GPU".into(),
            available: true, featured: false, adult_only: false,
            tier: Tier::Clearance, price: 300, discount: 10, promo_tag: None,
        },
        Product {
            id: 5, name: "Legacy Thin Client".into(), category: "Node".into(),
            available: false, featured: false, adult_only: false,
            tier: Tier::Clearance, price: 80, discount: 0, promo_tag: Some("LEGACY".into()),
        },
        Product {
            id: 6, name: "RX 7800 XT".into(), category: "GPU".into(),
            available: false, featured: true, adult_only: false,
            tier: Tier::Standard, price: 500, discount: 25, promo_tag: None,
        },
    ];

    block_on(run_demo(&mut catalog)).expect("v2 demo succeeded");
}
