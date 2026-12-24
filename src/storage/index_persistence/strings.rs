//! String interner persistence.
//!
//! This module handles the serialization and deserialization of the [`GLOBAL_INTERNER`].
//! The interner is critical for the database's operation as it maps all string labels and property keys to
//! compact integer IDs.
//!
//! # Format
//!
//! The interner is saved as a Bitcode-encoded [`StringInternerData`] struct,
//! followed by a 4-byte CRC32 checksum.
//!
//! ```text
//! [ Bitcode Encoded Data ] [ CRC32 (4 bytes) ]
//! ```
//!
//! # Safety
//!
//! Restoring the string interner **must** be the first step during database recovery. All other
//! persistence files (like vector indexes or adjacency lists) refer to strings by their interned IDs.
//! If the interner is not restored to the exact same state, these IDs will map to incorrect strings,
//! causing data corruption.

use crate::core::interning::StringInterner;
use crate::core::{GLOBAL_INTERNER, InternedString};
use bitcode::Encode;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use super::error::{IndexPersistenceError, Result};
use super::formats::{
    GraphIndexData, PersistedPropertyMap, PersistedPropertyValue, PersistedVersionType,
    StringInternerData, TemporalAdjacencyData, TemporalIndexData,
};
use super::{INTERNER_MAGIC, MANIFEST_VERSION};
use crate::encryption::cipher::Cipher;

/// Sentinel live id used when a persisted file-space interner id cannot be
/// mapped through the remap (i.e. it references a position past the end of the
/// saved interner file — genuine on-disk corruption). It is never a valid
/// interner id in practice, so downstream resolution of a property key / string
/// value / label stamped with it deterministically *fails* (the node/edge is
/// skipped and counted as a load error) rather than silently resolving to some
/// unrelated live string. This preserves corruption detection while the remap
/// eliminates the benign file-id vs live-id divergence that Issue #3490 was.
const UNMAPPABLE_FILE_ID: u32 = u32::MAX;

/// Translation table from **persisted file-space interner ids** to **live
/// interner ids**, produced by [`restore_string_interner`].
///
/// # Why this exists (Issue #3490)
///
/// Persistence stores raw `u32` interner ids for property keys, string values,
/// and node/edge labels. Those ids are assigned by the process-global
/// [`GLOBAL_INTERNER`] in first-intern order, so they are only meaningful
/// relative to the interner state that produced them. The saved interner file
/// records the strings in that id order (position `i` == the string that had
/// interner id `i` at save time).
///
/// On reload the live interner is generally **not** pristine, so re-interning
/// the saved strings yields *different* live ids than the file positions they
/// were saved at. Two mechanisms make the live interner diverge from the saved
/// file order before [`restore_string_interner`] runs:
///
/// 1. **WAL bootstrap deserialization.** During startup, `wal.read_from`
///    (`src/db/config.rs`) deserializes the on-disk WAL entries, and
///    `PropertyMap::deserialize` (`src/core/property/map.rs`) interns every
///    property **key** it decodes into the process-global interner. This
///    happens *before* the saved interner file is restored, so the keys land at
///    whatever ids the interner hands out next — not the ids they had when the
///    interner file was written. (WAL bootstrap is a raw deserialize, not a
///    differential replay: the differential WAL replay proper runs *after*
///    `load_indexes_startup`, and it does not intern.)
/// 2. **The interner is a process-global singleton.** `GLOBAL_INTERNER` is
///    shared across every `AletheiaDB` instance and every `open()` in the
///    process, so any prior or concurrent population (earlier opens, other
///    instances) leaves it already holding strings at ids unrelated to any one
///    saved file.
///
/// Either way, the string at file position `i` re-interns to some live id that
/// is generally not `i`. The old restore path asserted positional identity and
/// aborted with an `InternerMismatch`, which was swallowed to a warning and
/// silently abandoned the whole graph index — dropping data.
///
/// The fix decouples the two id namespaces: the saved interner file defines a
/// **file-local** id space, and this remap translates each persisted file id to
/// the live id the same string actually has in this process. Every persisted
/// `u32` interner id (keys, string values, labels, `removed_keys`) must be
/// routed through [`InternerRemap::remap_id`] before being resolved against the
/// live interner. The on-disk wire format is unchanged — this is purely a
/// load-time interpretation fix.
///
/// # Positional-identity invariant
///
/// The remap assumes `data.strings[i]` is exactly the string whose live id was
/// `i` when the interner file was saved. That holds only because
/// [`StringInterner::get_all_strings`](crate::core::interning::StringInterner::get_all_strings)
/// (`src/core/interning.rs`) `.flatten()`s the id-ordered slot table, and the
/// interner only ever leaves **tail** holes (capacity rollbacks), never
/// interior ones — so flattening drops only trailing empty slots and preserves
/// the position == id coupling for every retained string. If that ever changes
/// (interior holes), this remap and `get_all_strings` would need to co-evolve.
///
/// An [`InternerRemap::identity`] variant (used when no interner file was
/// loaded) passes ids through unchanged, exactly reproducing legacy behavior.
#[derive(Debug, Clone, Default)]
pub struct InternerRemap {
    /// `mapping[file_position]` == the live [`InternedString`] the saved string
    /// at that position resolves to in this process. `None` == identity remap
    /// (no translation; every id passes through unchanged).
    mapping: Option<Vec<InternedString>>,
}

impl InternerRemap {
    /// An identity remap: every persisted id is used verbatim as a live id.
    ///
    /// Used when there is no saved interner file to translate against (e.g. a
    /// first run, or best-effort recovery where the interner file is absent),
    /// preserving the exact pre-#3490 behavior for those paths.
    pub fn identity() -> Self {
        Self { mapping: None }
    }

    /// Build a remap from the saved strings, in file order.
    ///
    /// `positions[i]` is the live id that the string at file position `i`
    /// resolves to after being interned into the current [`GLOBAL_INTERNER`].
    fn from_positions(positions: Vec<InternedString>) -> Self {
        Self {
            mapping: Some(positions),
        }
    }

    /// Translate a persisted file-space interner id to its live id.
    ///
    /// Returns `None` when a mapping remap does not cover `file_id` (the id
    /// points past the end of the saved interner file — genuine corruption).
    /// Identity remaps always return `Some` (the id verbatim).
    pub fn resolve(&self, file_id: u32) -> Option<InternedString> {
        match &self.mapping {
            None => Some(InternedString::from_raw(file_id)),
            Some(positions) => positions.get(file_id as usize).copied(),
        }
    }

    /// Translate a persisted file-space id to a live id as a raw `u32`,
    /// substituting [`UNMAPPABLE_FILE_ID`] for an out-of-range (corrupt) id so
    /// that later resolution fails loudly instead of returning wrong data.
    fn remap_id(&self, file_id: u32) -> u32 {
        self.resolve(file_id)
            .map(|id| id.as_u32())
            .unwrap_or(UNMAPPABLE_FILE_ID)
    }

    /// Rewrite every persisted interner id in a loaded [`GraphIndexData`] in
    /// place, so the existing restore path (which resolves ids against the live
    /// interner) sees live ids. Covers node/edge labels and node/edge property
    /// maps (keys + string values).
    ///
    /// An identity remap leaves the data byte-for-byte unchanged.
    pub fn remap_graph_index_data(&self, data: &mut GraphIndexData) {
        if self.mapping.is_none() {
            return;
        }
        for_each_graph_id(data, |id| *id = self.remap_id(*id));
    }

    /// Rewrite every persisted interner id in a loaded [`TemporalIndexData`] in
    /// place. Covers node/edge version labels, version property maps (keys +
    /// string values), the `removed_keys` of delta versions, and the anchor
    /// `full_state` property maps.
    ///
    /// An identity remap leaves the data byte-for-byte unchanged.
    pub fn remap_temporal_index_data(&self, data: &mut TemporalIndexData) {
        if self.mapping.is_none() {
            return;
        }
        for_each_temporal_id(data, |id| *id = self.remap_id(*id));
    }

    /// Rewrite every persisted edge-type interner id in a loaded
    /// [`TemporalAdjacencyData`] in place. Each `PersistedTemporalAdjacencyEntry`
    /// stores its edge-type `label` as a file-space interner id; this translates
    /// it to the live id so the #3225 AS-OF temporal-traversal edge-type filter
    /// (which compares the entry `label` against a live [`InternedString`])
    /// matches the correct edge type after reload (Issue #3490).
    ///
    /// An unmappable (corrupt/out-of-range) file id becomes
    /// [`UNMAPPABLE_FILE_ID`], which fails the live-interner resolve check in
    /// the reconstruction step (that entry is skipped and counted loudly)
    /// rather than being stored as a garbage edge type.
    ///
    /// An identity remap leaves the data byte-for-byte unchanged.
    pub fn remap_temporal_adjacency_data(&self, data: &mut TemporalAdjacencyData) {
        if self.mapping.is_none() {
            return;
        }
        for node_entry in data.outgoing.iter_mut() {
            for entry in node_entry.entries.iter_mut() {
                entry.label = self.remap_id(entry.label);
            }
        }
    }
}

/// Call `f` on every interner id embedded in a persisted property map:
/// each property key and each `String` value.
fn for_each_property_map_id(map: &mut PersistedPropertyMap, f: &mut impl FnMut(&mut u32)) {
    for (key_idx, value) in map.entries.iter_mut() {
        f(key_idx);
        if let PersistedPropertyValue::String(value_idx) = value {
            f(value_idx);
        }
    }
}

/// Call `f` on every interner id in a [`GraphIndexData`]: node/edge labels and
/// node/edge property maps (keys + string values).
///
/// This is the one list of where graph data stores interner ids. The remap
/// and the backup's string table (`src/storage/backup.rs`) both walk it, so a
/// new id-bearing field added here reaches both.
pub(crate) fn for_each_graph_id(data: &mut GraphIndexData, mut f: impl FnMut(&mut u32)) {
    for node in data.nodes.iter_mut() {
        f(&mut node.label_idx);
        for_each_property_map_id(&mut node.properties, &mut f);
    }
    for edge in data.edges.iter_mut() {
        f(&mut edge.label_idx);
        for_each_property_map_id(&mut edge.properties, &mut f);
    }
}

/// Call `f` on every interner id in a [`TemporalIndexData`]: node/edge version
/// labels, version property maps (keys + string values), the `removed_keys` of
/// delta versions, and the anchor `full_state` property maps.
///
/// The one list of where temporal data stores interner ids, shared like
/// [`for_each_graph_id`].
pub(crate) fn for_each_temporal_id(data: &mut TemporalIndexData, mut f: impl FnMut(&mut u32)) {
    for version in data.node_versions.iter_mut() {
        f(&mut version.label_idx);
        for_each_property_map_id(&mut version.properties, &mut f);
        if let PersistedVersionType::Delta { removed_keys, .. } = &mut version.version_type {
            removed_keys.iter_mut().for_each(&mut f);
        }
    }
    for version in data.edge_versions.iter_mut() {
        f(&mut version.label_idx);
        for_each_property_map_id(&mut version.properties, &mut f);
        if let PersistedVersionType::Delta { removed_keys, .. } = &mut version.version_type {
            removed_keys.iter_mut().for_each(&mut f);
        }
    }
    for anchor in data.node_anchors.iter_mut() {
        for_each_property_map_id(&mut anchor.full_state, &mut f);
    }
    for anchor in data.edge_anchors.iter_mut() {
        for_each_property_map_id(&mut anchor.full_state, &mut f);
    }
}

/// [`StringInternerData`] with borrowed text, for a save.
///
/// It must encode to the same bytes: the fields, their types and their order
/// are those of [`StringInternerData`].
#[derive(Debug, Encode)]
pub(crate) struct StringTable<'a> {
    magic: [u8; 4],
    version: u16,
    string_count: u64,
    strings: Vec<&'a str>,
}

/// The string table of one index directory, in file order (Issue #4021).
///
/// Every index file of a directory stores interner ids. Those ids must mean
/// the same string in the one interner file of that directory. The live
/// interner order differs between processes (Issue #3490), and each index
/// file is saved on its own schedule. So a directory never saves live ids.
/// It saves file ids: positions in this table.
///
/// The table only grows. A save keeps every string at its position and
/// appends the live strings that it lacks. An index file that an earlier
/// process saved therefore still resolves through a table that a later
/// process saved. Before this table, the background worker saved the
/// interner in the live order of the new process. An older graph or temporal
/// file then resolved its ids to other strings after the next restart.
#[derive(Debug, Default)]
pub(crate) struct FileSpace {
    /// Whether the table holds the file of the directory (or knows that
    /// none exists yet).
    seeded: bool,
    /// The strings, at their file positions.
    strings: Vec<Arc<str>>,
    /// The first file position of each string.
    ids: HashMap<Arc<str>, u32>,
    /// How far the table has scanned the interner: every live string with
    /// a lower id is in the table. Valid for `scanned_generation` only.
    scanned_to: u32,
    /// The [`StringInterner::generation`] that `scanned_to` belongs to.
    scanned_generation: u64,
}

impl FileSpace {
    /// Whether the table holds the file of the directory already.
    pub(crate) fn is_seeded(&self) -> bool {
        self.seeded
    }

    /// Replaces the table with `strings`, in file order.
    ///
    /// A string that the live interner holds shares its text, so a table of
    /// a restored directory costs pointers, not a second copy of each string.
    pub(crate) fn seed<S: AsRef<str>>(&mut self, strings: impl IntoIterator<Item = S>) {
        self.strings.clear();
        self.ids.clear();
        self.scanned_to = 0;
        for string in strings {
            let string = string.as_ref();
            self.push(
                GLOBAL_INTERNER
                    .shared(string)
                    .unwrap_or_else(|| Arc::from(string)),
            );
        }
        self.seeded = true;
    }

    /// Appends `string` at the next position. A string that the table holds
    /// already keeps its first position for new ids.
    fn push(&mut self, string: Arc<str>) {
        let position = u32::try_from(self.strings.len()).unwrap_or(u32::MAX);
        self.ids.entry(Arc::clone(&string)).or_insert(position);
        self.strings.push(string);
    }

    /// Appends each live string that the table lacks, in live order.
    /// Returns whether the table grew.
    pub(crate) fn extend_from_live(&mut self) -> bool {
        self.extend_from(&GLOBAL_INTERNER)
    }

    /// [`Self::extend_from_live`] against `interner` instead of the global
    /// one, so tests can drive an interner of their own.
    ///
    /// Interner ids only grow until a clear, so it scans only the ids past
    /// the last scan of the same id space. Every save and remap of an index
    /// persist extends the table; a full rescan each time copied every live
    /// string several times per persist.
    pub(crate) fn extend_from(&mut self, interner: &StringInterner) -> bool {
        let generation = interner.generation();
        if generation != self.scanned_generation {
            self.scanned_generation = generation;
            self.scanned_to = 0;
        }
        let before = self.strings.len();
        let mut fresh = Vec::new();
        self.scanned_to = interner.for_each_string_from(self.scanned_to, |string| {
            if !self.ids.contains_key(string) {
                fresh.push(Arc::clone(string));
            }
        });
        for string in fresh {
            // A string can sit at two ids only across a rollback rescan.
            if !self.ids.contains_key(&string) {
                self.push(string);
            }
        }
        self.strings.len() != before
    }

    /// The table as an interner file. It borrows the text, so a save of a
    /// large table does not hold a second copy of each string.
    pub(crate) fn data(&self) -> StringTable<'_> {
        StringTable {
            magic: INTERNER_MAGIC,
            version: MANIFEST_VERSION,
            string_count: self.strings.len() as u64,
            strings: self.strings.iter().map(AsRef::as_ref).collect(),
        }
    }

    /// A remap from live ids to the file ids of this table.
    ///
    /// Apply it to index data before a save, with the same `remap_*`
    /// functions that translate loaded data. A live id that the table lacks
    /// maps to [`UNMAPPABLE_FILE_ID`], so a later load fails loudly on it.
    pub(crate) fn live_to_file(&self) -> InternerRemap {
        let mut positions: Vec<InternedString> = Vec::new();
        for (string, file_id) in &self.ids {
            if let Some(live) = GLOBAL_INTERNER.get_id(string.as_ref()) {
                let live = live.as_u32() as usize;
                if positions.len() <= live {
                    positions.resize(live + 1, InternedString::from_raw(UNMAPPABLE_FILE_ID));
                }
                positions[live] = InternedString::from_raw(*file_id);
            }
        }
        InternerRemap::from_positions(positions)
    }
}

/// Save the global string interner to disk with CRC32 checksum using atomic write.
///
/// # Examples
///
/// ```
/// use aletheiadb::storage::index_persistence::strings::save_string_interner;
/// use tempfile::tempdir;
///
/// let dir = tempdir().unwrap();
/// let path = dir.path().join("interner.idx");
///
/// save_string_interner(&path).unwrap();
/// assert!(path.exists());
/// ```
///
/// # Errors
///
/// Returns an error if:
/// - The file cannot be created or written to.
/// - The temporary file cannot be renamed to the target path.
pub fn save_string_interner(path: &Path) -> Result<()> {
    save_string_interner_with_cipher(path, None)
}

/// Save the global string interner, optionally encrypting it at rest
/// (Issue #481). With `cipher == None` this is identical to
/// [`save_string_interner`].
pub fn save_string_interner_with_cipher(
    path: &Path,
    cipher: Option<&Arc<dyn Cipher>>,
) -> Result<()> {
    let strings = GLOBAL_INTERNER.get_all_strings();

    let data = StringInternerData {
        magic: INTERNER_MAGIC,
        version: MANIFEST_VERSION,
        string_count: strings.len() as u64,
        strings,
    };

    super::common::save_encoded_maybe_encrypted(&data, path, cipher)
}

/// Saves `data` as the interner file at `path`, returning its string count.
pub(crate) fn save_string_table_with_keyring(
    data: &StringTable<'_>,
    path: &Path,
    keyring: Option<&super::common::IndexKeyring>,
) -> Result<u64> {
    super::common::save_encoded_maybe_encrypted_with_keyring(data, path, keyring)?;
    Ok(data.string_count)
}

/// Load the string interner from disk and validate CRC32 checksum.
///
/// # Examples
///
/// ```
/// use aletheiadb::storage::index_persistence::strings::{save_string_interner, load_string_interner};
/// use tempfile::tempdir;
///
/// let dir = tempdir().unwrap();
/// let path = dir.path().join("interner.idx");
///
/// save_string_interner(&path).unwrap();
///
/// let data = load_string_interner(&path).unwrap();
/// assert_eq!(data.version, aletheiadb::storage::index_persistence::MANIFEST_VERSION);
/// ```
///
/// # Errors
///
/// Returns an error if:
/// - The file does not exist or cannot be read.
/// - The file size exceeds [`MAX_STRING_INTERNER_FILE_SIZE`](super::MAX_STRING_INTERNER_FILE_SIZE).
/// - The CRC32 checksum does not match the data.
/// - The magic bytes or version are invalid.
/// - The string count exceeds [`MAX_STRING_COUNT`](super::MAX_STRING_COUNT) or length exceeds [`MAX_STRING_LENGTH`](super::MAX_STRING_LENGTH) (DoS protection).
pub fn load_string_interner(path: &Path) -> Result<StringInternerData> {
    load_string_interner_with_cipher(path, None)
}

/// Load the string interner, transparently decrypting it if it was written
/// encrypted (Issue #481). A legacy plaintext interner is loaded even when a
/// cipher is supplied (header sniffing).
///
/// # Errors
///
/// Same as [`load_string_interner`], plus a structured error if the file is
/// encrypted but no cipher is supplied or decryption fails.
pub fn load_string_interner_with_cipher(
    path: &Path,
    cipher: Option<&Arc<dyn Cipher>>,
) -> Result<StringInternerData> {
    let data: StringInternerData = super::common::load_encoded_maybe_encrypted(
        path,
        super::MAX_STRING_INTERNER_FILE_SIZE,
        "String interner",
        cipher,
    )?;
    validate_string_interner(data, path)
}

/// Load the string interner, decrypting via an
/// [`IndexKeyring`](super::common::IndexKeyring) that dispatches on the header
/// `key_version` (Issue #488 key rotation).
pub(crate) fn load_string_interner_with_keyring(
    path: &Path,
    keyring: Option<&super::common::IndexKeyring>,
) -> Result<StringInternerData> {
    let data: StringInternerData = super::common::load_encoded_maybe_encrypted_with_keyring(
        path,
        super::MAX_STRING_INTERNER_FILE_SIZE,
        "String interner",
        keyring,
    )?;
    validate_string_interner(data, path)
}

/// Validate a decoded string-interner payload (magic, version, DoS limits).
fn validate_string_interner(data: StringInternerData, path: &Path) -> Result<StringInternerData> {
    // Validate magic bytes
    if data.magic != INTERNER_MAGIC {
        return Err(IndexPersistenceError::InvalidMagic {
            path: path.to_path_buf(),
            expected: INTERNER_MAGIC,
            got: data.magic,
        });
    }

    // Validate version
    if data.version > MANIFEST_VERSION {
        return Err(IndexPersistenceError::UnsupportedVersion {
            found: data.version,
            supported: MANIFEST_VERSION,
        });
    }

    // Validate string count to prevent DoS via memory exhaustion.
    //
    // The effective limit honors the runtime cap configured at `open()` from
    // `persistence.max_interned_strings` (set on GLOBAL_INTERNER before indexes
    // load), floored by the generous `MAX_STRING_COUNT` backstop. This keeps the
    // two caps in lockstep: a database that raised the runtime cap and interned
    // past the old default reopens cleanly instead of being rejected here.
    let effective_max = super::MAX_STRING_COUNT.max(GLOBAL_INTERNER.max_capacity() as u64);
    if data.string_count > effective_max {
        return Err(IndexPersistenceError::SizeLimitExceeded {
            message: format!(
                "String count {} exceeds maximum allowed count {}",
                data.string_count, effective_max
            ),
        });
    }

    // Validate individual string lengths to prevent DoS
    for s in &data.strings {
        if s.len() > super::MAX_STRING_LENGTH {
            return Err(IndexPersistenceError::SizeLimitExceeded {
                message: format!(
                    "String length {} exceeds maximum allowed length {}",
                    s.len(),
                    super::MAX_STRING_LENGTH
                ),
            });
        }
    }

    Ok(data)
}

/// Restore the persisted strings into `GLOBAL_INTERNER`, returning a
/// [`InternerRemap`] that translates persisted file-space ids to live ids.
///
/// This must be called before loading any other indexes since they reference
/// string indices — but, crucially (Issue #3490), the caller must translate
/// every persisted `u32` interner id through the returned [`InternerRemap`]
/// (via [`InternerRemap::remap_graph_index_data`] /
/// [`InternerRemap::remap_temporal_index_data`]) rather than resolving raw
/// persisted ids directly against the live interner.
///
/// # File-id vs live-id contract
///
/// Each saved string is re-interned into the (possibly already-populated) live
/// interner. Because WAL replay may have interned property keys in a different
/// order before this runs, the live id assigned to the string at file position
/// `i` is generally **not** `i`. This function records `file_position -> live
/// id` for every saved string and returns it as the remap. It does **not**
/// assert positional identity (the pre-#3490 behavior that spuriously failed
/// with `InternerMismatch` and silently dropped the graph index).
///
/// Empty strings are interned like any other string; a saved `""` is a real
/// interned empty string (holes are already filtered out by
/// [`StringInterner::get_all_strings`](crate::core::interning::StringInterner::get_all_strings)
/// before save), so its file position still needs a live mapping in case data
/// references it.
///
/// # Examples
///
/// ```
/// use aletheiadb::storage::index_persistence::strings::{save_string_interner, load_string_interner, restore_string_interner};
/// use tempfile::tempdir;
///
/// let dir = tempdir().unwrap();
/// let path = dir.path().join("interner.idx");
///
/// // Save current state
/// save_string_interner(&path).unwrap();
///
/// // Load data
/// let data = load_string_interner(&path).unwrap();
///
/// // Restore (re-interns all strings) and obtain the file-id -> live-id remap.
/// let remap = restore_string_interner(&data).unwrap();
/// let _ = remap; // apply to loaded graph/temporal indexes before resolving ids
/// ```
///
/// # Errors
///
/// Currently infallible (returns `Ok`): persisted strings are re-admitted via
/// `intern_unchecked`, which bypasses the runtime capacity cap, so a reopen
/// under a cap lower than the persisted count loads cleanly instead of wedging.
/// The `Result` return is retained for signature stability with the callers'
/// `?` chains and to leave room for future validation.
pub fn restore_string_interner(data: &StringInternerData) -> Result<InternerRemap> {
    let mut positions = Vec::with_capacity(data.strings.len());
    for s in &data.strings {
        // Re-admit persisted strings via `intern_unchecked`, bypassing the
        // runtime capacity cap (configurable interner cap fix). These strings
        // were already admitted once when they were written, so restoring
        // known-good on-disk data must NEVER be blocked by a runtime cap that is
        // lower than the persisted count — that would wedge the whole reopen with
        // a confusing "Failed to intern string" mid-load. The load-validation cap
        // (`validate_string_interner`) still bounds the persisted COUNT up front,
        // so a genuinely oversized file is rejected before we reach here; NEW
        // interns on the live write path remain capped as normal.
        let interned_id = GLOBAL_INTERNER.intern_unchecked(s);
        // Record file_position (== `positions.len()`) -> live interner id. We do
        // NOT require live id == file position: the live interner may already
        // hold these strings (e.g. from WAL replay) at different ids. The remap
        // captures whatever translation is needed so persisted ids resolve to
        // the correct strings regardless of interning order (Issue #3490).
        positions.push(interned_id);
    }
    Ok(InternerRemap::from_positions(positions))
}

#[cfg(test)]
mod tests;
