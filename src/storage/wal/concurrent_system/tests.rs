use super::*;
use crate::GLOBAL_INTERNER;
use crate::core::id::NodeId;
use crate::core::property::PropertyMap;
use crate::core::temporal::time;
use tempfile::tempdir;

fn create_test_operation(id: u64) -> WalOperation {
    WalOperation::CreateNode {
        version_id: None,
        node_id: NodeId::new(id).unwrap(),
        label: GLOBAL_INTERNER.intern(format!("Node{id}")).unwrap(),
        properties: PropertyMap::new(),
        valid_from: time::now(),
        provenance: None,
    }
}

// ── Issue #3799: abort record durability per mode ─────────────────────

fn abort_record_on_disk(wal: &ConcurrentWalSystem) -> bool {
    wal.read_from(LSN::initial())
        .unwrap()
        .iter()
        .any(|e| matches!(e.operation, WalOperation::AbortTx { .. }))
}

#[test]
fn abort_record_is_durable_in_synchronous_mode() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path())
        .with_durability_mode(DurabilityMode::Synchronous);
    let wal = ConcurrentWalSystem::new(config).unwrap();
    assert_eq!(
        wal.append_abort_record(1, LSN(1)),
        AbortRecordOutcome::Durable
    );
    assert!(abort_record_on_disk(&wal));
}

#[test]
fn abort_record_is_durable_in_group_commit_mode() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path()).with_durability_mode(
        DurabilityMode::GroupCommit {
            max_delay_ms: 2,
            max_batch_size: 8,
        },
    );
    let wal = ConcurrentWalSystem::new(config).unwrap();
    assert_eq!(
        wal.append_abort_record(1, LSN(1)),
        AbortRecordOutcome::Durable
    );
    assert!(abort_record_on_disk(&wal));
}

/// Issue #3799: `append_batch_and_commit` still returns the base LSN and,
/// in GroupCommit mode, the epoch to wait on.
#[test]
fn append_batch_and_commit_returns_base_lsn_and_epoch() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path()).with_durability_mode(
        DurabilityMode::GroupCommit {
            max_delay_ms: 2,
            max_batch_size: 8,
        },
    );
    let wal = ConcurrentWalSystem::new(config).unwrap();
    let first = wal.current_lsn();
    let (base, epoch) = wal
        .append_batch_and_commit(vec![create_test_operation(1), create_test_operation(2)])
        .unwrap();
    assert_eq!(base, Some(first));
    let epoch = epoch.expect("GroupCommit returns an epoch");
    wal.group_commit_coordinator()
        .unwrap()
        .wait_for_flush(epoch)
        .unwrap();
    assert_eq!(wal.read_from(LSN::initial()).unwrap().len(), 2);
}

#[test]
fn abort_record_is_not_confirmed_in_async_mode() {
    let dir = tempdir().unwrap();
    let config =
        ConcurrentWalSystemConfig::new(dir.path()).with_durability_mode(DurabilityMode::Async {
            flush_interval_ms: 5,
        });
    let wal = ConcurrentWalSystem::new(config).unwrap();
    match wal.append_abort_record(1, LSN(1)) {
        AbortRecordOutcome::NotConfirmed(why) => assert!(why.contains("fsync"), "{why}"),
        other => panic!("Async mode cannot confirm durability: {other:?}"),
    }
}

// ── Issue #3617: WAL DEK force-roll (dual-generation rotation) ────────

fn wal_test_cipher(seed: u8) -> Arc<dyn crate::encryption::cipher::Cipher> {
    use zeroize::Zeroizing;
    let key = Zeroizing::new([seed; 32]);
    Arc::new(crate::encryption::Aes256GcmCipher::new(&key))
}

fn encrypted_sync_config(
    dir: &std::path::Path,
    cipher: Arc<dyn crate::encryption::cipher::Cipher>,
) -> ConcurrentWalSystemConfig {
    let mut config = ConcurrentWalSystemConfig::new(dir);
    config.durability_mode = DurabilityMode::Synchronous;
    config.wal_cipher = Some(cipher);
    config
}

#[test]
fn force_roll_writes_new_generation_and_recovers_both() {
    let dir = tempdir().unwrap();
    let old_dek = wal_test_cipher(7);
    let new_dek = wal_test_cipher(9);
    let wal =
        ConcurrentWalSystem::new(encrypted_sync_config(dir.path(), Arc::clone(&old_dek))).unwrap();

    // Write a couple entries under the OLD generation (v16, key_version 1).
    wal.append(create_test_operation(1)).unwrap();
    wal.append(create_test_operation(2)).unwrap();

    // Force-roll: seal the old segment and start a new one under a NEW DEK
    // (key_version 2). The keyring flip runs inside the atomic hand-off.
    let ring = wal.wal_keyring().unwrap();
    let advance_cipher = Arc::clone(&new_dek);
    wal.seal_active_segment_for_rotation(move || {
        ring.add_generation(2, advance_cipher);
    })
    .unwrap();

    // Subsequent appends land in the fresh, new-generation segment.
    wal.append(create_test_operation(3)).unwrap();
    wal.append(create_test_operation(4)).unwrap();
    wal.flush().unwrap();

    // Recovery via the (now two-generation) keyring recovers every entry —
    // old segments under the old DEK, new under the new.
    let entries = wal.read_from(LSN::initial()).unwrap();
    let ids: Vec<u64> = entries
        .iter()
        .filter_map(|e| match &e.operation {
            WalOperation::CreateNode { node_id, .. } => Some(node_id.as_u64()),
            _ => None,
        })
        .collect();
    assert_eq!(
        ids,
        vec![1, 2, 3, 4],
        "all entries across both generations recover"
    );
}

/// Hammer appends from many threads WHILE a force-roll happens: every
/// acknowledged entry must recover (none lost) and decrypt (none unreadable),
/// proving the seal is atomic w.r.t. concurrent appenders (Issue #3617).
#[test]
fn append_hammer_across_force_roll_loses_nothing() {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicU64, Ordering as AtOrd};

    let dir = tempdir().unwrap();
    let old_dek = wal_test_cipher(7);
    let new_dek = wal_test_cipher(9);
    let mut config = ConcurrentWalSystemConfig::new(dir.path());
    config.durability_mode = DurabilityMode::GroupCommit {
        max_batch_size: 16,
        max_delay_ms: 2,
    };
    config.wal_cipher = Some(Arc::clone(&old_dek));
    let wal = Arc::new(ConcurrentWalSystem::new(config).unwrap());

    let threads = 4u64;
    let per_thread = 200u64;
    let next_id = Arc::new(AtomicU64::new(1));
    let barrier = Arc::new(Barrier::new(threads as usize + 1));

    let mut handles = Vec::new();
    for _ in 0..threads {
        let wal = Arc::clone(&wal);
        let next_id = Arc::clone(&next_id);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            for _ in 0..per_thread {
                let id = next_id.fetch_add(1, AtOrd::Relaxed);
                let (_lsn, handle) = wal
                    .wal
                    .append_with_handle(create_test_operation(id))
                    .unwrap();
                // Ensure the entry is flushed so nothing is stuck unflushed.
                let _ = wal.commit();
                // Bounded wait (Issue #3802); the result is ignored here
                // because this test only needs the flush to happen.
                let _ = handle.wait_timeout(std::time::Duration::from_secs(120));
            }
        }));
    }

    // Release the appenders, then force-roll partway through the storm.
    barrier.wait();
    std::thread::sleep(std::time::Duration::from_millis(3));
    let ring = wal.wal_keyring().unwrap();
    let advance_cipher = Arc::clone(&new_dek);
    wal.seal_active_segment_for_rotation(move || {
        ring.add_generation(2, advance_cipher);
    })
    .unwrap();

    for h in handles {
        h.join().unwrap();
    }
    wal.flush().unwrap();

    let total = threads * per_thread;
    let entries = wal.read_from(LSN::initial()).unwrap();
    let mut ids: Vec<u64> = entries
        .iter()
        .filter_map(|e| match &e.operation {
            WalOperation::CreateNode { node_id, .. } => Some(node_id.as_u64()),
            _ => None,
        })
        .collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(
        ids.len() as u64,
        total,
        "every acknowledged entry across the roll must recover (none lost, none unreadable)"
    );
    assert_eq!(*ids.first().unwrap(), 1);
    assert_eq!(*ids.last().unwrap(), total);
}

// ── Issue #3616 PR2: runtime WAL keyring install (plaintext → encrypted) ──

// NOTE: `seed` is a CIPHER SEED (distinguishes one test cipher's key bytes
// from another), NOT a key_version. `WalKeyring::single` always stamps
// INITIAL_WAL_KEY_VERSION (== 1) as the on-disk key_version regardless of the
// seed, which is why T3 asserts the post-install cohort is "key_version 1".
fn wal_keyring(seed: u8) -> crate::encryption::wal_encryption::WalKeyring {
    crate::encryption::wal_encryption::WalKeyring::single(wal_test_cipher(seed))
}

fn recovered_ids(entries: &[crate::storage::wal::WalEntry]) -> Vec<u64> {
    entries
        .iter()
        .filter_map(|e| match &e.operation {
            WalOperation::CreateNode { node_id, .. } => Some(node_id.as_u64()),
            _ => None,
        })
        .collect()
}

/// T1 — None→Some transition: a fresh plaintext WAL reports `is_encrypted()
/// == false`; after `install_wal_keyring` it reports `true`; a record
/// appended after the install reads back correctly, and pre-install records
/// still recover (mixed plaintext/encrypted directory).
#[test]
fn install_keyring_none_to_some_transition() {
    let dir = tempdir().unwrap();
    let mut config = ConcurrentWalSystemConfig::new(dir.path());
    config.durability_mode = DurabilityMode::Synchronous;
    let wal = ConcurrentWalSystem::new(config).unwrap();

    assert!(
        !wal.is_encrypted(),
        "a fresh plaintext WAL must not be encrypted"
    );
    wal.append(create_test_operation(1)).unwrap();
    wal.append(create_test_operation(2)).unwrap();

    wal.install_wal_keyring(wal_keyring(7)).unwrap();
    assert!(
        wal.is_encrypted(),
        "installing a keyring must flip the WAL to encrypted"
    );

    // A record appended after the install lands in the fresh encrypted
    // segment and must read back correctly.
    wal.append(create_test_operation(3)).unwrap();
    wal.flush().unwrap();

    let entries = wal.read_from(LSN::initial()).unwrap();
    assert_eq!(
        recovered_ids(&entries),
        vec![1, 2, 3],
        "pre-install plaintext and post-install encrypted records both recover in order"
    );
}

/// T2 — concurrent appenders during install lose nothing. N appender threads
/// hammer while one thread installs a keyring mid-storm (mirrors
/// `append_hammer_across_force_roll_loses_nothing`). Every acknowledged
/// append must recover, none lost, none unreadable, no hang.
#[test]
fn install_keyring_during_concurrent_appends_loses_nothing() {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicU64, Ordering as AtOrd};

    let dir = tempdir().unwrap();
    let mut config = ConcurrentWalSystemConfig::new(dir.path());
    config.durability_mode = DurabilityMode::GroupCommit {
        max_batch_size: 16,
        max_delay_ms: 2,
    };
    // Starts PLAINTEXT — the install flips it to encrypted mid-storm.
    let wal = Arc::new(ConcurrentWalSystem::new(config).unwrap());

    let threads = 4u64;
    let per_thread = 200u64;
    let next_id = Arc::new(AtomicU64::new(1));
    let barrier = Arc::new(Barrier::new(threads as usize + 1));

    let mut handles = Vec::new();
    for _ in 0..threads {
        let wal = Arc::clone(&wal);
        let next_id = Arc::clone(&next_id);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            for _ in 0..per_thread {
                let id = next_id.fetch_add(1, AtOrd::Relaxed);
                let (_lsn, handle) = wal
                    .wal
                    .append_with_handle(create_test_operation(id))
                    .unwrap();
                let _ = wal.commit();
                // Bounded wait (Issue #3802); the result is ignored here
                // because this test only needs the flush to happen.
                let _ = handle.wait_timeout(std::time::Duration::from_secs(120));
            }
        }));
    }

    // Release the appenders, then install a keyring partway through.
    barrier.wait();
    std::thread::sleep(std::time::Duration::from_millis(3));
    wal.install_wal_keyring(wal_keyring(7)).unwrap();
    assert!(wal.is_encrypted());

    for h in handles {
        h.join().unwrap();
    }
    wal.flush().unwrap();

    let total = threads * per_thread;
    // In-process recovery via the live system's shared keyring cell (same
    // in-process limitation as `append_hammer_across_force_roll_loses_nothing`
    // — a full process-restart reopen is out of scope for this seam test).
    let entries = wal.read_from(LSN::initial()).unwrap();
    let mut ids = recovered_ids(&entries);
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(
        ids.len() as u64,
        total,
        "every acknowledged entry across the install must recover (none lost, none unreadable)"
    );
    assert_eq!(*ids.first().unwrap(), 1);
    assert_eq!(*ids.last().unwrap(), total);
}

/// T3 — install-then-roll ordering / mixed-format recovery. Records written
/// before install live in plaintext (v13) segments; records after install
/// live in encrypted (v16) segment(s). A full recovery reads BOTH cohorts
/// back correctly in order, and the on-disk directory really is mixed-format.
#[test]
fn install_keyring_mixed_format_recovery() {
    let dir = tempdir().unwrap();
    let mut config = ConcurrentWalSystemConfig::new(dir.path());
    config.durability_mode = DurabilityMode::Synchronous;
    let wal = ConcurrentWalSystem::new(config).unwrap();

    // Pre-install cohort → plaintext segment(s).
    for id in 1..=5 {
        wal.append(create_test_operation(id)).unwrap();
    }
    wal.flush().unwrap();
    assert!(
        !wal.all_segments_use_key_version(1),
        "pre-install segments must be plaintext (no key_version stamp)"
    );

    wal.install_wal_keyring(wal_keyring(9)).unwrap();

    // Post-install cohort → encrypted v16 segment(s).
    for id in 6..=10 {
        wal.append(create_test_operation(id)).unwrap();
    }
    wal.flush().unwrap();

    // The directory now holds BOTH plaintext and encrypted segments, so no
    // single key_version covers every segment.
    assert!(
        !wal.all_segments_use_key_version(1),
        "a mixed plaintext+encrypted directory is not wholly one key_version"
    );

    // POSITIVE proof the install actually produced an encrypted (v16) segment
    // on disk — not merely flipped the in-memory flag while still writing
    // plaintext. `!all_segments_use_key_version(1)` above is satisfied by the
    // surviving pre-install PLAINTEXT segments alone, so it cannot prove the
    // "mixed-format" claim; the max stamped key_version across the directory
    // being `Some(1)` requires at least one keyversioned v16 segment to exist.
    assert_eq!(
        crate::storage::wal::segment_reader::max_key_version_in_dir(dir.path()),
        Some(1),
        "the post-install cohort must be written as an encrypted v16 segment \
             stamped key_version 1 (INITIAL_WAL_KEY_VERSION), proving the mixed format"
    );

    let entries = wal.read_from(LSN::initial()).unwrap();
    assert_eq!(
        recovered_ids(&entries),
        (1..=10).collect::<Vec<_>>(),
        "both plaintext and encrypted cohorts recover in order"
    );
}

/// Encryption-at-rest negative control (FIX B, Issue #3616 PR2 review).
/// The five install tests before this one are all satisfied by the surviving
/// pre-install PLAINTEXT segments — none POSITIVELY assert that a post-install
/// segment is actually v16-encrypted on disk, so an install that flipped the
/// in-memory flag but kept writing plaintext (a future shared-cell desync)
/// would pass them all. This test closes that blind spot two ways:
///
/// 1. POSITIVE: at least one on-disk segment header is
///    `WAL_VERSION_ENCRYPTED_KEYVERSIONED` (v16), proven via the reader's own
///    header-only scan (`max_key_version_in_dir` returns `Some(1)`).
/// 2. STRONGEST: re-reading the WAL directory with NO keyring must NOT recover
///    the post-install cohort as plaintext (it is genuinely undecryptable),
///    while the pre-install cohort still reads back as plaintext v13.
#[test]
fn install_keyring_post_install_segment_is_encrypted_at_rest() {
    use crate::storage::wal::segment_reader::{
        max_key_version_in_dir, read_entries_from_dir_with_keyring,
    };

    let dir = tempdir().unwrap();
    let mut config = ConcurrentWalSystemConfig::new(dir.path());
    config.durability_mode = DurabilityMode::Synchronous;
    let wal = ConcurrentWalSystem::new(config).unwrap();

    // Pre-install cohort → plaintext v13 segment(s).
    for id in 1..=4 {
        wal.append(create_test_operation(id)).unwrap();
    }
    wal.flush().unwrap();
    assert_eq!(
        max_key_version_in_dir(dir.path()),
        None,
        "before install, no segment carries a stamped key_version (all plaintext)"
    );

    wal.install_wal_keyring(wal_keyring(7)).unwrap();

    // Post-install cohort → encrypted v16 segment(s).
    for id in 5..=8 {
        wal.append(create_test_operation(id)).unwrap();
    }
    wal.flush().unwrap();

    // (1) POSITIVE v16-at-rest proof: a keyversioned segment now exists on
    // disk, stamped INITIAL_WAL_KEY_VERSION (1). A desync that kept writing
    // plaintext would leave this `None`.
    assert_eq!(
        max_key_version_in_dir(dir.path()),
        Some(1),
        "the post-install cohort must be an encrypted v16 segment on disk"
    );

    // Full recovery WITH the keyring reads every cohort back in order.
    let entries = wal.read_from(LSN::initial()).unwrap();
    assert_eq!(
        recovered_ids(&entries),
        (1..=8).collect::<Vec<_>>(),
        "with the keyring, both plaintext and encrypted cohorts recover in order"
    );

    // (2) STRONGEST proof: re-read the SAME directory with NO keyring. The
    // post-install (v16) cohort must NOT be recoverable-as-plaintext — either
    // the read errors (undecryptable) or it returns only the plaintext prefix.
    // The pre-install (v13) cohort is plaintext and reads transparently.
    match read_entries_from_dir_with_keyring(dir.path(), LSN::initial(), None, true) {
        Ok(no_key_entries) => {
            let ids = recovered_ids(&no_key_entries);
            for id in 1..=4 {
                assert!(
                    ids.contains(&id),
                    "pre-install plaintext record {id} must still read without a keyring"
                );
            }
            for id in 5..=8 {
                assert!(
                    !ids.contains(&id),
                    "post-install record {id} must NOT be recoverable as plaintext \
                         without the keyring (it is encrypted at rest)"
                );
            }
        }
        Err(_) => {
            // Undecryptable without the keyring is itself proof of
            // encryption-at-rest for the post-install cohort.
        }
    }
}

/// T4 — double install rejected. Installing a second keyring when one is
/// already present returns a structured error (not a silent replace) and
/// loses no data.
#[test]
fn install_keyring_twice_is_rejected() {
    let dir = tempdir().unwrap();
    let mut config = ConcurrentWalSystemConfig::new(dir.path());
    config.durability_mode = DurabilityMode::Synchronous;
    let wal = ConcurrentWalSystem::new(config).unwrap();

    wal.append(create_test_operation(1)).unwrap();
    wal.install_wal_keyring(wal_keyring(7)).unwrap();
    wal.append(create_test_operation(2)).unwrap();

    let err = wal
        .install_wal_keyring(wal_keyring(9))
        .expect_err("a second install must be rejected, not silently applied");
    let msg = err.to_string();
    assert!(
        msg.contains("keyring") || msg.contains("already"),
        "rejection error should explain a keyring is already present, got: {msg}"
    );

    // Still encrypted and no data lost.
    assert!(wal.is_encrypted());
    wal.append(create_test_operation(3)).unwrap();
    wal.flush().unwrap();
    let entries = wal.read_from(LSN::initial()).unwrap();
    assert_eq!(
        recovered_ids(&entries),
        vec![1, 2, 3],
        "a rejected double-install must not lose or corrupt any records"
    );
}

/// T5 — no torn reads on the presence cell. Concurrent loaders read the cell
/// while one thread stores into it (via install); a load must always yield
/// either the old `None` or a fully-valid `Some`, never a partial/invalid
/// keyring.
#[test]
fn install_keyring_no_torn_reads_on_cell() {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicBool, Ordering as AtOrd};

    let dir = tempdir().unwrap();
    let mut config = ConcurrentWalSystemConfig::new(dir.path());
    config.durability_mode = DurabilityMode::Synchronous;
    let wal = Arc::new(ConcurrentWalSystem::new(config).unwrap());

    let loaders = 6usize;
    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(loaders + 1));

    let mut handles = Vec::new();
    for _ in 0..loaders {
        let wal = Arc::clone(&wal);
        let stop = Arc::clone(&stop);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            // Per-thread record of which cell states this loader observed, so
            // after join we can prove the None→Some store is actually seen
            // across threads (not merely that a load never tore). The bare
            // `k.current().is_some()` check alone can never fail, so it cannot
            // catch a store that is never observed.
            let mut saw_none = false;
            let mut saw_some = false;
            barrier.wait();
            while !stop.load(AtOrd::Relaxed) {
                match wal.wal_keyring() {
                    None => saw_none = true,
                    Some(k) => {
                        saw_some = true;
                        // Any observed keyring must be fully valid (never
                        // torn): a Some always has a resolvable current gen.
                        assert!(
                            k.current().is_some(),
                            "a loaded keyring must be fully-constructed (current generation present)"
                        );
                    }
                }
            }
            (saw_none, saw_some)
        }));
    }

    barrier.wait();
    // Let the loaders spin on the pre-install `None` first, so that state is
    // observed before the store flips it.
    std::thread::sleep(std::time::Duration::from_millis(5));
    // Hammer the store against the concurrent loads.
    wal.install_wal_keyring(wal_keyring(7)).unwrap();
    // Keep the loaders running long enough to observe the post-install `Some`.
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
        wal.wal_keyring().is_some(),
        "install must be visible after store"
    );
}

/// FIX A (Issue #3616 PR2 review) — concurrent double-install TOCTOU. Two
/// threads race `install_wal_keyring` on the same system. Without the install
/// lock both could observe `None`, both pass the presence check, and both run
/// seal→store→reopen — the second silently replacing the first keyring and
/// producing an undecryptable segment. With the lock, EXACTLY one returns
/// `Ok` and one returns `Err`, no data is lost, and the survivor keyring
/// decrypts the post-install cohort (no undecryptable segment).
#[test]
fn install_keyring_concurrent_double_install_rejected() {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering as AtOrd};

    let dir = tempdir().unwrap();
    let mut config = ConcurrentWalSystemConfig::new(dir.path());
    config.durability_mode = DurabilityMode::Synchronous;
    let wal = Arc::new(ConcurrentWalSystem::new(config).unwrap());

    // A few acknowledged appends before the install (plaintext v13).
    for id in 1..=3 {
        wal.append(create_test_operation(id)).unwrap();
    }
    wal.flush().unwrap();

    let ok_count = Arc::new(AtomicUsize::new(0));
    let err_count = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(2));

    let mut handles = Vec::new();
    for seed in [7u8, 9u8] {
        let wal = Arc::clone(&wal);
        let ok_count = Arc::clone(&ok_count);
        let err_count = Arc::clone(&err_count);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            match wal.install_wal_keyring(wal_keyring(seed)) {
                Ok(()) => ok_count.fetch_add(1, AtOrd::Relaxed),
                Err(_) => err_count.fetch_add(1, AtOrd::Relaxed),
            };
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    // Exactly one installer wins; the other is rejected (never a silent
    // second seal→store→reopen).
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
    assert!(wal.is_encrypted(), "the survivor keyring must be installed");

    // Post-install cohort is written under the survivor keyring (encrypted
    // v16 at rest).
    for id in 4..=6 {
        wal.append(create_test_operation(id)).unwrap();
    }
    wal.flush().unwrap();
    assert_eq!(
        crate::storage::wal::segment_reader::max_key_version_in_dir(dir.path()),
        Some(1),
        "the post-install cohort must be an encrypted v16 segment (survivor keyring), \
             not an undecryptable segment from a double seal→store→reopen"
    );

    // Every acknowledged append recovers in order, and the survivor keyring
    // decrypts the post-install cohort.
    let entries = wal.read_from(LSN::initial()).unwrap();
    assert_eq!(
        recovered_ids(&entries),
        (1..=6).collect::<Vec<_>>(),
        "no acknowledged append is lost and the survivor keyring decrypts the \
             post-install cohort"
    );
}

// ── Issue #3616 PR4: runtime WAL keyring UNINSTALL (encrypted → plaintext) ──
//
// The exact inverse of the PR2 install seam: seal the encrypted (v16) active
// segment, store `None` into the shared presence cell, and reopen a fresh
// PLAINTEXT (v13) segment — the structural seam the encrypted → plaintext
// DISABLE engine drives. Because dropping the keyring removes read-decrypt
// capability, the pre-uninstall encrypted segments become undecryptable
// through the live cell (`read_from` now snapshots `None`); the disable
// DRIVER retires them after capturing a plaintext snapshot (a later slice).
// These seam tests model that retire by deleting the pre-uninstall segment
// files, then prove the post-uninstall cohort is plaintext at rest.

/// D1 — Some→None transition: an encrypted WAL reports `is_encrypted() ==
/// true`; after `uninstall_wal_keyring` it reports `false`; records appended
/// after the uninstall land in a PLAINTEXT (v13) segment readable with NO
/// keyring, and a full round-trip with the retired keyring still recovers
/// every cohort (encrypted pre-uninstall + plaintext post-uninstall) in order.
#[test]
fn uninstall_keyring_some_to_none_transition() {
    use crate::storage::wal::segment_reader::read_entries_from_dir_with_keyring;
    use std::collections::HashSet;

    let dir = tempdir().unwrap();
    let mut config = ConcurrentWalSystemConfig::new(dir.path());
    config.durability_mode = DurabilityMode::Synchronous;
    let wal = ConcurrentWalSystem::new(config).unwrap();

    // Reach the ENCRYPTED state the disable engine strips (None → Some).
    wal.install_wal_keyring(wal_keyring(7)).unwrap();
    assert!(
        wal.is_encrypted(),
        "the WAL must be encrypted before uninstall"
    );

    // Pre-uninstall cohort → encrypted v16 segment(s).
    for id in 1..=4 {
        wal.append(create_test_operation(id)).unwrap();
    }
    wal.flush().unwrap();

    // Snapshot the encrypted segment files (the driver retires these after
    // capturing a plaintext snapshot); retain a keyring clone to model the
    // driver's decrypt capability over them until then.
    let pre_uninstall_stems: HashSet<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.strip_suffix(".log").map(str::to_string)
        })
        .collect();
    let retired = wal
        .wal_keyring()
        .expect("an encrypted WAL must expose its keyring");

    // Reverse seam.
    wal.uninstall_wal_keyring().unwrap();
    assert!(
        !wal.is_encrypted(),
        "uninstalling the keyring must flip the WAL to plaintext"
    );

    // Post-uninstall cohort → plaintext v13 segment(s).
    for id in 5..=8 {
        wal.append(create_test_operation(id)).unwrap();
    }
    wal.flush().unwrap();

    // (a) ROUND-TRIP: with the retired keyring the encrypted pre-uninstall
    // cohort and the plaintext post-uninstall cohort both recover in order
    // (plaintext segments parse regardless of a present keyring).
    let all = read_entries_from_dir_with_keyring(dir.path(), LSN::initial(), Some(&retired), true)
        .unwrap();
    assert_eq!(
        recovered_ids(&all),
        (1..=8).collect::<Vec<_>>(),
        "with the retired keyring both cohorts recover in order across the uninstall"
    );

    // (b) PLAINTEXT-AT-REST: model the driver's retire of the encrypted
    // segments, then a read with NO keyring recovers the post-uninstall
    // cohort as plaintext — positive proof the reopened segment is v13, not
    // an in-memory-flag flip that kept writing encrypted.
    for entry in std::fs::read_dir(dir.path()).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let stem = name
            .strip_suffix(".log")
            .or_else(|| name.strip_suffix(".log.meta"));
        if let Some(stem) = stem
            && pre_uninstall_stems.contains(stem)
        {
            std::fs::remove_file(entry.path()).unwrap();
        }
    }
    let plaintext_only =
        read_entries_from_dir_with_keyring(dir.path(), LSN::initial(), None, true).unwrap();
    assert_eq!(
        recovered_ids(&plaintext_only),
        (5..=8).collect::<Vec<_>>(),
        "after retiring the encrypted segments, the post-uninstall cohort reads back \
             as plaintext with NO keyring (the reopened segment is v13 at rest)"
    );
}

/// D2 — uninstall on a plaintext WAL is rejected. Uninstalling when NO keyring
/// is present returns a structured error (not a silent no-op or a spurious
/// roll) and loses no data — the mirror of the double-install rejection.
#[test]
fn uninstall_keyring_when_plaintext_is_rejected() {
    let dir = tempdir().unwrap();
    let mut config = ConcurrentWalSystemConfig::new(dir.path());
    config.durability_mode = DurabilityMode::Synchronous;
    let wal = ConcurrentWalSystem::new(config).unwrap();

    wal.append(create_test_operation(1)).unwrap();
    wal.append(create_test_operation(2)).unwrap();

    let err = wal
        .uninstall_wal_keyring()
        .expect_err("uninstalling a plaintext WAL must be rejected, not silently applied");
    let msg = err.to_string();
    assert!(
        msg.contains("keyring") || msg.contains("plaintext") || msg.contains("not"),
        "rejection error should explain no keyring is installed, got: {msg}"
    );

    // Still plaintext and no data lost.
    assert!(!wal.is_encrypted());
    wal.append(create_test_operation(3)).unwrap();
    wal.flush().unwrap();
    let entries = wal.read_from(LSN::initial()).unwrap();
    assert_eq!(
        recovered_ids(&entries),
        vec![1, 2, 3],
        "a rejected uninstall must not lose or corrupt any records"
    );
}

#[test]
fn test_concurrent_wal_system_creation() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path());
    let wal = ConcurrentWalSystem::new(config).unwrap();

    assert_eq!(wal.total_appends(), 0);
    assert_eq!(wal.current_lsn(), LSN(1));
}

#[test]
fn test_append_sync_mode() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path())
        .with_durability_mode(DurabilityMode::Synchronous);
    let wal = ConcurrentWalSystem::new(config).unwrap();

    let lsn = wal.append(create_test_operation(1)).unwrap();
    assert_eq!(lsn, LSN(1));
    assert_eq!(wal.total_appends(), 1);
}

#[test]
fn test_append_sync_mode_handles_more_than_stripe_capacity() {
    let dir = tempdir().unwrap();
    let mut config = ConcurrentWalSystemConfig::new(dir.path())
        .with_durability_mode(DurabilityMode::Synchronous);
    // Keep capacity intentionally tiny to regression-test the benchmark footgun:
    // mode-aware `append()` must continue making progress even when the buffered
    // async path would hit backpressure quickly.
    config.stripe_capacity = 8;
    let wal = ConcurrentWalSystem::new(config).unwrap();

    for i in 1..=64 {
        let lsn = wal.append(create_test_operation(i)).unwrap();
        assert_eq!(lsn, LSN(i));
    }

    assert_eq!(wal.total_appends(), 64);
    assert_eq!(wal.total_flushed(), 64);
}

// ── Issue #3800: WAL backpressure timeout ─────────────────────────────

/// A Synchronous-mode WAL with one 4-slot stripe and a 100 ms bound.
fn tiny_sync_wal(dir: &std::path::Path) -> ConcurrentWalSystem {
    let mut config = ConcurrentWalSystemConfig::new(dir)
        .with_durability_mode(DurabilityMode::Synchronous)
        .with_num_stripes(1)
        .with_max_append_block_ms(100);
    config.stripe_capacity = 4;
    ConcurrentWalSystem::new(config).unwrap()
}

fn ops(ids: std::ops::RangeInclusive<u64>) -> Vec<WalOperation> {
    ids.map(create_test_operation).collect()
}

fn expect_timeout<T: std::fmt::Debug>(
    result: Result<T>,
) -> crate::core::error::WalBackpressureTimeout {
    match result {
        Err(Error::Storage(StorageError::WalBackpressureTimeout(t))) => t,
        other => panic!("expected WalBackpressureTimeout, got: {other:?}"),
    }
}

fn durable_lsns(wal: &ConcurrentWalSystem) -> Vec<u64> {
    wal.read_from(LSN::initial())
        .unwrap()
        .iter()
        .map(|e| e.lsn.0)
        .collect()
}

/// The write-transaction append times out on a fitting batch: another
/// writer's 3 entries fill the ring first. In Synchronous mode nothing
/// else drains the ring. Before the fix, the prefix stayed there and each
/// later append also timed out. Now the timeout flushes the ring, so the
/// retry succeeds.
#[test]
fn sync_mode_timeout_is_transient_and_the_retry_succeeds() {
    let dir = tempdir().unwrap();
    let wal = tiny_sync_wal(dir.path());

    wal.wal.append_batch(ops(1..=3)).unwrap();
    let t = expect_timeout(wal.append_batch_async(ops(4..=5)));
    assert_eq!(t.drainer, WalDrainer::CallingThread);
    assert_eq!((t.batch_len, t.entries_placed), (2, 1));
    assert!(t.is_transient(), "{t:?}");

    // The other writer's entries and the placed prefix are durable.
    assert_eq!(durable_lsns(&wal), vec![1, 2, 3, 4]);

    wal.append_batch_async(ops(6..=7))
        .expect("the retry must succeed");
    wal.append(create_test_operation(8))
        .expect("a later append must succeed");
}

/// If the flush after the timeout fails, drained entries can be lost. The
/// result must then say "durability UNKNOWN", not "retry".
#[test]
fn sync_mode_failed_flush_after_timeout_is_durability_unknown() {
    let dir = tempdir().unwrap();
    let wal = tiny_sync_wal(dir.path());

    wal.wal.append_batch(ops(1..=3)).unwrap();
    wal.test_fail_settle_flush.store(true, Ordering::Relaxed);
    match wal.append_batch_async(ops(4..=5)) {
        Err(Error::Storage(StorageError::WalError { reason })) => {
            assert!(reason.contains("ring buffer full"), "{reason}");
            assert!(reason.contains("injected flush failure"), "{reason}");
            assert!(reason.contains("UNKNOWN"), "{reason}");
        }
        other => panic!("expected WalError, got: {other:?}"),
    }
}

/// The handle-returning batch path: the flush after the timeout also
/// completes another writer's handle.
#[test]
fn sync_mode_timeout_flush_completes_other_writers_handles() {
    let dir = tempdir().unwrap();
    let wal = tiny_sync_wal(dir.path());

    let (_, handle) = wal
        .wal
        .append_with_handle(create_test_operation(1))
        .unwrap();
    wal.wal.append_batch(ops(2..=3)).unwrap();
    let t = expect_timeout(wal.append_batch(ops(4..=5)));
    assert_eq!((t.batch_len, t.entries_placed), (2, 1));

    handle
        .wait_timeout(Duration::from_secs(5))
        .expect("the other writer's entry was flushed");
    wal.append(create_test_operation(6))
        .expect("a later append must succeed");
}

/// The single-entry path (`append` in Synchronous mode).
#[test]
fn sync_mode_single_entry_timeout_does_not_block_later_appends() {
    let dir = tempdir().unwrap();
    let wal = tiny_sync_wal(dir.path());

    wal.wal.append_batch(ops(1..=4)).unwrap();
    let t = expect_timeout(wal.append(create_test_operation(5)));
    assert_eq!((t.batch_len, t.entries_placed), (1, 0));
    wal.append(create_test_operation(6))
        .expect("a later append must succeed");
}

/// Issue #4106: a batch larger than a caller-drained ring is durable when the
/// append returns.
#[test]
fn sync_mode_batch_larger_than_the_ring_is_durable() {
    let dir = tempdir().unwrap();
    let wal = tiny_sync_wal(dir.path());

    // `append_batch` flushes. `append_batch_async` leaves that to `commit`.
    assert_eq!(wal.append_batch(ops(1..=6)).unwrap().len(), 6);
    assert_eq!(durable_lsns(&wal), (1..=6).collect::<Vec<_>>());
    wal.append_batch_async(ops(7..=12)).unwrap();
    assert_eq!(durable_lsns(&wal).len(), 6);
    wal.commit().unwrap();
    assert_eq!(durable_lsns(&wal), (1..=12).collect::<Vec<_>>());

    wal.append(create_test_operation(13))
        .expect("a later append must succeed");
}

/// Issue #4106: in Synchronous mode a batch that waits for the slot and times
/// out flushes the batch that is in it, so a retry succeeds.
#[test]
fn sync_mode_oversized_timeout_frees_the_slot() {
    let dir = tempdir().unwrap();
    let wal = tiny_sync_wal(dir.path());

    wal.append_batch_async(ops(1..=6)).unwrap();
    let t = expect_timeout(wal.append_batch_async(ops(7..=12)));
    assert_eq!((t.batch_len, t.entries_placed), (6, 0));
    assert_eq!(durable_lsns(&wal), (1..=6).collect::<Vec<_>>());
    wal.append_batch(ops(7..=12)).expect("the retry succeeds");
    assert_eq!(durable_lsns(&wal).len(), 12);
}

/// Issue #4106: shutdown writes an oversized batch that no flush took yet.
#[test]
fn shutdown_writes_a_pending_oversized_batch() {
    let dir = tempdir().unwrap();
    let mut wal = tiny_sync_wal(dir.path());
    wal.append_batch_async(ops(1..=6)).unwrap();
    wal.shutdown();
    assert_eq!(durable_lsns(&wal), (1..=6).collect::<Vec<_>>());
}

/// A GroupCommit WAL with one 4-slot stripe and the default 30 s bound.
/// The flusher sleeps for 1 h after its startup cycle, so only a wake-up
/// makes it drain.
fn tiny_epoch_wal(dir: &std::path::Path, mode: DurabilityMode) -> Arc<ConcurrentWalSystem> {
    let mut config = ConcurrentWalSystemConfig::new(dir)
        .with_durability_mode(mode)
        .with_flush_interval_ms(3_600_000)
        .with_num_stripes(1);
    config.stripe_capacity = 4;
    let wal = Arc::new(ConcurrentWalSystem::new(config).unwrap());
    assert!(
        poll_until(|| wal.flush_heartbeat() >= 1),
        "the startup flush cycle never completed"
    );
    wal
}

/// GroupCommit with `max_batch_size: 1`, so each registration wakes the
/// flusher and a test can wait for durability.
const ONE_TX_GROUP_COMMIT: DurabilityMode = DurabilityMode::GroupCommit {
    max_batch_size: 1,
    max_delay_ms: 5,
};

/// Run `append_frame_and_commit` on its own thread. Panic if it does not
/// return within [`LIVENESS_WATCHDOG`], which is much less than the 30 s
/// bound.
fn commit_with_watchdog(
    wal: &Arc<ConcurrentWalSystem>,
    operations: Vec<WalOperation>,
) -> Result<(Option<LSN>, Result<Option<u64>>)> {
    let (tx, rx) = std::sync::mpsc::channel();
    let wal = Arc::clone(wal);
    thread::spawn(move || {
        let _ = tx.send(wal.append_frame_and_commit(operations));
    });
    rx.recv_timeout(LIVENESS_WATCHDOG).expect(
        "the commit stalled on the full ring: it held the membership lock, so the \
             flusher could not drain (Issue #3898)",
    )
}

/// Issue #3898: a commit that finds a full ring lets the flusher drain
/// it. The commit completes. It does not wait for the bound.
#[test]
fn group_commit_commit_on_full_ring_completes_once_the_flusher_drains() {
    let dir = tempdir().unwrap();
    let wal = tiny_epoch_wal(dir.path(), ONE_TX_GROUP_COMMIT);

    // Fill the only stripe.
    wal.wal.append_batch(ops(1..=4)).unwrap();
    let (base, commit) = commit_with_watchdog(&wal, ops(5..=6))
        .expect("the append must succeed once the flusher drains");
    assert_eq!(base, Some(LSN(5)));
    let epoch = commit
        .expect("the commit step must succeed")
        .expect("GroupCommit has epochs");
    coordinator_of(&wal)
        .wait_for_flush(epoch)
        .expect("the frame is durable");
    assert_eq!(durable_lsns(&wal), (1..=6).collect::<Vec<_>>());
}

/// Issue #3898: AsyncBatched mode also has epochs and takes the same path.
#[test]
fn async_batched_commit_on_full_ring_completes_once_the_flusher_drains() {
    let dir = tempdir().unwrap();
    let wal = tiny_epoch_wal(
        dir.path(),
        DurabilityMode::AsyncBatched {
            max_batch_size: 1,
            max_delay_ms: 5,
        },
    );
    wal.wal.append_batch(ops(1..=4)).unwrap();
    let (_, commit) = commit_with_watchdog(&wal, ops(5..=6))
        .expect("the append must succeed once the flusher drains");
    commit.expect("the commit step must succeed");
}

/// Issue #4106: a frame larger than the ring commits. The ring is full of raw
/// entries, and one flush writes them and the frame in LSN order.
#[test]
fn group_commit_frame_larger_than_the_ring_commits() {
    let dir = tempdir().unwrap();
    let wal = tiny_epoch_wal(dir.path(), ONE_TX_GROUP_COMMIT);
    wal.wal.append_batch(ops(1..=4)).unwrap();
    let (base, commit) =
        commit_with_watchdog(&wal, ops(5..=14)).expect("an oversized frame must be accepted");
    assert_eq!(base, Some(LSN(5)));
    let epoch = commit
        .expect("the commit step must succeed")
        .expect("GroupCommit has epochs");
    coordinator_of(&wal)
        .wait_for_flush(epoch)
        .expect("the frame is durable");
    assert_eq!(durable_lsns(&wal), (1..=14).collect::<Vec<_>>());
}

/// A GroupCommit system with one 4-slot stripe, the given bound, and its
/// flusher stopped. The test thread drives the only flush cycles.
fn stopped_flusher_system(dir: &std::path::Path, bound_ms: u64) -> ConcurrentWalSystem {
    let mut config = group_commit_config(dir, 3_600_000)
        .with_num_stripes(1)
        .with_max_append_block_ms(bound_ms);
    config.stripe_capacity = 4;
    let system = ConcurrentWalSystem::new(config).unwrap();
    assert!(poll_until(|| system.flush_heartbeat() >= 1));
    system.shutdown_signal.store(true, Ordering::SeqCst);
    system.flush_notifier.notify();
    let real_flusher = system
        .flush_thread
        .as_ref()
        .expect("GroupCommit has a flusher");
    assert!(poll_until(|| real_flusher.is_finished()));
    // Clear the wake-up flag, so a test can see the next wake-up.
    *system.flush_notifier.lock.lock().unwrap() = false;
    system
}

/// `true` once something woke the (stopped) flusher.
fn flusher_was_woken(system: &ConcurrentWalSystem) -> bool {
    *system.flush_notifier.lock.lock().unwrap()
}

/// Issue #3898 keeps #3805 closed: a commit that waits for room places
/// no entry until the whole frame fits. So the flusher never drains part
/// of a frame, and the whole frame is in the epoch it registers into.
///
/// Deterministic: the real flusher is stopped, and this thread drives
/// the only flush cycles.
#[test]
fn group_commit_waiting_commit_places_no_entry_until_the_frame_fits() {
    let dir = tempdir().unwrap();
    let system = stopped_flusher_system(dir.path(), 10_000);
    let gc = coordinator_of(&system);
    let flusher = test_flusher(&system, &gc);
    let membership = membership_lock_of(&system);
    let stripe = system.wal.stripe(0).expect("one stripe");

    // 3 of 4 slots used. The 3-entry frame does not fit.
    system.wal.append_batch(ops(1..=3)).unwrap();

    thread::scope(|s| {
        let committer = s.spawn(|| system.append_frame_and_commit(ops(4..=6)));

        // The commit releases the lock, wakes the flusher, and waits. It
        // places nothing.
        assert!(
            poll_until(|| flusher_was_woken(&system)),
            "the waiting commit did not wake the flusher"
        );
        assert!(!committer.is_finished());
        assert!(
            membership.try_lock().is_ok(),
            "the waiting commit must not hold the membership lock"
        );
        thread::sleep(Duration::from_millis(50));
        assert_eq!(
            stripe.pending_count(),
            3,
            "no entry of the frame is placed yet"
        );

        // This drain holds the 3 raw entries only.
        let (entries, opened) = flusher.drain_and_open_epoch();
        assert_eq!(
            entries.iter().map(|e| e.lsn.0).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        let raw_epoch = opened.unwrap().unwrap().unwrap();
        flusher.finish_flush_epoch(raw_epoch, Ok(()));

        let (base, commit) = committer
            .join()
            .expect("committer thread")
            .expect("the append completes once the ring drains");
        assert_eq!(base, Some(LSN(4)));
        let epoch = commit
            .expect("the commit registers")
            .expect("GroupCommit has epochs");
        assert!(epoch > raw_epoch);

        // The next drain holds the whole frame, in the epoch of the commit.
        let (entries, opened) = flusher.drain_and_open_epoch();
        assert_eq!(
            entries.iter().map(|e| e.lsn.0).collect::<Vec<_>>(),
            vec![4, 5, 6]
        );
        assert_eq!(opened.unwrap().unwrap(), Some(epoch));
    });
}

/// Issue #3898: a commit that waits for room and times out places
/// nothing and does not keep the lock. A retry commits once the ring
/// drains.
#[test]
fn group_commit_room_wait_times_out_without_residue() {
    let dir = tempdir().unwrap();
    let system = stopped_flusher_system(dir.path(), 100);
    let gc = coordinator_of(&system);
    let flusher = test_flusher(&system, &gc);

    system.wal.append_batch(ops(1..=4)).unwrap();
    let t = expect_timeout(system.append_frame_and_commit(ops(5..=6)));
    assert_eq!(t.drainer, WalDrainer::BackgroundFlusher, "{t:?}");
    assert_eq!((t.batch_len, t.entries_placed), (2, 0));
    assert!(t.waited_ms >= 100, "{t:?}");
    assert!(
        membership_lock_of(&system).try_lock().is_ok(),
        "the failed commit must not keep the membership lock"
    );
    assert_eq!(
        system.wal.stripe(0).unwrap().pending_count(),
        4,
        "the timed-out frame placed nothing"
    );

    let (entries, _) = flusher.drain_and_open_epoch();
    assert_eq!(entries.len(), 4);
    let (_, commit) = system
        .append_frame_and_commit(ops(7..=8))
        .expect("the retry fits once the ring drains");
    commit.expect("the commit step must succeed");
}

/// Issue #4106 keeps #3805 closed: one drain takes a whole oversized frame, in
/// the epoch that its commit registers into. A second oversized frame waits
/// without the membership lock until that drain.
///
/// Deterministic: the real flusher is stopped, and this thread drives
/// the only flush cycles.
#[test]
fn group_commit_oversized_frames_stay_whole_in_their_own_epoch() {
    let dir = tempdir().unwrap();
    let system = stopped_flusher_system(dir.path(), 10_000);
    let gc = coordinator_of(&system);
    let flusher = test_flusher(&system, &gc);
    let membership = membership_lock_of(&system);
    let drain = || {
        let (entries, opened) = flusher.drain_and_open_epoch();
        let lsns: Vec<u64> = entries.iter().map(|e| e.lsn.0).collect();
        (lsns, opened.unwrap().unwrap().unwrap())
    };

    let (_, commit) = system.append_frame_and_commit(ops(1..=6)).unwrap();
    let first_epoch = commit.unwrap().unwrap();

    thread::scope(|s| {
        let second = s.spawn(|| system.append_frame_and_commit(ops(7..=12)));
        assert!(
            poll_until(|| flusher_was_woken(&system)),
            "the waiting commit did not wake the flusher"
        );
        assert!(!second.is_finished());
        // The waiter takes the lock only to check for room.
        assert!(
            poll_until(|| membership.try_lock().is_ok()),
            "the waiting commit must not hold the membership lock"
        );

        let (lsns, drained_epoch) = drain();
        assert_eq!(lsns, [1, 2, 3, 4, 5, 6]);
        assert_eq!(drained_epoch, first_epoch);
        flusher.finish_flush_epoch(drained_epoch, Ok(()));

        let (base, commit) = second.join().unwrap().expect("the drain frees the slot");
        assert_eq!(base, Some(LSN(7)));
        let second_epoch = commit.unwrap().unwrap();
        let (lsns, drained_epoch) = drain();
        assert_eq!(lsns, [7, 8, 9, 10, 11, 12]);
        assert_eq!(drained_epoch, second_epoch);
    });
}

/// Issue #4106: a commit that waits for the slot and times out places nothing.
/// So AsyncBatched commits, which do not wait for durability, cannot pile up
/// frames in memory behind a dead flusher.
#[test]
fn group_commit_oversized_frame_times_out_without_residue() {
    let dir = tempdir().unwrap();
    let system = stopped_flusher_system(dir.path(), 100);
    let gc = coordinator_of(&system);
    let flusher = test_flusher(&system, &gc);

    let (_, commit) = system.append_frame_and_commit(ops(1..=6)).unwrap();
    commit.unwrap();
    let t = expect_timeout(system.append_frame_and_commit(ops(7..=12)));
    assert_eq!((t.batch_len, t.entries_placed), (6, 0));
    let (entries, _) = flusher.drain_and_open_epoch();
    assert_eq!(entries.len(), 6);
    let (_, commit) = system
        .append_frame_and_commit(ops(7..=12))
        .expect("the retry succeeds after the drain");
    commit.expect("the commit step must succeed");
}

/// Issue #4106: a failed fsync fails the epoch of an oversized frame. The
/// commit is not acknowledged.
#[cfg(unix)]
#[test]
fn failed_flush_fails_the_epoch_of_an_oversized_frame() {
    let dir = tempdir().unwrap();
    let system = stopped_flusher_system(dir.path(), 10_000);
    let gc = coordinator_of(&system);
    let (_, commit) = system.append_frame_and_commit(ops(1..=6)).unwrap();
    let epoch = commit.unwrap().unwrap();
    system.coordinator.break_fsync();
    assert!(system.flush().is_err(), "the injected fsync failure");
    let msg = gc.wait_for_flush(epoch).unwrap_err().to_string();
    assert!(!msg.to_lowercase().contains("timeout"), "{msg}");
}

#[test]
fn test_append_async_mode() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path())
        .with_flush_interval_ms(10_000) // Explicitly set config interval to avoid racing with default 10ms
        .with_durability_mode(DurabilityMode::Async {
            flush_interval_ms: 10_000,
        });
    let mut wal = ConcurrentWalSystem::new(config).unwrap();

    // Append several entries
    for i in 1..=10 {
        let lsn = wal.append(create_test_operation(i)).unwrap();
        assert_eq!(lsn, LSN(i));
    }

    assert_eq!(wal.total_appends(), 10);

    // Explicit flush - ensure all entries are durable.
    // Note: The background flush thread may have already flushed some/all
    // entries, so we check total_flushed() rather than the return stats.
    // This makes the test deterministic regardless of timing.
    wal.flush().unwrap();

    // Wait for flush to complete (handle race with background thread)
    let start = std::time::Instant::now();
    let timeout = Duration::from_secs(5);
    while wal.total_flushed() < 10 {
        // LCOV_EXCL_START
        if start.elapsed() > timeout {
            break;
        }
        // LCOV_EXCL_STOP
        std::thread::sleep(Duration::from_millis(10));
    }

    assert_eq!(wal.total_flushed(), 10, "All 10 entries should be flushed");

    wal.shutdown();
    assert_eq!(wal.total_flushed(), 10, "All 10 entries should be flushed");
}

#[test]
fn test_concurrent_appends() {
    use std::sync::Arc;
    use std::thread;

    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path())
        .with_durability_mode(DurabilityMode::Async {
            flush_interval_ms: 100,
        })
        .with_num_stripes(4);
    let wal = Arc::new(ConcurrentWalSystem::new(config).unwrap());

    let num_threads = 4;
    let ops_per_thread = 100;

    let handles: Vec<_> = (0..num_threads)
        .map(|t| {
            let wal = Arc::clone(&wal);
            thread::spawn(move || {
                for i in 0..ops_per_thread {
                    let id = (t * ops_per_thread + i + 1) as u64;
                    wal.append_async(create_test_operation(id)).unwrap();
                }
            })
        })
        .collect();

    for h in handles {
        h.join().unwrap();
    }

    assert_eq!(wal.total_appends(), (num_threads * ops_per_thread) as u64);
}

#[test]
fn test_flush_persists_entries() {
    let dir = tempdir().unwrap();
    // Use Synchronous mode to avoid background flush thread interference
    let config = ConcurrentWalSystemConfig::new(dir.path())
        .with_durability_mode(DurabilityMode::Synchronous);
    let mut wal = ConcurrentWalSystem::new(config).unwrap();

    // Append entries (append_async in Sync mode still buffers)
    for i in 1..=5 {
        wal.append_async(create_test_operation(i)).unwrap();
    }

    // Force flush - since no background thread, all 5 entries should be flushed here
    let stats = wal.flush().unwrap();
    assert_eq!(stats.entries_flushed, 5);

    // Verify flushed count
    assert_eq!(wal.total_flushed(), 5);

    wal.shutdown();
}

#[test]
fn test_group_commit_mode() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path())
        .with_durability_mode(DurabilityMode::GroupCommit {
            max_batch_size: 10,
            max_delay_ms: 10,
        })
        .with_flush_interval_ms(5);
    let mut wal = ConcurrentWalSystem::new(config).unwrap();

    // Append entries
    for i in 1..=5 {
        wal.append(create_test_operation(i)).unwrap();
    }

    // Wait for background flush with polling (more resilient than single sleep)
    let start = std::time::Instant::now();
    let timeout = Duration::from_secs(5); // Increased timeout for CI
    let mut flushed = false;
    while start.elapsed() < timeout {
        if wal.total_flushed() >= 1 {
            flushed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    // Should have been flushed by background thread
    assert!(
        flushed,
        "Expected at least 1 entry to be flushed within {}ms, but got {} flushed",
        timeout.as_millis(),
        wal.total_flushed()
    );

    wal.shutdown();
}

#[test]
fn test_shutdown_flushes_remaining() {
    let dir = tempdir().unwrap();
    let config =
        ConcurrentWalSystemConfig::new(dir.path()).with_durability_mode(DurabilityMode::Async {
            flush_interval_ms: 100,
        });
    let mut wal = ConcurrentWalSystem::new(config).unwrap();

    // Append entries without explicit flush
    for i in 1..=5 {
        wal.append_async(create_test_operation(i)).unwrap();
    }

    // Shutdown should flush remaining
    wal.shutdown();

    // All entries should be flushed
    assert_eq!(wal.total_flushed(), 5);
}

// ============================================================
// Batch Append Tests (Issue #219)
// ============================================================

#[test]
fn test_append_batch_async() {
    let dir = tempdir().unwrap();
    let config =
        ConcurrentWalSystemConfig::new(dir.path()).with_durability_mode(DurabilityMode::Async {
            flush_interval_ms: 10_000,
        });
    let wal = ConcurrentWalSystem::new(config).unwrap();

    let ops = vec![
        create_test_operation(1),
        create_test_operation(2),
        create_test_operation(3),
    ];

    let lsns = wal.append_batch(ops).unwrap();

    assert_eq!(lsns.len(), 3);
    assert_eq!(lsns[0], LSN(1));
    assert_eq!(lsns[1], LSN(2));
    assert_eq!(lsns[2], LSN(3));
    assert_eq!(wal.total_appends(), 3);
}

#[test]
fn test_append_batch_sync() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path())
        .with_durability_mode(DurabilityMode::Synchronous);
    let wal = ConcurrentWalSystem::new(config).unwrap();

    let ops = vec![create_test_operation(1), create_test_operation(2)];

    let lsns = wal.append_batch(ops).unwrap();

    assert_eq!(lsns.len(), 2);
    assert_eq!(lsns[0], LSN(1));
    assert_eq!(lsns[1], LSN(2));
    assert_eq!(wal.total_appends(), 2);
}

#[test]
fn test_append_batch_empty() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path());
    let wal = ConcurrentWalSystem::new(config).unwrap();

    let lsns = wal.append_batch(vec![]).unwrap();

    assert_eq!(lsns.len(), 0);
    assert_eq!(wal.total_appends(), 0);
}

#[test]
fn test_append_batch_large() {
    let dir = tempdir().unwrap();
    let config =
        ConcurrentWalSystemConfig::new(dir.path()).with_durability_mode(DurabilityMode::Async {
            flush_interval_ms: 10_000,
        });
    let wal = ConcurrentWalSystem::new(config).unwrap();

    // Create 100 operations
    let ops: Vec<_> = (1..=100).map(create_test_operation).collect();

    let lsns = wal.append_batch(ops).unwrap();

    assert_eq!(lsns.len(), 100);
    assert_eq!(lsns[0], LSN(1));
    assert_eq!(lsns[99], LSN(100));
    assert_eq!(wal.total_appends(), 100);
}

#[test]
fn test_append_sync_persistence_guarantee() {
    // This test verifies that append_sync actually waits for the flush.
    // While we can't easily deterministic race condition, we can verify basic
    // persistence guarantee: immediately after append_sync returns, total_flushed
    // must be incremented.

    let dir = tempdir().unwrap();
    // Use Synchronous mode
    let config = ConcurrentWalSystemConfig::new(dir.path())
        .with_durability_mode(DurabilityMode::Synchronous);
    let wal = ConcurrentWalSystem::new(config).unwrap();

    // 1. Initial state
    assert_eq!(wal.total_flushed(), 0);

    // 2. Perform append_sync
    let lsn = wal.append_sync(create_test_operation(1)).unwrap();

    // 3. Immediately assert flushed count
    // If append_sync didn't wait, and flush was async/delayed, this might fail.
    // But since it's sync, it MUST be 1.
    assert_eq!(
        wal.total_flushed(),
        1,
        "Should be flushed immediately after return"
    );
    assert_eq!(lsn, LSN(1));

    // 4. Batch append sync
    let ops = vec![create_test_operation(2), create_test_operation(3)];
    let lsns = wal.append_batch(ops).unwrap();

    // 5. Assert flushed count increased by 2
    assert_eq!(
        wal.total_flushed(),
        3,
        "Batch should be flushed immediately"
    );
    assert_eq!(lsns.len(), 2);
}

// ── Issue #3798: background flusher liveness ─────────────────────────
//
// A flush thread that dies (or wedges) is currently invisible: writers
// simply block forever on full ring buffers and the health check keeps
// reporting "healthy". These tests pin the observable contract —
// a heartbeat, a survivable error path, and a health check that reads it.

/// Watchdog for every bounded poll below. No assertion here may depend on
/// timing luck: each one either observes its condition inside this window
/// or fails with an explicit message.
const LIVENESS_WATCHDOG: Duration = Duration::from_secs(5);

/// Poll `cond` every 10ms until it holds or the watchdog elapses.
fn poll_until(mut cond: impl FnMut() -> bool) -> bool {
    let deadline = std::time::Instant::now() + LIVENESS_WATCHDOG;
    while std::time::Instant::now() < deadline {
        if cond() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    cond()
}

fn group_commit_config(dir: &std::path::Path, flush_interval_ms: u64) -> ConcurrentWalSystemConfig {
    ConcurrentWalSystemConfig::new(dir)
        .with_durability_mode(DurabilityMode::GroupCommit {
            max_batch_size: 8,
            max_delay_ms: 5,
        })
        .with_flush_interval_ms(flush_interval_ms)
}

/// The system's own coordinator, for tests that drive flush cycles by hand.
fn coordinator_of(system: &ConcurrentWalSystem) -> Arc<GroupCommitCoordinator> {
    Arc::clone(
        system
            .group_commit_coordinator()
            .expect("GroupCommit mode has a coordinator"),
    )
}

/// Test handle to the membership lock (Issue #3805).
///
/// Lets a test hold the lock to simulate "a transaction is inside its
/// append→register window" and prove the flusher cannot drain inside it.
fn membership_lock_of(system: &ConcurrentWalSystem) -> Arc<std::sync::Mutex<()>> {
    Arc::clone(&system.commit_membership)
}

/// A [`BackgroundFlusher`] over `system`'s own parts, driven synchronously
/// on the calling thread.
///
/// Every flush-outcome test below needs one, and the struct is private, so
/// building it lives here rather than being copied per test.
fn test_flusher(
    system: &ConcurrentWalSystem,
    gc: &Arc<GroupCommitCoordinator>,
) -> BackgroundFlusher {
    BackgroundFlusher {
        wal: Arc::clone(&system.wal),
        coordinator: Arc::clone(&system.coordinator),
        shutdown: Arc::clone(&system.shutdown_signal),
        flush_notifier: Arc::clone(&system.flush_notifier),
        group_commit: Some(Arc::clone(gc)),
        error_counter: Arc::clone(&system.consecutive_flush_errors),
        interval: Duration::from_millis(10),
        sync_on_flush: false,
        flush_heartbeat: Arc::clone(&system.flush_heartbeat),
        last_beat_micros: Arc::clone(&system.last_beat_micros),
        flush_cycle_errors: Arc::clone(&system.flush_cycle_errors),
        test_inject_cycle_error: Arc::clone(&system.test_inject_cycle_error),
        commit_membership: Arc::clone(&system.commit_membership),
        epochs: Arc::clone(&system.epochs),
        test_after_drain: None,
    }
}

/// A system whose own flusher has run its startup cycle and then parked
/// for an hour, so the cycles a test drives by hand are the only ones.
fn quiesced_group_commit_system(dir: &std::path::Path) -> ConcurrentWalSystem {
    let system = ConcurrentWalSystem::new(group_commit_config(dir, 3_600_000)).unwrap();
    assert!(
        poll_until(|| system.flush_heartbeat() >= 1),
        "the startup flush cycle never completed, so this test cannot own the timeline"
    );
    system
}

/// A `finish_flush` the coordinator refuses must NOT strand its epoch.
///
/// `start_flush` has already advanced `current_epoch` by then, and the
/// frontier only moves over a contiguous run, so an abandoned epoch is a
/// permanent wall: every later commit would wait out its full
/// deadlock-detection timeout and fail, forever, on a WAL that is in fact
/// healthy. The flusher must hold the un-finished epoch and land it later.
///
/// Deterministic by construction: the cycles are driven synchronously on
/// this thread and the single acquisition failure is injected rather than
/// raced (the window between `start_flush` and `finish_flush` is
/// microseconds wide, so racing a real acquisition timeout into it is not
/// reproducible).
#[test]
fn test_stranded_finish_flush_is_retried_and_unwedges_the_frontier() {
    let dir = tempdir().unwrap();
    let system = quiesced_group_commit_system(dir.path());
    let gc = coordinator_of(&system);
    let flusher = test_flusher(&system, &gc);

    // A transaction waiting on the epoch the next cycle will flush.
    let (epoch, _) = gc.register_transaction().expect("registration succeeds");
    let errors_before = system.flush_cycle_errors();

    // Cycle 1: start_flush opens `epoch`, finish_flush is refused.
    gc.fail_next_acquisition_at_for_test(crate::storage::wal::group_commit::LockSite::FinishFlush);
    flusher.perform_flush_cycle();

    assert_eq!(
        system.flush_cycle_errors(),
        errors_before + 1,
        "the refused finish_flush must be counted, not swallowed silently"
    );
    assert!(
        gc.flushed_epoch().expect("frontier readable") < epoch,
        "precondition: the frontier is frozen behind the stranded epoch"
    );

    // Cycle 2: the retained epoch is retried and lands.
    flusher.perform_flush_cycle();
    assert!(
        gc.flushed_epoch().expect("frontier readable") >= epoch,
        "the durability frontier never recovered: epoch {} was stranded for good \
             (flushed_epoch = {})",
        epoch,
        gc.flushed_epoch().unwrap_or(0)
    );
    gc.wait_for_flush(epoch)
        .expect("the transaction waiting on the stranded epoch must be released");

    // ...and the coordinator keeps working for transactions registered
    // afterwards, which is what "unwedged" has to mean.
    let (next_epoch, _) = gc.register_transaction().expect("registration succeeds");
    flusher.perform_flush_cycle();
    assert!(
        gc.flushed_epoch().expect("frontier readable") >= next_epoch,
        "a transaction registered after the strand must still reach durability"
    );
    gc.wait_for_flush(next_epoch)
        .expect("post-recovery commit must not wait out its deadlock-detection timeout");
}

/// The `LockSite` the flush-outcome tests inject failures at, spelled once.
const FINISH_FLUSH: crate::storage::wal::group_commit::LockSite =
    crate::storage::wal::group_commit::LockSite::FinishFlush;
const START_FLUSH: crate::storage::wal::group_commit::LockSite =
    crate::storage::wal::group_commit::LockSite::StartFlush;

/// A synthetic disk-flush failure, exactly as `perform_flush_cycle` would
/// hand one to `simulate_flush_outcome` when `coordinator.flush()` fails.
///
/// Driven through that seam rather than by breaking the real coordinator:
/// the sequence under test needs the failure to land on a *specific* cycle
/// while a stranded epoch is outstanding, which no I/O-level fault
/// injection can schedule deterministically.
fn flush_failure(what: &str) -> Result<()> {
    Err(crate::core::error::Error::other(what.to_string()))
}

/// A FAILED disk flush must never be silently discarded because an earlier
/// epoch is still stranded.
///
/// The exact #3798-round-2 sequence: epoch A's `finish_flush` is refused
/// and strands; the next cycle's `coordinator.flush()` FAILS for epoch B;
/// a later cycle lands A and then advances the frontier past B. If the
/// failing outcome was dropped on the way in (because a pending finish was
/// outstanding), B's waiters are told their transaction is durable when it
/// never reached disk -- an acknowledged-but-lost commit, the worst failure
/// this subsystem can produce.
#[test]
fn test_failed_flush_outcome_survives_an_outstanding_pending_finish() {
    let dir = tempdir().unwrap();
    let system = quiesced_group_commit_system(dir.path());
    let gc = coordinator_of(&system);
    let flusher = test_flusher(&system, &gc);

    // Epoch A: opened, then stranded by a refused finish_flush.
    let (epoch_a, _) = gc.register_transaction().expect("registration succeeds");
    gc.fail_next_acquisition_at_for_test(FINISH_FLUSH);
    flusher.perform_flush_cycle();
    assert!(
        gc.flushed_epoch().expect("frontier readable") < epoch_a,
        "precondition: epoch {epoch_a} must be stranded before the failing flush"
    );

    // Epoch B: a transaction registered behind the strand, whose flush
    // then fails on disk.
    let (epoch_b, _) = gc.register_transaction().expect("registration succeeds");
    assert!(epoch_b > epoch_a, "B must be the epoch after A");
    flusher.simulate_flush_outcome(flush_failure("injected disk flush failure"));

    // Recovery: A lands, then the frontier is free to move past B.
    flusher.perform_flush_cycle();
    flusher.perform_flush_cycle();
    assert!(
        gc.flushed_epoch().expect("frontier readable") >= epoch_b,
        "the frontier never recovered past epoch {epoch_b}"
    );

    gc.wait_for_flush(epoch_a)
        .expect("epoch A's flush succeeded, so its waiters must be released cleanly");

    let err = gc.wait_for_flush(epoch_b).expect_err(
        "epoch B's flush FAILED, but its waiters were told the transaction is durable: \
             the failing outcome was discarded because a pending finish was outstanding",
    );
    let msg = err.to_string();
    assert!(
        msg.contains("injected disk flush failure"),
        "the epoch's own flush error must reach its waiters, got: {msg}"
    );
}

/// Two stranded finishes must drain in order and each deliver its OWN
/// outcome.
///
/// A queue that coalesced them, reordered them, or reused one outcome for
/// both would either wedge the contiguous-advance logic or hand a
/// successful epoch someone else's error (and vice versa).
#[test]
fn test_queued_finishes_drain_fifo_with_their_own_outcomes() {
    let dir = tempdir().unwrap();
    let system = quiesced_group_commit_system(dir.path());
    let gc = coordinator_of(&system);
    let flusher = test_flusher(&system, &gc);

    // Strand A with a SUCCESSFUL outcome.
    let (epoch_a, _) = gc.register_transaction().expect("registration succeeds");
    gc.fail_next_acquisition_at_for_test(FINISH_FLUSH);
    flusher.perform_flush_cycle();

    // Strand B, behind A, with a FAILING outcome.
    let (epoch_b, _) = gc.register_transaction().expect("registration succeeds");
    gc.fail_next_acquisition_at_for_test(FINISH_FLUSH);
    flusher.simulate_flush_outcome(flush_failure("epoch B never reached disk"));

    // One cycle drains both, oldest first.
    flusher.perform_flush_cycle();
    assert!(
        gc.flushed_epoch().expect("frontier readable") >= epoch_b,
        "both queued finishes must land, frontier is at {}",
        gc.flushed_epoch().unwrap_or(0)
    );

    gc.wait_for_flush(epoch_a)
        .expect("epoch A succeeded and must resolve as a success");
    let msg = gc
        .wait_for_flush(epoch_b)
        .expect_err("epoch B failed and must resolve as a failure")
        .to_string();
    assert!(
        msg.contains("epoch B never reached disk"),
        "each queued epoch must carry its own outcome, got: {msg}"
    );
}

/// A failing outcome whose epoch could not even be OPENED must still reach
/// the epoch those transactions land in.
///
/// A refused `start_flush` advances nothing, so `current_epoch` still
/// covers exactly the same registered transactions -- the ones whose data
/// was just lost. Letting the next cycle open that epoch and report a
/// clean success would be the same acknowledged-but-lost commit by another
/// route.
#[test]
fn test_failed_flush_outcome_survives_a_refused_start_flush() {
    let dir = tempdir().unwrap();
    let system = quiesced_group_commit_system(dir.path());
    let gc = coordinator_of(&system);
    let flusher = test_flusher(&system, &gc);

    let (epoch, _) = gc.register_transaction().expect("registration succeeds");

    // The disk flush fails AND the epoch cannot be opened to report it.
    gc.fail_next_acquisition_at_for_test(START_FLUSH);
    flusher.simulate_flush_outcome(flush_failure("disk exploded before the epoch opened"));

    // The next cycle opens that same epoch (nothing advanced).
    flusher.perform_flush_cycle();
    assert!(
        gc.flushed_epoch().expect("frontier readable") >= epoch,
        "the frontier must still advance once the coordinator recovers"
    );

    let msg = gc
        .wait_for_flush(epoch)
        .expect_err(
            "the lost flush was reported as a clean success: a failure whose start_flush \
                 was refused must still reach the epoch covering those transactions",
        )
        .to_string();
    assert!(
        msg.contains("disk exploded before the epoch opened"),
        "the carried failure must name the original error, got: {msg}"
    );
}

/// Issue #3805: the flusher must not drain inside a transaction's
/// append→register window.
///
/// The membership lock makes `append_batch_and_commit` (append+register)
/// and `drain_and_open_epoch` (drain+epoch-open) mutually exclusive. This
/// test runs a transaction inside its window on one thread (holding the
/// lock across append+register, exactly as `append_batch_and_commit`
/// does), proves a concurrent drain blocks until the window closes, then
/// proves the drain sees the registered transaction — so a failing flush
/// is attributed to the epoch the transaction actually waits on, never an
/// earlier one whose later success would be a false durability report.
///
/// Deterministic: channels control the interleaving; the only timing is
/// the sleep holding the window open and the assertion that the drain
/// blocked for most of it.
#[test]
fn test_membership_lock_closes_the_append_register_window() {
    let dir = tempdir().unwrap();
    let system = quiesced_group_commit_system(dir.path());
    let gc = coordinator_of(&system);
    let flusher = test_flusher(&system, &gc);
    let membership = membership_lock_of(&system);

    let (tx_appended, rx_appended) = std::sync::mpsc::channel::<()>();
    let (tx_registered, rx_registered) = std::sync::mpsc::channel::<u64>();

    std::thread::scope(|s| {
        // Simulate a transaction inside its append→register window: hold
        // the membership lock across the append and the register, exactly
        // as `append_batch_and_commit` does.
        s.spawn(|| {
            let _held = membership.lock().unwrap();
            let ops = vec![WalOperation::BeginTx { tx_id: 1 }];
            let lsns = system.wal.append_batch(ops).expect("append succeeds");
            assert!(!lsns.is_empty(), "the frame must be in the ring buffer");
            tx_appended.send(()).expect("test harness alive");

            // Hold the window open long enough for the flusher to
            // (incorrectly) barge in if the lock weren't excluding it.
            std::thread::sleep(Duration::from_millis(200));

            let epoch = system
                .commit()
                .expect("commit registers")
                .expect("GroupCommit mode returns an epoch");
            tx_registered.send(epoch).expect("test harness alive");
            // The lock releases here, closing the window.
        });

        // Wait until the transaction has appended and is holding the lock.
        rx_appended.recv().expect("transaction thread alive");

        // The drain must block until the transaction's window closes.
        let start = std::time::Instant::now();
        let (entries, opened) = flusher.drain_and_open_epoch();
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(150),
            "drain_and_open_epoch did not block on the membership lock \
                 (took {elapsed:?}): the append→register window is not closed"
        );

        // The drain sees the frame AND opens an epoch at or after the one
        // the transaction registered into. Before the fix it could have
        // drained first, opening an earlier epoch — the false-success
        // interleaving.
        assert!(
            !entries.is_empty(),
            "the drained batch must contain the frame"
        );
        let epoch = opened
            .expect("entries were drained, so an epoch must open")
            .expect("open succeeded")
            .expect("coordinator present");
        let wait_epoch = rx_registered.recv().expect("transaction thread alive");
        assert!(
            epoch >= wait_epoch,
            "drain opened epoch {epoch} before the transaction registered into \
                 {wait_epoch}: the append→register window was not closed"
        );

        // Outcome attribution: fail THIS flush — the one the drain above
        // opened for the transaction's frame — and the transaction must
        // see the failure on its own epoch, not a later success for a
        // frame that never reached disk. (Deliver to the drained epoch
        // directly: `simulate_flush_outcome` opens a NEW epoch, so the
        // failure would land on an epoch the transaction never waited on
        // and the wait would time out instead.)
        flusher.finish_flush_epoch(epoch, flush_failure("the frame never reached disk"));
        let msg = gc
            .wait_for_flush(wait_epoch)
            .expect_err("the flush failed, so the waiter must see an error, not a false success")
            .to_string();
        assert!(
            msg.contains("the frame never reached disk"),
            "the failing outcome must reach the transaction's own epoch, got: {msg}"
        );
    });
}

/// Issue #3908: `flush()` drains a registered transaction's frame. If the
/// write fails, that transaction's epoch must fail, even though the
/// flusher later finishes the epoch.
#[cfg(unix)]
#[test]
fn test_failed_flush_fails_the_drained_transactions_epoch() {
    let dir = tempdir().unwrap();
    let system = quiesced_group_commit_system(dir.path());
    let gc = coordinator_of(&system);
    let flusher = test_flusher(&system, &gc);

    let (_, epoch) = system
        .append_batch_and_commit(vec![WalOperation::BeginTx { tx_id: 1 }])
        .expect("append and register");
    let epoch = epoch.expect("GroupCommit mode returns an epoch");

    system.coordinator.break_fsync();
    assert!(system.flush().is_err(), "the injected fsync failure");

    // The foreground drain already finished the epoch with a failure.
    // The flusher runs one cycle. The ring is empty, so it opens no epoch.
    flusher.perform_flush_cycle();
    let msg = gc
        .wait_for_flush(epoch)
        .expect_err("the drained frame never reached disk, so the epoch must fail")
        .to_string();
    assert!(
        !msg.contains("Timeout") && !msg.contains("timeout"),
        "{msg}"
    );
}

/// Issue #3908: the same for the key-rotation seal.
#[cfg(unix)]
#[test]
fn test_failed_seal_fails_the_drained_transactions_epoch() {
    let dir = tempdir().unwrap();
    let system = quiesced_group_commit_system(dir.path());
    let gc = coordinator_of(&system);
    let flusher = test_flusher(&system, &gc);

    let (_, epoch) = system
        .append_batch_and_commit(vec![WalOperation::BeginTx { tx_id: 1 }])
        .expect("append and register");
    let epoch = epoch.expect("GroupCommit mode returns an epoch");

    system.coordinator.break_fsync();
    assert!(system.seal_active_segment_for_rotation(|| {}).is_err());

    flusher.perform_flush_cycle();
    let msg = gc
        .wait_for_flush(epoch)
        .expect_err("the drained frame never reached disk, so the epoch must fail")
        .to_string();
    assert!(
        !msg.contains("Timeout") && !msg.contains("timeout"),
        "{msg}"
    );
}

/// Issue #3908: a refused `finish_flush` on a foreground drain goes to
/// the flusher. The flusher retries it and delivers the failure.
#[cfg(unix)]
#[test]
fn test_refused_finish_on_foreground_flush_is_retried_by_the_flusher() {
    let dir = tempdir().unwrap();
    let system = quiesced_group_commit_system(dir.path());
    let gc = coordinator_of(&system);
    let flusher = test_flusher(&system, &gc);

    let (_, epoch) = system
        .append_batch_and_commit(vec![WalOperation::BeginTx { tx_id: 1 }])
        .expect("append and register");
    let epoch = epoch.expect("GroupCommit mode returns an epoch");

    system.coordinator.break_fsync();
    gc.fail_next_acquisition_at_for_test(FINISH_FLUSH);
    let beats_before = system.flush_heartbeat();
    assert!(system.flush().is_err(), "the injected fsync failure");
    // The refused finish_flush leaves the epoch open. The failed flush wakes
    // the system's own flusher, which can retry the queued finish before
    // this check, so a closed epoch is fine only when a flusher cycle ran.
    // The heartbeat moves when that cycle completes.
    if gc.flushed_epoch().expect("frontier readable") >= epoch {
        assert!(
            poll_until(|| system.flush_heartbeat() > beats_before),
            "the refused finish_flush closed the epoch without a flusher cycle"
        );
    }

    // The flusher retries the queued finish at the top of its cycle.
    flusher.perform_flush_cycle();
    gc.wait_for_flush(epoch)
        .expect_err("the retried finish must deliver the failure, not a success");
}

/// Issue #3908: a refused `start_flush` on a foreground drain carries the
/// failure to the next epoch that opens.
#[cfg(unix)]
#[test]
fn test_refused_start_on_foreground_flush_carries_the_failure() {
    let dir = tempdir().unwrap();
    let system = quiesced_group_commit_system(dir.path());
    let gc = coordinator_of(&system);
    let flusher = test_flusher(&system, &gc);

    let (_, epoch) = system
        .append_batch_and_commit(vec![WalOperation::BeginTx { tx_id: 1 }])
        .expect("append and register");
    let epoch = epoch.expect("GroupCommit mode returns an epoch");

    system.coordinator.break_fsync();
    gc.fail_next_acquisition_at_for_test(START_FLUSH);
    assert!(system.flush().is_err(), "the injected fsync failure");

    // No epoch opened. The flusher opens the same epoch and folds in the
    // carried failure.
    flusher.perform_flush_cycle();
    gc.wait_for_flush(epoch)
        .expect_err("the carried failure must reach the epoch of the lost frame");
}

/// Issue #3908: a flush that drains nothing opens no epoch.
#[test]
fn test_empty_foreground_flush_opens_no_epoch() {
    let dir = tempdir().unwrap();
    let system = quiesced_group_commit_system(dir.path());
    let gc = coordinator_of(&system);

    let before = gc.current_epoch().expect("epoch readable");
    system.flush().expect("empty flush succeeds");
    assert_eq!(gc.current_epoch().expect("epoch readable"), before);
}

/// Issue #3908: a successful foreground flush completes its epoch, so a
/// waiter does not need the flusher.
#[test]
fn test_successful_flush_completes_the_drained_transactions_epoch() {
    let dir = tempdir().unwrap();
    let system = quiesced_group_commit_system(dir.path());
    let gc = coordinator_of(&system);

    let (_, epoch) = system
        .append_batch_and_commit(vec![WalOperation::BeginTx { tx_id: 1 }])
        .expect("append and register");
    let epoch = epoch.expect("GroupCommit mode returns an epoch");

    system.flush().expect("flush succeeds");
    gc.wait_for_flush(epoch).expect("the frame is on disk");
}

/// `flush()` must not return before the entries a background cycle has
/// already drained are written.
///
/// The cycle is held between its drain and its write. A foreground
/// `flush()` that runs in that window finds the ring empty. If it returns
/// `Ok` there, an append made before the call is not yet on disk, and
/// `flush()` broke its contract. This is the race behind the macOS failure
/// of `test_flush_thread_survives_injected_cycle_error`.
#[test]
fn test_flush_waits_for_entries_a_background_cycle_drained() {
    use std::sync::mpsc;

    /// How long the held cycle waits for the test to release it. With the
    /// race, `flush()` returns well inside this window. With the fix,
    /// `flush()` waits for the held cycle's write, so a slow machine can
    /// make the test slower but not make it fail.
    const HOLD: Duration = Duration::from_millis(500);

    let dir = tempdir().unwrap();
    let system = quiesced_group_commit_system(dir.path());
    let gc = coordinator_of(&system);

    let (drained_tx, drained_rx) = mpsc::channel::<usize>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = std::sync::Mutex::new(release_rx);
    let mut flusher = test_flusher(&system, &gc);
    flusher.test_after_drain = Some(Arc::new(move |drained| {
        if drained == 0 {
            return;
        }
        let _ = drained_tx.send(drained);
        let _ = release_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .recv_timeout(HOLD);
    }));

    system
        .append(create_test_operation(1))
        .expect("append succeeds");
    let cycle = thread::spawn(move || flusher.perform_flush_cycle());
    let drained = drained_rx
        .recv_timeout(LIVENESS_WATCHDOG)
        .expect("the background cycle drained the appended entry");
    assert_eq!(drained, 1, "the cycle drained exactly the one append");

    system.flush().expect("flush succeeds");
    let on_disk_when_flush_returned = system.total_flushed();

    let _ = release_tx.send(());
    cycle.join().expect("the background cycle finishes");

    assert!(
        on_disk_when_flush_returned >= 1,
        "flush() returned Ok while the background flusher still held the \
             drained entry unwritten: total_flushed was {on_disk_when_flush_returned}"
    );
    assert_eq!(system.total_flushed(), 1, "the entry is written once");
}

/// A transient (non-poison) coordinator error must NOT take down the flush
/// thread: it should be counted, the cycle skipped, and flushing resumed.
#[test]
fn test_flush_thread_survives_injected_cycle_error() {
    let dir = tempdir().unwrap();
    let wal = ConcurrentWalSystem::new(group_commit_config(dir.path(), 20)).unwrap();

    // Make the next flush cycle observe a non-poison error, exactly as a
    // transient coordinator failure would.
    wal.test_inject_cycle_error.store(true, Ordering::Relaxed);

    assert!(
        poll_until(|| wal.flush_cycle_errors() >= 1),
        "flush thread died on non-poison error (current .expect() behavior): \
             flush_cycle_errors stayed at {} for {:?}, so no cycle was ever skipped-and-counted",
        wal.flush_cycle_errors(),
        LIVENESS_WATCHDOG
    );

    // Surviving means the heartbeat keeps advancing AFTER the error.
    let beat_after_error = wal.flush_heartbeat();
    assert!(
        poll_until(|| wal.flush_heartbeat() > beat_after_error),
        "flush heartbeat frozen at {beat_after_error} after the injected error: the flush thread \
             did not survive it"
    );

    // ...and the WAL still round-trips real work.
    wal.append(create_test_operation(1))
        .expect("append after an injected flush-cycle error must succeed");
    wal.flush()
        .expect("flush after an injected flush-cycle error must succeed");
    assert!(
        wal.total_flushed() >= 1,
        "the post-error append must reach disk"
    );
}

/// The flusher must publish a strictly increasing heartbeat so its
/// liveness is observable from outside the thread.
#[test]
fn test_flush_heartbeat_advances() {
    let dir = tempdir().unwrap();
    let wal = ConcurrentWalSystem::new(group_commit_config(dir.path(), 10)).unwrap();

    assert!(
        poll_until(|| wal.flush_heartbeat() >= 1),
        "flush_heartbeat() never reached 1 within {LIVENESS_WATCHDOG:?} with a 10ms flush interval: \
             the flusher publishes no liveness signal"
    );

    let first = wal.flush_heartbeat();
    assert!(
        poll_until(|| wal.flush_heartbeat() > first),
        "flush_heartbeat() stuck at {first} within {LIVENESS_WATCHDOG:?}: the signal does not advance per cycle"
    );
}

/// A flusher that runs its startup cycle and then sleeps ~forever is a
/// wedged flusher; the health check must say so even though no flush has
/// actually errored.
#[test]
fn test_is_healthy_detects_stale_heartbeat() {
    let dir = tempdir().unwrap();
    // One startup cycle, then a ~1h sleep: a heartbeat that cannot advance
    // again on its own -- wedged by configuration.
    let wal = ConcurrentWalSystem::new(group_commit_config(dir.path(), 3_600_000)).unwrap();
    wal.set_health_staleness_override_micros(50_000); // 50ms

    assert!(
        poll_until(|| !wal.is_healthy()),
        "is_healthy() stayed true for {LIVENESS_WATCHDOG:?} with the heartbeat frozen far beyond the \
             50ms staleness override: a wedged flusher is invisible to health checks"
    );
    assert_eq!(
        wal.consecutive_flush_errors(),
        0,
        "no flush actually failed here; only the heartbeat is stale"
    );
}

/// Edge pin (passes before AND after the liveness fix): a durability mode
/// with no flush thread has no heartbeat to go stale, so it must stay
/// healthy no matter how strict the staleness threshold is.
#[test]
fn test_is_healthy_true_without_flush_thread() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path())
        .with_durability_mode(DurabilityMode::Synchronous);
    let wal = ConcurrentWalSystem::new(config).unwrap();

    assert_eq!(
        wal.flush_heartbeat(),
        0,
        "Synchronous mode runs no background flusher"
    );
    wal.set_health_staleness_override_micros(1); // absurdly strict
    thread::sleep(Duration::from_millis(20));

    assert!(
        wal.is_healthy(),
        "a WAL with no flush thread has no heartbeat that can go stale"
    );
    wal.append(create_test_operation(1)).unwrap();
    assert!(
        wal.is_healthy(),
        "synchronous appends keep the WAL healthy regardless of heartbeat staleness"
    );
}

/// Pure formula: ten flush intervals, floored at five seconds.
///
/// The floor is what the default 10ms interval actually gets, and it is
/// deliberately far above a plausible scheduling or fsync hiccup: a
/// stalled flusher stays stalled, so the only thing a tight floor buys is
/// false alarms.
#[test]
fn test_staleness_threshold_formula() {
    assert_eq!(
        heartbeat_staleness_threshold(Duration::from_millis(10)),
        Duration::from_secs(5),
        "short intervals are floored at 5s"
    );
    assert_eq!(
        heartbeat_staleness_threshold(Duration::from_millis(200)),
        Duration::from_secs(5),
        "2s of ten-intervals is still below the floor"
    );
    assert_eq!(
        heartbeat_staleness_threshold(Duration::from_millis(1000)),
        Duration::from_secs(10),
        "above the floor the threshold is 10x the interval"
    );
    assert_eq!(
        heartbeat_staleness_threshold(Duration::ZERO),
        Duration::from_secs(5),
        "a zero interval still gets the floor"
    );
}

/// No panicking construct may remain on the flush-thread path.
///
/// A panic on that thread kills the only consumer of the ring buffers,
/// which IS the #3798 stall: writers then pile up behind full buffers with
/// nothing left to drain them. The scan therefore covers every region the
/// flush thread executes -- the flusher itself, the spawn site, and the
/// loop entry point -- delimited by explicit marker comments so the guard
/// travels with the code instead of with a heading someone may rename.
///
/// The poison arm's deliberate `panic!` stays allowed: a poisoned
/// coordinator means a thread died holding the lock, and continuing would
/// hang every waiter (see `note_cycle_error`).
#[test]
fn test_no_panicking_constructs_on_flush_thread_path() {
    const SOURCE: &str = include_str!("../concurrent_system.rs");

    // Markers and needles are assembled at runtime so this test's own
    // source can never match itself.
    let begin = format!("// ---- flush-thread path: {} ----", "begin");
    let end = format!("// ---- flush-thread path: {} ----", "end");

    let mut regions: Vec<&str> = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = SOURCE[cursor..].find(begin.as_str()) {
        let start = cursor + rel + begin.len();
        let rel_end = SOURCE[start..]
            .find(end.as_str())
            .expect("every flush-thread begin marker needs a matching end marker");
        regions.push(&SOURCE[start..start + rel_end]);
        cursor = start + rel_end + end.len();
    }

    assert_eq!(
        regions.len(),
        3,
        "expected three marked flush-thread regions (the flusher, the spawn site, and \
             flush_loop); markers were moved or dropped"
    );
    // Coverage anchors: a region pair collapsed around nothing would keep
    // the scan green while guarding no code at all.
    let all = regions.concat();
    for anchor in ["impl BackgroundFlusher", "thread::spawn", "fn flush_loop"] {
        assert!(
            all.contains(anchor),
            "the marked regions no longer cover `{anchor}`: the guard is watching the \
                 wrong code"
        );
    }

    for needle in [
        format!("{}{}", ".expect", "("),
        format!("{}{}", ".unwrap", "()"),
        format!("{}{}", "print", "ln!"),
        format!("{}{}", "eprint", "ln!"),
    ] {
        let hits: usize = regions.iter().map(|r| r.matches(&needle).count()).sum();
        assert_eq!(
            hits, 0,
            "found {hits} `{needle}` on the flush-thread path: a non-poison error must be counted \
                 and skipped, and logging must go through the non-panicking helper (the \
                 print macros panic on EPIPE)"
        );
    }
}

// ── Issue #3804: foreground callers behind a stalled fsync ───────────

mod issue_3804 {
    use super::*;
    use crate::storage::wal::writer_lock::WriterPhase;
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;

    /// Upper limit for a call that must not hang.
    const HANG: Duration = Duration::from_secs(10);

    fn wal_with(
        dir: &std::path::Path,
        mode: DurabilityMode,
        acquire_timeout_ms: u64,
    ) -> Arc<ConcurrentWalSystem> {
        let config = ConcurrentWalSystemConfig::new(dir)
            .with_durability_mode(mode)
            .with_acquire_timeout_ms(acquire_timeout_ms);
        Arc::new(ConcurrentWalSystem::new(config).unwrap())
    }

    fn wait_for_fsync(wal: &ConcurrentWalSystem) {
        let deadline = Instant::now() + HANG;
        while wal.coordinator.writer_phase() != WriterPhase::Fsync {
            assert!(Instant::now() < deadline, "holder never reached fsync");
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Start an `append_sync` that stops at the fsync point. The caller
    /// must hold a `stall_fsync` guard.
    fn stall_holder(wal: &Arc<ConcurrentWalSystem>) -> thread::JoinHandle<Result<LSN>> {
        let holder = {
            let w = Arc::clone(wal);
            thread::spawn(move || w.append_sync(create_test_operation(1)))
        };
        wait_for_fsync(wal);
        holder
    }

    /// Run `f` on a thread. Fail if it does not finish within [`HANG`].
    fn finishes<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> R {
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(HANG)
            .expect("foreground WAL call hung behind a stalled fsync")
    }

    fn assert_names(err: &Error, site: &str, holder: &str) {
        let text = err.to_string();
        for needle in [site, holder, "'fsync'", "drained no entries"] {
            assert!(text.contains(needle), "missing {needle:?} in: {text}");
        }
    }

    #[test]
    fn foreground_calls_time_out_behind_stalled_fsync() {
        let dir = tempdir().unwrap();
        let wal = wal_with(dir.path(), DurabilityMode::Synchronous, 150);
        let stall = wal.coordinator.stall_fsync();
        let holder = stall_holder(&wal);
        let h = "site 'append_sync'";

        let w = Arc::clone(&wal);
        let flush = finishes(move || {
            w.append_async(create_test_operation(2))?;
            w.flush()
        });
        assert_names(&flush.expect_err("flush must time out"), "'flush'", h);

        let w = Arc::clone(&wal);
        let append = finishes(move || w.append_sync(create_test_operation(3)));
        assert_names(
            &append.expect_err("append_sync must time out"),
            "at site 'append_sync'",
            h,
        );

        let w = Arc::clone(&wal);
        let batch = finishes(move || w.append_batch(vec![create_test_operation(4)]));
        assert_names(
            &batch.expect_err("append_batch must time out"),
            "'append_batch'",
            h,
        );

        let w = Arc::clone(&wal);
        let commit = finishes(move || w.commit());
        assert_names(&commit.expect_err("commit must time out"), "'commit'", h);

        let advanced = Arc::new(AtomicBool::new(false));
        let (w, a) = (Arc::clone(&wal), Arc::clone(&advanced));
        let rotate = finishes(move || {
            w.seal_active_segment_for_rotation(move || a.store(true, Ordering::SeqCst))
        });
        assert_names(
            &rotate.expect_err("rotation must time out"),
            "'key_rotation'",
            h,
        );
        assert!(
            !advanced.load(Ordering::SeqCst),
            "rotation must not advance"
        );

        assert_eq!(wal.writer_acquire_timeouts(), 5);

        // Release the volume. The holder finishes, and the buffered
        // entries of the timed-out calls are not lost.
        drop(stall);
        holder.join().unwrap().expect("held append completes");
        wal.flush().expect("flush after release");
        let on_disk = wal.read_from(LSN::initial()).unwrap().len();
        assert_eq!(
            on_disk, 4,
            "holder + flush + append_sync + append_batch entries"
        );
    }

    #[test]
    fn group_commit_foreground_times_out_behind_background_fsync() {
        // The headline case: the background flusher holds the lock in fsync.
        let dir = tempdir().unwrap();
        let wal = wal_with(dir.path(), DurabilityMode::group_commit_default(), 150);
        let stall = wal.coordinator.stall_fsync();
        wal.append_async(create_test_operation(1)).unwrap();
        wal.commit().unwrap();
        wait_for_fsync(&wal);

        let h = "site 'background_flush'";
        let w = Arc::clone(&wal);
        let flush = finishes(move || {
            w.append_async(create_test_operation(2))?;
            w.flush()
        });
        assert_names(&flush.expect_err("flush must time out"), "'flush'", h);

        let w = Arc::clone(&wal);
        let rotate = finishes(move || w.seal_active_segment_for_rotation(|| {}));
        assert_names(
            &rotate.expect_err("rotation must time out"),
            "'key_rotation'",
            h,
        );
        assert_eq!(wal.writer_acquire_timeouts(), 2);

        // Release the volume. The real fsync that follows can be slow on
        // a busy runner, so do not race it with a bounded foreground
        // flush. Wait for the background flusher to write both entries.
        drop(stall);
        let deadline = Instant::now() + HANG;
        while wal.read_from(LSN::initial()).unwrap().len() < 2 {
            assert!(
                Instant::now() < deadline,
                "buffered entries never reached disk"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(wal.read_from(LSN::initial()).unwrap().len(), 2);
    }

    #[test]
    fn synchronous_shutdown_flushes_buffered_entries() {
        // Synchronous mode has no flush thread. An entry that a timed-out
        // call left in the ring buffer must still reach disk on shutdown.
        let dir = tempdir().unwrap();
        {
            let wal = wal_with(dir.path(), DurabilityMode::Synchronous, 150);
            wal.append_async(create_test_operation(1)).unwrap();
        }
        let wal = wal_with(dir.path(), DurabilityMode::Synchronous, 150);
        assert_eq!(wal.read_from(LSN::initial()).unwrap().len(), 1);
    }

    #[test]
    fn zero_timeout_keeps_legacy_unbounded_wait() {
        let dir = tempdir().unwrap();
        let wal = wal_with(dir.path(), DurabilityMode::Synchronous, 0);
        let stall = wal.coordinator.stall_fsync();
        let holder = stall_holder(&wal);

        let (tx, rx) = std::sync::mpsc::channel();
        let w = Arc::clone(&wal);
        let waiter = thread::spawn(move || {
            let _ = tx.send(w.append_sync(create_test_operation(2)).is_ok());
        });
        // Still waiting well past any small bound.
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());

        drop(stall);
        assert!(rx.recv_timeout(HANG).expect("waiter finishes"));
        holder.join().unwrap().expect("held append completes");
        waiter.join().unwrap();
        assert_eq!(wal.writer_acquire_timeouts(), 0);
    }
}

// ── Async mode: a full stripe wakes the background flusher ────────────

/// An Async-mode WAL with one 4-slot stripe whose flusher ticks once a
/// minute, so only a wake-up drains the ring within the test. The 5 s stall
/// bound turns a writer that waits for the next tick into a test failure
/// instead of a minute-long hang.
fn tiny_async_wal(dir: &std::path::Path) -> ConcurrentWalSystem {
    let mut config = ConcurrentWalSystemConfig::new(dir)
        .with_durability_mode(DurabilityMode::Async {
            flush_interval_ms: 60_000,
        })
        .with_flush_interval_ms(60_000)
        .with_num_stripes(1)
        .with_max_append_block_ms(5_000);
    config.stripe_capacity = 4;
    ConcurrentWalSystem::new(config).unwrap()
}

/// Before the fix, the fifth single append found the stripe full and slept
/// until the flusher's next timer tick (a minute here, `flush_interval_ms`
/// in general): Async throughput was one stripe of entries per tick.
#[test]
fn async_mode_full_stripe_wakes_the_flusher_for_single_appends() {
    let dir = tempdir().unwrap();
    let wal = tiny_async_wal(dir.path());
    for i in 1..=32 {
        wal.append(create_test_operation(i))
            .unwrap_or_else(|e| panic!("append {i} must not wait for the timer tick: {e}"));
    }
    assert_eq!(wal.total_appends(), 32);
    assert!(
        wal.backpressure_naps() > 0,
        "a 4-slot stripe must have filled at least once"
    );
}

/// The write-transaction path appends a whole frame per commit.
#[test]
fn async_mode_full_stripe_wakes_the_flusher_for_commit_frames() {
    let dir = tempdir().unwrap();
    let wal = tiny_async_wal(dir.path());
    for k in 0..16_u64 {
        wal.append_batch_and_commit(ops(3 * k + 1..=3 * k + 3))
            .unwrap_or_else(|e| panic!("frame {k} must not wait for the timer tick: {e}"));
    }
    assert_eq!(wal.total_appends(), 48);
}

/// A batch wider than the stripe relies on the flusher draining during the
/// append; it must not wait one tick per stripe-full.
#[test]
fn async_mode_batch_wider_than_the_stripe_wakes_the_flusher() {
    let dir = tempdir().unwrap();
    let wal = tiny_async_wal(dir.path());
    let lsns = wal
        .append_batch_async(ops(1..=10))
        .expect("a 10-entry batch on a 4-slot stripe must complete");
    assert_eq!(lsns.len(), 10);
    wal.flush().unwrap();
    assert_eq!(durable_lsns(&wal), (1..=10).collect::<Vec<u64>>());
}

/// `flush` leaves the entries of an async mode in the page cache.
/// `flush_durable` must sync them, also when the ring is empty (ADR-0089).
#[cfg(unix)]
#[test]
fn a_durable_flush_syncs_in_every_mode() {
    for mode in [
        DurabilityMode::Async {
            flush_interval_ms: 60_000,
        },
        DurabilityMode::GroupCommit {
            max_delay_ms: 10,
            max_batch_size: 10,
        },
        DurabilityMode::Synchronous,
    ] {
        let dir = tempdir().unwrap();
        let config = ConcurrentWalSystemConfig::new(dir.path()).with_durability_mode(mode);
        let system = ConcurrentWalSystem::new(config).unwrap();
        system.flush_durable().unwrap();
        system.append(WalOperation::BeginTx { tx_id: 1 }).unwrap();
        system.flush_durable().unwrap();
        system.coordinator.break_fsync();
        system.flush().unwrap();
        assert!(system.flush_durable().is_err(), "{mode:?}");
    }
}

/// An async mode seals a segment without a sync. A later `flush_durable` must
/// sync the sealed segments too.
#[cfg(unix)]
#[test]
fn a_durable_flush_syncs_the_sealed_segments() {
    let dir = tempdir().unwrap();
    let mut config =
        ConcurrentWalSystemConfig::new(dir.path()).with_durability_mode(DurabilityMode::Async {
            flush_interval_ms: 60_000,
        });
    config.segment_size = 64;
    config.segments_to_retain = 100;
    let system = ConcurrentWalSystem::new(config).unwrap();
    for tx_id in 1..=20 {
        system.append(WalOperation::BeginTx { tx_id }).unwrap();
        system.flush().unwrap();
    }
    assert!(system.coordinator.current_segment_id() > 3);
    // A directory cannot be opened for writing, so a sync of it fails.
    let sealed = dir.path().join("000002.log");
    std::fs::remove_file(&sealed).unwrap();
    std::fs::create_dir(&sealed).unwrap();
    assert!(system.flush_durable().is_err());
    // A segment that truncation removed is no error.
    std::fs::remove_dir(&sealed).unwrap();
    system.flush_durable().unwrap();
    // The segments are done, so the next call leaves them alone.
    std::fs::create_dir(&sealed).unwrap();
    system.flush_durable().unwrap();
}
