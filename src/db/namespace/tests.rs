use super::*;

#[test]
fn registry_path_none_when_persistence_disabled() {
    let cfg = crate::storage::index_persistence::PersistenceConfig::default();
    assert!(!cfg.enabled);
    assert_eq!(registry_path_for(&cfg), None);
}

#[test]
fn registry_path_inside_data_dir() {
    let cfg = crate::storage::index_persistence::PersistenceConfig {
        enabled: true,
        data_dir: PathBuf::from("/var/lib/aletheia/indexes"),
        ..Default::default()
    };
    assert_eq!(
        registry_path_for(&cfg),
        Some(PathBuf::from("/var/lib/aletheia/indexes/namespaces.json"))
    );
}

#[test]
fn in_memory_create_get_list_conflict_remove() {
    let reg = NamespaceRegistry::in_memory();
    let ns = Namespace::new("agent:planner").unwrap();

    // default is always present but not stored.
    assert!(reg.get("default").is_some());
    assert_eq!(reg.list().len(), 1);

    let info = reg.create(&ns, Some("planner scope".to_string())).unwrap();
    assert_eq!(info.name, "agent:planner");
    assert_eq!(reg.get("agent:planner").unwrap().name, "agent:planner");

    // list: default first, then the created one.
    let list = reg.list();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].name, "default");
    assert_eq!(list[1].name, "agent:planner");

    // Duplicate create -> CONFLICT (AlreadyExists).
    assert!(matches!(
        reg.create(&ns, None),
        Err(Error::Namespace(NamespaceError::AlreadyExists { .. }))
    ));

    // Creating default -> CONFLICT.
    assert!(matches!(
        reg.create(&Namespace::default(), None),
        Err(Error::Namespace(NamespaceError::AlreadyExists { .. }))
    ));

    // Remove -> gone; second remove -> NOT_FOUND.
    reg.remove(&ns).unwrap();
    assert!(reg.get("agent:planner").is_none());
    assert!(matches!(
        reg.remove(&ns),
        Err(Error::Namespace(NamespaceError::NotFound { .. }))
    ));

    // Removing default -> INVALID_ARGUMENT.
    assert!(matches!(
        reg.remove(&Namespace::default()),
        Err(Error::Namespace(NamespaceError::InvalidName { .. }))
    ));
}

#[test]
fn ensure_registered_is_idempotent_and_skips_default() {
    let reg = NamespaceRegistry::in_memory();
    reg.ensure_registered(&Namespace::default()).unwrap();
    assert_eq!(reg.list().len(), 1, "default is never stored");

    let ns = Namespace::new("session:1").unwrap();
    reg.ensure_registered(&ns).unwrap();
    reg.ensure_registered(&ns).unwrap();
    assert_eq!(reg.list().len(), 2, "auto-register is idempotent");
}

#[cfg(feature = "serde")]
#[test]
fn open_round_trips_and_quarantines_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("namespaces.json");

    let reg = NamespaceRegistry::open(Some(path.clone())).unwrap();
    reg.create(&Namespace::new("agent:a").unwrap(), Some("a".to_string()))
        .unwrap();
    reg.create(&Namespace::new("agent:b").unwrap(), None)
        .unwrap();

    // Reload -> identical (default + the two stored).
    let reloaded = NamespaceRegistry::open(Some(path.clone())).unwrap();
    let names: Vec<String> = reloaded.list().into_iter().map(|i| i.name).collect();
    assert_eq!(names, vec!["default", "agent:a", "agent:b"]);
    assert_eq!(
        reloaded.get("agent:a").unwrap().description,
        Some("a".to_string())
    );

    // Corrupt the file -> quarantine + empty on next open.
    std::fs::write(&path, b"not json {{{").unwrap();
    let after = NamespaceRegistry::open(Some(path.clone())).unwrap();
    assert_eq!(after.list().len(), 1, "corrupt file -> only default");
    assert!(!path.exists());
    assert!(dir.path().join("namespaces.json.corrupt").exists());
}

/// Characterization of the sidecar load (clone class "registry sidecar
/// load", shared with the snapshot, tenant, trust-policy and drift-monitor
/// registries): a missing file starts empty with nothing moved; a future
/// version and an unreadable path are quarantined to `*.corrupt`.
#[cfg(feature = "serde")]
#[test]
fn open_sidecar_load_outcomes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("namespaces.json");
    let corrupt = dir.path().join("namespaces.json.corrupt");

    let reg = NamespaceRegistry::open(Some(path.clone())).unwrap();
    assert_eq!(reg.list().len(), 1, "missing sidecar -> only default");
    assert!(!corrupt.exists());

    let future = format!(
        r#"{{ "version": {}, "namespaces": [] }}"#,
        PERSIST_FORMAT_VERSION + 1
    );
    std::fs::write(&path, future.as_bytes()).unwrap();
    let reg = NamespaceRegistry::open(Some(path.clone())).unwrap();
    assert_eq!(reg.list().len(), 1, "future version -> only default");
    assert!(!path.exists());
    assert!(corrupt.is_file());
    std::fs::remove_file(&corrupt).unwrap();

    std::fs::create_dir(&path).unwrap();
    let reg = NamespaceRegistry::open(Some(path.clone())).unwrap();
    assert_eq!(reg.list().len(), 1, "unreadable sidecar -> only default");
    assert!(!path.exists());
    assert!(corrupt.is_dir());
}

/// Characterization of the sidecar write (clone class "registry sidecar
/// write", shared with snapshot, trust-policy, drift-monitor and tenant
/// registries): a missing parent directory is created, a stale `*.tmp`
/// sibling from a crashed save is replaced and gone afterwards, and a second
/// save overwrites the first.
#[cfg(feature = "serde")]
#[test]
fn sidecar_save_creates_parent_and_replaces_stale_tmp() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("missing").join("nested");
    let path = parent.join("namespaces.json");
    let reg = NamespaceRegistry::open(Some(path.clone())).unwrap();

    reg.create(&Namespace::new("agent:a").unwrap(), None)
        .unwrap();
    assert!(path.is_file(), "save creates the missing parent directory");

    let stale_tmp = parent.join("namespaces.tmp");
    std::fs::write(&stale_tmp, b"left by a crashed save").unwrap();
    reg.create(&Namespace::new("agent:b").unwrap(), None)
        .unwrap();
    assert!(!stale_tmp.exists(), "no temp file is left after a save");

    let on_disk: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(on_disk["version"], PERSIST_FORMAT_VERSION);
    assert_eq!(on_disk["namespaces"].as_array().unwrap().len(), 2);
}
