use super::*;

// captures can be identical. Only the owning capture may interpret them.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Owner(u64, PhantomData<*const ()>);

impl Owner {
    pub(crate) fn current() -> Self {
        ACTIVE.get()
    }

    fn next() -> u64 {
        let id = NEXT
            .get()
            .checked_add(1)
            .expect("capture identity exhausted");
        NEXT.set(id);
        id
    }

    pub(crate) fn enter() -> CaptureScope {
        CaptureScope(ACTIVE.replace(Self(Self::next(), PhantomData)))
    }

    pub(crate) fn check(self) -> Result<(), CaptureError> {
        if self == Self::current() {
            Ok(())
        } else {
            Err(CaptureError::ForeignCapture)
        }
    }
}

/// A slot may cross threads after capture. Include the thread that issued
/// the proxy so identical local capture numbers cannot alias.
#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct BuilderId(std::thread::ThreadId, u64);

impl BuilderId {
    pub(crate) fn current() -> Self {
        Self(std::thread::current().id(), Owner::current().0)
    }
}

pub(crate) struct CaptureScope(Owner);
impl Drop for CaptureScope {
    fn drop(&mut self) {
        ACTIVE.set(self.0);
    }
}

/// A proxy field only needs a column number until an operation builds a tree.
#[derive(Clone, Copy)]
pub(super) enum Handle {
    Field(FieldId),
    Expr(ExprId),
}

pub struct Val<T> {
    handle: Handle,
    owner: Owner,
    _ty: PhantomData<fn() -> T>,
}

impl<T> Copy for Val<T> {}
impl<T> Clone for Val<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Val<T> {
    #[doc(hidden)]
    pub fn new(id: ExprId) -> Self {
        Self {
            owner: Owner::current(),
            handle: Handle::Expr(id),
            _ty: PhantomData,
        }
    }

    #[doc(hidden)]
    pub fn field(field: FieldId) -> Self {
        Self {
            owner: Owner::current(),
            handle: Handle::Field(field),
            _ty: PhantomData,
        }
    }
}

impl<T: ColumnType> Val<T> {
    pub(crate) fn field_base(&self) -> Result<u16, CaptureError> {
        self.owner.check()?;
        match self.handle {
            Handle::Field(field) => Ok(field.0),
            Handle::Expr(_) => Err(CaptureError::InvalidReference),
        }
    }

    pub(super) fn handle(self) -> Handle {
        DRIVER.with_borrow_mut(|ctx| {
            if let Err(error) = self.owner.check() {
                return Handle::Expr(ctx.arena.refuse(error));
            }
            ctx.finish_lookup();
            match self.handle {
                Handle::Field(f) if ctx.arena.accepts_field::<T>(f) => Handle::Field(f),
                Handle::Field(_) => Handle::Expr(ctx.arena.refuse(CaptureError::InvalidReference)),
                Handle::Expr(id) => Handle::Expr(ctx.arena.resolve::<T>(id)),
            }
        })
    }

    pub(super) fn expr(self, a: &mut PlanArena) -> Ex<T> {
        if let Err(error) = self.owner.check() {
            return Ex::new(a.refuse(error));
        }
        Ex::new(match self.handle {
            Handle::Field(f) => a.intern(ExprNode::Field(f)),
            Handle::Expr(id) => id,
        })
    }

    pub(crate) fn id(self) -> ExprId {
        DRIVER.with_borrow_mut(|ctx| {
            let a = ctx.arena();
            self.expr(a).resolve(a)
        })
    }
}

impl<T: ColumnType> Operand<T> for Val<T> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<T> {
        self.expr(a)
    }
}

impl<T: ColumnType> Operand<T> for Cap<'_, Val<T>> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<T> {
        self.0.expr(a)
    }
}

impl<T: Ordered> Val<T> {
    pub fn between<L, H>(self, lo: L, hi: H) -> bool
    where
        for<'v> Cap<'v, L>: Operand<T>,
        for<'v> Cap<'v, H>: Operand<T>,
    {
        probe(|a| self.expr(a).between(a, Cap(&lo), Cap(&hi)))
    }
}

impl<T: ColumnType> Val<T> {
    /// Match a member of a supplied list on a direct column.
    pub fn is_in(self, values: impl AsRef<[T]>) -> bool {
        let values = values.as_ref().iter().map(T::to_scalar).collect();
        probe(|a| {
            let id = self.expr(a).resolve(a);
            Ex::new(expression::in_set(a, id, values))
        })
    }
}

/// Mirror for `p.name.chars().count()`, distinct from `p.name.len()` (UTF-8 octets).
#[derive(Clone, Copy)]
pub struct CharsVal {
    pub(super) text: Val<String>,
}

impl CharsVal {
    pub fn count(self) -> Val<usize> {
        build(|a| self.text.expr(a).chars(a).count(a))
    }
}

/// A branch may still be compact, or already belong to the destination arena.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Atom {
    Known(KnownExpr),
    Built(ExprId),
}

impl Atom {
    pub(super) fn lower(self, arena: &mut PlanArena) -> ExprId {
        match self {
            Self::Known(expr) => expr.lower(arena),
            Self::Built(id) => id,
        }
    }
}

// Both the replay path and the diagram often hold exactly one decision.
// Spill once on the second entry. Backtracking reuses the same allocation.
pub(super) enum Entries<T> {
    First([T; 1]),
    Many(Vec<T>),
}

impl<T> Default for Entries<T> {
    fn default() -> Self {
        Self::Many(Vec::new())
    }
}
impl<T> std::ops::Deref for Entries<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        match self {
            Self::First(one) => one,
            Self::Many(items) => items,
        }
    }
}
impl<T: Copy> Entries<T> {
    pub(super) fn push(&mut self, value: T) {
        match self {
            Self::Many(items) if items.capacity() == 0 => *self = Self::First([value]),
            Self::Many(items) => items.push(value),
            Self::First([first]) => *self = Self::Many(vec![*first, value]),
        }
    }
    fn pop(&mut self) {
        match self {
            Self::First(_) => *self = Self::default(),
            Self::Many(items) => {
                items.pop();
            }
        }
    }
    pub(super) fn last_mut(&mut self) -> Option<&mut T> {
        match self {
            Self::First([first]) => Some(first),
            Self::Many(items) => items.last_mut(),
        }
    }
}

/// Decisions already made on this path. Only a previously read flag can be true.
#[derive(Clone, Copy, Default)]
#[doc(hidden)]
pub struct Probe<'a>(pub(super) Option<&'a [(Atom, bool)]>);

#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct Flag(Owner, FieldId);

impl Probe<'_> {
    #[doc(hidden)]
    #[inline]
    pub fn flag(self, field: u16) -> Option<Flag> {
        self.0.map(|_| Flag(Owner::current(), FieldId(field)))
    }

    pub(crate) fn value(self, field: FieldId) -> bool {
        self.0
            .is_some_and(|path| path.contains(&(Atom::Known(KnownExpr::Field(field)), true)))
    }
}

#[derive(Default)]
pub(super) struct DriverCtx {
    pub(super) arena: PlanArena,
    // Replay the prefix, then keep the entire new false suffix for backtracking.
    pub(super) path: Entries<(Atom, bool)>,
    pub(super) cursor: usize,
    pub(super) lowered: usize,
    pub(super) pending_flag: Option<Flag>,
    pub(super) decisions: usize,
    total_decisions: usize,
}

/// Installs a fresh `DriverCtx` for one capture call and restores any enclosing capture on exit,
/// including during unwinds.
pub(super) struct DriverScope<'a> {
    arena: &'a mut PlanArena,
    saved: DriverCtx,
    _scope: CaptureScope,
}

impl<'a> DriverScope<'a> {
    pub(super) fn enter(arena: &'a mut PlanArena) -> Self {
        let mut scope = Self {
            arena,
            saved: DriverCtx::default(),
            _scope: Owner::enter(),
        };
        std::mem::swap(&mut scope.saved.arena, scope.arena);
        DRIVER.with_borrow_mut(|ctx| std::mem::swap(ctx, &mut scope.saved));
        scope
    }
}

impl Drop for DriverScope<'_> {
    fn drop(&mut self) {
        DRIVER.with_borrow_mut(|ctx| std::mem::swap(ctx, &mut self.saved));
        std::mem::swap(&mut self.saved.arena, self.arena);
    }
}

/// Run a closure that must return its result directly without reading any
/// row field or emitting decisions/expressions into the active capture.
pub(crate) fn capture_direct<T: Queryable, R>(
    f: impl FnOnce(&T::Proxy) -> Result<R, CaptureError>,
) -> Result<R, CaptureError> {
    let mut arena = PlanArena::for_schema(T::schema());
    let (out, touched) = {
        let _scope = DriverScope::enter(&mut arena);
        let proxy = T::make_proxy(Probe(Some(&[])));
        let out = f(&proxy);
        let touched = DRIVER.with_borrow_mut(|ctx| {
            ctx.finish_lookup();
            ctx.decisions > 0
                || !ctx.path.is_empty()
                || ctx.arena.capture_error().is_some()
                || !ctx.arena.nodes.is_empty()
        });
        (out, touched)
    };
    if touched || !arena.nodes.is_empty() {
        return Err(match arena.capture_error() {
            Some(CaptureError::InvalidReference) | None => CaptureError::InvalidOperands,
            Some(err) => err,
        });
    }
    if let Some(err) = arena.capture_error() {
        return Err(err);
    }
    out
}

thread_local! {
    static ACTIVE: Cell<Owner> = const { Cell::new(Owner(0, PhantomData)) };
    static NEXT: Cell<u64> = const { Cell::new(0) };
    pub(super) static DRIVER: RefCell<DriverCtx> = RefCell::new(DriverCtx::default());
}

pub(crate) fn driver_bind_param(val: Scalar) -> ExprId {
    DRIVER.with_borrow_mut(|ctx| ctx.arena().bind_param(val))
}

pub(super) fn build<T: ColumnType>(make: impl FnOnce(&mut PlanArena) -> Ex<T>) -> Val<T> {
    Val::new(DRIVER.with_borrow_mut(|ctx| {
        let a = ctx.arena();
        make(a).resolve(a)
    }))
}

pub(crate) fn selected<T: Queryable, P: crate::query::IntoSelect<T>>(
    owner: BuilderId,
    f: impl Fn(&T::Proxy) -> P,
) -> Val<P::Out>
where
    P::Out: ColumnType,
{
    if owner != BuilderId::current() {
        return build(|arena| Ex::new(arena.refuse(CaptureError::ForeignCapture)));
    }
    let mut selector = PlanArena::for_schema(T::schema());
    let ids = P::lower(&mut selector, f);
    build(|arena| {
        Ex::new(match ids.as_slice() {
            [id] => arena.import_mapped(&selector, *id, FieldMap::Offset(0)),
            _ => arena.refuse(CaptureError::InvalidReference),
        })
    })
}

pub(super) fn probe(make: impl FnOnce(&mut PlanArena) -> Ex<bool>) -> bool {
    build(make).is_true()
}

impl DriverCtx {
    // A later operation needs a real node. Lower the preceding decisions in
    // encounter order so their parameters come before the new operation's.
    pub(super) fn arena(&mut self) -> &mut PlanArena {
        self.finish_lookup();
        for &(atom, _) in &self.path[self.lowered..] {
            atom.lower(&mut self.arena);
        }
        self.lowered = self.path.len();
        &mut self.arena
    }

    pub(super) fn backtrack(&mut self) {
        self.path.pop();
        self.lowered = self.lowered.min(self.path.len());
    }

    pub(super) fn decide(&mut self, atom: Atom) -> bool {
        self.decisions = self.decisions.saturating_add(1);
        self.total_decisions = self.total_decisions.saturating_add(1);
        if self.total_decisions > MAX_TOTAL_DECISIONS {
            self.arena.refuse(CaptureError::TotalDecisions);
        } else if self.decisions > MAX_DECISIONS_PER_PROBE {
            self.arena.refuse(CaptureError::DecisionsPerProbe);
        }
        // A repeated test has one answer in a pure closure. It cannot fork again.
        if let Some(&(_, answer)) = self.path[..self.cursor].iter().find(|&&(id, _)| id == atom) {
            return answer;
        }
        if let Some(&(expected, choice)) = self.path.get(self.cursor) {
            if expected != atom {
                self.arena.refuse(CaptureError::ReplayDrift);
            }
            self.cursor += 1;
            choice
        } else {
            if self.arena.capture_error().is_none() {
                self.path.push((atom, false));
                self.cursor += 1;
            }
            false
        }
    }

    // Deref can walk past earlier flags. Only its destination is a read.
    pub(super) fn finish_lookup(&mut self) {
        if let Some(Flag(owner, field)) = self.pending_flag.take() {
            if let Err(error) = owner.check() {
                self.arena.refuse(error);
                return;
            }
            self.decide(Atom::Known(KnownExpr::Field(field)));
        }
    }
}

/// A step of Rust's automatic field lookup in a derived proxy.
#[doc(hidden)]
#[inline]
pub fn lookup_flag(continuation: bool, candidate: Option<Flag>) {
    DRIVER.with_borrow_mut(|ctx| {
        if !continuation {
            ctx.finish_lookup();
        }
        ctx.pending_flag = candidate;
    });
}

pub(super) fn decide(atom: Atom) -> bool {
    DRIVER.with_borrow_mut(|ctx| {
        ctx.finish_lookup();
        ctx.decide(atom)
    })
}

impl Val<bool> {
    pub fn is_true(self) -> bool {
        decide(match self.handle() {
            Handle::Field(field) => Atom::Known(KnownExpr::Field(field)),
            Handle::Expr(id) => Atom::Built(id),
        })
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
