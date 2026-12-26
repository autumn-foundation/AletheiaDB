use super::*;

#[test]
fn registry_path_is_none_when_persistence_disabled() {
    let cfg = crate::storage::index_persistence::PersistenceConfig::default();
    assert!(!cfg.enabled);
    assert_eq!(registry_path_for(&cfg), None);
}

#[test]
fn registry_path_is_inside_data_dir() {
    let cfg = crate::storage::index_persistence::PersistenceConfig {
        enabled: true,
        data_dir: PathBuf::from("/var/lib/aletheia/indexes"),
        ..Default::default()
    };
    // The sidecar lives INSIDE data_dir, never a sibling written outside it.
    assert_eq!(
        registry_path_for(&cfg),
        Some(PathBuf::from("/var/lib/aletheia/indexes/snapshots.json"))
    );
}

#[test]
fn registry_path_is_inside_data_dir_root() {
    // A power user who points data_dir at their data root gets the sidecar
    // contained within that root (not a sibling that could collide).
    let cfg = crate::storage::index_persistence::PersistenceConfig {
        enabled: true,
        data_dir: PathBuf::from("/var/lib/aletheia"),
        ..Default::default()
    };
    assert_eq!(
        registry_path_for(&cfg),
        Some(PathBuf::from("/var/lib/aletheia/snapshots.json"))
    );
}

#[test]
fn in_memory_registry_insert_get_conflict_remove() {
    let reg = SnapshotRegistry::in_memory();
    let snap = NamedSnapshot {
        name: "run1".to_string(),
        valid_time: Timestamp::from(1000),
        transaction_time: Timestamp::from(1000),
        created_at: Timestamp::from(1000),
        description: Some("first".to_string()),
    };
    reg.insert(snap.clone()).unwrap();
    assert_eq!(reg.get("run1"), Some(snap.clone()));

    // Duplicate -> CONFLICT (DuplicateId).
    let err = reg.insert(snap).unwrap_err();
    assert!(matches!(
        err,
        Error::Storage(crate::core::error::StorageError::DuplicateId { .. })
    ));

    // Remove -> gone; second remove -> NOT_FOUND.
    reg.remove("run1").unwrap();
    assert_eq!(reg.get("run1"), None);
    let err = reg.remove("run1").unwrap_err();
    assert!(matches!(
        err,
        Error::Storage(crate::core::error::StorageError::PropertyNotFound(_))
    ));
}

#[cfg(feature = "serde")]
#[test]
fn named_snapshot_serde_round_trips_full_hlc() {
    use crate::core::hlc::HybridTimestamp;
    // Coordinates with NONZERO logical counters (two commits in the same
    // wallclock microsecond) must round-trip losslessly — dropping logical
    // would collapse a pin onto its same-microsecond neighbor.
    let snap = NamedSnapshot {
        name: "s".to_string(),
        valid_time: HybridTimestamp::new_unchecked(111, 7),
        transaction_time: HybridTimestamp::new_unchecked(222, 3),
        created_at: HybridTimestamp::new_unchecked(333, 0),
        description: None,
    };
    let json = serde_json::to_string(&snap).unwrap();
    // Timestamps serialize as {wallclock, logical} objects (lossless).
    assert!(json.contains("\"wallclock\":111"), "json was {json}");
    assert!(json.contains("\"logical\":7"), "json was {json}");
    assert!(json.contains("\"wallclock\":222"), "json was {json}");
    assert!(json.contains("\"logical\":3"), "json was {json}");
    let back: NamedSnapshot = serde_json::from_str(&json).unwrap();
    assert_eq!(back, snap);
    // The logical counter specifically survives (the regression guard).
    assert_eq!(back.valid_time().logical(), 7);
    assert_eq!(back.transaction_time().logical(), 3);
}

#[cfg(feature = "serde")]
#[test]
fn ts_hlc_reconstructs_exact_wallclock_and_logical() {
    use crate::core::hlc::HybridTimestamp;
    // Direct serde round-trip of a single timestamp with logical > 0.
    #[derive(Serialize, Deserialize, PartialEq, Eq, Debug)]
    struct Wrap(#[serde(with = "ts_hlc")] Timestamp);
    let ts = HybridTimestamp::new_unchecked(1_700_000_000_000_000, 42);
    let json = serde_json::to_string(&Wrap(ts)).unwrap();
    let back: Wrap = serde_json::from_str(&json).unwrap();
    assert_eq!(back.0, ts);
    assert_eq!(back.0.wallclock(), 1_700_000_000_000_000);
    assert_eq!(back.0.logical(), 42);
}

#[cfg(feature = "serde")]
#[test]
fn ts_hlc_accepts_legacy_bare_integer_as_logical_zero() {
    // A legacy v1 sidecar stored bare-integer micros. The tolerant
    // deserializer must still load it (reconstructed with logical 0), so an
    // old file loads instead of hard-failing.
    let legacy = r#"{
            "version": 1,
            "snapshots": [
                { "name": "old", "valid_time": 111, "transaction_time": 222, "created_at": 333 }
            ]
        }"#;
    let parsed: PersistedRegistry = serde_json::from_str(legacy).unwrap();
    assert_eq!(parsed.version, 1);
    let s = &parsed.snapshots[0];
    assert_eq!(s.valid_time.wallclock(), 111);
    assert_eq!(s.valid_time.logical(), 0);
    assert_eq!(s.transaction_time.wallclock(), 222);
    assert_eq!(s.transaction_time.logical(), 0);
}

#[cfg(feature = "serde")]
#[test]
fn open_quarantines_corrupt_sidecar_and_starts_empty() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("snapshots.json");
    std::fs::write(&path, b"this is not valid json {{{").unwrap();

    // A corrupt sidecar must NOT brick startup: it quarantines and yields an
    // empty registry (unlike the security-critical auth store).
    let reg = SnapshotRegistry::open(Some(path.clone())).unwrap();
    assert!(
        reg.list().is_empty(),
        "registry starts empty after corruption"
    );

    // The bad bytes are preserved aside for inspection.
    assert!(!path.exists(), "corrupt file was moved aside");
    assert!(
        dir.path().join("snapshots.json.corrupt").exists(),
        "quarantined file exists"
    );
}

#[cfg(feature = "serde")]
#[test]
fn open_quarantines_future_version_and_starts_empty() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("snapshots.json");
    // A well-formed sidecar whose version is NEWER than this build
    // understands must be treated exactly like corruption: quarantine and
    // start empty, never brick startup or misread newer-format entries.
    let future = format!(
        r#"{{ "version": {}, "snapshots": [] }}"#,
        PERSIST_FORMAT_VERSION + 1
    );
    std::fs::write(&path, future.as_bytes()).unwrap();

    let reg = SnapshotRegistry::open(Some(path.clone())).unwrap();
    assert!(
        reg.list().is_empty(),
        "future-version registry starts empty"
    );
    // The unsupported file is preserved aside for inspection.
    assert!(!path.exists(), "future-version file was moved aside");
    assert!(
        dir.path().join("snapshots.json.corrupt").exists(),
        "quarantined file exists"
    );
}

/// Characterization of the sidecar load (clone class "registry sidecar
/// load", shared with the namespace, tenant, trust-policy and drift-monitor
/// registries): a missing file is the first-run case (empty, nothing moved),
/// and a path that cannot be read as a file is quarantined like corruption.
///
/// A directory at the sidecar path gives a non-NotFound read error even when
/// the suite runs as root, which a `chmod 000` file does not.
#[cfg(feature = "serde")]
#[test]
fn open_sidecar_missing_is_empty_and_unreadable_is_quarantined() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("snapshots.json");

    let reg = SnapshotRegistry::open(Some(path.clone())).unwrap();
    assert!(reg.list().is_empty(), "missing sidecar starts empty");
    assert!(!dir.path().join("snapshots.json.corrupt").exists());

    std::fs::create_dir(&path).unwrap();
    let reg = SnapshotRegistry::open(Some(path.clone())).unwrap();
    assert!(reg.list().is_empty(), "unreadable sidecar starts empty");
    assert!(!path.exists(), "unreadable sidecar was moved aside");
    assert!(dir.path().join("snapshots.json.corrupt").is_dir());
}

#[cfg(feature = "serde")]
#[test]
fn insert_rolls_back_on_save_failure() {
    // Point the sidecar at a path whose parent is a *file*, so directory
    // creation / the atomic write cannot succeed and save() returns Err.
    let dir = tempfile::tempdir().unwrap();
    let blocking_file = dir.path().join("not_a_dir");
    std::fs::write(&blocking_file, b"x").unwrap();
    let bad_path = blocking_file.join("nested").join("snapshots.json");

    let reg = SnapshotRegistry::open(Some(bad_path)).unwrap();
    let snap = NamedSnapshot {
        name: "run1".to_string(),
        valid_time: Timestamp::from(1000),
        transaction_time: Timestamp::from(1000),
        created_at: Timestamp::from(1000),
        description: None,
    };
    let err = reg.insert(snap);
    assert!(err.is_err(), "save failure surfaces as Err");
    // RAM did not diverge from disk: the failed insert left no entry.
    assert!(
        reg.get("run1").is_none(),
        "in-memory insert rolled back on save failure"
    );
    assert!(reg.list().is_empty());
}

/// Characterization of the sidecar write (clone class "registry sidecar
/// write", shared with namespace, trust-policy, drift-monitor and tenant
/// registries): a missing parent directory is created, a stale `*.tmp`
/// sibling from a crashed save is replaced and gone afterwards, and a second
/// save overwrites the first.
#[cfg(feature = "serde")]
#[test]
fn sidecar_save_creates_parent_and_replaces_stale_tmp() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("missing").join("nested");
    let path = parent.join("snapshots.json");
    let reg = SnapshotRegistry::open(Some(path.clone())).unwrap();
    let snap = |name: &str| NamedSnapshot {
        name: name.to_string(),
        valid_time: Timestamp::from(1000),
        transaction_time: Timestamp::from(1000),
        created_at: Timestamp::from(1000),
        description: None,
    };

    reg.insert(snap("run1")).unwrap();
    assert!(path.is_file(), "save creates the missing parent directory");

    let stale_tmp = parent.join("snapshots.tmp");
    std::fs::write(&stale_tmp, b"left by a crashed save").unwrap();
    reg.insert(snap("run2")).unwrap();
    assert!(!stale_tmp.exists(), "no temp file is left after a save");

    let on_disk: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(on_disk["version"], PERSIST_FORMAT_VERSION);
    assert_eq!(on_disk["snapshots"].as_array().unwrap().len(), 2);
}

/// Every commit that returned before `stable_now` is visible at it, and every
/// later one is not, also when they share a microsecond.
#[test]
fn stable_now_separates_earlier_from_later_commits() {
    let db = AletheiaDB::new().expect("db");
    let create = || db.create_node("S", Default::default()).expect("node");
    for _ in 0..500 {
        let before = create();
        let (vt, tt) = db.stable_now().expect("snapshot");
        let after = create();
        assert!(db.get_node_at_time(before, vt, tt).is_ok());
        assert!(db.get_node_at_time(after, vt, tt).is_err());
    }
}
