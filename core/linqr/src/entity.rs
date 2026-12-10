//! The entity contract: everything a query needs to know about a row type.
//!
//! The arena, the tracer and the evaluator are generic over these traits.
//! `#[derive(Queryable)]` (on structs and on unit enums) and `#[derive(Projection)]` (in
//! `linqr-macros`) are the intended way to implement them; the workspace contains no
//! hand-written implementation.
//!
//! A `FieldId` is the index of a leaf column. A nested `1:1` value struct contributes its leaves
//! inline, each with a path (`["meta", "priority"]`).
//!
//! Nothing here says where or how an entity is stored. A schema names the type and the paths of
//! its fields; table and collection names, column names and stored types belong to an adapter.
//! An adapter that wants something written beside the type attaches a [`Note`].

use crate::collections::prepared::NativeRead;
use crate::ir::{ExprId, FieldId, PlanArena, Scalar};
use std::cell::{Cell, RefCell, RefMut};

/// The kind of value a column holds. Several Rust types share one where they compare alike.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ColType {
    U64,
    I64,
    Bool,
    Text,
    /// A unit enum.
    Sym,
    /// A byte string.
    Bytes,
    /// A 64-bit float.
    F64,
    /// An instant: microseconds since the Unix epoch, UTC.
    Timestamp,
    /// A calendar day: days since 1970-01-01.
    Date,
    /// A UUID: 16 bytes.
    Uuid,
}

/// A note attached to an entity or to one of its fields, for the adapter named in `owner`. The
/// core carries notes and never reads them: what a key means is defined by its owner, which also
/// supplies the attribute that writes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Note {
    pub owner: &'static str,
    pub key: &'static str,
    pub value: &'static str,
}

fn find_note(notes: &[Note], owner: &str, key: &str) -> Option<&'static str> {
    notes.iter().find(|n| n.owner == owner && n.key == key).map(|n| n.value)
}

#[derive(Debug, Clone)]
pub struct ColumnDef {
    /// Path from the root entity (`["meta", "priority"]`).
    pub path: Vec<&'static str>,
    pub ty: ColType,
    pub nullable: bool,
    /// For an enum column: its variants in declaration order.
    pub variants: Option<&'static [&'static str]>,
    /// Notes for adapters. See [`Note`].
    pub notes: &'static [Note],
}

impl ColumnDef {
    pub fn note(&self, owner: &str, key: &str) -> Option<&'static str> {
        find_note(self.notes, owner, key)
    }
    /// The column's static type, as expression nodes carry it.
    pub fn value_type(&self) -> crate::ir::ValueType {
        use crate::ir::{EnumMeta, ValueKind, ValueType};
        let kind = match self.ty {
            ColType::U64 => ValueKind::U64,
            ColType::I64 => ValueKind::I64,
            ColType::Bool => ValueKind::Bool,
            ColType::Text => ValueKind::Str,
            ColType::Sym => ValueKind::Enum(EnumMeta { variants: self.variants.unwrap_or(&[]) }),
            ColType::Bytes => ValueKind::Bytes,
            ColType::F64 => ValueKind::F64,
            ColType::Timestamp => ValueKind::Timestamp,
            ColType::Date => ValueKind::Date,
            ColType::Uuid => ValueKind::Uuid,
        };
        ValueType::of(kind, self.nullable)
    }
}

/// Value-free description of an entity: its type name, leaf columns in `FieldId` order, and the
/// unique key.
#[derive(Debug)]
pub struct Schema {
    /// The Rust type's name (`SupportTicket`). An adapter derives a storage name from it.
    pub entity: &'static str,
    pub columns: Vec<ColumnDef>,
    pub key: Option<FieldId>,
    /// Notes for adapters. See [`Note`].
    pub notes: &'static [Note],
}

impl Schema {
    pub fn note(&self, owner: &str, key: &str) -> Option<&'static str> {
        find_note(self.notes, owner, key)
    }
    pub fn col(&self, f: FieldId) -> &ColumnDef {
        &self.columns[f.0 as usize]
    }
}
// One schema value exists per entity type (a `OnceLock` static), so identity is the address.
impl PartialEq for Schema {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}
impl Eq for Schema {}
impl std::hash::Hash for Schema {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (self as *const Schema as usize).hash(state)
    }
}

/// A field the concolic proxy exposes as a native Rust value (`bool`, unit enum). The tracer
/// enumerates every combination of these, which is why their product is capped at compile time.
#[derive(Clone, Copy, Debug)]
pub enum StaticDim {
    Bool(FieldId),
    Enum(FieldId, &'static [&'static str]),
}

impl StaticDim {
    pub fn states(&self) -> usize {
        match self {
            StaticDim::Bool(_) => 2,
            StaticDim::Enum(_, v) => v.len(),
        }
    }
}

/// A unit-enum value: its position in declaration order plus the variant table.
/// Ordering is by `ord`, so it matches the Rust enum's derived `Ord`, not the stored text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SymVal {
    pub ord: u16,
    pub variants: &'static [&'static str],
}
impl SymVal {
    pub fn name(&self) -> &'static str {
        self.variants[self.ord as usize]
    }
}

/// A Rust type that can be a column.
pub trait ColumnType: Sized + 'static {
    /// Optional direct reader with the same value and kind as `to_scalar`.
    #[doc(hidden)]
    const SCAN_READ: Option<NativeRead<Self>> = None;
    const COL: ColType;
    const NULLABLE: bool = false;
    const VARIANTS: Option<&'static [&'static str]> = None;
    fn to_scalar(&self) -> Scalar;
    /// The value this scalar holds. Exactly the scalar `to_scalar` produces is accepted: turning
    /// what an engine stored back into that scalar is the adapter's job.
    fn from_scalar(s: Scalar) -> Self;
    /// An equal value. Entities are not required to be `Clone`; this is what copies a column.
    fn dup(&self) -> Self;
}

/// Only these Rust types use the built-in integer proxy comparisons. A custom column can
/// store an integer while giving its comparison operators different units or semantics.
#[doc(hidden)]
pub fn is_primitive_integer<C: ColumnType>() -> bool {
    use std::any::TypeId;
    let ty = TypeId::of::<C>();
    ty == TypeId::of::<i64>() || ty == TypeId::of::<u64>() ||
        ty == TypeId::of::<i32>() || ty == TypeId::of::<u32>() ||
        ty == TypeId::of::<i16>() || ty == TypeId::of::<u16>() ||
        ty == TypeId::of::<i8>() || ty == TypeId::of::<u8>()
}

impl ColumnType for u64 {
    const SCAN_READ: Option<NativeRead<Self>> =
        Some(NativeRead::Unsigned(|v| *v));
    const COL: ColType = ColType::U64;
    #[inline]
    fn to_scalar(&self) -> Scalar { Scalar::U64(*self) }
    fn dup(&self) -> Self { *self }
    fn from_scalar(s: Scalar) -> Self {
        match s {
            Scalar::U64(v) => v,
            other => panic!("expected u64 scalar, got {:?}", other.kind()),
        }
    }
}
impl ColumnType for i64 {
    const SCAN_READ: Option<NativeRead<Self>> =
        Some(NativeRead::Signed(|v| *v));
    const COL: ColType = ColType::I64;
    #[inline]
    fn to_scalar(&self) -> Scalar { Scalar::I64(*self) }
    fn dup(&self) -> Self { *self }
    fn from_scalar(s: Scalar) -> Self {
        match s {
            Scalar::I64(v) => v,
            other => panic!("expected i64 scalar, got {:?}", other.kind()),
        }
    }
}
// Narrower integers share the `I64` kind. A stored value outside the Rust type's range
// is not a value of that type; decoding it is refused.
macro_rules! narrow_int_column {
    ($($t:ty),+) => {$(
        impl ColumnType for $t {
            const SCAN_READ: Option<NativeRead<Self>> =
                Some(NativeRead::Signed(|v| i64::from(*v)));
            const COL: ColType = ColType::I64;
            #[inline]
            fn to_scalar(&self) -> Scalar { Scalar::I64(*self as i64) }
            fn dup(&self) -> Self { *self }
            fn from_scalar(s: Scalar) -> Self {
                let wide = match s {
                    Scalar::I64(v) => v,
                    other => panic!(concat!("expected ", stringify!($t), " scalar, got {:?}"), other.kind()),
                };
                <$t>::try_from(wide).unwrap_or_else(|_| panic!(concat!("{} is out of range for ", stringify!($t)), wide))
            }
        }
    )+};
}
narrow_int_column!(i8, i16, i32, u8, u16, u32);

impl ColumnType for f64 {
    const COL: ColType = ColType::F64;
    #[inline]
    fn to_scalar(&self) -> Scalar { Scalar::F64(crate::ir::Real(*self)) }
    fn dup(&self) -> Self { *self }
    fn from_scalar(s: Scalar) -> Self {
        match s {
            Scalar::F64(v) => v.0,
            other => panic!("expected f64 scalar, got {:?}", other.kind()),
        }
    }
}
/// Stored as `f64`: every `f32` widens to one exactly and narrows back to itself.
impl ColumnType for f32 {
    const COL: ColType = ColType::F64;
    #[inline]
    fn to_scalar(&self) -> Scalar { Scalar::F64(crate::ir::Real(f64::from(*self))) }
    fn dup(&self) -> Self { *self }
    fn from_scalar(s: Scalar) -> Self {
        f64::from_scalar(s) as f32
    }
}

/// One Unicode scalar value, stored as a one-character string.
impl ColumnType for char {
    const COL: ColType = ColType::Text;
    #[inline]
    fn to_scalar(&self) -> Scalar { Scalar::Str(self.to_string()) }
    fn dup(&self) -> Self { *self }
    fn from_scalar(s: Scalar) -> Self {
        match s {
            Scalar::Str(v) => {
                let mut chars = v.chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) => c,
                    _ => panic!("expected one character, got a string of {} bytes", v.len()),
                }
            }
            other => panic!("expected char scalar, got {:?}", other.kind()),
        }
    }
}
impl ColumnType for Vec<u8> {
    const COL: ColType = ColType::Bytes;
    #[inline]
    fn to_scalar(&self) -> Scalar { Scalar::Bytes(self.clone()) }
    fn dup(&self) -> Self { self.clone() }
    fn from_scalar(s: Scalar) -> Self {
        match s {
            Scalar::Bytes(v) => v,
            other => panic!("expected bytes scalar, got {:?}", other.kind()),
        }
    }
}
impl ColumnType for bool {
    const SCAN_READ: Option<NativeRead<Self>> =
        Some(NativeRead::Flag(|v| *v));
    const COL: ColType = ColType::Bool;
    #[inline]
    fn to_scalar(&self) -> Scalar { Scalar::Bool(*self) }
    fn dup(&self) -> Self { *self }
    fn from_scalar(s: Scalar) -> Self {
        match s {
            Scalar::Bool(v) => v,
            other => panic!("expected bool scalar, got {:?}", other.kind()),
        }
    }
}
impl ColumnType for String {
    const COL: ColType = ColType::Text;
    #[inline]
    fn to_scalar(&self) -> Scalar { Scalar::Str(self.clone()) }
    fn dup(&self) -> Self { self.clone() }
    fn from_scalar(s: Scalar) -> Self {
        match s {
            Scalar::Str(v) => v,
            other => panic!("expected String scalar, got {:?}", other.kind()),
        }
    }
}
impl<T: ColumnType> ColumnType for Option<T> {
    const COL: ColType = T::COL;
    const NULLABLE: bool = true;
    const VARIANTS: Option<&'static [&'static str]> = T::VARIANTS;
    fn to_scalar(&self) -> Scalar {
        self.as_ref().map_or(Scalar::Null, T::to_scalar)
    }
    fn dup(&self) -> Self {
        self.as_ref().map(T::dup)
    }
    fn from_scalar(s: Scalar) -> Self {
        match s {
            Scalar::Null => None,
            other => Some(T::from_scalar(other)),
        }
    }
}

/// A unit-only enum usable as a column. Implemented by `#[derive(Queryable)]` on an enum.
/// Nothing else is required of the type: not `Copy`, not `Eq`.
// An unadorned closure's sort key or projection slot may be any `QueryableEnum` (a native enum
// proxy field), so this is the trait rustc names when a slot has some other type.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a query value",
    label = "expected a proxy field, a column expression, or a `#[derive(Queryable)]` enum",
    note = "sort keys take up to three values and projections up to six; for more, use a `#[derive(Projection)]` struct"
)]
pub trait QueryableEnum: Sized + 'static {
    /// Variant names in declaration order; the stored representation.
    const VARIANTS: &'static [&'static str];
    /// Every variant, in declaration order.
    const ALL: &'static [Self];
    fn index(&self) -> usize;
    fn from_index(i: usize) -> Self;
    fn as_str(&self) -> &'static str {
        Self::VARIANTS[self.index()]
    }
    fn to_sym(&self) -> SymVal {
        SymVal { ord: self.index() as u16, variants: Self::VARIANTS }
    }
    fn from_name(name: &str) -> Self {
        match Self::VARIANTS.iter().position(|v| *v == name) {
            Some(i) => Self::from_index(i),
            None => panic!("unknown enum variant: {name}"),
        }
    }
}

/// What `Field::Fields` is for a field that is not a nested struct.
#[derive(Clone, Copy)]
pub struct NotNested;
/// What `Field::Leaf` is for a nested struct: it has columns, but is not one.
pub struct NotAColumn;

/// A field whose type the derive cannot classify by name: a unit enum (one column) or a nested
/// `1:1` value struct (its leaves inline). Both derive `Queryable`, which implements this, so the
/// struct that contains the field needs no attribute to say which one it is.
pub trait Field: Sized + 'static {
    /// The field in an unadorned closure's proxy: the enum itself, or the nested struct's proxy.
    type Proxy;
    /// `q!` navigation into a nested struct.
    type Fields: Copy;
    /// `q!` column handle of an enum.
    type Leaf;
    const LEAVES: usize;
    const DIMS: usize;
    const STATES: usize;
    #[doc(hidden)]
    fn direct_field(_path: &[&str]) -> Option<FieldId> { None }
    /// An integer comparison on this proxy has the ordinary Rust primitive's meaning.
    #[doc(hidden)]
    fn direct_integer_field(_path: &[&str]) -> Option<FieldId> { None }
    fn push_columns(prefix: &[&'static str], name: &'static str, out: &mut Vec<ColumnDef>);
    fn push_static_dims(field_base: u16, out: &mut Vec<StaticDim>);
    fn make_proxy_at(arena: &mut PlanArena, picks: &[usize], field_base: u16, dim_base: usize) -> Self::Proxy;
    fn inert_proxy() -> Self::Proxy;
    fn fields_at(base: u16) -> Self::Fields;
    fn leaf_at(arena: &mut PlanArena, base: u16) -> Self::Leaf;
    /// The value of this field's `i`-th leaf.
    fn scalar_at(&self, i: usize) -> Scalar;
    fn duplicate(&self) -> Self;
}

/// A value a query can yield per row: an entity, one column value, a tuple of up to six column
/// values, or a `#[derive(Projection)]` struct. Decoded from the row's scalars, left to right.
pub trait FromRow: Sized + 'static {
    const WIDTH: usize;
    fn from_row(it: &mut dyn Iterator<Item = Scalar>) -> Self;
    /// `Some(copy)` when `row` already is a `Self` (an un-projected query over the entity), so
    /// in-memory results skip the scalar round trip. Overridden by `#[derive(Queryable)]`.
    fn from_entity(_row: &dyn std::any::Any) -> Option<Self> {
        None
    }
}
impl<C: ColumnType> FromRow for C {
    const WIDTH: usize = 1;
    fn from_row(it: &mut dyn Iterator<Item = Scalar>) -> Self {
        C::from_scalar(it.next().expect("row is missing a value"))
    }
}
macro_rules! tuple_from_row {
    ($n:expr; $($t:ident),+) => {
        impl<$($t: ColumnType),+> FromRow for ($($t,)+) {
            const WIDTH: usize = $n;
            fn from_row(it: &mut dyn Iterator<Item = Scalar>) -> Self {
                ($($t::from_scalar(it.next().expect("row is missing a value")),)+)
            }
        }
    };
}
tuple_from_row!(2; A, B);
tuple_from_row!(3; A, B, C);
tuple_from_row!(4; A, B, C, D);
tuple_from_row!(5; A, B, C, D, E);
tuple_from_row!(6; A, B, C, D, E, F);

/// Carried by every proxy. The concolic frontend leaves it empty (its arena lives in the tracer);
/// the explicit frontend lends the plan's arena through it for the single call of a `q!` closure.
#[derive(Default)]
pub struct ProxyCtx {
    arena: RefCell<PlanArena>,
    // An initial explicit capture can describe a single operation before it needs an arena.
    initial: Cell<Option<&'static Schema>>,
    pending: Cell<Option<crate::explicit::KnownExpr>>,
}

impl ProxyCtx {
    pub fn new(arena: PlanArena) -> Self {
        Self { arena: RefCell::new(arena), ..Self::default() }
    }
    pub(crate) fn begin(&self, schema: &'static Schema) {
        self.initial.set(Some(schema));
    }
    pub(crate) fn initial_schema(&self) -> Option<&'static Schema> { self.initial.get() }
    pub(crate) fn defer(&self, expr: crate::explicit::KnownExpr) -> bool {
        if self.initial.get().is_none() || self.pending.get().is_some() { return false; }
        self.pending.set(Some(expr));
        true
    }
    pub(crate) fn pending(&self) -> Option<crate::explicit::KnownExpr> { self.pending.get() }
    pub fn arena(&self) -> RefMut<'_, PlanArena> {
        let mut arena = self.arena.borrow_mut();
        if let Some(schema) = self.initial.take() {
            *arena = PlanArena::for_schema(schema);
            if let Some(expr) = self.pending.take() {
                let id = expr.lower(&mut arena);
                debug_assert_eq!(id, expr.root());
            }
        }
        arena
    }
    pub fn take_arena(&self) -> PlanArena { std::mem::take(&mut *self.arena()) }
}

/// The proxy type handed to query closures. Generated; `Fields` is the typed column-accessor
/// value `q!` builds from.
pub trait QProxy {
    type Fields: Copy;
    #[doc(hidden)]
    fn direct_field(_path: &[&str]) -> Option<FieldId> { None }
    #[doc(hidden)]
    fn direct_integer_field(_path: &[&str]) -> Option<FieldId> { None }
    /// Accessors whose first leaf column is `FieldId(base)` (non-zero for a nested struct).
    fn fields_at(base: u16) -> Self::Fields;
    fn fields() -> Self::Fields {
        Self::fields_at(0)
    }
    fn with_ctx<R>(&self, f: impl FnOnce(&ProxyCtx) -> R) -> R;
    /// Flat scalar and tuple proxies consist entirely of copyable expression handles.
    const FLAT: bool = false;
}

/// The proxy type of an entity, for signatures that take one: `fn helper(p: &ProxyOf<Product>) -> Pred`.
pub type ProxyOf<T> = <T as Queryable>::Proxy;

/// A row type queries can be captured over and evaluated in memory.
/// Implemented by `#[derive(Queryable)]`, for root entities and for nested value structs alike.
pub trait Queryable: FromRow + 'static {
    type Proxy: QProxy;
    /// The type's name.
    const NAME: &'static str;
    /// Leaf columns, nested structs included.
    const LEAVES: usize;
    /// Native (`bool` / enum) leaves, nested structs included.
    const DIMS: usize;
    /// Product of the native leaves' state counts; asserted `<= 64` at compile time.
    const STATIC_STATES: usize;
    const KEY: Option<FieldId>;

    fn push_columns(prefix: &[&'static str], out: &mut Vec<ColumnDef>);
    fn push_static_dims(field_base: u16, out: &mut Vec<StaticDim>);
    fn schema() -> &'static Schema;
    fn static_dims() -> &'static [StaticDim];

    /// A proxy for one concolic probe: `picks[dim_base + i]` selects the state of the i-th native
    /// leaf; column handles are `Field(field_base + i)`.
    fn make_proxy_at(arena: &mut PlanArena, picks: &[usize], field_base: u16, dim_base: usize) -> Self::Proxy;
    fn make_proxy(arena: &mut PlanArena, picks: &[usize]) -> Self::Proxy {
        Self::make_proxy_at(arena, picks, 0, 0)
    }
    /// A proxy that only carries `arena`, for the explicit frontend. Its column handles are never read.
    fn inert_proxy(arena: PlanArena) -> Self::Proxy;
    fn field_scalar(&self, f: FieldId) -> Scalar;
    /// Optional native selection primitive for this column.
    #[doc(hidden)]
    fn scan_field(_: FieldId) -> Option<crate::collections::prepared::Field<Self>> { None }
    #[doc(hidden)]
    fn visit_column<V: crate::collections::prepared::ColumnVisitor<Self>>(field: FieldId, visitor: V) -> V::Out {
        visitor.indirect(field)
    }
    /// An equal row, built column by column. Entities are not required to be `Clone`.
    fn duplicate(&self) -> Self;

    fn plan() -> crate::ir::Plan<Self> {
        crate::ir::Plan::new()
    }
    fn leaf_scalars(&self) -> Vec<Scalar> {
        (0..Self::LEAVES).map(|i| self.field_scalar(FieldId(i as u16))).collect()
    }
}

/// Helpers the derive output calls.
pub fn leaf_column<C: ColumnType>(prefix: &[&'static str], name: &'static str) -> ColumnDef {
    let mut path = prefix.to_vec();
    path.push(name);
    ColumnDef { path, ty: C::COL, nullable: C::NULLABLE, variants: C::VARIANTS, notes: &[] }
}

/// Placeholder id for the column handles of an inert proxy.
pub const INERT_EXPR: ExprId = ExprId(u16::MAX);
