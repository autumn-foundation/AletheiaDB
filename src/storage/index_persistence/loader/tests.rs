use super::*;
use crate::core::GLOBAL_INTERNER;
use tempfile::tempdir;

fn enc_cipher(seed: u8) -> Arc<dyn Cipher> {
    use crate::encryption::Aes256GcmCipher;
    use zeroize::Zeroizing;
    let mut key = Zeroizing::new([0u8; 32]);
    key[0] = seed;
    Arc::new(Aes256GcmCipher::new(&key))
}

#[test]
fn manager_load_path_dispatches_on_key_version_in_mixed_dir() {
    // Issue #488: the manager's load path must read a MIX of old-key and
    // new-key index files via keyring dispatch. We write the interner under
    // the OLD key (v1) and the manifest under the NEW key (v2), then load
    // both through a two-generation keyring manager.
    let dir = tempdir().unwrap();
    let (old, new) = (enc_cipher(0xE1), enc_cipher(0xE2));

    GLOBAL_INTERNER.intern("mixed_dir_label").unwrap();

    // Interner: OLD key, key_version 1.
    let mgr_old = IndexPersistenceManager::with_cipher(dir.path(), Some(old.clone()));
    mgr_old.save_string_interner().unwrap();

    // Manifest: NEW key, key_version 2 (strict single-gen keyring at v2).
    let ring_new = IndexKeyring::single_versioned(new.clone(), 2);
    let mgr_new = IndexPersistenceManager::with_keyring(dir.path(), Some(ring_new));
    mgr_new.save_manifest(&IndexManifest::new(4242)).unwrap();

    // Sanity: the two files really are stamped with different key_versions.
    let manifest_raw = std::fs::read(mgr_old.manifest_path()).unwrap();
    let interner_raw = std::fs::read(mgr_old.interner_path()).unwrap();
    assert_eq!(
        super::super::common::index_file_key_version(&manifest_raw),
        Some(2)
    );
    assert_eq!(
        super::super::common::index_file_key_version(&interner_raw),
        Some(1)
    );

    // A two-generation keyring (old v1 + new v2, current v2) loads BOTH.
    let ring_mixed = IndexKeyring::single_versioned(old, 1);
    ring_mixed.add_generation(2, new);
    let mgr_mixed = IndexPersistenceManager::with_keyring(dir.path(), Some(ring_mixed));
    let manifest = mgr_mixed.load_manifest_and_strings().unwrap();
    assert_eq!(manifest.lsn, 4242, "new-key manifest read via dispatch");
}

#[test]
fn test_persistence_manager_paths() {
    let dir = tempdir().unwrap();
    let manager = IndexPersistenceManager::new(dir.path());

    assert_eq!(manager.indexes_path(), dir.path().join("indexes"));
    assert_eq!(
        manager.manifest_path(),
        dir.path().join("indexes").join("manifest.idx")
    );
    assert_eq!(
        manager.vector_path("embedding"),
        dir.path().join("indexes").join("vector").join("embedding")
    );
}

#[test]
fn test_ensure_directories() {
    let dir = tempdir().unwrap();
    let manager = IndexPersistenceManager::new(dir.path());

    manager.ensure_directories().unwrap();

    assert!(manager.indexes_path().join("strings").exists());
    assert!(manager.graph_path().exists());
    assert!(manager.temporal_path().exists());
}

#[test]
fn test_save_and_load_manifest() {
    let dir = tempdir().unwrap();
    let manager = IndexPersistenceManager::new(dir.path());

    // Intern some strings first
    GLOBAL_INTERNER.intern("test_label").unwrap();

    // Save interner
    manager.save_string_interner().unwrap();

    // Save manifest
    let manifest = IndexManifest::new(100);
    manager.save_manifest(&manifest).unwrap();

    // Verify files exist
    assert!(manager.manifest_path().exists());
    assert!(manager.interner_path().exists());

    // Load back
    let loaded = manager.load_manifest_and_strings().unwrap();
    assert_eq!(loaded.lsn, 100);
}

// ── Issue #3708: runtime keyring-install seam ──────────────────────────────

/// The `None -> Some` runtime install flips encryption-at-rest on a live
/// plaintext manager: post-install index writes carry the `AEIX` header,
/// while pre-install plaintext files still read back (header sniffing).
#[test]
fn install_index_keyring_none_to_some_transition() {
    use crate::storage::index_persistence::common::is_encrypted_index;

    let dir = tempdir().unwrap();

    // A plaintext-opened manager reports no keyring and writes cleartext.
    let manager = IndexPersistenceManager::new(dir.path());
    assert!(
        manager.keyring().is_none(),
        "a plain manager has no keyring"
    );

    GLOBAL_INTERNER.intern("install_seam_label").unwrap();
    manager.save_string_interner().unwrap();
    manager.save_manifest(&IndexManifest::new(11)).unwrap();

    // Pre-install files are plaintext at rest.
    let interner_raw = std::fs::read(manager.interner_path()).unwrap();
    assert!(
        !is_encrypted_index(&interner_raw),
        "pre-install interner must be plaintext at rest"
    );

    // Install a keyring at runtime (the plaintext -> encrypted enable seam).
    manager
        .install_index_keyring(IndexKeyring::single(enc_cipher(0x51)))
        .unwrap();
    assert!(
        manager.keyring().is_some(),
        "installing a keyring must flip the manager to encrypted"
    );

    // A manifest written AFTER the install is AEIX-encrypted at rest.
    manager.save_manifest(&IndexManifest::new(22)).unwrap();
    let manifest_raw = std::fs::read(manager.manifest_path()).unwrap();
    assert!(
        is_encrypted_index(&manifest_raw),
        "post-install manifest must be AEIX-encrypted at rest (found plaintext)"
    );

    // A runtime install must encrypt MORE than just the manifest: re-saving
    // the string interner after the install (the same re-save the manifest
    // gets) must also carry the AEIX header, proving the keyring is threaded
    // through every persist path — not just the manifest write.
    manager.save_string_interner().unwrap();
    let interner_raw_post = std::fs::read(manager.interner_path()).unwrap();
    assert!(
        is_encrypted_index(&interner_raw_post),
        "post-install string interner must be AEIX-encrypted at rest (found plaintext)"
    );

    // The now-encrypted manifest and re-saved interner both round-trip
    // through the installed keyring (header sniffing selects the encrypted
    // read path for each).
    let manifest = manager.load_manifest_and_strings().unwrap();
    assert_eq!(
        manifest.lsn, 22,
        "post-install encrypted manifest must round-trip"
    );
}

/// Fail-closed double-install: installing when a keyring is already present is
/// rejected with `IndexKeyringAlreadyInstalled` (never a silent replace), and
/// data written under the first keyring still decrypts afterward.
#[test]
fn install_index_keyring_twice_is_rejected() {
    use crate::core::error::{Error, StorageError};

    let dir = tempdir().unwrap();
    let manager = IndexPersistenceManager::new(dir.path());

    // Install the first keyring and persist a manifest under it.
    manager
        .install_index_keyring(IndexKeyring::single(enc_cipher(0x11)))
        .unwrap();
    GLOBAL_INTERNER.intern("twice_label").unwrap();
    manager.save_manifest(&IndexManifest::new(7)).unwrap();

    // A second install with a DIFFERENT cipher must be rejected, not applied.
    let err = manager
        .install_index_keyring(IndexKeyring::single(enc_cipher(0x22)))
        .expect_err("a second install must be rejected, not silently applied");
    assert!(
        matches!(
            err,
            Error::Storage(StorageError::IndexKeyringAlreadyInstalled { .. })
        ),
        "double-install must return IndexKeyringAlreadyInstalled, got: {err:?}"
    );

    // Still encrypted under the FIRST keyring: had the 0x22 keyring silently
    // replaced it, the 0x11-encrypted manifest would fail to decrypt.
    assert!(manager.keyring().is_some());
    let manifest = manager.load_manifest_and_strings().unwrap();
    assert_eq!(
        manifest.lsn, 7,
        "a rejected double-install must not lose (or re-key) existing data"
    );
}

/// Torn-read-free atomic visibility of the install across concurrent readers.
/// The `ArcSwapOption` presence cell makes a *literal* torn read structurally
/// impossible (a load atomically observes the whole pointer), so what this
/// test actually validates is cross-thread STORE VISIBILITY: while one thread
/// installs, concurrent loaders read `keyring()` and must always see either
/// the old `None` or a fully-valid `Some` (a resolvable current generation),
/// never a partial/half-published state. The saw_none/saw_some records prove
/// the `None -> Some` store is actually made visible across threads.
/// (Name kept aligned with the WAL/cold sibling tests.)
#[test]
fn install_index_keyring_no_torn_reads_on_cell() {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicBool, Ordering as AtOrd};

    let dir = tempdir().unwrap();
    let manager = Arc::new(IndexPersistenceManager::new(dir.path()));

    let loaders = 6usize;
    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(loaders + 1));

    let mut handles = Vec::new();
    for _ in 0..loaders {
        let manager = Arc::clone(&manager);
        let stop = Arc::clone(&stop);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let mut saw_none = false;
            let mut saw_some = false;
            barrier.wait();
            while !stop.load(AtOrd::Relaxed) {
                match manager.keyring() {
                    Some(k) => {
                        saw_some = true;
                        // Any observed keyring must be fully constructed: an
                        // installed keyring always resolves a current cipher.
                        assert!(
                            k.current().is_some(),
                            "an installed keyring must resolve a current generation"
                        );
                    }
                    None => saw_none = true,
                }
            }
            (saw_none, saw_some)
        }));
    }

    barrier.wait();
    // Let loaders observe the pre-install `None` before the store flips it.
    std::thread::sleep(std::time::Duration::from_millis(5));
    manager
        .install_index_keyring(IndexKeyring::single(enc_cipher(0x71)))
        .unwrap();
    // Keep loaders running long enough to observe the post-install `Some`.
    std::thread::sleep(std::time::Duration::from_millis(5));
    stop.store(true, AtOrd::Relaxed);

    let mut any_saw_none = false;
    let mut any_saw_some = false;
    for h in handles {
        let (saw_none, saw_some) = h.join().unwrap();
        any_saw_none |= saw_none;
        any_saw_some |= saw_some;
    }
    assert!(
        any_saw_none,
        "loaders must have observed the pre-install None state"
    );
    assert!(
        any_saw_some,
        "loaders must have observed the post-install Some state \
             (proving the store is seen across threads)"
    );
    assert!(
        manager.keyring().is_some(),
        "install must be visible after the store"
    );
}

/// Concurrent double-install TOCTOU: two threads race `install_index_keyring`
/// on the same manager. Without the install lock both could observe `None`,
/// both pass the presence check, and both store — the second silently
/// replacing the first. With the lock, EXACTLY one returns `Ok` and one
/// returns `Err`, and the manager ends encrypted.
#[test]
fn install_index_keyring_concurrent_double_install_rejected() {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering as AtOrd};

    let dir = tempdir().unwrap();
    let manager = Arc::new(IndexPersistenceManager::new(dir.path()));

    let ok_count = Arc::new(AtomicUsize::new(0));
    let err_count = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(2));

    let mut handles = Vec::new();
    for seed in [0x11u8, 0x22u8] {
        let manager = Arc::clone(&manager);
        let ok_count = Arc::clone(&ok_count);
        let err_count = Arc::clone(&err_count);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            match manager.install_index_keyring(IndexKeyring::single(enc_cipher(seed))) {
                Ok(()) => ok_count.fetch_add(1, AtOrd::Relaxed),
                Err(_) => err_count.fetch_add(1, AtOrd::Relaxed),
            };
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    assert_eq!(
        ok_count.load(AtOrd::Relaxed),
        1,
        "exactly one concurrent install must succeed"
    );
    assert_eq!(
        err_count.load(AtOrd::Relaxed),
        1,
        "exactly one concurrent install must be rejected"
    );
    assert!(
        manager.keyring().is_some(),
        "the survivor keyring must be installed"
    );
}

#[test]
fn first_open_of_an_empty_dir_reports_the_missing_manifest_as_not_found() {
    // Onramp: the first `AletheiaDB::open` of a new path has no index files
    // yet. The loader reports that as `MissingIndex { "manifest.idx" }`, and
    // `load_indexes_startup` prints a warning for every error that is not
    // `is_not_found()`. The README's first program printed
    // "Warning: Failed to load manifest" on every first run.
    let dir = tempdir().unwrap();
    let mgr = IndexPersistenceManager::new(dir.path());

    let err = mgr.load_manifest_and_strings_with_remap().unwrap_err();

    assert!(
        matches!(&err, super::super::error::IndexPersistenceError::MissingIndex { name } if name == "manifest.idx"),
        "unexpected error: {err}"
    );
    assert!(
        err.is_not_found(),
        "first run must read as not-found: {err}"
    );
}

#[test]
fn index_files_without_manifest_or_interner_still_report_missing_manifest() {
    // A partial save (graph index on disk, no manifest, no interner) takes the
    // same `MissingIndex` path but warns, because it is not a first run.
    let dir = tempdir().unwrap();
    let mgr = IndexPersistenceManager::new(dir.path());
    fs::create_dir_all(mgr.graph_path()).unwrap();
    fs::write(mgr.graph_path().join("adjacency.idx"), b"partial").unwrap();

    let err = mgr.load_manifest_and_strings_with_remap().unwrap_err();

    assert!(
        matches!(&err, super::super::error::IndexPersistenceError::MissingIndex { name } if name == "manifest.idx"),
        "unexpected error: {err}"
    );
}

/// A table that did not reach the disk is saved again before any index file
/// gets a remap that depends on it.
#[test]
fn remap_retries_an_interner_save_that_failed() {
    let dir = tempdir().unwrap();
    let mgr = IndexPersistenceManager::new(dir.path());
    let label = GLOBAL_INTERNER.intern("remap_retry_label").unwrap();

    // A directory in the place of the file makes the rename fail.
    fs::create_dir_all(mgr.interner_path()).unwrap();
    mgr.live_to_file_remap().unwrap_err();
    mgr.live_to_file_remap()
        .expect_err("the strings are still not on disk");

    fs::remove_dir(mgr.interner_path()).unwrap();
    let remap = mgr.live_to_file_remap().unwrap();
    let saved = load_string_interner_with_keyring(&mgr.interner_path(), None).unwrap();
    let position = remap.resolve(label.as_u32()).unwrap().as_u32() as usize;
    assert_eq!(saved.strings[position], "remap_retry_label");
}
