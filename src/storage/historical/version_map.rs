//! The versions of one entity kind in memory, and which of them changed.
//!
//! A save that writes only what changed must know every changed version. The
//! map is reached through this type alone, and this type gives out no `&mut`
//! to the map itself. So no writer can change a version that is not noted.

use std::ops::Deref;

use crate::core::id::VersionId;
use crate::core::version::{FastHashMap, FastHashSet};

/// Versions by id. Reads go to the map through [`Deref`].
#[derive(Debug)]
pub(super) struct VersionMap<V> {
    map: FastHashMap<VersionId, V>,
    /// The versions that changed since the last
    /// [`take_changes`](Self::take_changes), or `None` if nobody asked for them.
    changed: Option<FastHashSet<VersionId>>,
}

impl<V> Default for VersionMap<V> {
    fn default() -> Self {
        Self {
            map: FastHashMap::default(),
            changed: None,
        }
    }
}

impl<V> Deref for VersionMap<V> {
    type Target = FastHashMap<VersionId, V>;

    fn deref(&self) -> &Self::Target {
        &self.map
    }
}

impl<V> VersionMap<V> {
    fn note(&mut self, id: VersionId) {
        if let Some(changed) = &mut self.changed {
            changed.insert(id);
        }
    }

    /// Add or replace a version. Returns the replaced one.
    pub(super) fn insert(&mut self, id: VersionId, version: V) -> Option<V> {
        self.note(id);
        self.map.insert(id, version)
    }

    /// Change a version in place.
    pub(super) fn get_mut(&mut self, id: &VersionId) -> Option<&mut V> {
        let version = self.map.get_mut(id)?;
        if let Some(changed) = &mut self.changed {
            changed.insert(*id);
        }
        Some(version)
    }

    /// Take a version out of memory.
    pub(super) fn remove(&mut self, id: &VersionId) -> Option<V> {
        self.note(*id);
        self.map.remove(id)
    }

    /// Make room for `additional` more versions.
    pub(super) fn reserve(&mut self, additional: usize) {
        self.map.reserve(additional);
    }

    /// Give memory back after many versions left.
    pub(super) fn shrink(&mut self) {
        if self.map.capacity() / 4 > self.map.len() {
            self.map.shrink_to_fit();
        }
    }

    /// Note changes from now on.
    pub(super) fn track_changes(&mut self) {
        self.changed.get_or_insert_default();
    }

    /// The versions that changed since the last call. Empty without
    /// [`track_changes`](Self::track_changes).
    ///
    /// An id with no version in the map was removed.
    pub(super) fn take_changes(&mut self) -> FastHashSet<VersionId> {
        self.changed
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests;
