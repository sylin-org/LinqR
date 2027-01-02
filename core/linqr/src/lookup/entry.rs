use crate::capture::Probe;
use crate::collections::{VecElement, prepared};
use crate::entity::{
    ColumnDef, DecodeError, Field, FromRow, OptionalField, ProxyCtx, QProxy, Queryable, Schema,
};
use crate::flat::FlatRow;
use crate::ir::{CaptureError, FieldId, PlanArena, Scalar};
use std::marker::PhantomData;

/// A requested identity and its visible result. A missing value cannot
/// distinguish an absent row from one outside the caller's grant.
///
/// A standalone sequence of entries may contain repeated keys. The row
/// schema therefore declares no unique key.
///
/// The value needs a non-null leaf so an absent row has a distinct encoding.
/// ```compile_fail
/// use linqr::{lookup::Entry, prelude::*};
/// #[derive(Queryable)]
/// struct Note { body: Option<String> }
/// const WIDTH: usize = Entry::<i64, Note>::WIDTH;
/// let _ = WIDTH;
/// ```
#[derive(Debug, PartialEq, Eq)]
pub struct Entry<K, T> {
    /// Key supplied by the caller.
    pub key: K,
    /// Matching row, if visible.
    pub value: Option<T>,
}

#[doc(hidden)]
pub struct EntryProxy<K: Queryable, T: OptionalField> {
    pub key: K::Proxy,
    pub value: T::OptProxy,
    context: ProxyCtx,
}

#[doc(hidden)]
pub struct Fields<K, T>(u16, PhantomData<fn() -> (K, T)>);

impl<K, T> Copy for Fields<K, T> {}
impl<K, T> Clone for Fields<K, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<K: Queryable, T: OptionalField> Fields<K, T> {
    pub fn key(self, arena: &mut PlanArena) -> K::Selection
    where
        K: FlatRow,
    {
        K::select_at(arena, self.0)
    }
    pub fn __key(self) -> <K::Proxy as QProxy>::Fields {
        K::Proxy::fields_at(self.0)
    }
    pub fn value(self, arena: &mut PlanArena) -> T::OptLeaf {
        T::opt_leaf_at(arena, self.0 + K::LEAVES as u16)
    }
    pub fn __value(self) -> T::OptFields {
        T::opt_fields_at(self.0 + K::LEAVES as u16)
    }
}

impl<K: Queryable, T: OptionalField> QProxy for EntryProxy<K, T> {
    type Fields = Fields<K, T>;
    fn fields_at(base: u16) -> Self::Fields {
        Fields(base, PhantomData)
    }
    fn checked_base(&self) -> Result<u16, CaptureError> {
        self.context.checked_base()
    }
    fn direct_field(path: &[&str]) -> Option<FieldId> {
        match path {
            ["key", rest @ ..] => K::Proxy::direct_field(rest),
            ["value", rest @ ..] => {
                T::opt_direct_field(rest).map(|f| FieldId(f.0 + K::LEAVES as u16))
            }
            _ => None,
        }
    }
}

impl<K: Queryable, T: Queryable + OptionalField> FromRow for Entry<K, T> {
    const WIDTH: usize = {
        let _ = crate::entity::require_optional_witness::<T>();
        K::WIDTH + <T as OptionalField>::LEAVES
    };
    fn try_from_row(it: &mut dyn Iterator<Item = Scalar>) -> Result<Self, DecodeError> {
        let _ = const { crate::entity::require_optional_witness::<T>() };
        Ok(Self {
            key: K::try_from_row(it)?,
            value: T::opt_try_from_row(it)?,
        })
    }
}

impl<K: Queryable, T: Queryable + OptionalField> Queryable for Entry<K, T> {
    type Proxy = EntryProxy<K, T>;
    const NAME: &'static str = "Entry";
    const LEAVES: usize = Self::WIDTH;
    const KEY: &'static [FieldId] = &[];

    fn schema() -> &'static Schema {
        crate::flat::schema::<Self>()
    }
    fn push_columns(prefix: &[&'static str], out: &mut Vec<ColumnDef>) {
        let mut path = prefix.to_vec();
        path.push("key");
        let start = out.len();
        K::push_columns(&path, out);
        // A scalar row has a synthetic "value" leaf. Here the field already
        // has a name. Composite keys keep their component paths.
        if let [leaf] = &mut out[start..]
            && leaf.path.get(path.len()..) == Some(&["value"])
        {
            leaf.path = path;
        }
        <Option<T> as Field>::push_columns(prefix, "value", out);
    }
    fn make_proxy_at(probe: Probe, base: u16) -> Self::Proxy {
        EntryProxy {
            key: K::make_proxy_at(probe, base),
            value: <Option<T> as Field>::make_proxy_at(probe, base + K::LEAVES as u16),
            context: ProxyCtx::with_field_base(base),
        }
    }
    fn field_scalar(&self, field: FieldId) -> Scalar {
        let i = usize::from(field.0);
        if i < K::LEAVES {
            self.key.field_scalar(field)
        } else {
            T::opt_scalar_at(&self.value, i - K::LEAVES)
        }
    }
    fn duplicate(&self) -> Self {
        Self {
            key: self.key.duplicate(),
            value: T::opt_duplicate(&self.value),
        }
    }
}

impl<K: Queryable, T: Queryable + OptionalField> VecElement for Entry<K, T> {
    type Row = Self;
    type Borrowed<'a> = &'a Self;
    fn row(&self) -> &Self {
        self
    }
    fn as_rows(items: &[Self]) -> Option<prepared::Rows<'_, Self>> {
        Some(prepared::Rows::Values(items))
    }
}
