//! WAL Segment Reader.
//!
//! This module provides standalone functions for reading WAL segments from disk
//! for recovery purposes. It does not require any WAL writer state.
//!
//! # Segment Format
//!
//! Each segment file on disk has the following binary layout:
//!
//! ```text
//!  Offset  Size  Field
//!  ──────  ────  ──────────────────────────────────────────────────
//!       0     4  Magic bytes: b"GWAL"  (WAL_MAGIC)
//!       4     1  Format version: 1 (plaintext) or 2 (encrypted)
//!       5     …  Entry frames (repeated until end of file)
//! ```
//!
//! **Entry frame (version 1 – plaintext)**:
//! ```text
//!  [bincode-serialised WalEntry bytes]
//! ```
//! Entries are length-prefixed by `bincode` (8-byte little-endian usize).
//!
//! **Entry frame (version 2 – encrypted)**:
//! ```text
//!  [4-byte LE u32 entry length][encrypted entry bytes]
//! ```
//! The header (magic + version) is always plaintext; only the entry frames
//! are encrypted in version 2.
//!
//! See the `WAL_MAGIC`, `WAL_VERSION`, `WAL_VERSION_ENCRYPTED`, and
//! `WAL_HEADER_SIZE` constants defined below for the associated values.
//!
//! # Memory Efficiency
//!
//! This module uses memory-mapped I/O (`memmap2`) to read WAL segments efficiently.
//! Instead of loading entire segment files (default 64MB) into memory, memory-mapped
//! files allow the OS to handle paging automatically. This provides several benefits:
//!
//! - **Lower memory usage**: OS pages in data as needed, not all at once
//! - **Better caching**: OS can cache frequently accessed pages
//! - **Automatic eviction**: OS evicts pages under memory pressure
//! - **Reduced recovery memory**: With 10 segments, peak memory drops from 640MB+ to O(working set)
//!
//! See issue #216 for details.
//!
//! # Panic Safety
//!
//! Recovery reads untrusted bytes. Decode them through the checked readers in
//! `bytes` (Issue #3963). Non-test builds deny `unwrap` and `expect` in this
//! module and its submodules.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use crate::core::error::{Error, Result, StorageError};

mod bytes;

use bytes::{
    peek_u32, read_f64, read_id_u64, read_len_prefixed, read_u8, read_u32, read_u64, rest, slice_at,
};

/// Read a WAL segment file's bytes for parsing.
///
/// Native builds memory-map the file (`memmap2`) for efficient reading without
/// loading it fully into memory. The `wasm32` profile lacks `memmap2`, so it
/// falls back to reading the whole segment into a `Vec<u8>`. Both return types
/// deref to `[u8]`, so call sites are identical.
#[cfg(not(target_arch = "wasm32"))]
fn read_segment_bytes(file: &File) -> Result<memmap2::Mmap> {
    // SAFETY: We only read from the memory map, never write. The file is opened
    // read-only. The mapping is valid for the caller's use and is automatically
    // unmapped when dropped. Callers verify the file size before mapping to
    // prevent out-of-bounds reads.
    unsafe { memmap2::Mmap::map(file) }.map_err(|e| {
        Error::from(StorageError::IoError(format!(
            "Failed to memory-map WAL segment: {e}"
        )))
    })
}

/// wasm fallback: read the entire segment into memory (no `memmap2`).
#[cfg(target_arch = "wasm32")]
fn read_segment_bytes(file: &File) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut buf = Vec::new();
    let mut f: &File = file;
    f.read_to_end(&mut buf).map_err(|e| {
        Error::from(StorageError::IoError(format!(
            "Failed to read WAL segment: {}",
            e
        )))
    })?;
    Ok(buf)
}
use crate::core::hlc::HybridTimestamp;
use crate::core::id::{EdgeId, NodeId, VersionId};
use crate::core::property::PropertyMap;
use crate::core::provenance::Provenance;

use super::serialization::{
    OP_ABORT_TX, OP_BEGIN_TX, OP_CHECKPOINT, OP_COMMIT_TX, OP_CREATE_EDGE, OP_CREATE_NODE,
    OP_DECLARE_UNIQUE_CONSTRAINT, OP_DELETE_EDGE, OP_DELETE_NODE, OP_DROP_UNIQUE_CONSTRAINT,
    OP_RETRACT_EDGE, OP_RETRACT_NODE, OP_UPDATE_EDGE, OP_UPDATE_NODE, VERSION_ID_ABSENT,
};
use super::{LSN, WalEntry, WalOperation};

/// Magic bytes identifying a AletheiaDB WAL segment file.
pub(crate) const WAL_MAGIC: [u8; 4] = *b"GWAL";

/// Current WAL format version (plaintext entries).
pub(crate) const WAL_VERSION: u8 = 1;

/// WAL format version for encrypted segments.
///
/// Version 2 segments use length-prefixed encrypted entries:
/// `[4-byte LE entry length][encrypted entry bytes]`
/// The header (magic + version) remains plaintext.
pub(crate) const WAL_VERSION_ENCRYPTED: u8 = 2;

/// WAL format version for plaintext segments whose `CreateNode`/`CreateEdge`/
/// `UpdateNode`/`UpdateEdge` payloads carry an optional [`Provenance`] bundle
/// after `valid_from` (Issue #3224).
///
/// Segments below this version simply lack the provenance bytes; parsing
/// falls back to `provenance: None` for them (see `read_provenance`).
pub(crate) const WAL_VERSION_PROVENANCE: u8 = 3;

/// WAL format version for encrypted segments whose decrypted payload uses
/// the provenance-carrying entry format (i.e. `WAL_VERSION_PROVENANCE`).
///
/// Mirrors the `WAL_VERSION` / `WAL_VERSION_ENCRYPTED` relationship: this is
/// `WAL_VERSION_ENCRYPTED`'s counterpart once provenance was added.
pub(crate) const WAL_VERSION_ENCRYPTED_PROVENANCE: u8 = 4;

/// WAL format version for plaintext segments whose provenance bundle also
/// carries the authenticated-principal field (Issue #3350).
///
/// Identical to [`WAL_VERSION_PROVENANCE`] except the serialized provenance
/// bundle has a fifth optional string (`principal`) after `correlation_id`.
/// Segments below this version simply lack the extra bytes; parsing falls
/// back to `principal: None` for them (see `read_provenance`).
pub(crate) const WAL_VERSION_PROVENANCE_PRINCIPAL: u8 = 5;

/// WAL format version for encrypted segments whose decrypted payload uses
/// the principal-carrying provenance format (i.e.
/// [`WAL_VERSION_PROVENANCE_PRINCIPAL`]).
pub(crate) const WAL_VERSION_ENCRYPTED_PROVENANCE_PRINCIPAL: u8 = 6;

/// WAL format version for plaintext segments that may contain transaction
/// framing markers (`BeginTx`/`CommitTx`, Issue #3413).
///
/// Identical entry payload layout to [`WAL_VERSION_PROVENANCE_PRINCIPAL`] for
/// every pre-existing op; it additionally permits the two framing op tags
/// (`OP_BEGIN_TX` / `OP_COMMIT_TX`). Bumping the header version (rather than
/// silently emitting the new tags into a v5 segment) makes an older reader
/// reject the file cleanly with "Unsupported WAL version" instead of
/// misparsing an unknown op tag, following the #3224 / #3421 precedent.
///
/// NOTE: sibling Issue #3406 will also extend the delete/retract payloads and
/// must coordinate the WAL version-byte bump with this one — if both land in
/// the same release train they should share a single combined version; if they
/// land separately the second takes 9/10. The `framed` predicate here and any
/// #3406 payload gate are independent booleans on the same version byte and
/// compose without conflict.
pub(crate) const WAL_VERSION_TX_FRAMING: u8 = 7;

/// WAL format version for encrypted segments whose decrypted payload uses the
/// transaction-framing entry format (i.e. [`WAL_VERSION_TX_FRAMING`]).
pub(crate) const WAL_VERSION_ENCRYPTED_TX_FRAMING: u8 = 8;

/// WAL format version for plaintext segments whose delete/retract payloads
/// carry the tombstone/retraction `version_id` (Issue #3406).
///
/// A strict superset of [`WAL_VERSION_TX_FRAMING`]: it keeps the tx-framing
/// markers and additionally appends an 8-byte `version_id` to the
/// `DeleteNode`/`DeleteEdge`/`RetractNode`/`RetractEdge` payloads, so crash
/// recovery reproduces the live tombstone version chain bit-for-bit instead of
/// synthesizing a (possibly colliding) id. The `framed` predicate
/// ([`is_framed_version`]) and this delete-version-id gate
/// ([`carries_delete_version_id`]) are independent booleans on the same version
/// byte and compose without conflict (per the #3413 reservation note above).
/// Bumping the header version makes an older reader reject the file cleanly
/// rather than mis-length the extended payload, following the #3224/#3413
/// precedent.
pub(crate) const WAL_VERSION_DELETE_VERSION_ID: u8 = 9;

/// WAL format version for encrypted segments whose decrypted payload uses the
/// delete-version-id entry format (i.e. [`WAL_VERSION_DELETE_VERSION_ID`]).
pub(crate) const WAL_VERSION_ENCRYPTED_DELETE_VERSION_ID: u8 = 10;

/// WAL format version for plaintext segments whose delete/retract payloads
/// additionally carry an optional [`Provenance`] bundle recording the acting
/// principal for the destructive op (Issue #3427).
///
/// A strict superset of [`WAL_VERSION_DELETE_VERSION_ID`]: it keeps the tx
/// framing markers and the tombstone/retraction `version_id`, and appends the
/// same `[presence][source][confidence][note][correlation_id][principal]`
/// provenance blob used by create/update after the `version_id` tail on the
/// `DeleteNode`/`DeleteEdge`/`RetractNode`/`RetractEdge` payloads. This lets
/// crash recovery reconstruct the tombstone/retraction version WITH its
/// acting-principal attribution instead of dropping it. The
/// [`carries_destructive_provenance`] gate is an independent monotonic `>=`
/// boolean on the same version byte, composing with the framing and
/// delete-version-id gates. Bumping the header version makes an older reader
/// reject the file cleanly rather than mis-length the extended payload,
/// following the #3224/#3406/#3413 precedent.
pub(crate) const WAL_VERSION_DESTRUCTIVE_PROVENANCE: u8 = 11;

/// WAL format version for encrypted segments whose decrypted payload uses the
/// destructive-op provenance entry format (i.e.
/// [`WAL_VERSION_DESTRUCTIVE_PROVENANCE`]).
pub(crate) const WAL_VERSION_ENCRYPTED_DESTRUCTIVE_PROVENANCE: u8 = 12;

/// WAL format version that serializes node/edge/constraint **label** strings as
/// length-prefixed UTF-8 (`[len: u32-LE][utf8 bytes]`) and re-interns them on
/// read, instead of persisting a raw [`InternedString`] id (Issue #3506).
///
/// A strict superset of [`WAL_VERSION_DESTRUCTIVE_PROVENANCE`]: it keeps every
/// prior field (tx framing, tombstone/retraction `version_id`, destructive-op
/// provenance) and only changes how the label field of `CreateNode`,
/// `CreateEdge`, `UpdateNode`, `UpdateEdge`, `DeclareUniqueConstraint`, and
/// `DropUniqueConstraint` is encoded. Prior versions wrote the label as a raw
/// 4-byte interner id and replayed it via [`InternedString::from_raw`] WITHOUT
/// re-interning the underlying string — correct only when the replaying
/// process reproduced the exact id→string layout of the writer. In a
/// non-identity interner layout (multiple `AletheiaDB` instances sharing the
/// process-global interner, repeated open/close, or the WAL-only replay path
/// that performs no interner restore) a raw-id label silently resolved to the
/// wrong string. v13+ segments carry the string itself, so labels are correct
/// under any interner layout, exactly as property keys/values already are.
///
/// The [`carries_string_labels`] gate is an independent monotonic `>=` boolean
/// on the same version byte, composing with the framing/delete-version-id/
/// destructive-provenance gates. ≤v12 segments keep the raw-id decode path
/// (best-effort, identity-layout only — we cannot retroactively recover a
/// string that was never written); v13+ segments are unconditionally correct.
/// Bumping the header version makes an older reader reject the file cleanly
/// rather than mis-length the variable-width label payload, following the
/// #3224/#3406/#3413/#3427 precedent.
pub(crate) const WAL_VERSION_STRING_LABELS: u8 = 13;

/// WAL format version for encrypted segments whose decrypted payload uses the
/// string-label entry format (i.e. [`WAL_VERSION_STRING_LABELS`], Issue #3506).
pub(crate) const WAL_VERSION_ENCRYPTED_STRING_LABELS: u8 = 14;

/// The last version of the contiguous `1..=14` range, which all have the 5-byte
/// header. The later versions are listed in [`is_supported_segment_version`].
const WAL_VERSION_MAX: u8 = WAL_VERSION_ENCRYPTED_STRING_LABELS;

/// WAL format version for encrypted segments that carry a 4-byte `key_version`
/// in an EXTENDED (9-byte) header, enabling dual-generation full-MEK key
/// rotation of the WAL layer (Issue #3617).
///
/// Header layout (little-endian):
/// ```text
///   [magic "GWAL":4][format version:1 = 16][key_version:u32 LE:4][frames…]
/// ```
/// (Legacy encrypted/plaintext segments keep the 5-byte header with no
/// `key_version`.) The decrypted entry payload uses the string-label layout
/// ([`WAL_VERSION_STRING_LABELS`], via [`payload_version`]); the `key_version`
/// selects which WAL DEK generation decrypts the frames, so a rotation can write
/// new appends under a new DEK while legacy segments still replay under the old
/// one. An older binary rejects this version cleanly ("Unsupported WAL version")
/// rather than misparsing the extended header.
///
/// # Version-byte parity invariant
///
/// Encrypted WAL versions are EVEN by contract (2,4,…,14) and plaintext ones
/// ODD (1,3,…,13,17); the encrypted-segment recovery tests assert every encrypted
/// segment's version byte is even. `WAL_VERSION_MAX + 1` (15) is ODD, so this
/// keyversioned *encrypted* container uses 16. Version 15 was never written to
/// disk, so it stays an unused gap: a v15 segment is rejected as unsupported.
pub(crate) const WAL_VERSION_ENCRYPTED_KEYVERSIONED: u8 = 16;

/// WAL format version for plaintext segments whose `CreateNode`/`CreateEdge`
/// payloads carry the `version_id` of the new entity (Issue #4143, ADR-0078).
///
/// A strict superset of [`WAL_VERSION_STRING_LABELS`]: it adds a fixed 8-byte
/// `version_id` after the entity id of the two create payloads. Replay then
/// gives a create the id that the live database gave it. The reader of an
/// older build rejects the segment ("Unsupported WAL version").
///
/// The value is 17 and not the unused 15, so that the error of a 0.3 or 0.4
/// build reads "17 (max supported: 16)".
pub(crate) const WAL_VERSION_CREATE_VERSION_ID: u8 = 17;

/// WAL format version for encrypted segments whose decrypted payload uses the
/// create-version-id entry format ([`WAL_VERSION_CREATE_VERSION_ID`]).
///
/// The header is the 9-byte header of [`WAL_VERSION_ENCRYPTED_KEYVERSIONED`].
/// Only the entry payload differs.
pub(crate) const WAL_VERSION_ENCRYPTED_CREATE_VERSION_ID: u8 = 18;

/// WAL format version for plaintext segments of a directory whose index files
/// a 0.6.0 build cannot read (ADR-0095).
///
/// The entries are the same as in [`WAL_VERSION_CREATE_VERSION_ID`]. 0.6.0 does
/// not refuse newer index files: it opens with what the log has, and its next
/// save removes the rest. It does refuse this version of the log.
pub(crate) const WAL_VERSION_NEW_INDEX_FILES: u8 = 19;

/// The encrypted form of [`WAL_VERSION_NEW_INDEX_FILES`], with the header and
/// the entries of [`WAL_VERSION_ENCRYPTED_CREATE_VERSION_ID`].
pub(crate) const WAL_VERSION_ENCRYPTED_NEW_INDEX_FILES: u8 = 20;

/// The newest WAL version, of both header families. The "max supported"
/// diagnostic names it. [`is_supported_segment_version`] decides.
const WAL_VERSION_NEWEST: u8 = WAL_VERSION_ENCRYPTED_NEW_INDEX_FILES;

/// Number of extra header bytes a keyversioned segment ([`is_keyversioned`])
/// carries beyond the 5-byte legacy header: the 4-byte `key_version` (u32 LE).
pub(crate) const WAL_KEYVERSION_FIELD_SIZE: usize = 4;

/// Returns `true` if `ver` is a WAL segment format version this build can
/// decode.
///
/// Supported versions are the contiguous fixed-header families
/// `1..=WAL_VERSION_MAX` (14), the keyversioned container
/// [`WAL_VERSION_ENCRYPTED_KEYVERSIONED`] (16), the create-version-id pair (17 and
/// 18, Issue #4143), and the new-index-files pair (19 and 20). Renumbering the keyversioned
/// container from 15 to 16 — to preserve the encrypted-versions-are-EVEN parity
/// invariant (Issue #3617) — leaves **15 an unused reserved gap** with no
/// defined on-disk format; a v15 segment is therefore rejected as unsupported,
/// exactly like any version above the max. (No writer ever emits v15, so this
/// only guards against corruption or a forward-incompatible file.)
#[inline]
fn is_supported_segment_version(ver: u8) -> bool {
    ver <= WAL_VERSION_MAX
        || matches!(
            ver,
            WAL_VERSION_ENCRYPTED_KEYVERSIONED
                | WAL_VERSION_CREATE_VERSION_ID
                | WAL_VERSION_ENCRYPTED_CREATE_VERSION_ID
                | WAL_VERSION_NEW_INDEX_FILES
                | WAL_VERSION_ENCRYPTED_NEW_INDEX_FILES
        )
}

/// Returns `true` if a segment of `version` has the 9-byte header that names
/// its WAL key generation (Issue #3617).
#[inline]
pub(crate) const fn is_keyversioned(version: u8) -> bool {
    matches!(
        version,
        WAL_VERSION_ENCRYPTED_KEYVERSIONED
            | WAL_VERSION_ENCRYPTED_CREATE_VERSION_ID
            | WAL_VERSION_ENCRYPTED_NEW_INDEX_FILES
    )
}

/// Returns `true` if `version` denotes an encrypted segment (the original
/// encrypted format or one of its provenance/framing-carrying successors).
#[inline]
fn is_encrypted_version(version: u8) -> bool {
    version == WAL_VERSION_ENCRYPTED
        || version == WAL_VERSION_ENCRYPTED_PROVENANCE
        || version == WAL_VERSION_ENCRYPTED_PROVENANCE_PRINCIPAL
        || version == WAL_VERSION_ENCRYPTED_TX_FRAMING
        || version == WAL_VERSION_ENCRYPTED_DELETE_VERSION_ID
        || version == WAL_VERSION_ENCRYPTED_DESTRUCTIVE_PROVENANCE
        || version == WAL_VERSION_ENCRYPTED_STRING_LABELS
        || is_keyversioned(version)
}

/// Returns `true` if `version` (a plaintext/payload version) supports the
/// [`WalOperation::BeginTx`]/[`WalOperation::CommitTx`] transaction-framing
/// markers (Issue #3413). Drives the additive `WalEntry::framed` flag.
#[inline]
fn is_framed_version(version: u8) -> bool {
    version >= WAL_VERSION_TX_FRAMING
}

/// Returns `true` if `version` (a plaintext/payload version) carries the
/// tombstone/retraction `version_id` in delete/retract payloads (Issue #3406).
///
/// Independent of [`is_framed_version`]: both are monotonic `>=` predicates on
/// the same version byte, so v9/v10 segments are simultaneously framed AND
/// delete-version-id-carrying.
#[inline]
fn carries_delete_version_id(version: u8) -> bool {
    version >= WAL_VERSION_DELETE_VERSION_ID
}

/// Returns `true` if `version` (a plaintext/payload version) carries the
/// `version_id` in create payloads (Issue #4143).
#[inline]
fn carries_create_version_id(version: u8) -> bool {
    version >= WAL_VERSION_CREATE_VERSION_ID
}

/// Returns `true` if `version` (a plaintext/payload version) carries the
/// optional [`Provenance`] blob trailing the delete/retract payloads (Issue
/// #3427).
///
/// Independent of [`is_framed_version`] / [`carries_delete_version_id`]: all
/// three are monotonic `>=` predicates on the same version byte, so v11/v12
/// segments are simultaneously framed, delete-version-id-carrying, AND
/// destructive-provenance-carrying.
#[inline]
fn carries_destructive_provenance(version: u8) -> bool {
    version >= WAL_VERSION_DESTRUCTIVE_PROVENANCE
}

/// Returns `true` if `version` (a plaintext/payload version) serializes labels
/// as length-prefixed UTF-8 and re-interns them on read (Issue #3506).
///
/// Independent of the framing/delete-version-id/destructive-provenance gates:
/// all are monotonic `>=` predicates on the same version byte, so v13/v14
/// segments carry every prior field AND string labels.
///
/// Exposed `pub(crate)` (Issue #3746) so the recovery/open path can refuse a
/// pre-v13 WAL tail (`!carries_string_labels`) whose raw-id labels would resolve
/// to the wrong strings under a rebuilt interner.
#[inline]
pub(crate) fn carries_string_labels(version: u8) -> bool {
    version >= WAL_VERSION_STRING_LABELS
}

/// Map a segment/container format version to the logical *payload* version
/// used to gate field parsing (e.g. `version >= WAL_VERSION_PROVENANCE`).
///
/// Encrypted versions describe the on-disk *container* (length-prefixed +
/// encrypted), not the entry payload layout once decrypted; this maps them
/// back to the plaintext version whose entry layout they share.
#[inline]
fn payload_version(version: u8) -> u8 {
    match version {
        WAL_VERSION_ENCRYPTED => WAL_VERSION,
        WAL_VERSION_ENCRYPTED_PROVENANCE => WAL_VERSION_PROVENANCE,
        WAL_VERSION_ENCRYPTED_PROVENANCE_PRINCIPAL => WAL_VERSION_PROVENANCE_PRINCIPAL,
        WAL_VERSION_ENCRYPTED_TX_FRAMING => WAL_VERSION_TX_FRAMING,
        WAL_VERSION_ENCRYPTED_DELETE_VERSION_ID => WAL_VERSION_DELETE_VERSION_ID,
        WAL_VERSION_ENCRYPTED_DESTRUCTIVE_PROVENANCE => WAL_VERSION_DESTRUCTIVE_PROVENANCE,
        WAL_VERSION_ENCRYPTED_STRING_LABELS => WAL_VERSION_STRING_LABELS,
        // The keyversioned container (Issue #3617) only prefixes a key_version
        // to the header; its decrypted entry payload uses the same layout as
        // WAL_VERSION_ENCRYPTED_STRING_LABELS.
        WAL_VERSION_ENCRYPTED_KEYVERSIONED => WAL_VERSION_STRING_LABELS,
        WAL_VERSION_ENCRYPTED_CREATE_VERSION_ID => WAL_VERSION_CREATE_VERSION_ID,
        WAL_VERSION_ENCRYPTED_NEW_INDEX_FILES => WAL_VERSION_NEW_INDEX_FILES,
        v => v,
    }
}

/// The keyversioned header length (Issue #3617): the
/// 5-byte legacy header plus the 4-byte `key_version`.
pub(crate) const WAL_KEYVERSIONED_HEADER_SIZE: usize = WAL_HEADER_SIZE + WAL_KEYVERSION_FIELD_SIZE;

/// Decode the segment header layout for a known-supported `version`.
///
/// Returns `(header_len, key_version)` — the number of leading header bytes
/// before the first entry frame, and the stamped `key_version` for a
/// keyversioned (v16 or v18) segment (`None` for every legacy
/// 5-byte header). `buffer` must already have passed the magic + version-bound
/// checks. Errors only when a keyversioned header is truncated before its 4-byte
/// `key_version`.
fn decode_header_layout(version: u8, buffer: &[u8]) -> Result<(usize, Option<u32>)> {
    if is_keyversioned(version) {
        let kv = peek_u32(buffer, WAL_HEADER_SIZE).ok_or_else(|| {
            StorageError::CorruptedData(
                "Keyversioned WAL segment header truncated before key_version".to_string(),
            )
        })?;
        Ok((WAL_KEYVERSIONED_HEADER_SIZE, Some(kv)))
    } else {
        Ok((WAL_HEADER_SIZE, None))
    }
}

/// How a caller supplies WAL DEK ciphers to the segment reader (Issue #3617).
///
/// Recovery must decrypt each segment under the WAL DEK generation named by its
/// header `key_version`; during a full-MEK rotation two generations are live at
/// once. This resolver lets the reader select the right cipher per segment while
/// keeping the legacy single-cipher entry points (`Option<&Arc<dyn Cipher>>`)
/// working unchanged.
pub enum WalCipherSource<'a> {
    /// Plaintext WAL — no cipher.
    None,
    /// A single cipher used for every segment regardless of `key_version`
    /// (the never-rotated / legacy single-generation callers).
    Single(&'a Arc<dyn crate::encryption::cipher::Cipher>),
    /// A multi-generation keyring: legacy segments resolve to the pre-rotation
    /// (oldest) generation, keyversioned segments to the named generation.
    Keyring(&'a crate::encryption::wal_encryption::WalKeyring),
}

impl WalCipherSource<'_> {
    /// Whether any cipher material is present (an encrypted segment cannot be
    /// read when this is `false`).
    fn is_present(&self) -> bool {
        !matches!(self, WalCipherSource::None)
    }

    /// Resolve the decryption cipher for a segment, given the `key_version` read
    /// from its header (`None` for a legacy segment carrying no key-version).
    fn resolve(
        &self,
        key_version: Option<u32>,
    ) -> Option<Arc<dyn crate::encryption::cipher::Cipher>> {
        match self {
            WalCipherSource::None => None,
            WalCipherSource::Single(c) => Some((*c).clone()),
            WalCipherSource::Keyring(k) => k.cipher_for_segment(key_version),
        }
    }
}

impl<'a> From<Option<&'a Arc<dyn crate::encryption::cipher::Cipher>>> for WalCipherSource<'a> {
    fn from(cipher: Option<&'a Arc<dyn crate::encryption::cipher::Cipher>>) -> Self {
        match cipher {
            Some(c) => WalCipherSource::Single(c),
            None => WalCipherSource::None,
        }
    }
}

/// The newest *plaintext* WAL entry payload version: the shape that
/// `serialization::serialize_operation_into` writes and that
/// `flush_coordinator` stamps on new plaintext segments.
///
/// Derived from [`WAL_VERSION_NEWEST`] via [`payload_version`], so it cannot lag
/// a format bump. Round-trip harnesses that serialize a fresh entry and re-parse
/// it (e.g. the `wal_entry_parsing` fuzz target via
/// `crate::fuzzing::wal::parse_current_entry`) MUST parse at this version:
/// a stale version skips bytes that the serializer wrote, misaligns the buffer,
/// and fails the entry checksum.
///
/// History of the newest plaintext version: #3224→3, #3421→5, #3413→7,
/// #3406→9, #3427→11, #3506→13, #4143→17, ADR-0095→19. Bump on every WAL plaintext format
/// increase.
#[inline]
// Only referenced by the fuzz-only `crate::fuzzing` module, so it is compiled
// only under `any(fuzzing, feature = "fuzzing")`; on non-fuzzing builds it is
// omitted entirely (no dead-code hit) while fuzz targets still get it.
#[cfg(any(fuzzing, feature = "fuzzing"))]
pub(crate) fn newest_plaintext_wal_version() -> u8 {
    payload_version(WAL_VERSION_NEWEST)
}

/// Size of the WAL segment header (magic + version).
pub(crate) const WAL_HEADER_SIZE: usize = 5;

/// Read all WAL entries from a directory, starting from the specified LSN.
///
/// This function scans the directory for segment files (*.log), reads them in order,
/// and returns all entries with LSN >= start_lsn.
///
/// # Arguments
///
/// * `wal_dir` - Path to the WAL directory containing segment files
/// * `start_lsn` - Only entries with LSN >= this value are returned
///
/// # Returns
///
/// A vector of WAL entries sorted by LSN.
///
/// # Examples
///
/// ```
/// use aletheiadb::storage::wal::LSN;
/// use aletheiadb::storage::wal::segment_reader::read_entries_from_dir;
/// use std::fs::File;
/// use std::io::Write;
/// use tempfile::tempdir;
///
/// let dir = tempdir().unwrap();
/// let wal_dir = dir.path();
///
/// // Create a dummy segment file
/// let segment_path = wal_dir.join("0.log");
/// let mut file = File::create(&segment_path).unwrap();
///
/// // Write WAL header: Magic bytes *b"GWAL" and version 1
/// file.write_all(b"GWAL").unwrap();
/// file.write_all(&[1]).unwrap();
/// file.sync_all().unwrap();
///
/// // Read entries (returns an empty vector since we wrote no entries)
/// let entries = read_entries_from_dir(wal_dir, LSN(1)).unwrap();
/// assert!(entries.is_empty());
/// ```
pub fn read_entries_from_dir(wal_dir: &Path, start_lsn: LSN) -> Result<Vec<WalEntry>> {
    read_entries_from_dir_with_cipher(wal_dir, start_lsn, None)
}

/// Read all WAL entries from a directory with optional decryption.
///
/// This function scans the directory for segment files (*.log), reads them in order,
/// and returns all entries with LSN >= start_lsn. If a cipher is provided, version 2
/// (encrypted) segments are decrypted transparently. Version 1 (plaintext) segments
/// are always read without decryption regardless of the cipher parameter.
///
/// # Arguments
///
/// * `wal_dir` - Path to the WAL directory containing segment files
/// * `start_lsn` - Only entries with LSN >= this value are returned
/// * `cipher` - Optional cipher for decrypting version 2 segments
///
/// # Returns
///
/// A vector of WAL entries sorted by LSN.
pub fn read_entries_from_dir_with_cipher(
    wal_dir: &Path,
    start_lsn: LSN,
    cipher: Option<&Arc<dyn crate::encryption::cipher::Cipher>>,
) -> Result<Vec<WalEntry>> {
    // Default recovery policy: tolerate a crash-torn trailing entry in the
    // FINAL segment (Issue #3433). Operators who prefer fail-stop recovery opt
    // out via the `tolerate_torn_tail = false` recovery config flag, which
    // reaches this reader through `read_entries_from_dir_with_options`.
    read_entries_from_dir_with_options(wal_dir, start_lsn, cipher, true)
}

/// Read all WAL entries from a directory with optional decryption and an
/// explicit crash-torn-tail recovery policy (Issue #3433).
///
/// When `tolerate_torn_tail` is `true` (the default), an undecodable trailing
/// entry in the **final** segment — the shape a crash during append leaves: a
/// zeroed/garbage op-type byte, a mid-field truncation, or a checksum mismatch
/// on a half-written payload — is treated as end-of-log: everything decoded
/// before it is applied, a WARNING is logged (segment path + byte offset +
/// underlying error), and the read stops. This generalizes #3413's
/// truncation-only tolerance to every crash-torn shape.
///
/// The tolerance is strictly **tail-scoped**:
/// * corruption in a NON-final segment (a newer segment exists past it) always
///   hard-errors — that is real damage, not a torn append;
/// * for encrypted (length-prefixed) segments, an undecodable frame that is
///   FOLLOWED BY a valid frame in the final segment also hard-errors (it is
///   resyncable mid-log corruption). Plaintext entries carry no per-entry
///   length prefix, so once an entry is undecodable a following entry cannot be
///   found — for plaintext, an undecodable entry in the final segment is
///   therefore unavoidably treated as the tail (documented asymmetry).
///
/// When `tolerate_torn_tail` is `false`, ANY parse failure hard-errors, exactly
/// as a strict per-segment [`read_segment`] does — fail-stop recovery.
pub fn read_entries_from_dir_with_options(
    wal_dir: &Path,
    start_lsn: LSN,
    cipher: Option<&Arc<dyn crate::encryption::cipher::Cipher>>,
    tolerate_torn_tail: bool,
) -> Result<Vec<WalEntry>> {
    read_entries_from_dir_with_source(wal_dir, start_lsn, &cipher.into(), tolerate_torn_tail)
}

/// Same as [`read_entries_from_dir_with_options`], but also reports whether ANY
/// segment read used the **pre-v13 raw-label encoding** (Issue #3506).
///
/// The boolean is the logical OR of every read segment's
/// [`read_segment_with_cipher_tolerant_flagged`] flag: `true` iff at least one
/// segment stored raw file-space label / property-key ids (`from_raw`, not
/// re-interned). When it is `false`, every entry returned holds live global
/// interner ids (v13+ inline strings, re-interned on read), so an id-range check
/// against a foreign backup's file-space interner count is meaningless and must
/// be skipped. Callers that need this distinction (the PITR vocabulary-drift
/// guard) use it to stay fail-closed for legacy raw archives while no longer
/// false-rejecting recoverable v13 restores.
pub fn read_entries_from_dir_with_options_reporting_raw_labels(
    wal_dir: &Path,
    start_lsn: LSN,
    cipher: Option<&Arc<dyn crate::encryption::cipher::Cipher>>,
    tolerate_torn_tail: bool,
) -> Result<(Vec<WalEntry>, bool)> {
    read_entries_from_dir_with_source_flagged(
        wal_dir,
        start_lsn,
        &cipher.into(),
        tolerate_torn_tail,
    )
}

/// Read all WAL entries from a directory using a multi-generation
/// [`WalKeyring`](crate::encryption::wal_encryption::WalKeyring) (Issue #3617).
///
/// The dual-generation recovery entry point: a directory holding both old-DEK
/// (legacy or keyversioned) segments and new-DEK keyversioned segments — the
/// mixed state an in-flight full-MEK WAL rotation leaves — decrypts every
/// segment under the WAL DEK generation its header names. `None` reads a
/// plaintext WAL exactly like the single-cipher path with `None`.
pub fn read_entries_from_dir_with_keyring(
    wal_dir: &Path,
    start_lsn: LSN,
    keyring: Option<&crate::encryption::wal_encryption::WalKeyring>,
    tolerate_torn_tail: bool,
) -> Result<Vec<WalEntry>> {
    let source = match keyring {
        Some(k) => WalCipherSource::Keyring(k),
        None => WalCipherSource::None,
    };
    read_entries_from_dir_with_source(wal_dir, start_lsn, &source, tolerate_torn_tail)
}

/// Like [`read_entries_from_dir_with_keyring`] from the first LSN, but returns
/// only the entries that `keep` accepts.
///
/// `keep` sees each entry one time, in file order. The entries that it refuses
/// are released segment by segment, so the read holds one decoded segment and
/// the kept entries, not the whole log. `on_segment` gets the id and all the
/// entries of each segment, before `keep` sees them.
pub(crate) fn read_kept_entries_from_dir(
    wal_dir: &Path,
    keyring: Option<&crate::encryption::wal_encryption::WalKeyring>,
    tolerate_torn_tail: bool,
    keep: impl FnMut(&WalEntry) -> bool,
    on_segment: impl FnMut(u64, &[WalEntry]) -> Result<()>,
) -> Result<Vec<WalEntry>> {
    let source = match keyring {
        Some(k) => WalCipherSource::Keyring(k),
        None => WalCipherSource::None,
    };
    read_entries_from_dir_filtered(
        wal_dir,
        LSN::initial(),
        &source,
        tolerate_torn_tail,
        keep,
        on_segment,
    )
    .map(|(entries, _raw_labels)| entries)
}

fn read_entries_from_dir_with_source(
    wal_dir: &Path,
    start_lsn: LSN,
    source: &WalCipherSource<'_>,
    tolerate_torn_tail: bool,
) -> Result<Vec<WalEntry>> {
    read_entries_from_dir_with_source_flagged(wal_dir, start_lsn, source, tolerate_torn_tail)
        .map(|(entries, _raw_labels)| entries)
}

/// Directory read that additionally reports whether ANY read segment used the
/// pre-v13 raw-label encoding (see
/// [`read_entries_from_dir_with_options_reporting_raw_labels`]).
fn read_entries_from_dir_with_source_flagged(
    wal_dir: &Path,
    start_lsn: LSN,
    source: &WalCipherSource<'_>,
    tolerate_torn_tail: bool,
) -> Result<(Vec<WalEntry>, bool)> {
    read_entries_from_dir_filtered(
        wal_dir,
        start_lsn,
        source,
        tolerate_torn_tail,
        |_| true,
        |_, _| Ok(()),
    )
}

/// The directory read behind every variant above. Returns the entries that
/// `keep` accepts, sorted by LSN, and the raw-label flag of the segments read.
fn read_entries_from_dir_filtered(
    wal_dir: &Path,
    start_lsn: LSN,
    source: &WalCipherSource<'_>,
    tolerate_torn_tail: bool,
    mut keep: impl FnMut(&WalEntry) -> bool,
    mut on_segment: impl FnMut(u64, &[WalEntry]) -> Result<()>,
) -> Result<(Vec<WalEntry>, bool)> {
    let mut entries = Vec::new();
    let mut any_raw_labels = false;

    // Only the FINAL segment is allowed to tolerate a torn trailing entry, and
    // only when the caller's recovery policy leaves tolerance on.
    let segment_paths = sorted_segment_paths(wal_dir);
    let last_idx = segment_paths.len().saturating_sub(1);
    for (i, (id, path)) in segment_paths.iter().enumerate() {
        let segment_tolerates = tolerate_torn_tail && i == last_idx;
        let (segment_entries, segment_raw_labels) =
            read_segment_with_cipher_tolerant_flagged(path, start_lsn, source, segment_tolerates)?;
        any_raw_labels |= segment_raw_labels;
        on_segment(*id, &segment_entries)?;
        entries.extend(segment_entries.into_iter().filter(&mut keep));
    }

    // Sort entries by LSN to ensure correct ordering across segments.
    // In a striped WAL architecture, entries can be flushed to different segments
    // in an order that differs from their LSN assignment order.
    entries.sort_by_key(|entry| entry.lsn);

    Ok((entries, any_raw_labels))
}

/// Enumerate `*.log` WAL segment files in `wal_dir`, sorted by segment ID.
///
/// Shared between the recovery read path ([`read_entries_from_dir_with_cipher`])
/// and the LSN seeding scan ([`max_lsn_in_dir`]). An unreadable directory
/// yields an empty list, matching the historical behavior of the read path.
pub(super) fn sorted_segment_paths(wal_dir: &Path) -> Vec<(u64, std::path::PathBuf)> {
    // ⚡ Bolt Optimization: Pre-allocate space for WAL segment paths to prevent
    // small heap reallocations when reading directories.
    let mut segments = Vec::with_capacity(16);
    if let Ok(dir_entries) = std::fs::read_dir(wal_dir) {
        for entry in dir_entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && name.ends_with(".log")
                && let Some(seg_id) = name
                    .strip_suffix(".log")
                    .and_then(|s| s.parse::<u64>().ok())
            {
                segments.push((seg_id, entry.path()));
            }
        }
    }
    segments.sort_by_key(|(id, _)| *id);
    segments
}

/// Log a warning from the LSN seeding scan under both logging configurations,
/// matching this module's existing logging style.
fn log_scan_warning(message: &str) {
    #[cfg(feature = "observability")]
    tracing::warn!("{}", message);
    #[cfg(not(feature = "observability"))]
    eprintln!("WARNING: {}", message);
}

/// Scan a WAL directory for the maximum LSN present in any segment file.
///
/// Standalone, additive helper for Issue #3420: on startup the LSN allocator
/// must be seeded past every LSN already durable on disk, otherwise a
/// restarted process re-allocates LSNs that already exist in older segments
/// (breaking LSN total ordering) and new writes land *below* the manifest
/// LSN, causing the next startup's differential replay to skip them.
///
/// # Torn-tail tolerance
///
/// This scan runs inside database **constructors**, so unlike the recovery
/// read path it must tolerate the data shapes a crash (or another process
/// sharing the WAL directory) can leave behind: a truncated final entry, a
/// zeroed preallocated tail, or a torn entry whose header decoded but whose
/// payload is garbage (e.g. an unknown operation type byte). On encountering
/// an undecodable entry, the scan stops reading **that segment**, keeps the
/// maximum LSN decoded from its prefix, logs a warning, and continues with
/// the remaining segments. A segment that is unreadable from byte 0 (missing
/// `GWAL` magic, unsupported version, oversized, or encrypted without a
/// cipher) is skipped entirely with a warning. Only filesystem-level I/O
/// errors (open/metadata/mmap failures) propagate, exactly as they do from
/// [`read_segment_with_cipher`].
///
/// **Consistency with replay:** the recovery replay reader
/// (`parse_plaintext_entries`) stops at a truncated or zeroed tail and
/// hard-errors on any other undecodable entry — either way, replay never
/// applies anything at or beyond the first undecodable entry of a segment.
/// Seeding the allocator from each segment's decodable prefix (plus the
/// index-manifest floor applied by the caller) therefore cannot under-seed
/// relative to what replay actually applies; tolerating the tail here only
/// removes constructor failures on data replay would never have applied.
/// Replay's own error behavior is deliberately unchanged.
///
/// # Returns
///
/// `Ok(None)` when the directory contains no segments or no decodable
/// entries; otherwise the maximum LSN across all decodable entries.
pub fn max_lsn_in_dir(
    wal_dir: &Path,
    cipher: Option<&Arc<dyn crate::encryption::cipher::Cipher>>,
) -> Result<Option<LSN>> {
    let mut max: Option<LSN> = None;
    for (_, path) in sorted_segment_paths(wal_dir) {
        max = max.max(max_lsn_in_segment(&path, cipher)?);
    }
    Ok(max)
}

/// Scan a WAL directory for the maximum stamped `key_version` across all
/// segments (Issue #488 version-provisioning).
///
/// Reads only segment *headers* — never decrypts a body — so it needs no
/// cipher and is safe to call before the keyring exists. Returns `None` when no
/// segment carries a stamped key version: an unencrypted WAL, an empty
/// directory, or only legacy/pre-rotation segments that predate the
/// keyversioned container. The durable `open()` path
/// folds this into the provisioned keyring version alongside the index-file
/// header version. Per-segment I/O errors are swallowed (best-effort, like
/// [`max_lsn_in_dir`]); a segment whose header does not carry a key version
/// simply does not contribute.
#[must_use]
pub fn max_key_version_in_dir(wal_dir: &Path) -> Option<u32> {
    let mut max: Option<u32> = None;
    for (_, path) in sorted_segment_paths(wal_dir) {
        if let Some(kv) = segment_key_version(&path) {
            max = Some(max.map_or(kv, |m| m.max(kv)));
        }
    }
    max
}

/// Read only a WAL segment header and return its stamped `key_version`, or
/// `None` for a legacy/plaintext/short/undecodable header. Never reads or
/// decrypts the segment body.
fn segment_key_version(path: &Path) -> Option<u32> {
    use std::io::Read;
    let mut file = File::open(path).ok()?;
    let mut header = [0u8; WAL_KEYVERSIONED_HEADER_SIZE];
    let mut filled = 0usize;
    while filled < header.len() {
        match file.read(&mut header[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    let buffer = &header[..filled];
    if buffer.len() < WAL_HEADER_SIZE || buffer[0..4] != WAL_MAGIC {
        return None;
    }
    let version = buffer[4];
    match decode_header_layout(version, buffer) {
        Ok((_, key_version)) => key_version,
        Err(_) => None,
    }
}

/// The first complete frame of each encrypted segment in `wal_dir`, oldest
/// segment first. The frames are still encrypted. A segment that is plaintext,
/// has no complete frame, or cannot be read gives nothing.
///
/// This reads one frame per segment, when the iterator gets to it.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn first_encrypted_frames(wal_dir: &Path) -> impl Iterator<Item = Vec<u8>> {
    sorted_segment_paths(wal_dir)
        .into_iter()
        .filter_map(|(_, path)| {
            let file = File::open(path).ok()?;
            // An empty file cannot be mapped on every platform.
            if file.metadata().ok()?.len() == 0 {
                return None;
            }
            let bytes = read_segment_bytes(&file).ok()?;
            let buffer = &bytes[..];
            if buffer.len() < WAL_HEADER_SIZE || buffer[0..4] != WAL_MAGIC {
                return None;
            }
            let version = buffer[4];
            if !is_supported_segment_version(version) || !is_encrypted_version(version) {
                return None;
            }
            let (offset, _) = decode_header_layout(version, buffer).ok()?;
            complete_frame_at(buffer, offset).map(<[u8]>::to_vec)
        })
}

/// The length-prefixed encrypted frame at `offset`, if the buffer holds all of
/// it. `None` at a zero length, which marks the end of the data.
fn complete_frame_at(buffer: &[u8], offset: usize) -> Option<&[u8]> {
    let len = peek_u32(buffer, offset)? as usize;
    if len == 0 {
        return None;
    }
    slice_at(buffer, offset.checked_add(4)?, len)
}

/// Best-effort maximum-LSN scan of a single segment (see [`max_lsn_in_dir`]).
///
/// Never fails on undecodable entry data — returns the maximum LSN of the
/// segment's decodable prefix instead. Only filesystem-level I/O errors
/// propagate.
fn max_lsn_in_segment(
    path: &Path,
    cipher: Option<&Arc<dyn crate::encryption::cipher::Cipher>>,
) -> Result<Option<LSN>> {
    // Filesystem-level failures propagate exactly like read_segment_with_cipher.
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(
                StorageError::IoError(format!("Failed to open WAL segment {path:?}: {e}")).into(),
            );
        }
    };

    let metadata = file
        .metadata()
        .map_err(|e| StorageError::IoError(format!("Failed to get file metadata: {e}")))?;

    // A zero-byte file can occur if a crash happens immediately after segment
    // creation; it trivially contributes no LSNs.
    if metadata.len() == 0 {
        return Ok(None);
    }

    // Read the segment bytes (mmap on native, in-memory read on wasm).
    let mmap = read_segment_bytes(&file)?;
    let buffer = &mmap[..];

    // Header validation: a segment that is undecodable from byte 0 (garbage
    // or partially written header, unsupported version) contributes no
    // decodable LSNs. Replay would apply nothing from it either, so skipping
    // it with a warning cannot under-seed relative to what replay applies —
    // and it keeps the constructor usable when e.g. another process is
    // mid-way through creating a segment in a shared WAL directory.
    let (version, offset, key_version) = if buffer.len() >= WAL_HEADER_SIZE
        && buffer[0..4] == WAL_MAGIC
    {
        let ver = buffer[4];
        if !is_supported_segment_version(ver) {
            log_scan_warning(&format!(
                "Skipping WAL segment {path:?} with unsupported version {ver} (max {WAL_VERSION_NEWEST}) during LSN seeding scan"
            ));
            return Ok(None);
        }
        match decode_header_layout(ver, buffer) {
            Ok((off, kv)) => (ver, off, kv),
            Err(_) => {
                // A keyversioned header truncated before its key_version is a
                // torn brand-new segment; it contributes no decodable LSNs.
                log_scan_warning(&format!(
                    "Skipping WAL segment {path:?} with a truncated keyversioned header during LSN seeding scan"
                ));
                return Ok(None);
            }
        }
    } else {
        log_scan_warning(&format!(
            "Skipping WAL segment {path:?} without a valid GWAL header during LSN seeding scan"
        ));
        return Ok(None);
    };

    if is_encrypted_version(version) {
        // The seeding scan uses the single configured cipher for every segment
        // (Single/None semantics). A missing/mismatched generation just skips
        // the segment — the index-manifest LSN floor is the second seed and any
        // old-generation tail is truncated once the rotation completes.
        let source: WalCipherSource<'_> = cipher.into();
        let Some(cipher) = source.resolve(key_version) else {
            log_scan_warning(&format!(
                "Skipping encrypted WAL segment {path:?} (version {version}) during LSN seeding scan: no cipher configured"
            ));
            return Ok(None);
        };
        Ok(scan_encrypted_max_lsn(
            buffer, offset, &cipher, path, version,
        ))
    } else {
        Ok(scan_plaintext_max_lsn(buffer, offset, version, path))
    }
}

/// Walk plaintext entry frames, returning the maximum LSN of the decodable
/// prefix. Mirrors `parse_plaintext_entries`' benign-stop cases (truncated
/// tail, zeroed preallocated tail) and additionally *stops* — with a warning
/// instead of an error — at any other undecodable entry (torn tail).
fn scan_plaintext_max_lsn(
    buffer: &[u8],
    mut offset: usize,
    version: u8,
    path: &Path,
) -> Option<LSN> {
    let mut max: Option<LSN> = None;
    while offset < buffer.len() {
        match parse_entry_at(buffer, offset, version) {
            Ok((entry, bytes_consumed)) => {
                max = max.max(Some(entry.lsn));
                offset += bytes_consumed;
            }
            Err(e) => {
                // Same benign-stop cases as parse_plaintext_entries: a partial
                // entry at EOF or a zeroed preallocated tail.
                if offset + 24 > buffer.len() || buffer[offset..offset + 24].iter().all(|&b| b == 0)
                {
                    break;
                }
                // Torn entry (e.g. valid header, garbage payload): stop this
                // segment, keeping the decodable prefix's max. See the
                // consistency argument on max_lsn_in_dir.
                log_scan_warning(&format!(
                    "Undecodable WAL entry in segment {path:?} at offset {offset} during LSN seeding scan ({e}); \
                     seeding from this segment's decodable prefix"
                ));
                break;
            }
        }
    }
    max
}

/// Walk encrypted (length-prefixed) entry frames, returning the maximum LSN
/// of the decodable prefix. Mirrors `parse_encrypted_entries`' benign-stop
/// cases (partial length prefix, zero length, truncated frame) and stops —
/// with a warning instead of an error — at a frame that fails to decrypt or
/// parse (torn tail).
fn scan_encrypted_max_lsn(
    buffer: &[u8],
    mut offset: usize,
    cipher: &Arc<dyn crate::encryption::cipher::Cipher>,
    path: &Path,
    container_version: u8,
) -> Option<LSN> {
    let entry_version = payload_version(container_version);
    let mut max: Option<LSN> = None;
    while offset < buffer.len() {
        // Partial length prefix at EOF, zero-length end marker, or truncated
        // frame: same benign stops as parse_encrypted_entries.
        let Some(entry_len) = peek_u32(buffer, offset) else {
            break;
        };
        let entry_len = entry_len as usize;
        if entry_len == 0 {
            break;
        }
        offset += 4;
        let Some(encrypted_entry) = slice_at(buffer, offset, entry_len) else {
            break;
        };
        offset += entry_len;

        let decrypted = match crate::encryption::wal_encryption::decrypt_wal_payload(
            encrypted_entry,
            cipher,
        ) {
            Ok(d) => d,
            Err(e) => {
                log_scan_warning(&format!(
                    "Undecryptable WAL entry in segment {path:?} during LSN seeding scan ({e}); \
                         seeding from this segment's decodable prefix"
                ));
                break;
            }
        };

        match parse_entry_at(&decrypted, 0, entry_version) {
            Ok((entry, _bytes_consumed)) => max = max.max(Some(entry.lsn)),
            Err(e) => {
                log_scan_warning(&format!(
                    "Undecodable decrypted WAL entry in segment {path:?} during LSN seeding scan ({e}); \
                     seeding from this segment's decodable prefix"
                ));
                break;
            }
        }
    }
    max
}

/// Read WAL entries from a single segment file.
///
/// This function uses memory-mapped I/O for efficient reading without loading
/// the entire file into memory. The OS handles paging automatically, which is
/// especially important for large segment files (default 64MB).
///
/// # Arguments
///
/// * `path` - Path to the segment file
/// * `start_lsn` - Only entries with LSN >= this value are returned
///
/// # Returns
///
/// A vector of WAL entries from this segment.
///
/// # Memory Efficiency
///
/// Uses `memmap2` for memory-mapped I/O. Peak memory usage is O(working set)
/// rather than O(file size). See issue #216.
///
/// # Examples
///
/// ```
/// use aletheiadb::storage::wal::LSN;
/// use aletheiadb::storage::wal::segment_reader::read_segment;
/// use std::fs::File;
/// use std::io::Write;
/// use tempfile::tempdir;
///
/// let dir = tempdir().unwrap();
/// let segment_path = dir.path().join("segment.log");
///
/// // Create a segment file with a valid header: Magic bytes *b"GWAL" and version 1
/// let mut file = File::create(&segment_path).unwrap();
/// file.write_all(b"GWAL").unwrap();
/// file.write_all(&[1]).unwrap();
/// file.sync_all().unwrap();
///
/// // Read the empty segment
/// let entries = read_segment(&segment_path, LSN(1)).unwrap();
/// assert!(entries.is_empty());
/// ```
pub fn read_segment(path: &Path, start_lsn: LSN) -> Result<Vec<WalEntry>> {
    read_segment_with_cipher(path, start_lsn, None)
}

/// Read WAL entries from a single segment file with optional decryption.
///
/// This function uses memory-mapped I/O for efficient reading. It transparently
/// handles both version 1 (plaintext) and version 2 (encrypted) segments:
///
/// - **Version 1**: Entries are parsed directly (no cipher needed).
/// - **Version 2**: Each entry is length-prefixed (`[4-byte LE len][encrypted data]`).
///   A cipher must be provided to decrypt version 2 segments.
///
/// # Arguments
///
/// * `path` - Path to the segment file
/// * `start_lsn` - Only entries with LSN >= this value are returned
/// * `cipher` - Optional cipher for decrypting version 2 segments
///
/// # Returns
///
/// A vector of WAL entries from this segment.
///
/// # Errors
///
/// Returns an error if:
/// - The segment is version 2 but no cipher is provided
/// - Decryption fails (wrong key, corrupted data, tampered header)
/// - The segment format is invalid
pub fn read_segment_with_cipher(
    path: &Path,
    start_lsn: LSN,
    cipher: Option<&Arc<dyn crate::encryption::cipher::Cipher>>,
) -> Result<Vec<WalEntry>> {
    // Standalone single-segment reads keep the strict contract: a torn trailing
    // entry hard-errors, exactly as before. Only the recovery dir-reader
    // (`read_entries_from_dir_with_cipher`) opts the FINAL segment into
    // torn-tail tolerance (Issue #3413).
    read_segment_with_cipher_tolerant(path, start_lsn, &cipher.into(), false)
}

/// Read WAL entries from a single segment, optionally tolerating a torn
/// trailing entry (a crash during the final flush, Issue #3413).
///
/// When `tolerate_torn_tail` is `true` and the segment's LAST entry fails to
/// parse **because its declared payload runs past end-of-buffer** (a truncated
/// trailing entry — e.g. a half-written `CommitTx` marker), the decodable
/// prefix is kept and the read stops without error. Any other parse failure
/// (checksum mismatch, unknown op type, invalid UTF-8 — all of which mean the
/// entry's bytes were fully present but wrong) still hard-errors, and so does
/// every parse failure when `tolerate_torn_tail` is `false`.
fn read_segment_with_cipher_tolerant(
    path: &Path,
    start_lsn: LSN,
    source: &WalCipherSource<'_>,
    tolerate_torn_tail: bool,
) -> Result<Vec<WalEntry>> {
    read_segment_with_cipher_tolerant_flagged(path, start_lsn, source, tolerate_torn_tail)
        .map(|(entries, _raw_labels)| entries)
}

/// Same as [`read_segment_with_cipher_tolerant`], but also reports whether this
/// segment used the **pre-v13 raw-label encoding** (`!carries_string_labels`,
/// Issue #3506).
///
/// A `true` flag means the segment stored label / property-key ids as raw
/// file-space [`InternedString`] ids (`InternedString::from_raw`, no re-intern),
/// so those ids are only correct when the replaying process reproduces the
/// writer's interner layout. Consumers that must distinguish self-describing
/// (v13+, re-interned to live ids on read) segments from raw legacy ones — e.g.
/// the PITR vocabulary-drift guard in `src/db/pitr.rs` — use this to gate a
/// range check that is only meaningful for raw ids. An empty / torn-header /
/// NotFound segment contributes no entries and reports `false`.
fn read_segment_with_cipher_tolerant_flagged(
    path: &Path,
    start_lsn: LSN,
    source: &WalCipherSource<'_>,
    tolerate_torn_tail: bool,
) -> Result<(Vec<WalEntry>, bool)> {
    // Open file, only treating NotFound as "empty" - all other errors are propagated
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), false)),
        Err(e) => {
            return Err(
                StorageError::IoError(format!("Failed to open WAL segment {path:?}: {e}")).into(),
            );
        }
    };

    let metadata = file
        .metadata()
        .map_err(|e| StorageError::IoError(format!("Failed to get file metadata: {e}")))?;

    // Handle empty files explicitly to avoid mmap failure on some platforms (e.g. macOS/Windows)
    // A zero-byte file can occur if a crash happens immediately after segment creation.
    if metadata.len() == 0 {
        return Ok((Vec::new(), false));
    }

    // Read the segment bytes (mmap on native, in-memory read on wasm).
    let mmap = read_segment_bytes(&file)?;

    // Use the resulting bytes as a slice
    let buffer = &mmap[..];

    // ⚡ Bolt Optimization: Pre-allocate vector based on buffer size.
    // Assuming an average WAL entry is ~128 bytes, this prevents numerous
    // heap reallocations when reading large segments.
    let capacity_hint = (buffer.len() / 128).max(1);
    let mut entries = Vec::with_capacity(capacity_hint);

    // Detect WAL format version and header layout (Issue #3617: a
    // keyversioned segment carries a 9-byte header with a trailing key_version;
    // all legacy families use the 5-byte header).
    let (version, mut offset, key_version) =
        if buffer.len() >= WAL_HEADER_SIZE && buffer[0..4] == WAL_MAGIC {
            // Version 1+ format: has magic header
            let ver = buffer[4];
            if !is_supported_segment_version(ver) {
                return Err(StorageError::CorruptedData(format!(
                    "Unsupported WAL version: {ver} (max supported: {WAL_VERSION_NEWEST})"
                ))
                .into());
            }
            let (off, kv) = match decode_header_layout(ver, buffer) {
                Ok(layout) => layout,
                // A keyversioned header truncated mid-`key_version` (5..9
                // bytes present) on the FINAL segment, under torn-tail tolerance,
                // is a crash-torn empty tail — not a hard error. This mirrors the
                // #3433 torn-tail contract already applied to a torn trailing
                // ENTRY: without the full 9-byte header there are no decodable
                // frames, so keep nothing and stop cleanly rather than aborting
                // recovery on the whole segment.
                Err(e) if tolerate_torn_tail => {
                    log_torn_tail_warning(path, WAL_HEADER_SIZE, &e);
                    return Ok((Vec::new(), false));
                }
                Err(e) => return Err(e),
            };
            (ver, off, kv)
        } else if !buffer.is_empty() {
            // Invalid format: no magic header
            return Err(StorageError::CorruptedData(
                "Invalid WAL segment: missing GWAL magic header".to_string(),
            )
            .into());
        } else {
            return Ok((Vec::new(), false)); // Empty segment
        };

    // Encrypted segments require a WAL DEK. Resolve the right generation for
    // this segment's key_version up front (legacy segments -> pre-rotation
    // generation); a missing cipher/generation is a loud error, never silent
    // wrong data. Only the integer version numbers are named — never key bytes.
    let resolved_cipher = if is_encrypted_version(version) {
        match source.resolve(key_version) {
            Some(c) => Some(c),
            None if source.is_present() => {
                return Err(StorageError::Encryption(format!(
                    "Cannot read encrypted WAL segment (version {version}, key_version {key_version:?}): \
                     no matching WAL DEK generation available"
                ))
                .into());
            }
            None => {
                return Err(StorageError::Encryption(format!(
                    "Cannot read encrypted WAL segment (version {version}) without a cipher"
                ))
                .into());
            }
        }
    } else {
        None
    };

    // Dispatch to the appropriate parsing loop based on version.
    // `resolved_cipher` is `Some` only for an encrypted version.
    if let Some(cipher) = resolved_cipher.as_ref() {
        // Encrypted: length-prefixed encrypted entries.
        parse_encrypted_entries(
            buffer,
            &mut offset,
            start_lsn,
            cipher,
            path,
            &mut entries,
            version,
            tolerate_torn_tail,
        )?;
    } else {
        // Plaintext (1/3/5/7): plaintext entries.
        parse_plaintext_entries(
            buffer,
            &mut offset,
            version,
            start_lsn,
            path,
            &mut entries,
            tolerate_torn_tail,
        )?;
    }

    // Raw-label ids are only emitted by pre-v13 (`!carries_string_labels`)
    // payload layouts; v13+ segments store labels/keys as inline strings and
    // re-intern them to live global-interner ids on read (Issue #3506), so a
    // v13+ segment never yields a raw file-space id.
    let raw_labels = !carries_string_labels(payload_version(version));
    Ok((entries, raw_labels))
}

/// Log a WARNING that replay stopped at a crash-torn trailing entry, under both
/// logging configurations (Issue #3433). Carries the segment path, byte offset,
/// and the underlying parse/decrypt error so operators can audit exactly where
/// the log tail was truncated.
fn log_torn_tail_warning(path: &Path, offset: usize, err: &Error) {
    let msg = format!(
        "Crash-torn trailing WAL entry in final segment {path:?} at byte offset {offset}: {err}; \
         stopping replay here and keeping the decodable prefix (torn entries were never \
         acknowledged, so discarding them is correct)"
    );
    #[cfg(feature = "observability")]
    tracing::warn!("{}", msg);
    #[cfg(not(feature = "observability"))]
    eprintln!("WARNING: {}", msg);
}

/// Parse plaintext (versions 1/3/5/7) entries from a WAL segment buffer.
///
/// See [`read_segment_with_cipher_tolerant`] for the meaning of
/// `tolerate_torn_tail`.
fn parse_plaintext_entries(
    buffer: &[u8],
    offset: &mut usize,
    version: u8,
    start_lsn: LSN,
    path: &Path,
    entries: &mut Vec<WalEntry>,
    tolerate_torn_tail: bool,
) -> Result<()> {
    // LSN of the last entry we successfully decoded (regardless of the
    // `start_lsn` push filter). A genuine continuation entry after an
    // undecodable one has a strictly higher LSN; this guards the forward probe
    // (below) against a ~2^-32 CRC false positive from mis-aligned bytes.
    let mut last_parsed_lsn: Option<LSN> = None;

    while *offset < buffer.len() {
        match parse_entry_at(buffer, *offset, version) {
            Ok((entry, bytes_consumed)) => {
                last_parsed_lsn = Some(entry.lsn);
                if entry.lsn >= start_lsn {
                    entries.push(entry);
                }
                *offset += bytes_consumed;
            }
            Err(e) => {
                // Distinguish between expected EOF truncation vs. unexpected corruption
                if *offset + 24 > buffer.len() {
                    // Partial header (torn write, < 24 bytes left): the entry
                    // cannot even form a header, so nothing valid can follow —
                    // this is a genuine torn tail. An all-zero remainder is
                    // benign pre-allocation padding and is ALWAYS treated as
                    // end-of-log (hard-erroring on it would brick normal
                    // startup). A NONZERO partial header is a torn append:
                    // tolerated under the flag, fail-stop when opted out
                    // (Issue #3433 / PR #3461 config fix — this branch used to
                    // `break` unconditionally, ignoring `tolerate_torn_tail`).
                    let remainder = &buffer[*offset..];
                    if remainder.iter().all(|&b| b == 0) {
                        #[cfg(feature = "observability")]
                        tracing::debug!(
                            "Zeroed partial region at end of WAL segment {:?} (offset {}/{}), stopping read",
                            path,
                            offset,
                            buffer.len()
                        );
                        break;
                    }
                    if tolerate_torn_tail {
                        log_torn_tail_warning(path, *offset, &e);
                        break;
                    }
                    return Err(e);
                } else {
                    let header_slice = &buffer[*offset..*offset + 24];
                    if header_slice.iter().all(|&b| b == 0) {
                        #[cfg(feature = "observability")]
                        tracing::debug!(
                            "Zeroed region at end of WAL segment {:?} (offset {}/{}), stopping read",
                            path,
                            offset,
                            buffer.len()
                        );
                        break;
                    }

                    // An undecodable full entry (Issue #3433 / PR #3461
                    // corruption-safety fix). Plaintext entries carry NO
                    // per-entry length prefix, so we cannot resync by a length
                    // field — but we CAN still tell a crash-torn tail apart
                    // from mid-log corruption by scanning forward for a real
                    // continuation entry (`plaintext_valid_entry_follows`):
                    //
                    // * A valid entry with a HIGHER LSN survives after this one
                    //   => acknowledged committed data lies past the corruption.
                    //   This is mid-log damage, NOT a torn tail, and MUST
                    //   hard-error even with `tolerate_torn_tail = true` — the
                    //   tolerant default must never silently drop the bytes of a
                    //   real transaction (which, plaintext being length-prefix
                    //   free, could be up to a whole 64 MB segment).
                    // * Nothing valid follows (scan reaches EOF) => a genuine
                    //   crash-torn tail (zeroed/garbage op-type, mid-field
                    //   truncation, or a checksum mismatch on a half-written
                    //   payload). The torn entry was never acknowledged, so we
                    //   keep the decodable prefix and stop — but only under the
                    //   flag (a non-final segment or `tolerate_torn_tail = false`
                    //   still hard-errors).
                    //
                    // This mirrors the encrypted path's `encrypted_valid_frame_follows`
                    // lookahead, closing the plaintext data-loss asymmetry.
                    if !plaintext_valid_entry_follows(buffer, *offset, version, last_parsed_lsn)
                        && tolerate_torn_tail
                    {
                        log_torn_tail_warning(path, *offset, &e);
                        break;
                    }

                    #[cfg(feature = "observability")]
                    tracing::error!(
                        "Failed to parse WAL entry in segment {:?} at offset {}: {}",
                        path,
                        offset,
                        e
                    );
                    #[cfg(not(feature = "observability"))]
                    {
                        eprintln!(
                            "CRITICAL: Failed to parse WAL entry in segment {:?} at offset {}: {}",
                            path, offset, e
                        );
                        eprintln!("Header slice: {:?}", header_slice);
                    }
                    return Err(e);
                }
            }
        }
    }
    Ok(())
}

/// Scanning forward from `start` (byte by byte, because plaintext WAL entries
/// carry no per-entry length prefix), does any position decode via
/// [`parse_entry_at`] into a valid, CRC-checked entry whose LSN is strictly
/// greater than `last_parsed_lsn`? (Issue #3433 / PR #3461 corruption-safety.)
///
/// This is the plaintext analogue of [`encrypted_valid_frame_follows`]. A
/// `true` answer means a real committed entry survives PAST an undecodable one
/// — i.e. mid-log corruption, not a crash-torn tail — so replay must hard-error
/// regardless of `tolerate_torn_tail`. A `false` answer (the scan reaches
/// end-of-buffer with nothing valid after) means a genuine torn tail, and the
/// caller applies the flag.
///
/// The `> last_parsed_lsn` guard rejects a ~2^-32 CRC false positive from
/// mis-aligned bytes: a genuine continuation always has a strictly higher LSN
/// than the last entry we decoded (WAL LSNs increase monotonically). When
/// nothing has been decoded yet (`None`), any valid following entry counts —
/// a corrupt first entry with a valid entry after it is still mid-log damage.
///
/// The scan runs only on the error path during recovery (rare) and is bounded
/// by the remaining segment bytes.
fn plaintext_valid_entry_follows(
    buffer: &[u8],
    start: usize,
    version: u8,
    last_parsed_lsn: Option<LSN>,
) -> bool {
    // `start` itself already failed to parse; begin at the next byte.
    let mut scan = start + 1;
    while scan + 24 <= buffer.len() {
        if let Ok((entry, _)) = parse_entry_at(buffer, scan, version) {
            match last_parsed_lsn {
                Some(last) if entry.lsn > last => return true,
                None => return true,
                _ => {}
            }
        }
        scan += 1;
    }
    false
}

/// Parse encrypted (versions 2/4/6/8) entries from a WAL segment buffer.
///
/// Each entry is stored as `[4-byte LE length][encrypted entry bytes]`.
/// The encrypted entry bytes are decrypted using the provided cipher,
/// then parsed as a normal WAL entry using the payload version implied by
/// `container_version` (see [`payload_version`]).
///
/// See [`read_segment_with_cipher_tolerant`] for the meaning of
/// `tolerate_torn_tail`.
#[allow(clippy::too_many_arguments)]
fn parse_encrypted_entries(
    buffer: &[u8],
    offset: &mut usize,
    start_lsn: LSN,
    cipher: &Arc<dyn crate::encryption::cipher::Cipher>,
    path: &Path,
    entries: &mut Vec<WalEntry>,
    container_version: u8,
    tolerate_torn_tail: bool,
) -> Result<()> {
    let entry_version = payload_version(container_version);
    let mut decrypted_any = false;
    while *offset < buffer.len() {
        // Byte offset of this frame's length prefix, for torn-tail warnings.
        let frame_start = *offset;
        // Need at least 4 bytes for the length prefix
        let Some(entry_len) = peek_u32(buffer, *offset) else {
            // Partial length prefix at EOF -- a torn write. An all-zero
            // remainder is benign pre-allocation padding (always end-of-log);
            // a nonzero partial prefix is a torn tail: tolerated under the flag,
            // fail-stop when opted out (Issue #3433 / PR #3461 config fix —
            // this used to `break` unconditionally, ignoring the flag).
            if rest(buffer, *offset).iter().all(|&b| b == 0) {
                break;
            }
            let err = Error::Storage(StorageError::CorruptedData(format!(
                "Partial encrypted length prefix at end of WAL segment {:?} (offset {}/{})",
                path,
                *offset,
                buffer.len()
            )));
            if tolerate_torn_tail {
                log_torn_tail_warning(path, frame_start, &err);
                break;
            }
            return Err(err);
        };

        let entry_len = entry_len as usize;

        // Check for zeroed length prefix (indicates end of data in pre-allocated files)
        if entry_len == 0 {
            // Zero-length entry marks end of valid data (pre-allocation
            // padding). Always benign — never gated on the flag.
            break;
        }

        *offset += 4;

        // Validate entry length
        let Some(encrypted_entry) = slice_at(buffer, *offset, entry_len) else {
            // Truncated encrypted entry at EOF -- a torn write. A length-prefix
            // that points past the end of the buffer means the frame body was
            // never fully written, so nothing valid can follow: a genuine torn
            // tail. Tolerated under the flag, fail-stop when opted out
            // (Issue #3433 / PR #3461 config fix — used to `break`
            // unconditionally, ignoring the flag).
            let err = Error::Storage(StorageError::CorruptedData(format!(
                "Truncated encrypted entry at end of WAL segment {:?} (offset {}, entry_len {}, buf_len {})",
                path,
                *offset,
                entry_len,
                buffer.len()
            )));
            if tolerate_torn_tail {
                log_torn_tail_warning(path, frame_start, &err);
                break;
            }
            return Err(err);
        };
        *offset += entry_len;

        // Decrypt the entry. A crash-torn tail can leave a length-complete but
        // undecryptable final frame (Issue #3433). Encrypted frames ARE
        // length-prefixed, so unlike plaintext we can — and MUST — distinguish a
        // torn tail from mid-log corruption: tolerate only when NO valid frame
        // follows this one; if a later frame still decrypts and parses, this is
        // resyncable mid-log damage and must hard-error even in the final
        // segment.
        let decrypted =
            match crate::encryption::wal_encryption::decrypt_wal_payload(encrypted_entry, cipher) {
                Ok(d) => {
                    decrypted_any = true;
                    d
                }
                Err(e) => {
                    let err = Error::Storage(StorageError::Encryption(format!(
                        "Failed to decrypt WAL entry in segment {path:?}: {e}"
                    )));
                    // No frame of the segment decrypts, and there is more than
                    // one. A torn write does not look like this: a page that did
                    // not reach the disk reads as zeros, and a zero length ends
                    // the frames. A commit has three frames or more, so with the
                    // wrong key or cipher this stops the replay before it drops
                    // commits (Issue #4272).
                    let valid_frame_follows =
                        encrypted_valid_frame_follows(buffer, *offset, cipher, entry_version);
                    if !decrypted_any
                        && !valid_frame_follows
                        && complete_frame_at(buffer, *offset).is_some()
                    {
                        return Err(Error::Storage(StorageError::Encryption(format!(
                            "No entry in WAL segment {path:?} decrypts with {} and the key in use. \
                             The segment was written with another key or cipher. Open the \
                             database with the key and the `encryption.algorithm` that wrote it",
                            cipher.algorithm_name()
                        ))));
                    }
                    if tolerate_torn_tail && !valid_frame_follows {
                        log_torn_tail_warning(path, frame_start, &err);
                        break;
                    }
                    return Err(err);
                }
            };

        // Parse the decrypted bytes as a normal entry, using the payload
        // version implied by the container version (plaintext-equivalent).
        match parse_entry_at(&decrypted, 0, entry_version) {
            Ok((entry, _bytes_consumed)) => {
                if entry.lsn >= start_lsn {
                    entries.push(entry);
                }
            }
            Err(e) => {
                // Same crash-torn-tail policy as the decrypt branch above:
                // tolerate a length-complete-but-undecodable final frame only
                // when no valid frame follows it.
                if tolerate_torn_tail
                    && !encrypted_valid_frame_follows(buffer, *offset, cipher, entry_version)
                {
                    log_torn_tail_warning(path, frame_start, &e);
                    break;
                }
                #[cfg(feature = "observability")]
                tracing::error!(
                    "Failed to parse decrypted WAL entry in segment {:?}: {}",
                    path,
                    e
                );
                #[cfg(not(feature = "observability"))]
                eprintln!(
                    "CRITICAL: Failed to parse decrypted WAL entry in segment {:?}: {}",
                    path, e
                );
                return Err(e);
            }
        }
    }
    Ok(())
}

/// Does any length-prefixed encrypted frame at or after `offset` still decrypt
/// AND parse into a valid WAL entry? (Issue #3433)
///
/// Used by [`parse_encrypted_entries`] to distinguish a crash-torn tail from
/// resyncable mid-log corruption: because encrypted frames are length-prefixed,
/// a failed frame that is FOLLOWED BY a recoverable frame is real damage (and
/// must hard-error), whereas a failed frame with nothing decodable after it is
/// the torn tail (and may be dropped). Partial/zero-length trailing frames end
/// the scan without counting as "valid following".
///
/// KNOWN LIMITATION (defensive follow-up, not fixed here): the 4-byte little-
/// endian length prefix that frames each ciphertext lives OUTSIDE the AEAD
/// envelope — it is neither encrypted nor authenticated. A mid-stream corrupted
/// or tampered length prefix can therefore point the scan at the wrong offset
/// and desync this lookahead (skip a real following frame, or realign onto
/// garbage), weakening the torn-tail-vs-mid-log-corruption discrimination for
/// encrypted segments specifically. Hardening this needs a WAL format change
/// (bind the length into the frame's AAD, or length-prefix-inside-envelope) and
/// is tracked separately; do NOT rely on this probe as an integrity guarantee
/// against an adversary who can edit length prefixes.
fn encrypted_valid_frame_follows(
    buffer: &[u8],
    mut offset: usize,
    cipher: &Arc<dyn crate::encryption::cipher::Cipher>,
    entry_version: u8,
) -> bool {
    while offset < buffer.len() {
        let Some(entry_len) = peek_u32(buffer, offset) else {
            return false;
        };
        let entry_len = entry_len as usize;
        if entry_len == 0 {
            return false;
        }
        offset += 4;
        let Some(frame) = slice_at(buffer, offset, entry_len) else {
            return false;
        };
        offset += entry_len;
        if let Ok(decrypted) = crate::encryption::wal_encryption::decrypt_wal_payload(frame, cipher)
            && parse_entry_at(&decrypted, 0, entry_version).is_ok()
        {
            return true;
        }
        // Otherwise keep scanning: a single bad frame followed by more bad
        // frames is still a tail unless SOMETHING valid appears later.
    }
    false
}

/// Advance `offset` by `n` bytes with overflow protection.
#[inline]
fn advance(offset: &mut usize, n: usize) -> Result<()> {
    *offset = offset.checked_add(n).ok_or_else(|| {
        Error::Storage(StorageError::CorruptedData(
            "WAL offset overflow".to_string(),
        ))
    })?;
    Ok(())
}

/// Verify at least `n` bytes are available from `offset` in `buffer`.
///
/// Returns an overflow error if `offset + n` would overflow, or a `CorruptedData`
/// error with `context` in the message if the buffer is too short.
#[inline]
fn require_bytes(buffer: &[u8], offset: usize, n: usize, context: &str) -> Result<()> {
    let end = offset.checked_add(n).ok_or_else(|| {
        Error::Storage(StorageError::CorruptedData(
            "WAL offset overflow".to_string(),
        ))
    })?;
    if end > buffer.len() {
        return Err(
            StorageError::CorruptedData(format!("Insufficient buffer size for {context}")).into(),
        );
    }
    Ok(())
}

/// Read an optional `String` field: `[1-byte presence][4-byte LE len][UTF-8 bytes]`.
///
/// The length and bytes are only present when the presence byte is nonzero.
fn read_opt_string(buffer: &[u8], offset: &mut usize, context: &str) -> Result<Option<String>> {
    if read_u8(buffer, offset, context)? == 0 {
        return Ok(None);
    }
    let bytes = read_len_prefixed(buffer, offset, context)?;
    let s = std::str::from_utf8(bytes)
        .map_err(|e| StorageError::CorruptedData(format!("Invalid UTF-8 in {context}: {e}")))?
        .to_string();
    Ok(Some(s))
}

/// Read an optional `f64` field: `[1-byte presence][8-byte LE value]`.
fn read_opt_f64(buffer: &[u8], offset: &mut usize, context: &str) -> Result<Option<f64>> {
    if read_u8(buffer, offset, context)? == 0 {
        return Ok(None);
    }
    read_f64(buffer, offset, context).map(Some)
}

/// Read an optional [`Provenance`] bundle written by `serialize_provenance_into`.
///
/// Segments below [`WAL_VERSION_PROVENANCE`] never contain these bytes at
/// all; for those, this returns `Ok(None)` without touching `offset`.
fn read_provenance(buffer: &[u8], offset: &mut usize, version: u8) -> Result<Option<Provenance>> {
    if version < WAL_VERSION_PROVENANCE {
        return Ok(None);
    }
    if read_u8(buffer, offset, "provenance presence")? == 0 {
        return Ok(None);
    }

    let source = read_opt_string(buffer, offset, "provenance.source")?;
    let confidence = read_opt_f64(buffer, offset, "provenance.confidence")?;
    let note = read_opt_string(buffer, offset, "provenance.note")?;
    let correlation_id = read_opt_string(buffer, offset, "provenance.correlation_id")?;
    // The authenticated-principal field (Issue #3350) only exists on
    // segments at or above WAL_VERSION_PROVENANCE_PRINCIPAL; older
    // provenance-carrying segments end the bundle at correlation_id.
    let principal = if version >= WAL_VERSION_PROVENANCE_PRINCIPAL {
        read_opt_string(buffer, offset, "provenance.principal")?
    } else {
        None
    };

    let mut builder = Provenance::builder();
    if let Some(source) = source {
        builder = builder.source(source);
    }
    if let Some(confidence) = confidence {
        builder = builder.confidence(confidence);
    }
    if let Some(note) = note {
        builder = builder.note(note);
    }
    if let Some(correlation_id) = correlation_id {
        builder = builder.correlation_id(correlation_id);
    }
    if let Some(principal) = principal {
        builder = builder.principal(principal);
    }
    let provenance = builder.build().map_err(|e| {
        StorageError::CorruptedData(format!("Invalid provenance in WAL entry: {e}"))
    })?;
    Ok(Some(provenance))
}

/// Read a label from `buffer` at `offset`, advancing `offset` past it.
///
/// For v13+ segments ([`carries_string_labels`], Issue #3506) the label is a
/// length-prefixed UTF-8 string (`[len: u32-LE][utf8 bytes]`) which is
/// re-interned into the process-global interner on read, so it resolves to the
/// correct string under ANY interner layout (byte-identical to the property-key
/// codec). For ≤v12 segments the label is a raw 4-byte [`InternedString`] id
/// wrapped via [`InternedString::from_raw`] — correct only when the replaying
/// process reproduces the writer's interner layout (the pre-#3506 behavior,
/// preserved for backward compatibility).
#[inline]
fn read_label(
    buffer: &[u8],
    offset: &mut usize,
    version: u8,
    context: &str,
) -> Result<crate::core::interning::InternedString> {
    if carries_string_labels(version) {
        let bytes = read_len_prefixed(buffer, offset, context)?;
        let s = std::str::from_utf8(bytes).map_err(|e| {
            StorageError::CorruptedData(format!("Invalid UTF-8 in WAL label ({context}): {e}"))
        })?;
        Ok(crate::core::interning::GLOBAL_INTERNER.intern(s)?)
    } else {
        let label_id = read_u32(buffer, offset, context)?;
        Ok(crate::core::interning::InternedString::from_raw(label_id))
    }
}

/// Read a PropertyMap and valid_from HybridTimestamp for version 1+ entries.
///
/// For version 0 (legacy format), returns an empty property map and the entry's
/// transaction timestamp as the valid_from time.
fn read_props_and_valid_from(
    buffer: &[u8],
    offset: &mut usize,
    version: u8,
    tx_timestamp: HybridTimestamp,
) -> Result<(PropertyMap, HybridTimestamp)> {
    if version >= WAL_VERSION {
        let (props, props_len) = PropertyMap::deserialize(rest(buffer, *offset))?;
        advance(offset, props_len)?;
        let (valid_from, ts_len) = HybridTimestamp::deserialize(rest(buffer, *offset))?;
        advance(offset, ts_len)?;
        Ok((props, valid_from))
    } else {
        Ok((PropertyMap::new(), tx_timestamp))
    }
}

fn parse_create_node_op(
    buffer: &[u8],
    offset: &mut usize,
    version: u8,
    tx_timestamp: HybridTimestamp,
) -> Result<WalOperation> {
    let node_id = read_node_id(buffer, offset, "CreateNode")?;
    let version_id = parse_opt_create_version_id(buffer, offset, version, "CreateNode")?;
    let label = read_label(buffer, offset, version, "CreateNode label")?;
    let (properties, valid_from) =
        read_props_and_valid_from(buffer, offset, version, tx_timestamp)?;
    let provenance = read_provenance(buffer, offset, version)?;
    Ok(WalOperation::CreateNode {
        node_id,
        version_id,
        label,
        properties,
        valid_from,
        provenance,
    })
}

fn parse_create_edge_op(
    buffer: &[u8],
    offset: &mut usize,
    version: u8,
    tx_timestamp: HybridTimestamp,
) -> Result<WalOperation> {
    let edge_id = read_edge_id(buffer, offset, "CreateEdge")?;
    let version_id = parse_opt_create_version_id(buffer, offset, version, "CreateEdge")?;
    let source = read_node_id(buffer, offset, "CreateEdge source")?;
    let target = read_node_id(buffer, offset, "CreateEdge target")?;
    let label = read_label(buffer, offset, version, "CreateEdge label")?;
    let (properties, valid_from) =
        read_props_and_valid_from(buffer, offset, version, tx_timestamp)?;
    let provenance = read_provenance(buffer, offset, version)?;
    Ok(WalOperation::CreateEdge {
        edge_id,
        version_id,
        source,
        target,
        label,
        properties,
        valid_from,
        provenance,
    })
}

fn parse_update_node_op(
    buffer: &[u8],
    offset: &mut usize,
    version: u8,
    tx_timestamp: HybridTimestamp,
) -> Result<WalOperation> {
    let node_id = read_node_id(buffer, offset, "UpdateNode")?;
    let version_id = read_version_id(buffer, offset, "UpdateNode")?;
    let (label, properties, valid_from) = if version >= WAL_VERSION {
        let label = read_label(buffer, offset, version, "UpdateNode label")?;
        let (props, valid_from) = read_props_and_valid_from(buffer, offset, version, tx_timestamp)?;
        (label, props, valid_from)
    } else {
        (
            crate::core::interning::InternedString::from_raw(0),
            PropertyMap::new(),
            tx_timestamp,
        )
    };
    let provenance = read_provenance(buffer, offset, version)?;
    Ok(WalOperation::UpdateNode {
        node_id,
        version_id,
        label,
        properties,
        valid_from,
        provenance,
    })
}

fn parse_update_edge_op(
    buffer: &[u8],
    offset: &mut usize,
    version: u8,
    tx_timestamp: HybridTimestamp,
) -> Result<WalOperation> {
    // Upfront check is required: for V1 it pre-validates EdgeId+VersionId+LabelId (20 bytes)
    // as a unit, producing the "UpdateEdge" error message that tests assert on.
    // Removing it would shift the failure to read_label with a different message.
    // For v13+ (Issue #3506) the label is a variable-width UTF-8 string, so the
    // fixed 4-byte label slot no longer exists — pre-validate only the fixed
    // EdgeId+VersionId (16 bytes) and let read_label validate the label bytes.
    let required = if version >= WAL_VERSION && !carries_string_labels(version) {
        20
    } else {
        16
    };
    require_bytes(buffer, *offset, required, "UpdateEdge")?;
    let edge_id = read_edge_id(buffer, offset, "UpdateEdge")?;
    let version_id = read_version_id(buffer, offset, "UpdateEdge")?;
    let (label, properties, valid_from) = if version >= WAL_VERSION {
        let label = read_label(buffer, offset, version, "UpdateEdge label")?;
        let (props, valid_from) = read_props_and_valid_from(buffer, offset, version, tx_timestamp)?;
        (label, props, valid_from)
    } else {
        (
            crate::core::interning::InternedString::from_raw(0),
            PropertyMap::new(),
            tx_timestamp,
        )
    };
    let provenance = read_provenance(buffer, offset, version)?;
    Ok(WalOperation::UpdateEdge {
        edge_id,
        version_id,
        label,
        properties,
        valid_from,
        provenance,
    })
}

/// Parse the optional `version_id` of a create payload (Issue #4143).
///
/// Segments below [`WAL_VERSION_CREATE_VERSION_ID`] do not have the field, so
/// this returns `None` and replay makes an id.
fn parse_opt_create_version_id(
    buffer: &[u8],
    offset: &mut usize,
    version: u8,
    context: &str,
) -> Result<Option<VersionId>> {
    if !carries_create_version_id(version) {
        return Ok(None);
    }
    read_opt_version_id(buffer, offset, context)
}

/// Parse an optional tombstone/retraction `version_id` trailing a delete/retract
/// payload (Issue #3406).
///
/// For segments below [`WAL_VERSION_DELETE_VERSION_ID`] the field is absent, so
/// this returns `None` and replay falls back to synthesizing the id. For v9+
/// segments it reads a fixed 8-byte LE u64; the
/// [`VERSION_ID_ABSENT`] sentinel maps back to `None`.
fn parse_opt_closing_version_id(
    buffer: &[u8],
    offset: &mut usize,
    version: u8,
    context: &str,
) -> Result<Option<VersionId>> {
    if !carries_delete_version_id(version) {
        return Ok(None);
    }
    read_opt_version_id(buffer, offset, context)
}

/// Read a fixed 8-byte LE `version_id`, with [`VERSION_ID_ABSENT`] as `None`.
fn read_opt_version_id(
    buffer: &[u8],
    offset: &mut usize,
    context: &str,
) -> Result<Option<VersionId>> {
    let raw = read_u64(buffer, offset, context)?;
    if raw == VERSION_ID_ABSENT {
        return Ok(None);
    }
    let vid = VersionId::new(raw).map_err(|e| {
        Error::Storage(StorageError::CorruptedData(format!(
            "Invalid version ID in WAL {context}: {e}"
        )))
    })?;
    Ok(Some(vid))
}

fn parse_delete_node_op(
    buffer: &[u8],
    offset: &mut usize,
    version: u8,
    tx_timestamp: HybridTimestamp,
) -> Result<WalOperation> {
    let node_id = read_node_id(buffer, offset, "DeleteNode")?;
    let valid_from = if version >= WAL_VERSION {
        let (ts, ts_len) = HybridTimestamp::deserialize(rest(buffer, *offset))?;
        advance(offset, ts_len)?;
        ts
    } else {
        tx_timestamp
    };
    let version_id = parse_opt_closing_version_id(buffer, offset, version, "DeleteNode")?;
    // Issue #3427: v11+ segments append the same provenance blob create/update
    // carry. Older (v9/v10/legacy) segments stop at the version_id tail and must
    // parse byte-identically, so gate the read on `carries_destructive_provenance`.
    let provenance = if carries_destructive_provenance(version) {
        read_provenance(buffer, offset, version)?
    } else {
        None
    };
    Ok(WalOperation::DeleteNode {
        node_id,
        valid_from,
        version_id,
        provenance,
    })
}

fn parse_delete_edge_op(
    buffer: &[u8],
    offset: &mut usize,
    version: u8,
    tx_timestamp: HybridTimestamp,
) -> Result<WalOperation> {
    let edge_id = read_edge_id(buffer, offset, "DeleteEdge")?;
    let valid_from = if version >= WAL_VERSION {
        let (ts, ts_len) = HybridTimestamp::deserialize(rest(buffer, *offset))?;
        advance(offset, ts_len)?;
        ts
    } else {
        tx_timestamp
    };
    let version_id = parse_opt_closing_version_id(buffer, offset, version, "DeleteEdge")?;
    // Issue #3427: version-gated trailing provenance blob (see parse_delete_node_op).
    let provenance = if carries_destructive_provenance(version) {
        read_provenance(buffer, offset, version)?
    } else {
        None
    };
    Ok(WalOperation::DeleteEdge {
        edge_id,
        valid_from,
        version_id,
        provenance,
    })
}

/// Parse a `RetractNode` payload: `[node_id: 8][valid_to: 12]` plus, for v9+
/// segments, an 8-byte tombstone `version_id` (Issue #3406).
///
/// The `valid_to` needs no version gating: the `OP_RETRACT_NODE` tag (Issue
/// #3230) only ever appears in segments written by versions that serialize
/// `valid_to`. The trailing `version_id` is gated on
/// [`WAL_VERSION_DELETE_VERSION_ID`].
fn parse_retract_node_op(buffer: &[u8], offset: &mut usize, version: u8) -> Result<WalOperation> {
    let node_id = read_node_id(buffer, offset, "RetractNode")?;
    let (valid_to, ts_len) = HybridTimestamp::deserialize(rest(buffer, *offset))?;
    advance(offset, ts_len)?;
    let version_id = parse_opt_closing_version_id(buffer, offset, version, "RetractNode")?;
    // Issue #3427: version-gated trailing provenance blob (see parse_delete_node_op).
    let provenance = if carries_destructive_provenance(version) {
        read_provenance(buffer, offset, version)?
    } else {
        None
    };
    Ok(WalOperation::RetractNode {
        node_id,
        valid_to,
        version_id,
        provenance,
    })
}

/// Parse a `RetractEdge` payload: `[edge_id: 8][valid_to: 12]` plus, for v9+
/// segments, an 8-byte tombstone `version_id` (Issue #3406).
///
/// See [`parse_retract_node_op`] for version-gating details.
fn parse_retract_edge_op(buffer: &[u8], offset: &mut usize, version: u8) -> Result<WalOperation> {
    let edge_id = read_edge_id(buffer, offset, "RetractEdge")?;
    let (valid_to, ts_len) = HybridTimestamp::deserialize(rest(buffer, *offset))?;
    advance(offset, ts_len)?;
    let version_id = parse_opt_closing_version_id(buffer, offset, version, "RetractEdge")?;
    // Issue #3427: version-gated trailing provenance blob (see parse_delete_node_op).
    let provenance = if carries_destructive_provenance(version) {
        read_provenance(buffer, offset, version)?
    } else {
        None
    };
    Ok(WalOperation::RetractEdge {
        edge_id,
        valid_to,
        version_id,
        provenance,
    })
}

fn parse_checkpoint_op(buffer: &[u8], offset: &mut usize) -> Result<WalOperation> {
    // LSN (8 bytes) + HybridTimestamp (12 bytes) = 20 bytes
    require_bytes(buffer, *offset, 20, "Checkpoint")?;
    let cp_lsn = LSN(read_u64(buffer, offset, "Checkpoint")?);
    let (cp_timestamp, consumed) = HybridTimestamp::deserialize(rest(buffer, *offset))?;
    advance(offset, consumed)?;
    Ok(WalOperation::Checkpoint {
        lsn: cp_lsn,
        timestamp: cp_timestamp,
    })
}

/// Parse a `BeginTx` payload: `[tx_id: 8]` (Issue #3413).
///
/// No version gating is needed: the `OP_BEGIN_TX` tag only ever appears in
/// segments at or above [`WAL_VERSION_TX_FRAMING`].
fn parse_begin_tx_op(buffer: &[u8], offset: &mut usize) -> Result<WalOperation> {
    let tx_id = read_u64(buffer, offset, "BeginTx")?;
    Ok(WalOperation::BeginTx { tx_id })
}

/// Parse a `CommitTx` payload: `[tx_id: 8][entry_count: 4][commit_timestamp: 12]`
/// (Issue #3413). See [`parse_begin_tx_op`] for why no version gating is needed.
fn parse_commit_tx_op(buffer: &[u8], offset: &mut usize) -> Result<WalOperation> {
    let tx_id = read_u64(buffer, offset, "CommitTx header")?;
    let entry_count = read_u32(buffer, offset, "CommitTx header")?;
    let (commit_timestamp, ts_len) = HybridTimestamp::deserialize(rest(buffer, *offset))?;
    advance(offset, ts_len)?;
    Ok(WalOperation::CommitTx {
        tx_id,
        entry_count,
        commit_timestamp,
    })
}

/// Parse an `AbortTx` payload: `[tx_id: 8][begin_lsn: 8]` (Issue #3799).
///
/// The caller accepts the tag only in a framed (v7+) segment. A pre-v7 segment
/// with tag 14 is corrupt.
fn parse_abort_tx_op(buffer: &[u8], offset: &mut usize) -> Result<WalOperation> {
    let tx_id = read_u64(buffer, offset, "AbortTx")?;
    let begin_lsn = LSN(read_u64(buffer, offset, "AbortTx")?);
    Ok(WalOperation::AbortTx { tx_id, begin_lsn })
}

/// Parse a single WAL entry from a buffer at the specified offset.
///
/// This function extracts the parsing logic that was previously duplicated
/// in multiple places (issue #218). It handles all WAL operation types and
/// returns both the parsed entry and the number of bytes consumed.
///
/// # Arguments
///
/// * `buffer` - The buffer containing serialized WAL data
/// * `offset` - The offset in the buffer to start parsing from
/// * `version` - The WAL format version
///
/// # Returns
///
/// A tuple of (WalEntry, bytes_consumed) on success, or an error if:
/// - The buffer is too small to contain a valid entry
/// - The operation type is unknown
/// - The data is corrupted or truncated
///
/// # Example
///
/// ```ignore
/// let (entry, bytes_consumed) = parse_entry_at(&buffer, 0, WAL_VERSION)?;
/// let next_offset = offset + bytes_consumed;
/// ```
pub(crate) fn parse_entry_at(
    buffer: &[u8],
    offset: usize,
    version: u8,
) -> Result<(WalEntry, usize)> {
    let start_offset = offset;
    let mut cur = offset;

    // Need at least 24 bytes for LSN (8) + HybridTimestamp (12) + checksum (4)
    require_bytes(buffer, cur, 24, "WAL entry header")?;

    let lsn = LSN(read_u64(buffer, &mut cur, "WAL entry header")?);

    let (timestamp, _) = HybridTimestamp::deserialize(rest(buffer, cur)).map_err(|e| {
        StorageError::CorruptedData(format!("Failed to deserialize timestamp: {e}"))
    })?;
    advance(&mut cur, 12)?;

    let checksum = read_u32(buffer, &mut cur, "WAL entry header")?;
    let op_type = read_u8(buffer, &mut cur, "operation type")?;

    let operation = match op_type {
        OP_CREATE_NODE => parse_create_node_op(buffer, &mut cur, version, timestamp)?,
        OP_CREATE_EDGE => parse_create_edge_op(buffer, &mut cur, version, timestamp)?,
        OP_UPDATE_NODE => parse_update_node_op(buffer, &mut cur, version, timestamp)?,
        OP_UPDATE_EDGE => parse_update_edge_op(buffer, &mut cur, version, timestamp)?,
        OP_DELETE_NODE => parse_delete_node_op(buffer, &mut cur, version, timestamp)?,
        OP_DELETE_EDGE => parse_delete_edge_op(buffer, &mut cur, version, timestamp)?,
        OP_RETRACT_NODE => parse_retract_node_op(buffer, &mut cur, version)?,
        OP_RETRACT_EDGE => parse_retract_edge_op(buffer, &mut cur, version)?,
        OP_CHECKPOINT => parse_checkpoint_op(buffer, &mut cur)?,
        OP_DECLARE_UNIQUE_CONSTRAINT => {
            let label = read_label(buffer, &mut cur, version, "DeclareUniqueConstraint.label")?;
            let property = read_label(
                buffer,
                &mut cur,
                version,
                "DeclareUniqueConstraint.property",
            )?;
            WalOperation::DeclareUniqueConstraint { label, property }
        }
        OP_DROP_UNIQUE_CONSTRAINT => {
            let label = read_label(buffer, &mut cur, version, "DropUniqueConstraint.label")?;
            let property = read_label(buffer, &mut cur, version, "DropUniqueConstraint.property")?;
            WalOperation::DropUniqueConstraint { label, property }
        }
        OP_BEGIN_TX => parse_begin_tx_op(buffer, &mut cur)?,
        OP_COMMIT_TX => parse_commit_tx_op(buffer, &mut cur)?,
        OP_ABORT_TX if is_framed_version(version) => parse_abort_tx_op(buffer, &mut cur)?,
        _ => {
            return Err(StorageError::CorruptedData(format!(
                "Unknown WAL operation type: {op_type}"
            ))
            .into());
        }
    };

    // Verify checksum to ensure data integrity (critical for WAL correctness)
    // The entry is `bytes_consumed` bytes from `start_offset`. An out-of-range
    // span hashes as empty, so the checksum fails. It does not panic.
    let bytes_consumed = cur - start_offset;
    let span = slice_at(buffer, start_offset, bytes_consumed).unwrap_or_default();
    let mut hasher = crc32fast::Hasher::new();
    // Hash LSN (8 bytes) + timestamp (12 bytes) = bytes 0..20
    hasher.update(span.get(..20).unwrap_or_default());
    // Hash operation data (from after checksum field to end of entry)
    hasher.update(span.get(24..).unwrap_or_default());
    let computed_checksum = hasher.finalize();

    if checksum != computed_checksum {
        return Err(StorageError::CorruptedData(format!(
            "WAL entry checksum mismatch for LSN {}: expected {:#x}, got {:#x}. Entry is corrupted.",
            lsn.0, checksum, computed_checksum
        ))
        .into());
    }

    let entry = WalEntry {
        lsn,
        timestamp,
        operation,
        checksum,
        // Segments at or above WAL_VERSION_TX_FRAMING carry transaction
        // framing markers; `version` here is the plaintext/payload version
        // (encrypted container versions are mapped via `payload_version`
        // before reaching this function), so the comparison is uniform.
        framed: is_framed_version(version),
        // Stamp the decoded plaintext/payload version (Issue #3746). This is the
        // single per-entry decode site for BOTH the plaintext and the
        // encrypted-then-decrypted paths (`parse_plaintext_entries` and
        // `parse_encrypted_entries` both call `parse_entry_at` with the payload
        // version), so recovery can later refuse a pre-v13 tail whose raw-id
        // labels would resolve to the wrong strings under a rebuilt interner.
        segment_version: Some(version),
    };
    Ok((entry, bytes_consumed))
}

/// Read and validate a [`NodeId`], then advance `offset` past it.
///
/// On error, `offset` does not change.
#[inline]
fn read_node_id(buffer: &[u8], offset: &mut usize, context: &str) -> Result<NodeId> {
    let mut at = *offset;
    let raw = read_id_u64(buffer, &mut at, "NodeId", context)?;
    let id = NodeId::new(raw).map_err(|e| invalid_id("node", context, &e))?;
    *offset = at;
    Ok(id)
}

/// Read and validate an [`EdgeId`], then advance `offset` past it.
///
/// On error, `offset` does not change.
#[inline]
fn read_edge_id(buffer: &[u8], offset: &mut usize, context: &str) -> Result<EdgeId> {
    let mut at = *offset;
    let raw = read_id_u64(buffer, &mut at, "EdgeId", context)?;
    let id = EdgeId::new(raw).map_err(|e| invalid_id("edge", context, &e))?;
    *offset = at;
    Ok(id)
}

/// Read and validate a [`VersionId`], then advance `offset` past it.
///
/// On error, `offset` does not change.
#[inline]
fn read_version_id(buffer: &[u8], offset: &mut usize, context: &str) -> Result<VersionId> {
    let mut at = *offset;
    let raw = read_id_u64(buffer, &mut at, "VersionId", context)?;
    let id = VersionId::new(raw).map_err(|e| invalid_id("version", context, &e))?;
    *offset = at;
    Ok(id)
}

/// Build the error for an ID that fails validation.
#[cold]
#[inline(never)]
fn invalid_id(kind: &str, context: &str, e: &dyn std::fmt::Display) -> Error {
    StorageError::CorruptedData(format!("Invalid {kind} ID in WAL {context}: {e}")).into()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod regression_tests;

#[cfg(test)]
mod fuzz_tests;

#[cfg(test)]
mod sentry_tests;
