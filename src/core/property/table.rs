//! The key-to-value table behind a [`PropertyMap`](super::PropertyMap).

use super::{PropertyKey, PropertyValue};
use crate::core::hasher::IdentityHasher;
use std::collections::{HashMap, hash_map};
use std::hash::BuildHasherDefault;

type Hashed = HashMap<PropertyKey, PropertyValue, BuildHasherDefault<IdentityHasher>>;

/// Most entries that a sorted table holds. A larger table is a hash table, so
/// that a build of `n` entries in the worst key order stays O(n).
pub(crate) const MAX_SORTED_ENTRIES: usize = 64;

/// A table of properties that is compact for the usual, small entity.
///
/// A store keeps one table per entity version, so the table size sets the
/// size of the store in memory. A hash table has a power-of-two number of
/// buckets and keeps one in eight empty: 15 properties take 32 buckets. A
/// sorted vector takes one slot per property, and a binary search over at most
/// [`MAX_SORTED_ENTRIES`] keys costs about the same as a hash probe.
///
/// The representation is not visible: a table that shrinks can stay hashed,
/// and equality compares the entries only.
#[derive(Clone, Debug)]
pub(crate) enum PropertyTable {
    /// Entries in ascending key order, each key once.
    Sorted(Vec<(PropertyKey, PropertyValue)>),
    /// More than [`MAX_SORTED_ENTRIES`] entries were in the table.
    Hashed(Hashed),
}

impl PropertyTable {
    /// Create an empty table. This does not allocate.
    pub(crate) const fn new() -> Self {
        Self::Sorted(Vec::new())
    }

    /// Create an empty table with space for `capacity` entries.
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        if capacity <= MAX_SORTED_ENTRIES {
            Self::Sorted(Vec::with_capacity(capacity))
        } else {
            Self::Hashed(HashMap::with_capacity_and_hasher(
                capacity,
                BuildHasherDefault::default(),
            ))
        }
    }

    /// Copy the entries into one new table with space for `capacity` entries.
    pub(crate) fn clone_with_capacity(&self, capacity: usize) -> Self {
        let mut copy = Self::with_capacity(capacity.max(self.len()));
        match (&mut copy, self) {
            (Self::Sorted(to), Self::Sorted(from)) => to.extend_from_slice(from),
            (Self::Hashed(to), from) => to.extend(from.iter().map(|(k, v)| (*k, v.clone()))),
            (to @ Self::Sorted(_), from) => {
                for (key, value) in from.iter() {
                    to.insert(*key, value.clone());
                }
            }
        }
        copy
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Sorted(entries) => entries.len(),
            Self::Hashed(map) => map.len(),
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Entries that fit without a new allocation.
    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        match self {
            Self::Sorted(entries) => entries.capacity(),
            Self::Hashed(map) => map.capacity(),
        }
    }

    /// Estimate of the heap bytes of the table, without the data of the values.
    pub(crate) fn table_size(&self) -> usize {
        let slot = std::mem::size_of::<(PropertyKey, PropertyValue)>();
        match self {
            Self::Sorted(entries) => entries.capacity() * slot,
            // The empty buckets and the control bytes, about 8 bytes per entry.
            Self::Hashed(map) => map.capacity() * (slot + 8),
        }
    }

    #[inline]
    pub(crate) fn get(&self, key: &PropertyKey) -> Option<&PropertyValue> {
        match self {
            Self::Sorted(entries) => entries
                .binary_search_by_key(key, |(k, _)| *k)
                .ok()
                .map(|index| &entries[index].1),
            Self::Hashed(map) => map.get(key),
        }
    }

    #[inline]
    pub(crate) fn contains_key(&self, key: &PropertyKey) -> bool {
        self.get(key).is_some()
    }

    /// Insert an entry, and return the value that it replaces.
    pub(crate) fn insert(
        &mut self,
        key: PropertyKey,
        value: PropertyValue,
    ) -> Option<PropertyValue> {
        let entries = match self {
            Self::Hashed(map) => return map.insert(key, value),
            Self::Sorted(entries) => entries,
        };
        match entries.binary_search_by_key(&key, |(k, _)| *k) {
            Ok(index) => Some(std::mem::replace(&mut entries[index].1, value)),
            Err(index) if entries.len() < MAX_SORTED_ENTRIES => {
                entries.insert(index, (key, value));
                None
            }
            Err(_) => {
                let mut map = Hashed::with_capacity_and_hasher(
                    entries.len() * 2,
                    BuildHasherDefault::default(),
                );
                map.extend(entries.drain(..));
                map.insert(key, value);
                *self = Self::Hashed(map);
                None
            }
        }
    }

    /// Remove an entry, and return its value.
    pub(crate) fn remove(&mut self, key: &PropertyKey) -> Option<PropertyValue> {
        match self {
            Self::Sorted(entries) => entries
                .binary_search_by_key(key, |(k, _)| *k)
                .ok()
                .map(|index| entries.remove(index).1),
            Self::Hashed(map) => map.remove(key),
        }
    }

    /// Release the space that no entry uses.
    pub(crate) fn shrink_to_fit(&mut self) {
        match self {
            Self::Sorted(entries) => entries.shrink_to_fit(),
            Self::Hashed(map) => map.shrink_to_fit(),
        }
    }

    #[inline]
    pub(crate) fn iter(&self) -> Iter<'_> {
        match self {
            Self::Sorted(entries) => Iter::Sorted(entries.iter()),
            Self::Hashed(map) => Iter::Hashed(map.iter()),
        }
    }
}

impl PartialEq for PropertyTable {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Sorted(a), Self::Sorted(b)) => a == b,
            _ => self.len() == other.len() && self.iter().all(|(k, v)| other.get(k) == Some(v)),
        }
    }
}

#[cfg(test)]
impl FromIterator<(PropertyKey, PropertyValue)> for PropertyTable {
    fn from_iter<I: IntoIterator<Item = (PropertyKey, PropertyValue)>>(entries: I) -> Self {
        let mut table = Self::new();
        for (key, value) in entries {
            table.insert(key, value);
        }
        table
    }
}

/// Iterator over the entries of a [`PropertyTable`].
pub(crate) enum Iter<'a> {
    Sorted(std::slice::Iter<'a, (PropertyKey, PropertyValue)>),
    Hashed(hash_map::Iter<'a, PropertyKey, PropertyValue>),
}

impl<'a> Iterator for Iter<'a> {
    type Item = (&'a PropertyKey, &'a PropertyValue);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Sorted(entries) => entries.next().map(|(k, v)| (k, v)),
            Self::Hashed(entries) => entries.next(),
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Sorted(entries) => entries.size_hint(),
            Self::Hashed(entries) => entries.size_hint(),
        }
    }
}

#[cfg(test)]
mod tests;
