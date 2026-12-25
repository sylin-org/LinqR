use super::*;

// ============================================================================
// Binary decision diagram in evaluation order

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct BddId(u32);
impl BddId {
    // The first two IDs are fixed Boolean terminals.
    fn entry(index: usize) -> Self {
        Self(index as u32 + 2)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum BddNode {
    BoolTerm(bool),
    ExprTerm(Atom),
    Binary { cond: Atom, low: BddId, high: BddId },
}

struct BddTable {
    nodes: Entries<BddNode>,
    dedup: HashMap<BddNode, BddId>,
    work_left: Cell<usize>,
}

impl BddTable {
    fn new() -> Self {
        Self {
            nodes: Entries::default(),
            dedup: HashMap::new(),
            work_left: Cell::new(MAX_TOTAL_DECISIONS * MAX_DECISIONS_PER_PROBE),
        }
    }
    fn exhausted(&self) -> bool {
        self.work_left.get() == 0
    }
    fn step(&self) -> bool {
        let remaining = self.work_left.get();
        self.work_left.set(remaining.saturating_sub(1));
        remaining != 0
    }
    // The two terminals occupy no entries in the diagram.
    fn false_id(&self) -> BddId {
        BddId(0)
    }
    fn true_id(&self) -> BddId {
        BddId(1)
    }
    fn node(&self, id: BddId) -> &BddNode {
        match id.0 {
            0 => &BddNode::BoolTerm(false),
            1 => &BddNode::BoolTerm(true),
            n => &self.nodes[n as usize - 2],
        }
    }

    fn leaf(&mut self, term: LeafTerm) -> BddId {
        let value = match term {
            LeafTerm::Bool(b) => return if b { self.true_id() } else { self.false_id() },
            LeafTerm::Field(id) => Atom::Known(KnownExpr::Field(id)),
            LeafTerm::Expr(id) => Atom::Built(id),
        };
        self.intern(BddNode::ExprTerm(value))
    }

    fn intern(&mut self, node: BddNode) -> BddId {
        // Small diagrams already have all their keys in the node vector. Only build the
        // second index when the diagram grows, preserving IDs across the transition.
        const LINEAR_LIMIT: usize = 8;
        if self.dedup.is_empty() {
            if let Some(i) = self.nodes.iter().position(|n| n == &node) {
                return BddId::entry(i);
            }
            if self.nodes.len() < LINEAR_LIMIT {
                let id = BddId::entry(self.nodes.len());
                self.nodes.push(node);
                return id;
            }
            self.dedup.extend(
                self.nodes
                    .iter()
                    .copied()
                    .enumerate()
                    .map(|(i, n)| (n, BddId::entry(i))),
            );
        }
        if let Some(&id) = self.dedup.get(&node) {
            return id;
        }
        let id = BddId::entry(self.nodes.len());
        self.nodes.push(node);
        self.dedup.insert(node, id);
        id
    }

    fn lower(&self, id: BddId, arena: &mut PlanArena) -> ExprId {
        self.root(id, arena).lower(arena)
    }

    fn lower_bool(&self, id: BddId, arena: &mut PlanArena) -> ExprId {
        let expr = self.lower(id, arena);
        if arena.ty(expr) == ValueType::of(ValueKind::Bool, true) {
            arena.compare_literal(CmpOp::Eq, expr, Scalar::Bool(true))
        } else {
            expr
        }
    }

    // All output slots use the same reducer. Only Boolean terminals enable
    // logical rewrites. Value branches retain their ordered CASE expression.
    fn root(&self, id: BddId, arena: &mut PlanArena) -> Atom {
        if let Some(error) = arena.capture_error() {
            return Atom::Built(arena.refuse(error));
        }
        if !self.step() {
            return Atom::Built(arena.refuse(CaptureError::DecisionDiagram));
        }
        Atom::Built(match self.node(id) {
            BddNode::BoolTerm(b) => arena.intern(ExprNode::ConstBool(*b)),
            BddNode::ExprTerm(e) => return *e,
            BddNode::Binary { cond, low, high } => {
                let f = self.false_id();
                let t = self.true_id();
                // Only identity can pass the decision through. Equal outcomes
                // must still evaluate a potentially checked condition.
                if *low == f && *high == t {
                    return *cond;
                }
                let cond_raw = cond.lower(arena);
                let cond = if arena.ty(cond_raw) == ValueType::of(ValueKind::Bool, true) {
                    arena.compare_literal(CmpOp::Eq, cond_raw, Scalar::Bool(true))
                } else {
                    cond_raw
                };
                if *low == t && *high == f {
                    arena.mk_negated(cond)
                } else if low == high {
                    let value = self.lower(*low, arena);
                    arena.intern(ExprNode::CaseWhen {
                        arms: vec![(cond, value)],
                        else_expr: value,
                    })
                } else if *low == f {
                    let h = self.lower_bool(*high, arena);
                    arena.mk_and(cond, h)
                } else if *high == f {
                    let nc = arena.mk_negated(cond);
                    let l = self.lower_bool(*low, arena);
                    arena.mk_and(nc, l)
                } else if *low == t {
                    let nc = arena.mk_negated(cond);
                    let h = self.lower_bool(*high, arena);
                    arena.mk_or(nc, h)
                } else if *high == t {
                    let l = self.lower_bool(*low, arena);
                    arena.mk_or(cond, l)
                } else {
                    // Both arms read the same second test, with opposite polarity.
                    // Recover the same comparison that an explicit expression emits.
                    if let (
                        BddNode::Binary {
                            cond: a,
                            low: ll,
                            high: lh,
                        },
                        BddNode::Binary {
                            cond: b,
                            low: hl,
                            high: hh,
                        },
                    ) = (self.node(*low), self.node(*high))
                        && a == b
                        && ll == hh
                        && lh == hl
                    {
                        let op = match (*hl, *hh) {
                            pair if pair == (f, t) => Some(CmpOp::Eq),
                            pair if pair == (t, f) => Some(CmpOp::Ne),
                            _ => None,
                        };
                        if let Some(op) = op {
                            let right = a.lower(arena);
                            return Atom::Built(arena.compare(op, cond, right));
                        }
                    }
                    let h = self.lower(*high, arena);
                    let l = self.lower(*low, arena);
                    arena.intern(ExprNode::CaseWhen {
                        arms: vec![(cond, h)],
                        else_expr: l,
                    })
                }
            }
        })
    }
}

struct Trace<'t, T: Queryable, F, MapOut> {
    f: &'t F,
    map_out: &'t mut MapOut,
    _entity: PhantomData<fn() -> T>,
}

impl<T, Out, F, MapOut, Roots> Trace<'_, T, F, MapOut>
where
    T: Queryable,
    F: Fn(&T::Proxy) -> Out,
    MapOut: FnMut(Out, &mut BddTable) -> Result<Roots, CaptureError>,
    Roots: AsRef<[BddId]> + AsMut<[BddId]>,
{
    // A predicate has one root on the stack. A projection carries one per output slot.
    fn join_binary(bdd: &mut BddTable, cond: Atom, mut low: Roots, high: Roots) -> Roots {
        // A branch that contributes to one output must not wrap independent
        // siblings. If it changes no result, retain its check once.
        let observable = low.as_ref() != high.as_ref();
        for (slot, (low, &high)) in low.as_mut().iter_mut().zip(high.as_ref()).enumerate() {
            if *low == high && (observable || slot != 0) {
                continue;
            }
            *low = bdd.intern(BddNode::Binary {
                cond,
                low: *low,
                high,
            });
        }
        low
    }

    // Each call visits one new leaf. The path already contains the false answers
    // we just observed, so only the true siblings require another invocation.
    fn walk(&mut self, bdd: &mut BddTable) -> Result<Roots, CaptureError> {
        let (depth, proxy) = DRIVER.with_borrow_mut(|ctx| {
            ctx.cursor = 0;
            ctx.decisions = 0;
            let proxy = T::make_proxy(Probe(Some(&ctx.path)));
            ctx.arena
                .capture_error()
                .map_or(Ok((ctx.path.len(), proxy)), Err)
        })?;
        let out = (self.f)(&proxy);
        DRIVER.with_borrow_mut(|ctx| {
            ctx.finish_lookup();
            if let Some(error) = ctx.arena.capture_error() {
                return Err(error);
            }
            if ctx.cursor < depth {
                return Err(CaptureError::ReplayDrift);
            }
            Ok(())
        })?;
        let mut roots = (self.map_out)(out, bdd)?;
        while let Some(atom) = DRIVER.with_borrow_mut(|ctx| {
            if ctx.path.len() == depth {
                return None;
            }
            let (atom, choice) = ctx.path.last_mut().unwrap();
            *choice = true;
            Some(*atom)
        }) {
            // A branch must belong to a row expression. Keys, counts and
            // retained rows alone have nowhere to preserve a fallible test.
            if roots.as_ref().is_empty() {
                return Err(CaptureError::InvalidOperands);
            }
            let high = self.walk(bdd)?;
            DRIVER.with_borrow_mut(|ctx| ctx.backtrack());
            roots = Self::join_binary(bdd, atom, roots, high);
        }
        Ok(roots)
    }
}

fn trace_bdds<T, Out, F, MapOut, Roots>(
    arena: &mut PlanArena,
    bdd: &mut BddTable,
    f: &F,
    map_out: &mut MapOut,
) -> Result<Roots, CaptureError>
where
    T: Queryable,
    F: Fn(&T::Proxy) -> Out,
    MapOut: FnMut(Out, &mut BddTable) -> Result<Roots, CaptureError>,
    Roots: AsRef<[BddId]> + AsMut<[BddId]>,
{
    let _scope = DriverScope::enter(arena);

    let mut trace = Trace::<T, F, MapOut> {
        f,
        map_out,
        _entity: PhantomData,
    };
    trace.walk(bdd)
}

pub fn capture_predicate<T: Queryable, F: Fn(&T::Proxy) -> bool>(
    arena: &mut PlanArena,
    f: F,
) -> ExprId {
    capture_atom::<T>(arena, |p| LeafTerm::Bool(f(p))).lower(arena)
}

pub(crate) fn capture_atom<T: Queryable>(
    arena: &mut PlanArena,
    f: impl Fn(&T::Proxy) -> LeafTerm,
) -> Atom {
    let mut bdd = BddTable::new();
    let roots =
        trace_bdds::<T, _, _, _, _>(arena, &mut bdd, &f, &mut |term, tbl: &mut BddTable| {
            Ok([tbl.leaf(term)])
        });
    let roots = match roots {
        Ok(roots) => roots,
        Err(error) => return Atom::Built(arena.refuse(error)),
    };
    let atom = bdd.root(roots[0], arena);
    if bdd.exhausted() {
        Atom::Built(arena.refuse(CaptureError::DecisionDiagram))
    } else {
        atom
    }
}

/// What one output slot of an unadorned closure is on one
/// probe. A `Val` is an expression; a native `bool` field is a concrete value for that
/// probe, and the BDD reducer turns the per-probe values back into one expression.
#[derive(Clone, Copy)]
pub enum LeafTerm {
    Field(FieldId),
    Bool(bool),
    Expr(ExprId),
}

/// A value an unadorned closure may return in a sort-key or projection slot.
pub trait Leaf {
    type Out;
    fn term(&self) -> LeafTerm;
}
impl<T: ColumnType> Leaf for Val<T> {
    type Out = T;
    fn term(&self) -> LeafTerm {
        match self.handle() {
            Handle::Field(field) => LeafTerm::Field(field),
            Handle::Expr(id) => LeafTerm::Expr(id),
        }
    }
}
impl Leaf for bool {
    type Out = bool;
    fn term(&self) -> LeafTerm {
        LeafTerm::Bool(*self)
    }
}
impl<E: QueryableEnum> Leaf for E {
    type Out = E;
    fn term(&self) -> LeafTerm {
        LeafTerm::Expr(driver_bind_param(Scalar::Sym(self.to_sym())))
    }
}

/// Probes `f` over every path and reduces each of its `arity` output slots to one expression.
pub(crate) fn capture_values<T, Out, F, Extract>(
    arena: &mut PlanArena,
    arity: usize,
    f: F,
    mut extract: Extract,
) -> Vec<ExprId>
where
    T: Queryable,
    F: Fn(&T::Proxy) -> Out,
    Extract: FnMut(Out, &mut dyn FnMut(LeafTerm)) -> Result<(), CaptureError>,
{
    let mut bdd = BddTable::new();
    let roots = trace_bdds::<T, _, _, _, _>(arena, &mut bdd, &f, &mut |out, tbl: &mut BddTable| {
        let mut ids = Vec::with_capacity(arity);
        extract(out, &mut |term| ids.push(tbl.leaf(term)))?;
        assert_eq!(
            ids.len(),
            arity,
            "a captured result must supply its declared number of slots"
        );
        Ok(ids)
    });
    let roots = match roots {
        Ok(roots) => roots,
        Err(error) => return vec![arena.refuse(error); arity],
    };
    let exprs = roots.into_iter().map(|r| bdd.lower(r, arena)).collect();
    if bdd.exhausted() {
        vec![arena.refuse(CaptureError::DecisionDiagram); arity]
    } else {
        exprs
    }
}

/// A literal as a `Val`, for a branch that has to have the same type as a column:
/// `if p.featured { 0.into() } else { p.price }`.
impl<T: IntoScalar> From<T> for Val<T> {
    fn from(v: T) -> Self {
        Val::new(driver_bind_param(v.into_scalar()))
    }
}
impl<T: IntoScalar> Val<T> {
    pub fn lit(v: T) -> Self {
        v.into()
    }
}

// Conversion of a Rust literal into a bound `Scalar` (`Val::from`, `Val<Option<T>>::unwrap_or`).
pub trait IntoScalar {
    fn into_scalar(self) -> Scalar;
}
impl IntoScalar for i64 {
    fn into_scalar(self) -> Scalar {
        Scalar::I64(self)
    }
}
impl IntoScalar for u64 {
    fn into_scalar(self) -> Scalar {
        Scalar::U64(self)
    }
}
impl IntoScalar for usize {
    fn into_scalar(self) -> Scalar {
        Scalar::U64(self as u64)
    }
}
impl IntoScalar for String {
    fn into_scalar(self) -> Scalar {
        Scalar::Str(self)
    }
}
impl<T: IntoScalar> IntoScalar for Option<T> {
    fn into_scalar(self) -> Scalar {
        self.map_or(Scalar::Null, T::into_scalar)
    }
}
impl<T: crate::entity::ArrayElem> IntoScalar for Vec<T> {
    fn into_scalar(self) -> Scalar {
        self.to_scalar()
    }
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
        decide(Atom::Built(id))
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
    u64,
    u32,
    u16,
    u8,
    usize,
    i64,
    i32,
    i16,
    i8,
    f64,
    f32,
    char,
    String,
    Vec<u8>
);

impl<T> RuleOutput for Option<T> {
    type Proxy = Val<Option<T>>;
    fn from_expr(id: ExprId) -> Val<Option<T>> {
        Val::new(id)
    }
}
impl<T: crate::entity::ArrayElem> RuleOutput for Vec<T> {
    type Proxy = Val<Vec<T>>;
    fn from_expr(id: ExprId) -> Val<Vec<T>> {
        Val::new(id)
    }
}

/// Captures an element predicate inside `Val<Vec<T>>::any` / `all` using the active capture arena
/// and owner while isolating its BDD path from the enclosing row trace.
pub(super) fn capture_array_quantifier<T: crate::entity::ArrayElem, F: Fn(Val<T>) -> bool>(
    array: Val<Vec<T>>,
    is_all: bool,
    f: F,
) -> bool {
    struct InnerTraceGuard {
        path: Entries<(Atom, bool)>,
        cursor: usize,
        lowered: usize,
        pending_flag: Option<Flag>,
        decisions: usize,
    }

    impl Drop for InnerTraceGuard {
        fn drop(&mut self) {
            DRIVER.with_borrow_mut(|ctx| {
                ctx.arena.leave_array_scope();
                std::mem::swap(&mut ctx.path, &mut self.path);
                ctx.cursor = self.cursor;
                ctx.lowered = self.lowered;
                ctx.pending_flag = self.pending_flag;
                ctx.decisions = self.decisions;
            });
        }
    }

    fn walk_elem<T: crate::entity::ArrayElem, F: Fn(Val<T>) -> bool>(
        f: &F,
        elem: Val<T>,
        bdd: &mut BddTable,
    ) -> Result<BddId, CaptureError> {
        let depth = DRIVER.with_borrow_mut(|ctx| {
            ctx.cursor = 0;
            ctx.decisions = 0;
            ctx.arena.capture_error().map_or(Ok(ctx.path.len()), Err)
        })?;
        let out = f(elem);
        DRIVER.with_borrow_mut(|ctx| {
            ctx.finish_lookup();
            if let Some(error) = ctx.arena.capture_error() {
                return Err(error);
            }
            if ctx.cursor < depth {
                return Err(CaptureError::ReplayDrift);
            }
            Ok(())
        })?;
        let mut root = bdd.leaf(LeafTerm::Bool(out));
        while let Some(atom) = DRIVER.with_borrow_mut(|ctx| {
            if ctx.path.len() == depth {
                return None;
            }
            let (atom, choice) = ctx.path.last_mut().unwrap();
            *choice = true;
            Some(*atom)
        }) {
            let high = walk_elem(f, elem, bdd)?;
            DRIVER.with_borrow_mut(|ctx| ctx.backtrack());
            if root != high {
                root = bdd.intern(BddNode::Binary {
                    cond: atom,
                    low: root,
                    high,
                });
            }
        }
        Ok(root)
    }

    let elem_ty = ValueType::of(T::COL.kind(T::VARIANTS), false);
    let setup = DRIVER.with_borrow_mut(|ctx| {
        let arena = ctx.arena();
        let array_id = array.expr(arena).resolve(arena);
        if let Some(err) = arena.capture_error() {
            return Err(err);
        }
        let depth = arena.enter_array_scope();
        let elem_id = arena.intern(ExprNode::ArrayElem { depth, ty: elem_ty });
        let mut guard = InnerTraceGuard {
            path: Entries::default(),
            cursor: ctx.cursor,
            lowered: ctx.lowered,
            pending_flag: ctx.pending_flag.take(),
            decisions: ctx.decisions,
        };
        std::mem::swap(&mut ctx.path, &mut guard.path);
        ctx.cursor = 0;
        ctx.lowered = 0;
        ctx.decisions = 0;
        Ok((array_id, Val::<T>::new(elem_id), guard))
    });

    let (array_id, elem_val, guard) = match setup {
        Ok(v) => v,
        Err(err) => {
            let id = DRIVER.with_borrow_mut(|ctx| ctx.arena.refuse(err));
            return decide(Atom::Built(id));
        }
    };

    let mut bdd = BddTable::new();
    let walked = walk_elem(&f, elem_val, &mut bdd);
    let pred_id = DRIVER.with_borrow_mut(|ctx| match walked {
        Ok(root) => {
            let id = bdd.lower_bool(root, &mut ctx.arena);
            if bdd.exhausted() {
                ctx.arena.refuse(CaptureError::DecisionDiagram)
            } else {
                id
            }
        }
        Err(err) => ctx.arena.refuse(err),
    });
    drop(guard);

    let node = if is_all {
        ExprNode::ArrayAll {
            array: array_id,
            elem: elem_ty,
            pred: pred_id,
        }
    } else {
        ExprNode::ArrayAny {
            array: array_id,
            elem: elem_ty,
            pred: pred_id,
        }
    };
    let quant_id = DRIVER.with_borrow_mut(|ctx| ctx.arena().intern(node));
    decide(Atom::Built(quant_id))
}

/// Evaluates an explicit `q!`-lowered domain rule method once and imports its expression node
/// directly into the active concolic capture arena.
#[doc(hidden)]
pub fn eval_explicit_rule<T, Col, F>(caller_proxy: &T::Proxy, f: F) -> Col::Proxy
where
    T: crate::entity::Queryable,
    Col: RuleOutput + ColumnType,
    F: FnOnce(&T::Proxy) -> crate::explicit::Q<crate::explicit::Ex<Col>>,
{
    use crate::entity::QProxy;
    let base = match caller_proxy.checked_base() {
        Ok(base) => base,
        Err(error) => return Col::from_expr(DRIVER.with_borrow_mut(|ctx| ctx.arena.refuse(error))),
    };
    let mut tmp = PlanArena::for_schema(T::schema());
    let ex = crate::explicit::run_explicit::<T, _, _>(&mut tmp, f, Ex::resolve);
    let id = DRIVER.with_borrow_mut(|ctx| {
        ctx.arena()
            .import_mapped(&tmp, ex, crate::ir::FieldMap::Offset(base))
    });
    Col::from_expr(id)
}
