//! An encrypted database opens with the cipher that its files name, and a
//! wrong key or cipher is an error, not an empty database (Issue #4272).
//!
//! `Auto` follows the CPU, so each test writes with the cipher that `Auto` does
//! not choose on this machine. That is what a directory from another CPU type
//! looks like.

use aletheiadb::encryption::config::EncryptionConfig;
use aletheiadb::encryption::factory::Algorithm;
use aletheiadb::*;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

/// The cipher that `Auto` does not choose on this CPU.
fn foreign() -> Algorithm {
    match Algorithm::Auto.resolve() {
        Algorithm::Aes256Gcm => Algorithm::ChaCha20Poly1305,
        _ => Algorithm::Aes256Gcm,
    }
}

struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("right.hex"), "42".repeat(32)).unwrap();
        std::fs::write(dir.path().join("wrong.hex"), "43".repeat(32)).unwrap();
        Self { dir }
    }

    fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    fn open(&self, key: &str, algorithm: Algorithm) -> Result<AletheiaDB> {
        let config = AletheiaDBConfig::builder()
            .wal(
                WalConfigBuilder::new()
                    .wal_dir(self.data().join("wal"))
                    .durability_mode(DurabilityMode::Synchronous)
                    .build(),
            )
            .persistence(PersistenceConfig {
                enabled: true,
                data_dir: self.data().join("indexes"),
                load_on_startup: true,
                ..Default::default()
            })
            .encryption(EncryptionConfig {
                algorithm,
                ..EncryptionConfig::file_based(self.dir.path().join(key))
            })
            .build();
        AletheiaDB::with_unified_config(config)
    }

    /// A directory with `nodes` nodes in the WAL. A clean close also saves the
    /// index snapshot; a crash leaves the WAL only.
    fn write(&self, algorithm: Algorithm, nodes: usize, clean_close: bool) {
        let db = self.open("right.hex", algorithm).unwrap();
        for _ in 0..nodes {
            db.create_node("N", Default::default()).unwrap();
        }
        if clean_close {
            db.persist_indexes().unwrap();
        } else {
            db.simulate_crash();
        }
    }

    /// Every file but the lock files, with its bytes.
    fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, out);
                } else if !path.ends_with("writer.lock") {
                    let bytes = std::fs::read(&path).unwrap();
                    out.insert(path, bytes);
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.data(), &mut out);
        out
    }

    /// The open fails, says why, and changes no file.
    fn assert_refused(&self, key: &str, algorithm: Algorithm) {
        let before = self.files();
        match self.open(key, algorithm) {
            Ok(db) => panic!(
                "opened with {key} and {algorithm:?}: {} nodes",
                db.node_count()
            ),
            Err(e) => assert!(e.to_string().contains("encryption.algorithm"), "{e}"),
        }
        assert!(before == self.files(), "the refused open changed the files");
    }

    fn assert_opens(&self, algorithm: Algorithm, nodes: usize) {
        let db = self.open("right.hex", algorithm).unwrap();
        assert_eq!(db.node_count(), nodes);
    }
}

#[test]
fn auto_uses_the_cipher_of_the_index_files() {
    let f = Fixture::new();
    f.write(foreign(), 5, true);
    f.assert_opens(Algorithm::Auto, 5);
    // The close above saved the indexes again, with the same cipher.
    f.assert_opens(Algorithm::Auto, 5);
    f.assert_opens(foreign(), 5);
}

#[test]
fn a_wrong_named_cipher_is_refused() {
    let f = Fixture::new();
    f.write(foreign(), 5, true);
    f.assert_refused("right.hex", Algorithm::Auto.resolve());
    f.assert_opens(foreign(), 5);
}

#[test]
fn a_wrong_key_is_refused() {
    let f = Fixture::new();
    f.write(foreign(), 5, true);
    f.assert_refused("wrong.hex", foreign());
    f.assert_refused("wrong.hex", Algorithm::Auto);
    f.assert_opens(foreign(), 5);
}

/// The index files alone are enough to refuse: a snapshot can hold data that
/// is no longer in the WAL.
#[test]
fn a_wrong_key_is_refused_without_a_wal() {
    let f = Fixture::new();
    f.write(foreign(), 5, true);
    std::fs::remove_file(f.data().join("wal/000001.log")).unwrap();
    f.assert_refused("wrong.hex", foreign());
    f.assert_opens(foreign(), 5);
}

/// With no snapshot nothing names the cipher, so `Auto` cannot find it. One
/// committed node is enough to refuse.
#[test]
fn a_wrong_cipher_or_key_is_refused_before_the_first_snapshot() {
    let f = Fixture::new();
    f.write(foreign(), 1, false);
    f.assert_refused("right.hex", Algorithm::Auto);
    f.assert_refused("wrong.hex", foreign());
    f.assert_opens(foreign(), 1);
}

/// Before the fix, an open with the wrong cipher replaced the snapshot with an
/// empty one under that cipher. The WAL still has the data, so `Auto` must not
/// trust that snapshot.
#[test]
fn a_snapshot_replaced_under_another_cipher_does_not_hide_the_wal() {
    let f = Fixture::new();
    f.write(foreign(), 5, true);
    let other = Fixture::new();
    other.write(Algorithm::Auto, 0, true);
    let indexes = f.data().join("indexes");
    std::fs::remove_dir_all(&indexes).unwrap();
    std::fs::rename(other.data().join("indexes"), &indexes).unwrap();

    f.assert_refused("right.hex", Algorithm::Auto);
    f.assert_opens(foreign(), 5);
}

/// The old bug also let a session write under the wrong cipher. Those writes
/// are in a segment of their own, and are not dropped without a word.
#[test]
fn a_segment_under_another_cipher_is_refused_by_name() {
    let f = Fixture::new();
    f.write(foreign(), 5, false);
    let other = Fixture::new();
    other.write(Algorithm::Auto, 1, false);
    let segment = f.data().join("wal/000002.log");
    std::fs::rename(other.data().join("wal/000001.log"), &segment).unwrap();

    f.assert_refused("right.hex", foreign());
    let error = f.open("right.hex", foreign()).err().unwrap().to_string();
    assert!(error.contains("000002.log"), "{error}");
    // What the error says to do works.
    std::fs::remove_file(&segment).unwrap();
    f.assert_opens(foreign(), 5);
}

/// A crash in the first write of a new database leaves a frame that is not
/// complete: the file is short, or the missing part reads as zeros. No commit
/// was acknowledged, so that still opens, empty.
#[test]
fn a_torn_first_write_still_opens() {
    let f = Fixture::new();
    f.write(Algorithm::Auto, 1, false);
    let bytes = std::fs::read(f.data().join("wal/000001.log")).unwrap();
    // 9 bytes of header, then the length of the first frame.
    let first_frame = 13 + u32::from_le_bytes(bytes[9..13].try_into().unwrap()) as usize;
    for written in 9..first_frame {
        for zeros in [0, bytes.len() - written] {
            let torn = Fixture::new();
            std::fs::create_dir_all(torn.data().join("wal")).unwrap();
            let mut left = bytes[..written].to_vec();
            left.resize(written + zeros, 0);
            std::fs::write(torn.data().join("wal/000001.log"), left).unwrap();
            torn.assert_opens(Algorithm::Auto, 0);
        }
    }
}

/// One damaged frame that a good frame follows is damage, not a wrong key, and
/// keeps its own error.
#[test]
fn one_damaged_frame_is_not_reported_as_a_wrong_key() {
    let f = Fixture::new();
    f.write(Algorithm::Auto, 3, false);
    let segment = f.data().join("wal/000001.log");
    let mut bytes = std::fs::read(&segment).unwrap();
    bytes[9 + 4 + 40] ^= 0xff;
    std::fs::write(&segment, &bytes).unwrap();
    let error = match f.open("right.hex", Algorithm::Auto) {
        Ok(db) => panic!("opened with {} nodes", db.node_count()),
        Err(e) => e.to_string(),
    };
    assert!(error.contains("Failed to decrypt WAL entry"), "{error}");
}
