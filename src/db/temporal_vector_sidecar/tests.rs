use super::*;

#[test]
fn tiers_use_the_data_dir_and_stay_in_memory_with_encryption() {
    let persistence = PersistenceConfig {
        enabled: true,
        data_dir: PathBuf::from("/data"),
        ..Default::default()
    };
    let tiers = SnapshotTierConfig::default().with_cache_capacity(7);
    let plain = resolve_tiers(&tiers, &persistence, false);
    assert_eq!(
        plain.spill_dir,
        Some(PathBuf::from("/data").join(SPILL_DIR))
    );
    let encrypted = resolve_tiers(&tiers.clone().with_spill_dir("/x"), &persistence, true);
    assert_eq!(encrypted.recent_window, usize::MAX);
    assert_eq!(encrypted.spill_dir, None);
    assert_eq!(encrypted.cache_capacity, 7);
    let own = resolve_tiers(&tiers.clone().with_spill_dir("/x"), &persistence, false);
    assert_eq!(own.spill_dir, Some(PathBuf::from("/x")));
    let ephemeral = resolve_tiers(&tiers, &PersistenceConfig::default(), false);
    assert_eq!(ephemeral.spill_dir, None);
}

#[test]
fn cleanup_deletes_only_spill_files_of_other_processes() {
    let dir = tempfile::tempdir().unwrap();
    let other = dir.path().join(format!("tvs-0-1-0.{SPILL_EXTENSION}"));
    let own = dir
        .path()
        .join(format!("tvs-{}-1-0.{SPILL_EXTENSION}", std::process::id()));
    let unrelated = dir.path().join("notes.txt");
    for path in [&other, &own, &unrelated] {
        std::fs::write(path, b"x").unwrap();
    }
    remove_stale_spill_files(dir.path());
    assert!(!other.exists());
    assert!(own.exists());
    assert!(unrelated.exists());
    remove_stale_spill_files(&dir.path().join("missing"));
}

fn configs() -> Vec<TemporalVectorConfig> {
    let base =
        TemporalVectorConfig::default_with_hnsw(HnswConfig::new(8, DistanceMetric::Euclidean));
    let mut mmap = base.clone();
    if let Some(h) = mmap.hnsw_config.as_mut() {
        h.storage = StorageMode::MemoryMapped {
            path: PathBuf::from("/tmp/x.usearch"),
        };
        h.quantization = Quantization::I8;
        h.capacity = 77;
    }
    vec![
        base.clone(),
        TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TimeInterval(60),
            retention_policy: RetentionPolicy::KeepAll,
            ..base.clone()
        },
        TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::ChangeThreshold(0.25),
            retention_policy: RetentionPolicy::KeepDuration(Duration::new(5, 7)),
            ..base.clone()
        },
        TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::Hybrid {
                transaction_interval: 3,
                time_interval_secs: 9,
                change_threshold: 0.5,
            },
            max_snapshots: 12_345,
            full_snapshot_interval: 4,
            ..base
        },
        mmap,
    ]
}

#[test]
fn every_config_round_trips() {
    for config in configs() {
        let entry = PersistedEntry::new("p", &config).unwrap();
        assert_eq!(entry.to_config().unwrap(), config);
    }
}

#[test]
fn config_without_hnsw_or_with_custom_metric_is_not_stored() {
    assert!(PersistedEntry::new("p", &TemporalVectorConfig::default_temporal_only()).is_none());
    let mut config = configs().remove(0);
    if let Some(h) = config.hnsw_config.as_mut() {
        h.custom_metric = Some(crate::index::vector::CustomMetric {
            name: "zero".to_string(),
            distance_fn: std::sync::Arc::new(|_, _| 0.0),
        });
    }
    assert!(PersistedEntry::new("p", &config).is_none());
}

#[test]
fn upsert_keeps_other_entries_and_replaces_same_property() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(SIDECAR_FILE);
    let all = configs();
    upsert_entry(&path, PersistedEntry::new("b", &all[0]).unwrap()).unwrap();
    upsert_entry(&path, PersistedEntry::new("a", &all[1]).unwrap()).unwrap();
    upsert_entry(&path, PersistedEntry::new("b", &all[2]).unwrap()).unwrap();

    let entries = load_entries(&path);
    let names: Vec<&str> = entries.iter().map(PersistedEntry::property).collect();
    assert_eq!(names, vec!["a", "b"]);
    assert_eq!(entries[1].to_config().unwrap(), all[2]);
}

#[test]
fn large_sidecar_loads() {
    // Many entries with long names: the file is larger than a few KiB
    // but well under the size limit, so it must load.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(SIDECAR_FILE);
    let config = configs().remove(0);
    for i in 0..40 {
        let name = format!("{i:03}{}", "p".repeat(200));
        upsert_entry(&path, PersistedEntry::new(&name, &config).unwrap()).unwrap();
    }
    assert!(std::fs::metadata(&path).unwrap().len() > 8 * 1024);
    assert_eq!(load_entries(&path).len(), 40);
}

#[test]
fn missing_file_gives_no_entries() {
    let dir = tempfile::tempdir().unwrap();
    assert!(load_entries(&dir.path().join(SIDECAR_FILE)).is_empty());
}

#[test]
fn unknown_version_is_quarantined() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(SIDECAR_FILE);
    let future = Sidecar {
        version: SIDECAR_VERSION + 1,
        entries: Vec::new(),
    };
    save_encoded_with_crc(&future, &path).unwrap();
    assert!(load_entries(&path).is_empty());
    assert!(!path.exists(), "the file is moved aside");
}

#[test]
fn bad_value_in_entry_is_an_error() {
    let mut entry = PersistedEntry::new("p", &configs()[0]).unwrap();
    entry.config.hnsw.metric = 200;
    assert!(entry.to_config().is_err());
}

#[test]
fn bad_retention_nanos_is_an_error() {
    let mut entry = PersistedEntry::new("p", &configs()[2]).unwrap();
    entry.config.retention = PersistedRetention::KeepDuration {
        secs: u64::MAX,
        nanos: 1_000_000_000,
    };
    assert!(entry.to_config().is_err());
}

#[test]
fn upsert_over_bad_file_keeps_it_aside() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(SIDECAR_FILE);
    std::fs::write(&path, b"bad").unwrap();
    upsert_entry(&path, PersistedEntry::new("a", &configs()[0]).unwrap()).unwrap();
    assert_eq!(load_entries(&path).len(), 1);
    let aside = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(std::result::Result::ok)
        .any(|e| e.file_name().to_string_lossy().contains(".corrupt-"));
    assert!(aside);
}

#[test]
fn failed_restore_keeps_entry_and_open_continues() {
    let dir = tempfile::tempdir().unwrap();
    let sidecar = dir.path().join("indexes").join(SIDECAR_FILE);
    {
        let db = AletheiaDB::open(dir.path()).unwrap();
        drop(db);
    }
    // `max_snapshots == 0` fails config validation at restore.
    let bad = TemporalVectorConfig {
        max_snapshots: 0,
        ..configs().remove(0)
    };
    upsert_entry(&sidecar, PersistedEntry::new("p", &bad).unwrap()).unwrap();

    let db = AletheiaDB::open(dir.path()).unwrap();
    assert!(!db.is_temporal_vector_index_enabled());
    assert_eq!(load_entries(&sidecar).len(), 1, "the entry stays");
}

#[test]
fn ephemeral_database_writes_no_sidecar() {
    let db = AletheiaDB::new().unwrap();
    assert!(sidecar_path(&db.persistence_config).is_none());
    db.enable_temporal_vector_index("p", configs().remove(0))
        .unwrap();
}

#[test]
fn ephemeral_database_has_no_sidecar() {
    let config = PersistenceConfig {
        enabled: false,
        ..Default::default()
    };
    assert!(sidecar_path(&config).is_none());
}
