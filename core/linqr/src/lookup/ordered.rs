use super::{Entry, KeyArg};
use crate::collections::{IntoSource, MemSource, Owned, prepared};
use crate::entity::{ColumnDef, HasKey, OptionalField, Queryable};
use crate::ir::{EvalError, OrderState, Scalar};
use crate::{FirstRow, InMemory, LinqSource};
use std::collections::HashMap;
use std::fmt;

/// A request or a returned row could not be reconciled by identity.
/// Errors never include key values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum LookupError {
    /// An identity is empty, null, malformed or outside its declared domain.
    InvalidKey,
    /// The input contained a row for an unrequested identity.
    UnexpectedKey,
    /// Two returned rows claim the same identity.
    DuplicateKey,
}

impl fmt::Display for LookupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidKey => "invalid lookup key",
            Self::UnexpectedKey => "row returned for an unrequested key",
            Self::DuplicateKey => "multiple rows returned for one key",
        })
    }
}
impl std::error::Error for LookupError {}

/// One entry per distinct requested identity, in first-seen request order.
/// Order follows the input iterator, including for unordered collections.
///
/// ```
/// use linqr::prelude::*;
/// #[derive(Queryable)]
/// struct Ticket { id: i64 }
/// let rows = [Ticket { id: 4 }, Ticket { id: 7 }];
/// let found = Lookup::try_new([7, 2, 7, 4], rows)?;
/// assert!(found.contains_key(2));
/// assert!(found.get(2).is_none());
/// assert_eq!(found.query(|e| e.value.is_none()).select(|e| e.key).all()?, [2]);
/// assert_eq!(found.into_values().map(|t| t.id).collect::<Vec<_>>(), [7, 4]);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug)]
pub struct Lookup<K, T> {
    entries: Vec<Entry<K, T>>,
    index: HashMap<Vec<Scalar>, usize>,
}

fn validate(columns: &[ColumnDef], values: &[Scalar]) -> Result<(), LookupError> {
    if values.is_empty()
        || values.len() != columns.len()
        || columns
            .iter()
            .zip(values)
            .any(|(col, value)| value.validate().is_err() || !col.domain.contains(value))
    {
        return Err(LookupError::InvalidKey);
    }
    Ok(())
}

fn encode<K>(columns: &[ColumnDef], key: impl KeyArg<K>) -> Result<Vec<Scalar>, LookupError> {
    let mut values = Vec::with_capacity(columns.len());
    key.push_key_scalars(&mut values);
    validate(columns, &values)?;
    Ok(values)
}

impl<K: Queryable, T> Lookup<K, T> {
    /// Reconcile already authorized rows with a request. Repeated requests
    /// share one position. Duplicate or unexpected answers are errors.
    pub fn try_new<A: KeyArg<K>>(
        keys: impl IntoIterator<Item = A>,
        rows: impl IntoIterator<Item = T>,
    ) -> Result<Self, LookupError>
    where
        T: HasKey<Key = K>,
    {
        let columns = &K::schema().columns;
        if columns.is_empty()
            || T::KEY_FIELDS.len() != columns.len()
            || T::KEY_FIELDS
                .iter()
                .any(|id| usize::from(id.0) >= T::LEAVES)
        {
            return Err(LookupError::InvalidKey);
        }
        let mut entries = Vec::new();
        let mut index = HashMap::new();
        for arg in keys {
            let values = encode(columns, arg)?;
            if let std::collections::hash_map::Entry::Vacant(slot) = index.entry(values) {
                let mut cells = slot.key().iter().cloned();
                let key = K::try_from_row(&mut cells).map_err(|_| LookupError::InvalidKey)?;
                if cells.len() != 0
                    || slot
                        .key()
                        .iter()
                        .enumerate()
                        .any(|(i, v)| key.field_scalar(crate::ir::FieldId(i as u16)) != *v)
                {
                    return Err(LookupError::InvalidKey);
                }
                slot.insert(entries.len());
                entries.push(Entry { key, value: None });
            }
        }

        for row in rows {
            let identity: Vec<_> = T::KEY_FIELDS
                .iter()
                .map(|&id| row.field_scalar(id))
                .collect();
            validate(columns, &identity)?;
            let &at = index.get(&identity).ok_or(LookupError::UnexpectedKey)?;
            if entries[at].value.replace(row).is_some() {
                return Err(LookupError::DuplicateKey);
            }
        }
        Ok(Self { entries, index })
    }

    /// Check the argument and look up its entry, including a missing result.
    pub fn try_entry(&self, key: impl KeyArg<K>) -> Result<Option<&Entry<K, T>>, LookupError> {
        let identity = encode(&K::schema().columns, key)?;
        Ok(self.index.get(&identity).map(|&i| &self.entries[i]))
    }

    /// Return the requested entry. Invalid and unrequested keys yield `None`.
    /// Use [`Self::try_entry`] to distinguish an invalid argument.
    pub fn entry(&self, key: impl KeyArg<K>) -> Option<&Entry<K, T>> {
        self.try_entry(key).ok().flatten()
    }

    /// Return the visible value for this identity, if any.
    pub fn get(&self, key: impl KeyArg<K>) -> Option<&T> {
        self.entry(key)?.value.as_ref()
    }

    /// Whether this identity was requested, even if no visible value was returned.
    pub fn contains_key(&self, key: impl KeyArg<K>) -> bool {
        self.entry(key).is_some()
    }
}

impl<K, T> Lookup<K, T> {
    /// Number of distinct requested identities.
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    /// Whether the request contained no identities.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    /// All requested identities and results in request order.
    pub fn entries(&self) -> &[Entry<K, T>] {
        &self.entries
    }
    /// Requested identities without visible rows.
    pub fn missing_keys(&self) -> impl Iterator<Item = &K> {
        self.entries
            .iter()
            .filter(|e| e.value.is_none())
            .map(|e| &e.key)
    }
    /// Move all entries out in request order.
    pub fn into_entries(self) -> Vec<Entry<K, T>> {
        self.entries
    }
    /// Move the visible rows out in request order, skipping gaps.
    pub fn into_values(self) -> impl Iterator<Item = T> {
        self.entries.into_iter().filter_map(|e| e.value)
    }
}

impl<K: Queryable, T: Queryable + OptionalField> Lookup<K, T> {
    /// Move the entries into an owned query source, releasing the index.
    pub fn into_source(self) -> Owned<Vec<Entry<K, T>>> {
        self.entries.into_source()
    }
}

impl<K: Queryable, T: Queryable + OptionalField> LinqSource for &Lookup<K, T> {
    type Entity = Entry<K, T>;
    type Family = InMemory;
}
impl<K: Queryable, T: Queryable + OptionalField> crate::scoped::BaseMemSource for &Lookup<K, T> {}
impl<K: Queryable, T: Queryable + OptionalField> FirstRow for &Lookup<K, T> {}
impl<'a, K: Queryable, T: Queryable + OptionalField> MemSource for &'a Lookup<K, T> {
    type Item = &'a Entry<K, T>;
    const ORDER: OrderState = OrderState::TotalOrder;
    fn exact_len(&self) -> Option<usize> {
        Some(self.len())
    }
    fn as_rows(&self) -> Option<prepared::Rows<'_, Self::Entity>> {
        Some(prepared::Rows::Values(self.entries()))
    }
    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> {
        self.entries().try_into_items()
    }
    fn page_items<'p>(self) -> Result<Box<dyn Iterator<Item = Self::Item> + 'p>, EvalError>
    where
        Self: 'p,
        Self::Item: 'p,
    {
        self.entries().page_items()
    }
    fn try_visit_until(
        self,
        visit: impl FnMut(Self::Item) -> Result<bool, EvalError>,
    ) -> Result<(), EvalError> {
        self.entries().try_visit_until(visit)
    }
    fn try_for_each_item(
        self,
        visit: impl FnMut(Self::Item) -> Result<(), EvalError>,
    ) -> Result<(), EvalError> {
        self.entries().try_for_each_item(visit)
    }
}
