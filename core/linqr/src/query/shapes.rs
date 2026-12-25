use super::*;

impl<T: ColumnType> Val<T> {
    /// Marks this column expression as an ascending sort key.
    pub fn asc(self) -> SortSpec {
        SortSpec {
            expr: self.id(),
            dir: SortDir::Asc,
        }
    }
    /// Marks this column expression as a descending sort key.
    pub fn desc(self) -> SortSpec {
        SortSpec {
            expr: self.id(),
            dir: SortDir::Desc,
        }
    }
}

// A slot can be a symbolic expression, a native flag, or a captured enum literal.
// The decision diagram reduces each slot separately, including conditional keys.

/// Direction for a sort key, including fields of non-Copy enums.
pub trait SortDirection: Leaf {
    /// Produces a descending sort key for this field or expression.
    fn desc(&self) -> DirectedKey {
        DirectedKey(self.term(), SortDir::Desc)
    }
    /// Produces an ascending sort key for this field or expression.
    fn asc(&self) -> DirectedKey {
        DirectedKey(self.term(), SortDir::Asc)
    }
}
impl<T: Leaf> SortDirection for T {}
/// Sort key pairing a captured leaf expression with an explicit [`SortDir`].
pub struct DirectedKey(LeafTerm, SortDir);
impl SingleSortKey for DirectedKey {
    fn key(&self) -> (LeafTerm, SortDir) {
        (self.0, self.1)
    }
}

/// One sort key expression together with its sort direction.
pub trait SingleSortKey {
    /// Returns the captured leaf term and sort direction for this key.
    fn key(&self) -> (LeafTerm, SortDir);
}
impl<L: Leaf> SingleSortKey for L {
    fn key(&self) -> (LeafTerm, SortDir) {
        (self.term(), SortDir::Asc)
    }
}
impl<L: Leaf> SingleSortKey for (L, SortDir) {
    fn key(&self) -> (LeafTerm, SortDir) {
        (self.0.term(), self.1)
    }
}
impl SingleSortKey for SortSpec {
    fn key(&self) -> (LeafTerm, SortDir) {
        (LeafTerm::Expr(self.expr), self.dir)
    }
}

/// One sort key or a tuple of up to eight sort keys returned from an `order_by` closure.
pub trait IntoSortKeys {
    /// Number of sort keys in this tuple or single key.
    const ARITY: usize;
    /// Collects all `(term, direction)` pairs in primary-to-secondary order.
    fn keys(&self) -> Vec<(LeafTerm, SortDir)>;
    /// Hands each key to `sink`, primary first. Tuples override this to avoid allocating.
    fn visit(&self, sink: &mut dyn FnMut(LeafTerm, SortDir)) {
        for (term, dir) in self.keys() {
            sink(term, dir);
        }
    }
}
impl<K: SingleSortKey> IntoSortKeys for K {
    const ARITY: usize = 1;
    fn keys(&self) -> Vec<(LeafTerm, SortDir)> {
        vec![self.key()]
    }
    fn visit(&self, sink: &mut dyn FnMut(LeafTerm, SortDir)) {
        let (term, dir) = self.key();
        sink(term, dir);
    }
}
macro_rules! tuple_sort_keys {
    ($n:expr; $($k:ident . $i:tt),+) => {
        impl<$($k: SingleSortKey),+> IntoSortKeys for ($($k,)+) {
            const ARITY: usize = $n;
            fn keys(&self) -> Vec<(LeafTerm, SortDir)> {
                vec![$(self.$i.key()),+]
            }
            fn visit(&self, sink: &mut dyn FnMut(LeafTerm, SortDir)) {
                $(
                    let (term, dir) = self.$i.key();
                    sink(term, dir);
                )+
            }
        }
    };
}
tuple_sort_keys!(1; K1.0);
tuple_sort_keys!(2; K1.0, K2.1);
tuple_sort_keys!(3; K1.0, K2.1, K3.2);
tuple_sort_keys!(4; K1.0, K2.1, K3.2, K4.3);
tuple_sort_keys!(5; K1.0, K2.1, K3.2, K4.3, K5.4);
tuple_sort_keys!(6; K1.0, K2.1, K3.2, K4.3, K5.4, K6.5);
tuple_sort_keys!(7; K1.0, K2.1, K3.2, K4.3, K5.4, K6.5, K7.6);
tuple_sort_keys!(8; K1.0, K2.1, K3.2, K4.3, K5.4, K6.5, K7.6, K8.7);

/// What an unadorned projection closure returns: one leaf, a tuple of up to eight, or a
/// `#[derive(Projection)]` struct's `..Proj { .. }` literal.
pub trait SelectShape {
    /// Decoded Rust output type for each projected row.
    type Out: FromRow;
    /// Number of projected output columns.
    const ARITY: usize;
    /// Collects the captured leaf terms for every projected column in order.
    fn terms(&self) -> Vec<LeafTerm>;
    /// Hands each slot to `sink` in order. Tuples override this to avoid allocating.
    fn visit(&self, sink: &mut dyn FnMut(LeafTerm)) {
        for term in self.terms() {
            sink(term);
        }
    }
}
impl<L: Leaf> SelectShape for L
where
    L::Out: ColumnType,
{
    type Out = L::Out;
    const ARITY: usize = 1;
    fn terms(&self) -> Vec<LeafTerm> {
        vec![self.term()]
    }
    fn visit(&self, sink: &mut dyn FnMut(LeafTerm)) {
        sink(self.term())
    }
}
macro_rules! tuple_select_shape {
    ($n:expr; $($t:ident . $i:tt),+) => {
        impl<$($t: Leaf),+> SelectShape for ($($t,)+)
        where
            $($t::Out: ColumnType),+
        {
            type Out = ($($t::Out,)+);
            const ARITY: usize = $n;
            fn terms(&self) -> Vec<LeafTerm> { vec![$(self.$i.term()),+] }
            fn visit(&self, sink: &mut dyn FnMut(LeafTerm)) { $(sink(self.$i.term());)+ }
        }
    };
}
tuple_select_shape!(2; A.0, B.1);
tuple_select_shape!(3; A.0, B.1, C.2);
tuple_select_shape!(4; A.0, B.1, C.2, D.3);
tuple_select_shape!(5; A.0, B.1, C.2, D.3, E.4);
tuple_select_shape!(6; A.0, B.1, C.2, D.3, E.4, F.5);
tuple_select_shape!(7; A.0, B.1, C.2, D.3, E.4, F.5, G.6);
tuple_select_shape!(8; A.0, B.1, C.2, D.3, E.4, F.5, G.6, H.7);

// ============================================================================
// Frontend traits: implemented by closure return types (see module docs)
// ============================================================================

/// A predicate may return a Rust boolean, a boolean column, or an explicit `q!` expression.
#[diagnostic::on_unimplemented(
    message = "a filter closure must return `bool`, or be written with `q!(|p| ..)`; this one returns `{Self}`"
)]
pub trait IntoFilter<T: Queryable>: Sized {
    /// True when `start` returns a pre-built `Rule<T>` directly without calling `filter_by`.
    #[doc(hidden)]
    const SHAREABLE: bool = false;
    #[doc(hidden)]
    fn start(f: impl Fn(&T::Proxy) -> Self) -> Rule<T> {
        Rule::empty().filter_by(f)
    }
    /// A direct field returning this type represents the boolean value of that field.
    #[doc(hidden)]
    const DIRECT_FLAG: bool = false;
    #[doc(hidden)]
    fn initial<F: Fn(&T::Proxy) -> Self>(f: F) -> Initial<F> {
        Initial::Original(f)
    }
    /// Captures and lowers the predicate closure `f` into `arena`.
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> ExprId;
}
#[doc(hidden)]
pub enum Initial<F> {
    Known(KnownExpr),
    Original(F),
    Built(PlanArena, ExprId),
}
impl<F> Initial<F> {
    fn explicit<V: ExShape>(out: V, ctx: &crate::explicit::Capture) -> Self {
        if let Some(expr) = out.pending(ctx) {
            return Self::Known(expr);
        }
        let mut arena = ctx.take_arena();
        let id = out.first(&mut arena);
        Self::Built(arena, id)
    }
}

// A predicate and a scalar measure each have one output. Both keep it inline
// until a consumer actually needs the tree. Capture runs exactly once.
fn initial_scalar<T: Queryable, P: SelectShape, F: Fn(&T::Proxy) -> P>(f: F) -> Initial<F> {
    let mut arena = PlanArena::for_schema(T::schema());
    let root = capture_atom::<T>(&mut arena, |p| {
        let mut term = None;
        f(p).visit(&mut |value| term = Some(value));
        term.expect("a scalar selector supplies one value")
    });
    match root {
        Atom::Known(expr) => Initial::Known(expr),
        Atom::Built(id) => Initial::Built(arena, id),
    }
}
impl<T: Queryable> IntoFilter<T> for bool {
    const DIRECT_FLAG: bool = true;
    fn initial<F: Fn(&T::Proxy) -> Self>(f: F) -> Initial<F> {
        initial_scalar::<T, _, _>(f)
    }
    fn lower<F: Fn(&T::Proxy) -> bool>(arena: &mut PlanArena, f: F) -> ExprId {
        capture_predicate::<T, F>(arena, f)
    }
}
impl<T: Queryable> IntoFilter<T> for Val<bool> {
    const DIRECT_FLAG: bool = true;
    fn initial<F: Fn(&T::Proxy) -> Self>(f: F) -> Initial<F> {
        initial_scalar::<T, _, _>(f)
    }
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> ExprId {
        <Self as IntoSelect<T>>::lower(arena, f)[0]
    }
}
impl<T: Queryable> IntoFilter<T> for Q<Ex<bool>> {
    fn initial<F: Fn(&T::Proxy) -> Self>(f: F) -> Initial<F> {
        crate::explicit::initial::<T, _, _>(f, Initial::explicit)
    }
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> ExprId {
        run_explicit::<T, _, _>(arena, f, Ex::resolve)
    }
}

/// What an ordering closure may return: proxy-field keys (unadorned closure) or `Q<keys>` (`q!`).
/// Keys inside one tuple are primary-to-secondary, left to right.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a sort key: return a column, `(column, SortDir)`, or a tuple of up to eight of those"
)]
pub trait IntoOrder<T: Queryable>: Sized {
    /// Captures and lowers the sort-key closure `f` into `arena`.
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> Vec<SortSpec>;
}
impl<T: Queryable, K: IntoSortKeys> IntoOrder<T> for K {
    fn lower<F: Fn(&T::Proxy) -> K>(arena: &mut PlanArena, f: F) -> Vec<SortSpec> {
        // Directions are plain Rust values in the key; they must be the same on every path.
        let mut dirs = Vec::<SortDir>::with_capacity(K::ARITY);
        let exprs = capture_values::<T, K, F, _>(arena, K::ARITY, f, |k, sink| {
            let mut inconsistent = false;
            let (first, mut i) = (dirs.is_empty(), 0);
            k.visit(&mut |term, dir| {
                if first {
                    dirs.push(dir);
                } else if dirs.get(i) != Some(&dir) {
                    inconsistent = true;
                }
                i += 1;
                sink(term);
            });
            if inconsistent {
                Err(CaptureError::RowDependentDirection)
            } else {
                Ok(())
            }
        });
        exprs
            .into_iter()
            .zip(dirs)
            .map(|(expr, dir)| SortSpec { expr, dir })
            .collect()
    }
}
impl<T: Queryable, K: ExSortKeys> IntoOrder<T> for Q<K> {
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> Vec<SortSpec> {
        run_explicit::<T, _, _>(arena, f, ExSortKeys::specs)
    }
}

/// What a projection closure may return: a `SelectShape` (unadorned closure) or `Q<shape>` (`q!`).
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a projection: return one column expression, a tuple of up to eight, or a `#[derive(Projection)]` struct literal (`NameProj {{ .. }}`)"
)]
pub trait IntoSelect<T: Queryable>: Sized {
    #[doc(hidden)]
    fn capture_selector<F: Fn(&T::Proxy) -> Self>(f: F) -> Initial<F> {
        Initial::Original(f)
    }
    /// Decoded Rust output type produced by this projection.
    type Out: FromRow;
    /// Captures and lowers the projection closure `f` into `arena`.
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> Vec<ExprId>;
}
pub(crate) enum MeasureExpr {
    SourceField(FieldId),
    Expression(ExprId),
}
impl<T: Queryable, P: SelectShape> IntoSelect<T> for P {
    type Out = P::Out;
    fn capture_selector<F: Fn(&T::Proxy) -> Self>(f: F) -> Initial<F> {
        if P::ARITY == 1 {
            initial_scalar::<T, _, _>(f)
        } else {
            Initial::Original(f)
        }
    }
    fn lower<F: Fn(&T::Proxy) -> P>(arena: &mut PlanArena, f: F) -> Vec<ExprId> {
        lower_selector::<T, P>(arena, f)
    }
}
pub(crate) fn lower_selector<T: Queryable, P: SelectShape>(
    arena: &mut PlanArena,
    f: impl Fn(&T::Proxy) -> P,
) -> Vec<ExprId> {
    capture_values::<T, P, _, _>(arena, P::ARITY, f, |p, sink| {
        p.visit(sink);
        Ok(())
    })
}
impl<T: Queryable, V: ExShape> IntoSelect<T> for Q<V> {
    fn capture_selector<F: Fn(&T::Proxy) -> Self>(f: F) -> Initial<F> {
        crate::explicit::initial::<T, _, _>(f, Initial::explicit)
    }
    type Out = V::Out;
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> Vec<ExprId> {
        run_explicit::<T, _, _>(arena, f, |out, a| out.ids(a))
    }
}

// ============================================================================
// Detached plan builder
// ============================================================================
