//! Index loading and directory management.

use std::fs;
use std::path::{Path, PathBuf};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Mutex;
use std::sync::{Arc, Weak};

use arc_swap::ArcSwapOption;

use super::common::IndexKeyring;
use super::error::Result;
use super::formats::IndexManifest;
use super::manifest::{load_manifest_with_keyring, save_manifest_with_keyring};
use super::strings::{
    FileSpace, InternerRemap, load_string_interner_with_keyring, save_string_table_with_keyring,
};
use crate::encryption::cipher::Cipher;
use crate::storage::wal::LSN;
use crate::storage::wal::flush_coordinator::FlushCoordinator;

/// Manages index persistence directory structure.
pub struct IndexPersistenceManager {
    /// Base directory for all index files
    base_path: PathBuf,
    /// Optional key-version-addressable cipher set for encryption-at-rest of
    /// index files (Issue #481 single-generation; Issue #488 rotation).
    /// `None` means indexes are persisted/read as plaintext (default,
    /// back-compatible). When `Some`, files are written with the encrypted
    /// index header stamped with the keyring's current `key_version`, and read
    /// back by dispatching on each file's header `key_version` (so a mix of
    /// old- and new-key files during a rotation reads correctly). A legacy
    /// plaintext file is still read correctly via header sniffing.
    ///
    /// The cell is an [`ArcSwapOption`] so a keyring can be **installed at
    /// runtime** (`None` -> `Some`, Issue #3708) into a live plaintext manager —
    /// the index-tier mirror of the WAL's `install_wal_keyring` seam (#3669) and
    /// the cold tier's
    /// [`install_cold_keyring`](crate::storage::redb_cold_storage::RedbColdStorage::install_cold_keyring)
    /// (#3733) — without reopening. Every persist/load path `load()`s it
    /// lock-free through [`Self::keyring`], so an install is observed atomically
    /// and never as a torn read; the install itself is serialized by
    /// [`install_lock`](Self::install_lock).
    keyring: ArcSwapOption<IndexKeyring>,
    /// Serializes runtime keyring installs (Issue #3708) so two concurrent
    /// installers cannot both observe the cell as `None`, both pass the presence
    /// check, and both store -- the second silently replacing the first keyring.
    /// Held for the entire [`install_index_keyring`](Self::install_index_keyring)
    /// body (presence check + store) so a second concurrent installer blocks,
    /// then observes `Some`, and returns the existing rejection `Err`. A private
    /// LEAF taken only at the top of install; the hot persist/load paths never
    /// touch it, and the install body acquires no other AletheiaDB primitive
    /// while holding it (CLAUDE.md lock order).
    #[cfg(not(target_arch = "wasm32"))]
    install_lock: Mutex<()>,
    /// The string table of this directory, in file order (Issue #4021). Every
    /// index file of the directory stores positions in it, never live ids. A
    /// private leaf: a holder takes no other AletheiaDB lock.
    file_space: parking_lot::Mutex<FileSpace>,
    /// The log of this database. It deletes only segments below the LSN of the
    /// manifest on disk, so each manifest save publishes that LSN to it. The
    /// lock also makes one manifest save at a time, so the published LSN is that
    /// of the file. Below it are only the leaf locks of the log.
    log: parking_lot::Mutex<Weak<FlushCoordinator>>,
    /// Held for a whole save. See [`Self::lock_saves`].
    save_lock: parking_lot::Mutex<()>,
    /// Which files a save writes. A private leaf.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) layout: parking_lot::RwLock<super::incremental::Layout>,
}

impl IndexPersistenceManager {
    /// Create a new persistence manager (no encryption).
    pub fn new(base_path: impl Into<PathBuf>) -> Self {
        Self {
            base_path: base_path.into(),
            keyring: ArcSwapOption::empty(),
            #[cfg(not(target_arch = "wasm32"))]
            install_lock: Mutex::new(()),
            file_space: parking_lot::Mutex::new(FileSpace::default()),
            log: parking_lot::Mutex::default(),
            save_lock: parking_lot::Mutex::default(),
            #[cfg(not(target_arch = "wasm32"))]
            layout: parking_lot::RwLock::default(),
        }
    }

    /// Create a new persistence manager with an optional index cipher.
    ///
    /// Passing `None` is equivalent to [`IndexPersistenceManager::new`]. A
    /// `Some(cipher)` builds a single-generation keyring (the non-rotation
    /// path), byte-for-byte identical to Issue #481.
    pub fn with_cipher(
        base_path: impl Into<PathBuf>,
        index_cipher: Option<Arc<dyn Cipher>>,
    ) -> Self {
        Self {
            base_path: base_path.into(),
            keyring: ArcSwapOption::new(index_cipher.map(|c| Arc::new(IndexKeyring::single(c)))),
            #[cfg(not(target_arch = "wasm32"))]
            install_lock: Mutex::new(()),
            file_space: parking_lot::Mutex::new(FileSpace::default()),
            log: parking_lot::Mutex::default(),
            save_lock: parking_lot::Mutex::default(),
            #[cfg(not(target_arch = "wasm32"))]
            layout: parking_lot::RwLock::default(),
        }
    }

    /// Like [`Self::with_cipher`] but PROVISIONS the single-generation keyring's
    /// write-stamp version to `key_version` (Issue #488 version-provisioning).
    ///
    /// The durable `open()` path resolves `key_version` from the max on-disk key
    /// version (index-file AEIX headers folded with WAL segment headers) so a
    /// rotated-then-reopened database reports the correct
    /// [`current_version`](super::common::IndexKeyring::current_version) instead
    /// of a hard-coded 1. Reads stay `match_any` (the sole cipher decrypts every
    /// header version, byte-identical to [`Self::with_cipher`]); only the
    /// stamped/reported version differs. Passing `None` is plaintext (no
    /// keyring), exactly like [`Self::with_cipher`].
    pub fn with_cipher_versioned(
        base_path: impl Into<PathBuf>,
        index_cipher: Option<Arc<dyn Cipher>>,
        key_version: u32,
    ) -> Self {
        Self {
            base_path: base_path.into(),
            keyring: ArcSwapOption::new(
                index_cipher.map(|c| Arc::new(IndexKeyring::single_versioned(c, key_version))),
            ),
            #[cfg(not(target_arch = "wasm32"))]
            install_lock: Mutex::new(()),
            file_space: parking_lot::Mutex::new(FileSpace::default()),
            log: parking_lot::Mutex::default(),
            save_lock: parking_lot::Mutex::default(),
            #[cfg(not(target_arch = "wasm32"))]
            layout: parking_lot::RwLock::default(),
        }
    }

    /// Create a new persistence manager with an explicit
    /// [`IndexKeyring`](super::common::IndexKeyring) (Issue #488 key rotation).
    /// Test-only: production builds the manager via [`Self::with_cipher`] and
    /// mutates the shared keyring in place during rotation.
    #[cfg(test)]
    pub(crate) fn with_keyring(
        base_path: impl Into<PathBuf>,
        keyring: Option<IndexKeyring>,
    ) -> Self {
        Self {
            base_path: base_path.into(),
            keyring: ArcSwapOption::new(keyring.map(Arc::new)),
            #[cfg(not(target_arch = "wasm32"))]
            install_lock: Mutex::new(()),
            file_space: parking_lot::Mutex::new(FileSpace::default()),
            log: parking_lot::Mutex::default(),
            save_lock: parking_lot::Mutex::default(),
            #[cfg(not(target_arch = "wasm32"))]
            layout: parking_lot::RwLock::default(),
        }
    }

    /// The index keyring, if encryption-at-rest is enabled.
    ///
    /// Returns an **owned** clone of the keyring (a cheap `Arc`-bump — the
    /// [`IndexKeyring`] is `Arc<RwLock<..>>`-backed, so the clone shares the same
    /// generations and observes concurrent `add_generation`/`retire`). The cell
    /// is `load()`ed lock-free, so a concurrent runtime install (Issue #3708) is
    /// observed atomically as either the old `None` or the fully-valid `Some`,
    /// never a torn read. Callers passing the keyring into a
    /// `*_with_keyring(Option<&IndexKeyring>)` persist/load fn use
    /// `keyring().as_ref()`.
    pub(crate) fn keyring(&self) -> Option<IndexKeyring> {
        self.keyring.load_full().map(|arc| (*arc).clone())
    }

    /// Install an index keyring into a live plaintext manager at runtime
    /// (Issue #3708): the `None` -> `Some` transition that flips
    /// encryption-at-rest on **without reopening** the database. The index-tier
    /// mirror of the WAL's `install_wal_keyring` (#3669) and the cold tier's
    /// [`install_cold_keyring`](crate::storage::redb_cold_storage::RedbColdStorage::install_cold_keyring)
    /// (#3733) seams. Unlike the WAL there is no on-disk seal step — the index
    /// header is per-file and sniffed on read, so pre-install plaintext files
    /// keep reading correctly and post-install writes are AEIX-encrypted.
    ///
    /// Installing the keyring alone does **not** retroactively encrypt
    /// already-persisted plaintext index files; the hot-live enable driver runs
    /// a separate wrap pass (`reencrypt`) after installing. Presence is a
    /// one-way transition: key rotation extends an already-installed keyring via
    /// its shared `add_generation` handle, not this seam.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::IndexKeyringAlreadyInstalled`] if a keyring is
    /// already installed (a double-install) — a caller precondition failure the
    /// MCP surface maps to `FAILED_PRECONDITION` (non-retriable), never a silent
    /// replace.
    ///
    /// [`StorageError::IndexKeyringAlreadyInstalled`]:
    /// crate::core::error::StorageError::IndexKeyringAlreadyInstalled
    // The production consumer is the hot-live plaintext -> encrypted enable
    // engine (Issue #3708), which drives this from `enable_encryption` after the
    // WAL's `install_wal_keyring` and the index plaintext -> `AEIX` wrap pass,
    // mirroring the WAL/cold seams.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn install_index_keyring(
        &self,
        keyring: IndexKeyring,
    ) -> crate::core::error::Result<()> {
        // Serialize the ENTIRE install -- presence check + store -- under a
        // dedicated leaf mutex. Without it two concurrent installers could both
        // observe `None`, both pass the check, and both store, the second
        // silently replacing the first keyring.
        let _install_guard = self.install_lock.lock().unwrap_or_else(|e| e.into_inner());

        // Reject a double-install: presence is a one-way None -> Some transition.
        if self.keyring.load().is_some() {
            return Err(
                crate::core::error::StorageError::IndexKeyringAlreadyInstalled {
                    reason: "an index keyring is already installed; runtime install only \
                         supports the plaintext -> encrypted (None -> Some) transition \
                         (key rotation extends the keyring via add_generation)"
                        .to_string(),
                }
                .into(),
            );
        }

        self.keyring.store(Some(Arc::new(keyring)));
        Ok(())
    }

    /// Get the base path.
    pub fn base_path(&self) -> &Path {
        &self.base_path
    }

    /// Get the indexes directory path.
    pub fn indexes_path(&self) -> PathBuf {
        self.base_path.join("indexes")
    }

    /// Get the manifest file path.
    pub fn manifest_path(&self) -> PathBuf {
        self.indexes_path().join("manifest.idx")
    }

    /// Get the string interner file path.
    pub fn interner_path(&self) -> PathBuf {
        self.indexes_path().join("strings").join("interner.idx")
    }

    /// Get the graph index directory path.
    pub fn graph_path(&self) -> PathBuf {
        self.indexes_path().join("graph")
    }

    /// Get the temporal index directory path.
    pub fn temporal_path(&self) -> PathBuf {
        self.indexes_path().join("temporal")
    }

    /// Get the vector index directory for a property.
    pub fn vector_path(&self, property_name: &str) -> PathBuf {
        self.indexes_path().join("vector").join(property_name)
    }

    /// Get the path of the replicated unique-constraint set (Issue #4160).
    pub(crate) fn replicated_constraints_path(&self) -> PathBuf {
        self.indexes_path().join("replicated_constraints.idx")
    }

    /// Ensure all required directories exist.
    pub fn ensure_directories(&self) -> Result<()> {
        fs::create_dir_all(self.indexes_path().join("strings"))?;
        fs::create_dir_all(self.graph_path())?;
        fs::create_dir_all(self.temporal_path())?;
        fs::create_dir_all(self.indexes_path().join("vector"))?;
        Ok(())
    }

    /// Check if indexes exist on disk.
    pub fn indexes_exist(&self) -> bool {
        self.manifest_path().exists()
    }

    /// Load all indexes from disk.
    ///
    /// Load order:
    /// 1. String interner first (if exists) - required for all other indexes
    /// 2. Manifest (if exists)
    /// 3. Other indexes can be loaded in parallel after this
    ///
    /// # Resilient Recovery
    ///
    /// This function is designed for best-effort recovery from partial save failures.
    /// If the manifest is missing but the string interner exists, we still load the
    /// interner so that graph/temporal restoration can proceed. This handles the case
    /// where a crash occurred after saving indexes but before saving the manifest.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The manifest file is missing AND no other index files exist
    /// - Failed to load or restore string interner
    /// - Failed to load manifest (if it exists)
    pub fn load_manifest_and_strings(&self) -> Result<IndexManifest> {
        let (manifest, remap) = self.load_manifest_and_strings_with_remap()?;
        remap.intern_all();
        Ok(manifest)
    }

    /// Load the manifest and restore the string interner, returning the
    /// file-id -> live-id [`InternerRemap`] alongside the manifest.
    ///
    /// This is the Issue #3490-aware entry point: callers that go on to restore
    /// the graph and/or temporal indexes (e.g. `load_indexes_startup`) MUST use
    /// this variant and translate the loaded index data through the returned
    /// remap (see [`InternerRemap::remap_graph_index_data`] /
    /// [`InternerRemap::remap_temporal_index_data`]) before resolving any
    /// persisted interner id. The plain [`Self::load_manifest_and_strings`]
    /// wrapper discards the remap and is only safe for callers that do not
    /// resolve persisted interner ids afterward, or that restore against a
    /// pristine interner (where the remap is identity).
    ///
    /// When no interner file exists, the returned remap is
    /// [`InternerRemap::identity`] (ids pass through unchanged), preserving the
    /// legacy behavior for that best-effort path.
    pub fn load_manifest_and_strings_with_remap(&self) -> Result<(IndexManifest, InternerRemap)> {
        // 1. Load and restore string interner FIRST (if it exists)
        // This must happen before manifest check to enable recovery when manifest is missing
        // but other index files exist (partial save failure scenario)
        let interner_path = self.interner_path();
        let (interner_was_loaded, remap) = if interner_path.exists() {
            // Decrypt the persisted interner with the configured index cipher
            // (Issue #481). The caller threads the file-id -> live-id remap
            // (Issue #3490) through the graph / temporal index data, and that
            // interns the names.
            let interner_data =
                load_string_interner_with_keyring(&interner_path, self.keyring().as_ref())?;
            let remap = InternerRemap::from_file(interner_data.strings);
            // Later saves keep each string at its file position, so the
            // index files on disk keep their meaning (Issue #4021).
            self.file_space.lock().settle(&remap, false);
            (true, remap)
        } else {
            (false, InternerRemap::identity())
        };

        // 2. Check if manifest exists
        let manifest_path = self.manifest_path();
        if !manifest_path.exists() {
            // Manifest is missing. If we loaded the interner, we can attempt recovery.
            if interner_was_loaded {
                // Return a default manifest - best-effort recovery mode
                // The caller (load_indexes_startup) will attempt to load individual index files
                eprintln!(
                    "Warning: Manifest missing but string interner exists - attempting best-effort recovery"
                );
                return Ok((super::formats::IndexManifest::new(0), remap));
            }

            // No manifest and no interner. With no graph or temporal index
            // either, this is the first open of a new path: the caller treats
            // `MissingIndex` as not-found and stays quiet. Index files without
            // a manifest or interner are a partial save, so say so here.
            if self.graph_path().join("adjacency.idx").exists()
                || self.temporal_path().join("versions.idx").exists()
            {
                eprintln!(
                    "Warning: Manifest and string interner missing but index files exist - restoring without them"
                );
            }
            return Err(super::error::IndexPersistenceError::MissingIndex {
                name: "manifest.idx".to_string(),
            });
        }

        // 3. Load manifest
        let manifest = load_manifest_with_keyring(&manifest_path, self.keyring().as_ref())?;

        Ok((manifest, remap))
    }

    /// Records that the index files of the directory went through `remap`.
    ///
    /// With `all_loaded`, strings that none of them uses leave the table of the
    /// directory. See [`FileSpace::settle`].
    pub(crate) fn settle_strings(&self, remap: &InternerRemap, all_loaded: bool) {
        if !remap.is_identity() {
            self.file_space.lock().settle(remap, all_loaded);
        }
    }

    /// Wait for a running save, and keep other saves out.
    ///
    /// Take it before the applied watermark is read. Without it, a slow save
    /// can put its older file over the file of a later save, while the manifest
    /// has the LSN of the later one. Recovery would then skip the commits
    /// between the two.
    ///
    /// It comes before every lock of a commit. It is not reentrant.
    pub(crate) fn lock_saves(&self) -> parking_lot::MutexGuard<'_, ()> {
        self.save_lock.lock()
    }

    /// The LSN of the manifest on disk, before anything else is loaded.
    ///
    /// Returns `None` if there is no readable manifest.
    pub(crate) fn manifest_lsn_on_disk(&self) -> Option<u64> {
        let path = self.manifest_path();
        if !path.exists() {
            return None;
        }
        load_manifest_with_keyring(&path, self.keyring().as_ref())
            .ok()
            .map(|manifest| manifest.lsn)
    }

    /// Save the manifest.
    pub fn save_manifest(&self, manifest: &IndexManifest) -> Result<()> {
        self.ensure_directories()?;
        // A version of AletheiaDB that does not know the sorted files warns
        // about this number. Without it, it takes the directory for empty.
        #[cfg(not(target_arch = "wasm32"))]
        let sorted = self.incremental().map(|_| {
            let mut manifest = manifest.clone();
            manifest.version = super::MANIFEST_VERSION_SORTED;
            manifest
        });
        #[cfg(not(target_arch = "wasm32"))]
        let manifest = sorted.as_ref().unwrap_or(manifest);
        let one_save_at_a_time = self.log.lock();
        let log = one_save_at_a_time.upgrade();
        // A failed save can leave either manifest on disk, so the lower LSN
        // holds until the save is done.
        if let Some(log) = &log {
            log.snapshot_lsn().lower_to(LSN(manifest.lsn));
        }
        save_manifest_with_keyring(manifest, &self.manifest_path(), self.keyring().as_ref())?;
        if let Some(log) = &log {
            log.snapshot_lsn().set(LSN(manifest.lsn));
            // The save is good without the deletion. The next one tries again.
            if let Err(e) = log.cleanup_old_segments() {
                crate::storage::wal::log_wal_diagnostic(&format!(
                    "Old WAL segments stay after an index save: {e}"
                ));
            }
        }
        Ok(())
    }

    /// Let `log` delete the segments that each later manifest save covers.
    pub(crate) fn shrink_after_saves(&self, log: &Arc<FlushCoordinator>) {
        *self.log.lock() = Arc::downgrade(log);
    }

    /// Save the string interner, returning the exact number of strings written.
    ///
    /// The file keeps every string of the file on disk at its position and
    /// appends the live strings that it lacks (Issue #4021). So an index file
    /// that an earlier process saved still resolves after this save.
    pub fn save_string_interner(&self) -> Result<u64> {
        self.ensure_directories()?;
        let mut space = self.file_space.lock();
        self.seed_file_space(&mut space);
        space.extend_from_live();
        self.write_file_space(&mut space)
    }

    /// Writes `space` as the interner file, returning its string count.
    fn write_file_space(&self, space: &mut FileSpace) -> Result<u64> {
        let count = save_string_table_with_keyring(
            &space.data(),
            &self.interner_path(),
            self.keyring().as_ref(),
        )?;
        space.mark_saved();
        Ok(count)
    }

    /// The remap from live interner ids to the file ids of this directory.
    ///
    /// Apply it to graph, temporal and temporal adjacency data before they
    /// are written (Issue #4021). When a live string is not in the interner
    /// file yet, this saves the file first, so a written id always resolves.
    pub(crate) fn live_to_file_remap(&self) -> Result<InternerRemap> {
        let mut space = self.file_space.lock();
        self.seed_file_space(&mut space);
        space.extend_from_live();
        if space.has_unsaved() {
            self.ensure_directories()?;
            self.write_file_space(&mut space)?;
        }
        Ok(space.live_to_file())
    }

    /// Reads the interner file on disk into `space` once. A manager that did
    /// not load the directory still keeps the positions of its files. A
    /// missing or unreadable file seeds an empty table, as before.
    fn seed_file_space(&self, space: &mut FileSpace) {
        if space.is_seeded() {
            return;
        }
        let strings =
            load_string_interner_with_keyring(&self.interner_path(), self.keyring().as_ref())
                .map(|data| data.strings)
                .unwrap_or_default();
        space.seed(strings.into_iter().map(Arc::from));
    }
}

#[cfg(test)]
mod tests;
