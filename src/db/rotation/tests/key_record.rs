//! After a rotation, `encryption.state` and the open database both name the new
//! key. Open takes the key from that file, so an old name there means a database
//! that no key in the config can open.

use super::*;
use crate::db::encryption_state::{encryption_state_path, read_encryption_state};

/// A database directory and the keys of a test.
struct Fixture {
    tmp: TempDir,
    /// Whether the database has a cold tier.
    cold: bool,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            tmp: TempDir::new().unwrap(),
            cold: true,
        };
        for name in ["first", "second", "third"] {
            crate::encryption::FileKeyProvider::generate_key_file(&fixture.key_path(name)).unwrap();
        }
        fixture
    }

    /// A database that started as plaintext and then got the key `first`.
    fn enabled() -> Self {
        let fixture = Self::new();
        let mut db = fixture.open();
        node_with_cold_history(&db);
        db.enable_encryption(fixture.key("first")).unwrap();
        fixture
    }

    fn key_path(&self, name: &str) -> std::path::PathBuf {
        self.tmp.path().join(format!("{name}.key"))
    }

    fn key(&self, name: &str) -> KeyProviderConfig {
        KeyProviderConfig::File {
            path: self.key_path(name),
        }
    }

    fn data_dir(&self) -> std::path::PathBuf {
        self.tmp.path().join("data")
    }

    fn ledger_exists(&self) -> bool {
        self.data_dir().join("rotation.state").exists()
    }

    fn recorded_key(&self) -> Option<KeyProviderConfig> {
        read_encryption_state(&self.data_dir())
            .unwrap()
            .and_then(|state| state.key_source)
    }

    /// Opens with a config that has no encryption, as before the enable. Only
    /// `encryption.state` can name the key.
    fn open(&self) -> AletheiaDB {
        AletheiaDB::with_unified_config(self.config()).unwrap()
    }

    fn config(&self) -> AletheiaDBConfig {
        let root = self.tmp.path();
        let mut config = AletheiaDBConfig::builder()
            .wal(WalConfigBuilder::new().wal_dir(root.join("wal")).build())
            .persistence(crate::storage::index_persistence::PersistenceConfig {
                enabled: true,
                data_dir: self.data_dir(),
                load_on_startup: true,
                ..Default::default()
            })
            .build();
        config.historical.enable_cold_storage = self.cold;
        config.historical.cold_storage_path = Some(root.join("cold.redb"));
        config
    }

    /// Checks that `name` is the only key that the database needs.
    fn assert_opens_with_only(&self, name: &str) {
        for other in ["first", "second", "third"] {
            if other != name && self.key_path(other).exists() {
                std::fs::remove_file(self.key_path(other)).unwrap();
            }
        }
        assert_eq!(self.recorded_key(), Some(self.key(name)));
        let db = self.open();
        assert_readable(&db);
        assert!(!self.ledger_exists());
        drop(db);
        assert_readable(&self.open());
    }
}

/// Every version of the seeded node, from memory and from the cold tier.
fn assert_readable(db: &AletheiaDB) {
    assert_eq!(db.node_count(), 1);
    let node = crate::core::NodeId::new(0).unwrap();
    assert_eq!(revisions(db, node), vec![0, 1, 2, 3, 4]);
}

#[test]
fn a_database_opens_with_the_new_key_after_enable_and_rotation() {
    let fixture = Fixture::enabled();
    fixture
        .open()
        .rotate_index_keys(fixture.key("second"))
        .unwrap();
    fixture.assert_opens_with_only("second");
}

/// The documented way to open a database that an earlier release rotated without
/// a record of the new key.
#[test]
fn a_database_with_a_stale_record_opens_with_the_new_key_in_the_old_place() {
    let fixture = Fixture::enabled();
    let state_path = encryption_state_path(&fixture.data_dir());
    let state = std::fs::read(&state_path).unwrap();
    fixture
        .open()
        .rotate_index_keys(fixture.key("second"))
        .unwrap();
    std::fs::write(&state_path, state).unwrap();
    std::fs::copy(fixture.key_path("second"), fixture.key_path("first")).unwrap();
    fixture.assert_opens_with_only("first");
}

#[test]
fn two_rotations_in_one_session_use_the_key_of_the_first() {
    let fixture = Fixture::enabled();
    let db = fixture.open();
    db.rotate_index_keys(fixture.key("second")).unwrap();

    // `second` is the current key now, and `first` is not.
    assert!(db.rotate_index_keys(fixture.key("second")).is_err());
    let report = db.rotate_index_keys(fixture.key("third")).unwrap();
    assert_eq!((report.old_version, report.new_version), (2, 3));
    assert_readable(&db);
    drop(db);
    fixture.assert_opens_with_only("third");
}

#[test]
fn a_rotation_can_go_back_to_the_first_key_in_one_session() {
    let fixture = Fixture::enabled();
    let db = fixture.open();
    db.rotate_index_keys(fixture.key("second")).unwrap();
    db.rotate_index_keys(fixture.key("first")).unwrap();
    drop(db);
    fixture.assert_opens_with_only("first");
}

#[test]
fn encryption_can_be_turned_off_in_the_session_of_a_rotation() {
    let fixture = Fixture::enabled();
    let mut db = fixture.open();
    db.rotate_index_keys(fixture.key("second")).unwrap();
    std::fs::remove_file(fixture.key_path("first")).unwrap();
    db.disable_encryption().unwrap();
    drop(db);
    std::fs::remove_file(fixture.key_path("second")).unwrap();
    assert_readable(&fixture.open());
}

/// A rotation records the new key and then removes its ledger. After a crash
/// between the two, the ledger still asks for a rotation to a key that the
/// database already has.
#[test]
fn an_open_removes_the_ledger_of_a_rotation_that_recorded_its_key() {
    let fixture = Fixture::enabled();
    let db = fixture.open();
    let ledger = RotationLedger::forward_scope(2, fixture.key("second"), true, true, false);
    db.rotate_index_keys(fixture.key("second")).unwrap();
    write_ledger(db.persistence_manager.as_ref().unwrap(), &ledger).unwrap();
    drop(db);
    assert!(fixture.ledger_exists());
    fixture.assert_opens_with_only("second");
}

/// The same leftover ledger, in the running database: it is not a rotation to
/// roll back, and it does not block the next one.
#[test]
fn a_leftover_ledger_does_not_affect_the_running_database() {
    let fixture = Fixture::enabled();
    let db = fixture.open();
    db.rotate_index_keys(fixture.key("second")).unwrap();
    let ledger = RotationLedger::index_scope(RotationDirection::Forward, 2, fixture.key("second"));
    let manager = db.persistence_manager.as_ref().unwrap();

    write_ledger(manager, &ledger).unwrap();
    assert!(db.cancel_pending_rotation().is_err());
    write_ledger(manager, &ledger).unwrap();
    assert_eq!(db.resume_pending_index_rotation().unwrap(), None);
    write_ledger(manager, &ledger).unwrap();
    db.rotate_index_keys(fixture.key("third")).unwrap();
    drop(db);
    fixture.assert_opens_with_only("third");
}

/// A crash right after the ledger was written: the next open does all the work.
#[test]
fn an_open_that_finishes_a_rotation_records_the_new_key() {
    let fixture = Fixture::enabled();
    let db = fixture.open();
    let ledger = RotationLedger::forward_scope(2, fixture.key("second"), true, true, false);
    write_ledger(db.persistence_manager.as_ref().unwrap(), &ledger).unwrap();
    drop(db);

    let db = fixture.open();
    assert_readable(&db);
    assert_eq!(fixture.recorded_key(), Some(fixture.key("second")));
    // The running database knows the new key too.
    std::fs::remove_file(fixture.key_path("first")).unwrap();
    db.rotate_index_keys(fixture.key("third")).unwrap();
    drop(db);
    fixture.assert_opens_with_only("third");
}

#[test]
fn a_running_database_that_finishes_a_rotation_records_the_new_key() {
    let fixture = Fixture::enabled();
    let db = fixture.open();
    let ledger = RotationLedger::forward_scope(2, fixture.key("second"), true, true, false);
    write_ledger(db.persistence_manager.as_ref().unwrap(), &ledger).unwrap();
    db.resume_pending_index_rotation().unwrap().unwrap();
    std::fs::remove_file(fixture.key_path("first")).unwrap();
    db.rotate_index_keys(fixture.key("third")).unwrap();
    drop(db);
    fixture.assert_opens_with_only("third");
}

/// The ledger must stay until the new key is on record. Without both, no file
/// says which key the data has.
#[test]
fn a_rotation_that_cannot_record_its_key_stays_pending() {
    let fixture = Fixture::enabled();
    let db = fixture.open();
    let state_path = encryption_state_path(&fixture.data_dir());
    let state = std::fs::read(&state_path).unwrap();
    std::fs::write(&state_path, "damaged").unwrap();
    assert!(db.rotate_index_keys(fixture.key("second")).is_err());
    assert!(fixture.ledger_exists());
    drop(db);

    std::fs::write(&state_path, state).unwrap();
    assert_readable(&fixture.open());
    fixture.assert_opens_with_only("second");
}

/// A stop after the WAL has the new key, and before the key is on record. The
/// next open must read the WAL with the new key, and give new writes LSNs after
/// it.
#[test]
fn an_open_reads_a_wal_that_is_done_before_the_rotation_is() {
    let mut fixture = Fixture::new();
    fixture.cold = false;
    fixture
        .open()
        .enable_encryption(fixture.key("first"))
        .unwrap();
    let state_path = encryption_state_path(&fixture.data_dir());
    let state = std::fs::read(&state_path).unwrap();
    let db = fixture.open();
    db.rotate_index_keys(fixture.key("second")).unwrap();
    let mut ledger = RotationLedger::forward_scope(2, fixture.key("second"), true, false, false);
    ledger.wal = LayerStatus::Complete;
    write_ledger(db.persistence_manager.as_ref().unwrap(), &ledger).unwrap();
    std::fs::write(&state_path, state).unwrap();
    // Only the WAL has these nodes.
    let create = |db: &AletheiaDB| {
        db.create_node("Late", PropertyMapBuilder::new().build())
            .unwrap()
    };
    let mut nodes: Vec<_> = (0..5).map(|_| create(&db)).collect();
    let last_lsn = db.wal.current_lsn();
    db.simulate_crash();

    let db = fixture.open();
    assert!(db.wal.current_lsn() >= last_lsn);
    nodes.push(create(&db));
    db.simulate_crash();
    assert_eq!(fixture.recorded_key(), Some(fixture.key("second")));
    std::fs::remove_file(fixture.key_path("first")).unwrap();
    let db = fixture.open();
    for node in nodes {
        assert!(db.get_node(node).is_ok());
    }
}

/// Every layer is done, but the key is not on record. An open without the cold
/// tier must still finish the rotation.
#[test]
fn an_open_without_the_cold_tier_finishes_a_rotation_that_is_done() {
    let mut fixture = Fixture::enabled();
    let state_path = encryption_state_path(&fixture.data_dir());
    let state = std::fs::read(&state_path).unwrap();
    let db = fixture.open();
    db.rotate_index_keys(fixture.key("second")).unwrap();
    let mut ledger = RotationLedger::forward_scope(2, fixture.key("second"), true, true, false);
    ledger.wal = LayerStatus::Complete;
    ledger.cold = LayerStatus::Complete;
    write_ledger(db.persistence_manager.as_ref().unwrap(), &ledger).unwrap();
    drop(db);
    std::fs::write(&state_path, state).unwrap();

    fixture.cold = false;
    drop(fixture.open());
    assert!(!fixture.ledger_exists());
    fixture.cold = true;
    fixture.assert_opens_with_only("second");
}

#[test]
fn a_cancelled_rotation_keeps_the_old_key_on_record() {
    let fixture = Fixture::enabled();
    let db = fixture.open();
    let ledger = RotationLedger::index_scope(RotationDirection::Forward, 2, fixture.key("second"));
    write_ledger(db.persistence_manager.as_ref().unwrap(), &ledger).unwrap();
    db.cancel_pending_rotation().unwrap();
    drop(db);
    fixture.assert_opens_with_only("first");
}

/// A database whose key comes from the config has no `encryption.state`. A
/// rotation must not add one, because it would override later config changes.
#[test]
fn a_rotation_adds_no_record_when_the_config_names_the_key() {
    let fixture = Fixture::new();
    let root = fixture.tmp.path();
    let db = build_db(root, &fixture.key_path("first"));
    seed(&db);
    db.rotate_index_keys(fixture.key("second")).unwrap();
    db.rotate_index_keys(fixture.key("third")).unwrap();
    drop(db);
    assert!(!encryption_state_path(&fixture.data_dir()).exists());
    assert_eq!(build_db(root, &fixture.key_path("third")).node_count(), 2);
}

/// The key that wraps the key of a new erasure subject comes from the current
/// master key, not from the one that the database opened with.
#[cfg(feature = "audit-export")]
#[test]
fn a_subject_added_after_a_rotation_is_readable_with_the_new_key() {
    use crate::db::crypto_shred::DesignationTarget;
    let fixture = Fixture::enabled();
    let db = fixture.open();
    let person_with_subject = |subject: &str| {
        let person = db
            .create_node("Person", PropertyMapBuilder::new().build())
            .unwrap();
        let target = DesignationTarget::WholeNode(person.as_u64());
        db.designate_subject(subject, vec![target]).unwrap();
        let email = PropertyMapBuilder::new().insert("email", "a@b.c").build();
        db.replace_node(person, "Person", email).unwrap();
        person
    };
    // This leaves the wrap cipher of the first key in the cache, and no subject
    // whose key the rotation has to wrap again.
    person_with_subject("erased");
    db.erase_subject("erased").unwrap();
    db.rotate_index_keys(fixture.key("second")).unwrap();
    let person = person_with_subject("subject");
    drop(db);

    let node = fixture.open().get_node(person).unwrap();
    assert_eq!(
        node.properties.get("email").and_then(|v| v.as_str()),
        Some("a@b.c")
    );
}
