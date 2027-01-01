//! The text of string properties in an index file (ADR-0089).
//!
//! An index file refers to labels and property keys by their id in the string
//! table of the directory. That table only grows, and all of it is in memory.
//! This fits names, of which there are few. It does not fit property values: the
//! text of a version that moved to disk, or that was changed long ago, would stay
//! in memory for good.
//!
//! So an index file carries the text of its string properties itself, each text
//! once. The table goes away with the file data.
//!
//! In a [`PersistedPropertyValue::String`], an id with [`TEXT_BIT`] is a position
//! in this table. An id without it is an id of the string table. Files up to
//! `MANIFEST_VERSION` 4 have only the latter.
//!
//! [`PersistedPropertyValue::String`]: super::formats::PersistedPropertyValue::String

use std::collections::hash_map::{Entry, RandomState};
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, BuildHasherDefault};
use std::sync::Arc;

use crate::core::GLOBAL_INTERNER;
use crate::core::error::{Error, StorageError};
use crate::core::hasher::IdentityHasher;

use super::error::{IndexPersistenceError, Result};

/// Marks a position in the text table of a file. The string table never has 2 billion
/// names, so its ids do not have this bit.
const TEXT_BIT: u32 = 1 << 31;

/// Whether `id` is a position in the text table of its file.
pub(crate) const fn is_text_id(id: u32) -> bool {
    id & TEXT_BIT != 0 && id != u32::MAX
}

/// The position of `id` in the text table of its file. `None` for an id of the
/// string table.
pub(crate) fn text_position(id: u32) -> Option<usize> {
    is_text_id(id).then_some((id & !TEXT_BIT) as usize)
}

/// The text with this id in the text table of a file.
///
/// `None` for an id of the string table, or for a position that `texts` lacks.
pub(crate) fn text_of(texts: &[Arc<str>], id: u32) -> Option<&Arc<str>> {
    texts.get(text_position(id)?)
}

/// The id for the position `position` of a text table.
pub(super) fn text_id(position: usize) -> Result<u32> {
    u32::try_from(position)
        .ok()
        // The last id is the one for "no such string".
        .filter(|position| *position < TEXT_BIT - 1)
        .map(|position| position | TEXT_BIT)
        .ok_or_else(|| IndexPersistenceError::Serialization("too many distinct texts".to_string()))
}

/// Makes equal texts of `texts` and `known` share one allocation.
pub(crate) fn share_texts(texts: &mut [Arc<str>], known: &[Arc<str>]) {
    let known: HashSet<&Arc<str>> = known.iter().collect();
    for text in texts {
        if let Some(shared) = known.get(text) {
            *text = Arc::clone(shared);
        }
    }
}

/// The distinct texts of one index file, while it is made.
///
/// A save asks for the id of every string property, so the table hashes each text
/// once: `ids` has the hash as its key, and does not read a text again to grow.
#[derive(Debug, Default)]
pub(crate) struct TextTable {
    texts: Vec<Arc<str>>,
    /// The first id of each text, by the hash of the text. A text whose hash
    /// another text has is at the next free hash.
    ids: HashMap<u64, u32, BuildHasherDefault<IdentityHasher>>,
    /// Makes the keys of `ids`. It has a random seed, so that stored texts cannot
    /// be chosen to have equal hashes.
    hasher: RandomState,
    /// How many of `texts` are in `ids`. `id_of` adds the rest.
    indexed: usize,
}

impl TextTable {
    /// The table of a file, to add more texts to.
    pub(crate) fn from_file(texts: Vec<Arc<str>>) -> Self {
        Self {
            texts,
            ..Self::default()
        }
    }

    /// The texts, as the file stores them.
    pub(crate) fn into_file(self) -> Vec<Arc<str>> {
        self.texts
    }

    /// Number of texts.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn len(&self) -> usize {
        self.texts.len()
    }

    /// The position of `text`, which gets a place in the table if it has none.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn position_of(&mut self, text: &Arc<str>) -> Result<u32> {
        self.id_of(text).map(|id| id & !TEXT_BIT)
    }

    /// The id of `text`, which gets a place in the table if it has none.
    pub(crate) fn id_of(&mut self, text: &Arc<str>) -> Result<u32> {
        // An incremental save makes a table for each record, and many records have
        // one text. Hash it only when there is a second text to compare it with.
        if self.texts.is_empty() {
            self.texts.push(Arc::clone(text));
            return text_id(0);
        }
        while let Some(known) = self.texts.get(self.indexed) {
            let hash = self.hasher.hash_one(known);
            first_id(&mut self.ids, &self.texts, hash, known, self.indexed)?;
            self.indexed += 1;
        }
        let hash = self.hasher.hash_one(text);
        self.id_with_hash(hash, text)
    }

    /// The id of `text`, whose hash is `hash`. All of `texts` must be in `ids`.
    fn id_with_hash(&mut self, hash: u64, text: &Arc<str>) -> Result<u32> {
        let next = self.texts.len();
        let id = first_id(&mut self.ids, &self.texts, hash, text, next)?;
        if text_position(id) == Some(next) {
            self.texts.push(Arc::clone(text));
            self.indexed = self.texts.len();
        }
        Ok(id)
    }
}

/// The id that `ids` has for `text`. If it has none, `text` gets the id of
/// `position`.
fn first_id(
    ids: &mut HashMap<u64, u32, BuildHasherDefault<IdentityHasher>>,
    texts: &[Arc<str>],
    mut hash: u64,
    text: &Arc<str>,
    position: usize,
) -> Result<u32> {
    loop {
        match ids.entry(hash) {
            Entry::Vacant(free) => return Ok(*free.insert(text_id(position)?)),
            Entry::Occupied(taken) if text_of(texts, *taken.get()) == Some(text) => {
                return Ok(*taken.get());
            }
            Entry::Occupied(_) => hash = hash.wrapping_add(1),
        }
    }
}

/// Gives a string property its id in an index file.
pub(crate) trait StringIds {
    /// The id for `text`.
    fn id_of(&mut self, text: &Arc<str>) -> Result<u32>;
}

impl StringIds for TextTable {
    fn id_of(&mut self, text: &Arc<str>) -> Result<u32> {
        Self::id_of(self, text)
    }
}

/// Puts the text in the string table of the process, for good. Only the public
/// functions that return one value or one version without a file use it.
pub(crate) struct Interned;

impl StringIds for Interned {
    fn id_of(&mut self, text: &Arc<str>) -> Result<u32> {
        GLOBAL_INTERNER
            .intern(text.as_ref())
            .map(|id| id.as_u32())
            .map_err(|e| match e {
                // Keep the signal typed, so that the background worker stops
                // the index and does not retry it without end.
                Error::Storage(StorageError::CapacityExceeded { current, limit, .. }) => {
                    IndexPersistenceError::InternerCapacityExceeded { current, limit }
                }
                other => IndexPersistenceError::Serialization(format!(
                    "Failed to intern string: {other}"
                )),
            })
    }
}

#[cfg(test)]
mod tests;
