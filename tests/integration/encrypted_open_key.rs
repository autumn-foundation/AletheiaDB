//! Issue #4272: an encrypted database opens with the cipher that its files
//! were written with. When the key or the cipher cannot read the files, open
//! fails. It does not give an empty database.

#![cfg(not(target_arch = "wasm32"))]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use aletheiadb::config::durable_config_for_data_dir;
use aletheiadb::encryption::config::EncryptionConfig;
use aletheiadb::encryption::factory::Algorithm;
use aletheiadb::encryption::key_provider::FileKeyProvider;
use aletheiadb::{AletheiaDB, AletheiaDBConfig, PropertyMapBuilder};
use tempfile::TempDir;

const NODES: usize = 8;

/// The cipher that `auto` selects on this machine.
fn native() -> Algorithm {
    Algorithm::Auto.resolve()
}

/// The cipher that `auto` selects on the other CPU type.
fn foreign() -> Algorithm {
    match native() {
        Algorithm::Aes256Gcm => Algorithm::ChaCha20Poly1305,
        _ => Algorithm::Aes256Gcm,
    }
}

struct Fixture {
    dir: TempDir,
    key: PathBuf,
    other_key: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().expect("tempdir");
        let key = dir.path().join("master.key");
        let other_key = dir.path().join("other.key");
        FileKeyProvider::generate_key_file(&key).expect("key");
        FileKeyProvider::generate_key_file(&other_key).expect("other key");
        Self {
            dir,
            key,
            other_key,
        }
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("db")
    }

    fn config_at(&self, root: &Path, key: &Path, algorithm: Algorithm) -> AletheiaDBConfig {
        let mut config = durable_config_for_data_dir(root);
        config.encryption = EncryptionConfig {
            algorithm,
            ..EncryptionConfig::file_based(key)
        };
        config
    }

    fn try_open(&self, key: &Path, algorithm: Algorithm) -> aletheiadb::Result<AletheiaDB> {
        AletheiaDB::with_unified_config(self.config_at(&self.root(), key, algorithm))
    }

    fn open(&self, algorithm: Algorithm) -> AletheiaDB {
        self.try_open(&self.key, algorithm).expect("open")
    }

    /// Writes a database with `algorithm` and closes it, so that it has index
    /// files and one WAL segment.
    fn closed(algorithm: Algorithm) -> Self {
        let fixture = Self::new();
        let db = fixture.open(algorithm);
        add_nodes(&db, NODES);
        drop(db);
        fixture
    }

    /// The same, but the process stops before it writes an index file.
    fn crashed(algorithm: Algorithm) -> Self {
        let fixture = Self::new();
        let db = fixture.open(algorithm);
        add_nodes(&db, NODES);
        db.simulate_crash();
        assert_eq!(index_files(&fixture.root()).len(), 0, "no index files");
        fixture
    }

    fn wal_dir(&self) -> PathBuf {
        durable_config_for_data_dir(self.root()).wal.wal_dir
    }
}

fn add_nodes(db: &AletheiaDB, count: usize) {
    for n in 0..count {
        let properties = PropertyMapBuilder::new().insert("n", n as i64).build();
        db.create_node("Item", properties).expect("create node");
    }
}

/// Every encrypted index file below `root`, with its bytes.
fn index_files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).expect("read dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                pending.push(path);
            } else {
                let bytes = std::fs::read(&path).expect("read");
                if bytes.starts_with(b"AEIX") {
                    files.insert(path, bytes);
                }
            }
        }
    }
    files
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("create dir");
    for entry in std::fs::read_dir(from).expect("read dir") {
        let entry = entry.expect("entry");
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).expect("copy");
        }
    }
}

fn refused(fixture: &Fixture, key: &Path, algorithm: Algorithm) -> String {
    match fixture.try_open(key, algorithm) {
        Ok(db) => panic!("open gave a database with {} nodes", db.node_count()),
        Err(error) => error.to_string(),
    }
}

#[test]
fn auto_reads_a_database_from_the_other_cpu_type() {
    for fixture in [Fixture::closed(foreign()), Fixture::crashed(foreign())] {
        let db = fixture.open(Algorithm::Auto);
        assert_eq!(db.node_count(), NODES);
        add_nodes(&db, 1);
        drop(db);

        // The new files have the same cipher as the old ones.
        assert_eq!(fixture.open(foreign()).node_count(), NODES + 1);
        assert_eq!(fixture.open(Algorithm::Auto).node_count(), NODES + 1);
    }
}

#[test]
fn auto_reads_a_wal_only_database_from_the_other_cpu_type() {
    let fixture = Fixture::new();
    let open = |algorithm| {
        let mut config = fixture.config_at(&fixture.root(), &fixture.key, algorithm);
        config.persistence.enabled = false;
        AletheiaDB::with_unified_config(config).expect("open")
    };
    let db = open(foreign());
    add_nodes(&db, NODES);
    drop(db);
    assert_eq!(open(Algorithm::Auto).node_count(), NODES);
}

/// With no WAL entry left, the index file headers name the cipher.
#[test]
fn auto_reads_index_files_from_the_other_cpu_type_without_a_wal() {
    let fixture = Fixture::closed(foreign());
    std::fs::remove_dir_all(fixture.wal_dir()).expect("remove WAL");
    assert_eq!(fixture.open(Algorithm::Auto).node_count(), NODES);
}

/// An earlier build opened the directory with the other cipher and put an empty
/// index snapshot over the good one. The WAL still has the data.
#[test]
fn auto_reads_a_directory_whose_snapshot_the_other_cipher_replaced() {
    let fixture = Fixture::closed(foreign());
    let empty = fixture.dir.path().join("empty");
    drop(
        AletheiaDB::with_unified_config(fixture.config_at(&empty, &fixture.key, native()))
            .expect("open"),
    );
    let empty_config = durable_config_for_data_dir(&empty);
    std::fs::remove_dir_all(empty_config.wal.wal_dir).expect("remove WAL");
    for path in index_files(&fixture.root()).into_keys() {
        std::fs::remove_file(path).expect("remove index file");
    }
    copy_dir(&empty, &fixture.root());
    assert!(!index_files(&fixture.root()).is_empty());

    assert_eq!(fixture.open(Algorithm::Auto).node_count(), NODES);
}

#[test]
fn a_wrong_cipher_or_key_is_refused_and_changes_no_index_file() {
    for fixture in [Fixture::closed(native()), Fixture::crashed(native())] {
        let before = index_files(&fixture.root());

        refused(&fixture, &fixture.key, foreign());
        for algorithm in [Algorithm::Auto, native(), foreign()] {
            refused(&fixture, &fixture.other_key, algorithm);
        }

        assert_eq!(index_files(&fixture.root()), before);
        assert_eq!(fixture.open(Algorithm::Auto).node_count(), NODES);
    }
}

#[test]
fn a_wrong_cipher_or_key_is_refused_without_a_wal() {
    let fixture = Fixture::closed(native());
    std::fs::remove_dir_all(fixture.wal_dir()).expect("remove WAL");

    let wrong_cipher = refused(&fixture, &fixture.key, foreign());
    assert!(
        wrong_cipher.contains("aes-256-gcm") && wrong_cipher.contains("chacha20-poly1305"),
        "names both ciphers: {wrong_cipher}"
    );
    refused(&fixture, &fixture.other_key, Algorithm::Auto);

    assert_eq!(fixture.open(Algorithm::Auto).node_count(), NODES);
}

/// The key can read the index files, but not the WAL: commits would be lost.
#[test]
fn a_wal_that_the_key_cannot_read_is_refused_when_the_index_files_are_readable() {
    let fixture = Fixture::closed(native());
    let other = Fixture::closed(native());
    std::fs::remove_dir_all(fixture.wal_dir()).expect("remove WAL");
    copy_dir(&other.wal_dir(), &fixture.wal_dir());
    refused(&fixture, &fixture.key, native());
}
