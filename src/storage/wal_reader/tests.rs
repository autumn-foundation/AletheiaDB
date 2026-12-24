use super::*;
use crate::GLOBAL_INTERNER;
use crate::core::id::NodeId;
use crate::core::property::PropertyMap;
use crate::core::temporal::time;
use crate::storage::wal::DurabilityMode;
use crate::storage::wal::WalOperation;
use crate::storage::wal::concurrent_system::{ConcurrentWalSystem, ConcurrentWalSystemConfig};
use tempfile::tempdir;

fn create_op(id: u64) -> WalOperation {
    WalOperation::CreateNode {
        version_id: None,
        node_id: NodeId::new(id).unwrap(),
        label: GLOBAL_INTERNER.intern(format!("ReaderNode{id}")).unwrap(),
        properties: PropertyMap::new(),
        valid_from: time::now(),
        provenance: None,
    }
}

/// Plaintext directory: `read_wal_entries_with_cipher_and_options` with
/// `None` (and its `read_wal_entries_with_options` delegator) must return
/// every durable entry. Exercises the plaintext-delegation branch of the
/// new cipher-aware reader directly at the unit level (integration tests
/// that also hit it live under `tests/`, which coverage ignores).
#[test]
fn cipher_and_options_reads_plaintext_with_none() {
    let dir = tempdir().unwrap();
    {
        let config = ConcurrentWalSystemConfig::new(dir.path())
            .with_durability_mode(DurabilityMode::Synchronous);
        let wal = ConcurrentWalSystem::new(config).unwrap();
        wal.append(create_op(1)).unwrap();
        wal.append(create_op(2)).unwrap();
        // drop → flush any remainder
    }

    let via_cipher_fn =
        read_wal_entries_with_cipher_and_options(dir.path(), LSN(1), None, true).unwrap();
    assert_eq!(
        via_cipher_fn.len(),
        2,
        "plaintext read via the cipher-aware function (None) must return both entries"
    );

    // The thin delegator must return the identical set.
    let via_delegator = read_wal_entries_with_options(dir.path(), LSN(1), true).unwrap();
    let lsns_a: Vec<u64> = via_cipher_fn.iter().map(|e| e.lsn.0).collect();
    let lsns_b: Vec<u64> = via_delegator.iter().map(|e| e.lsn.0).collect();
    assert_eq!(
        lsns_a, lsns_b,
        "delegator must match the cipher-aware reader"
    );
    assert_eq!(lsns_a, vec![1, 2]);
}

/// Encrypted directory: the reader MUST thread the supplied cipher through
/// (decrypt path) — and MUST fail without it. Guards the fix that
/// `ConcurrentWalSystem::read_from` no longer drops the cipher, and kills
/// the mutant that would ignore the `cipher` argument.
#[cfg(feature = "encryption")]
#[test]
fn cipher_and_options_decrypts_encrypted_and_requires_cipher() {
    use crate::encryption::key_provider::FileKeyProvider;
    use crate::encryption::{EncryptionConfig, EncryptionManager};

    let dir = tempdir().unwrap();
    let key_path = dir.path().join("mek.key");
    FileKeyProvider::generate_key_file(&key_path).unwrap();
    let manager = EncryptionManager::from_config(&EncryptionConfig::file_based(&key_path)).unwrap();
    let cipher = Arc::clone(manager.wal_cipher());

    {
        let mut config = ConcurrentWalSystemConfig::new(dir.path())
            .with_durability_mode(DurabilityMode::Synchronous);
        config.wal_cipher = Some(Arc::clone(&cipher));
        let wal = ConcurrentWalSystem::new(config).unwrap();
        wal.append(create_op(1)).unwrap();
        wal.append(create_op(2)).unwrap();
    }

    // With the cipher: entries decode.
    let decrypted =
        read_wal_entries_with_cipher_and_options(dir.path(), LSN(1), Some(&cipher), true).unwrap();
    assert_eq!(
        decrypted.iter().map(|e| e.lsn.0).collect::<Vec<_>>(),
        vec![1, 2],
        "encrypted segments must decode when the cipher is threaded through"
    );

    // Without the cipher: encrypted segments cannot be read (proves the
    // cipher argument is load-bearing, not ignored).
    assert!(
        read_wal_entries_with_cipher_and_options(dir.path(), LSN(1), None, true).is_err(),
        "reading an encrypted WAL without a cipher must hard-error"
    );
}
