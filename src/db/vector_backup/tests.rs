use super::*;
use crate::PropertyMapBuilder;
use crate::index::vector::temporal::{RetentionPolicy, SnapshotStrategy};
use crate::index::vector::{DistanceMetric, Quantization};
use std::path::PathBuf;

fn tuned() -> HnswConfig {
    HnswConfig::new(4, DistanceMetric::Euclidean)
        .with_m(24)
        .with_ef_construction(150)
        .with_ef_search(70)
        .with_capacity(500)
        .with_quantization(Quantization::F16)
}

fn entry(property: &str, hnsw: &HnswConfig) -> VectorIndexEntry {
    VectorIndexEntry {
        property: property.to_string(),
        hnsw: PersistedHnsw::new(hnsw).unwrap(),
    }
}

#[test]
fn export_then_restore_keeps_each_config_value() {
    let src = AletheiaDB::new().unwrap();
    let temporal = TemporalVectorConfig {
        snapshot_strategy: SnapshotStrategy::TimeInterval(30),
        retention_policy: RetentionPolicy::KeepN(9),
        max_snapshots: 123,
        full_snapshot_interval: 3,
        hnsw_config: Some(tuned()),
    };
    src.enable_vector_index("b", HnswConfig::new(2, DistanceMetric::Cosine))
        .unwrap();
    src.enable_vector_index("a", tuned()).unwrap();
    src.enable_temporal_vector_index("a", temporal.clone())
        .unwrap();

    let configs = src.export_vector_index_configs();
    let names: Vec<&str> = configs
        .current
        .iter()
        .map(|e| e.property.as_str())
        .collect();
    assert_eq!(names, vec!["a", "b"], "sorted by property");
    assert_eq!(configs.temporal.len(), 1);

    let dst = AletheiaDB::new().unwrap();
    dst.restore_vector_index_configs(&configs);
    assert_eq!(dst.current.get_hnsw_config_for("a"), Some(tuned()));
    assert_eq!(
        dst.current.get_hnsw_config_for("b"),
        Some(HnswConfig::new(2, DistanceMetric::Cosine))
    );
    assert_eq!(
        dst.current.get_temporal_vector_config_for("a"),
        Some(temporal)
    );
}

#[test]
fn empty_database_exports_no_config() {
    let db = AletheiaDB::new().unwrap();
    let configs = db.export_vector_index_configs();
    assert!(configs.is_empty());
    assert_eq!(configs, VectorIndexConfigs::default());
}

#[test]
fn memory_mapped_config_restores_in_memory() {
    let dir = tempfile::tempdir().unwrap();
    let path: PathBuf = dir.path().join("source.usearch");
    let mut hnsw = tuned();
    hnsw.storage = StorageMode::MemoryMapped { path: path.clone() };
    let temporal = TemporalVectorConfig::default_with_hnsw(hnsw.clone());
    let configs = VectorIndexConfigs {
        current: vec![entry("a", &hnsw)],
        temporal: vec![PersistedEntry::new("a", &temporal).unwrap()],
    };

    let db = AletheiaDB::new().unwrap();
    db.restore_vector_index_configs(&configs);
    let restored = db.current.get_hnsw_config_for("a").unwrap();
    assert_eq!(restored.storage, StorageMode::InMemory);
    let restored = db.current.get_temporal_vector_config_for("a").unwrap();
    assert_eq!(restored.hnsw_config.unwrap().storage, StorageMode::InMemory);
    assert!(!path.exists(), "the source file path is not used");
}

#[test]
fn vector_with_wrong_dimension_is_skipped() {
    let db = AletheiaDB::new().unwrap();
    // No index yet, so both writes are accepted.
    let good = db
        .create_node(
            "N",
            PropertyMapBuilder::new()
                .insert_vector("e", &[1.0, 0.0])
                .build(),
        )
        .unwrap();
    db.create_node(
        "N",
        PropertyMapBuilder::new()
            .insert_vector("e", &[1.0, 0.0, 0.0])
            .build(),
    )
    .unwrap();

    let counts = db
        .current
        .rebuild_vector_index_skip_bad("e", HnswConfig::new(2, DistanceMetric::Cosine))
        .unwrap();
    assert_eq!(counts, (1, 1), "one indexed, one skipped");
    let hits = db.search_vectors_in("e", &[1.0, 0.0], 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].0, good);
}

#[test]
fn temporal_entry_without_current_entry_skips_bad_vectors() {
    let db = AletheiaDB::new().unwrap();
    db.create_node(
        "N",
        PropertyMapBuilder::new()
            .insert_vector("e", &[1.0, 0.0, 0.0])
            .build(),
    )
    .unwrap();
    let good = db
        .create_node(
            "N",
            PropertyMapBuilder::new()
                .insert_vector("e", &[1.0, 0.0])
                .build(),
        )
        .unwrap();
    let temporal =
        TemporalVectorConfig::default_with_hnsw(HnswConfig::new(2, DistanceMetric::Cosine));
    let configs = VectorIndexConfigs {
        current: Vec::new(),
        temporal: vec![PersistedEntry::new("e", &temporal).unwrap()],
    };
    db.restore_vector_index_configs(&configs);
    assert_eq!(db.list_temporal_vector_indexes(), vec!["e"]);
    let hits = db.search_vectors_in("e", &[1.0, 0.0], 10).unwrap();
    assert_eq!(hits.iter().map(|h| h.0).collect::<Vec<_>>(), vec![good]);
}

#[test]
fn stored_capacity_is_limited() {
    let huge = HnswConfig::new(2, DistanceMetric::Cosine).with_capacity(1 << 40);
    let configs = VectorIndexConfigs {
        current: vec![entry("a", &huge)],
        temporal: vec![
            PersistedEntry::new("b", &TemporalVectorConfig::default_with_hnsw(huge.clone()))
                .unwrap(),
        ],
    };
    let db = AletheiaDB::new().unwrap();
    db.restore_vector_index_configs(&configs);
    for property in ["a", "b"] {
        let capacity = db.current.get_hnsw_config_for(property).unwrap().capacity;
        assert!(capacity <= MIN_RESTORE_CAPACITY, "{property}: {capacity}");
    }
    let temporal = db.current.get_temporal_vector_config_for("b").unwrap();
    assert!(temporal.hnsw_config.unwrap().capacity <= MIN_RESTORE_CAPACITY);
}

#[test]
fn property_name_that_is_not_one_path_part_is_refused() {
    let db = AletheiaDB::new().unwrap();
    let config = || HnswConfig::new(2, DistanceMetric::Cosine);
    for bad in ["", ".", "..", "../x", "a/b", "/abs", "a\\b", "a\0b"] {
        assert!(
            db.enable_vector_index(bad, config()).is_err(),
            "{bad:?} must be refused"
        );
    }
    let long = "p".repeat(256);
    assert!(db.enable_vector_index(&long, config()).is_err());
    for good in ["embedding", "my.embedding", "emb-1", "emb:v2", "é"] {
        db.enable_vector_index(good, config()).unwrap();
    }
    // A crafted backup entry is refused the same way.
    let configs = VectorIndexConfigs {
        current: vec![entry("../../escape", &config())],
        temporal: Vec::new(),
    };
    db.restore_vector_index_configs(&configs);
    assert!(!db.is_vector_index_enabled_for("../../escape"));
}

#[test]
fn v7_archive_restores_data_with_no_vector_index() {
    use crate::storage::backup::{BACKUP_MAGIC, BackupPayloadV7, read_artifact};

    let dir = tempfile::tempdir().unwrap();
    let v8 = dir.path().join("v8.albk");
    let src = AletheiaDB::new().unwrap();
    src.enable_vector_index("e", HnswConfig::new(2, DistanceMetric::Cosine))
        .unwrap();
    let id = src
        .create_node(
            "N",
            PropertyMapBuilder::new()
                .insert_vector("e", &[1.0, 0.0])
                .build(),
        )
        .unwrap();
    src.backup(&v8).unwrap();

    // Write the same data in the v7 shape.
    let p = read_artifact(&v8).unwrap();
    let v7 = BackupPayloadV7 {
        created_at_micros: p.created_at_micros,
        source_lsn: p.source_lsn,
        current_node_count: p.current_node_count,
        current_edge_count: p.current_edge_count,
        node_version_count: p.node_version_count,
        edge_version_count: p.edge_version_count,
        interner: p.interner,
        graph: p.graph,
        temporal: p.temporal,
        schema_constraints: p.schema_constraints,
        unique_constraints: p.unique_constraints,
        keyring_sidecar: p.keyring_sidecar,
    };
    let mut bytes = BACKUP_MAGIC.to_vec();
    bytes.extend_from_slice(&7u16.to_le_bytes());
    bytes.extend(zstd::encode_all(bitcode::encode(&v7).as_slice(), 3).unwrap());
    let v7_path = dir.path().join("v7.albk");
    std::fs::write(&v7_path, bytes).unwrap();

    let check = |db: &AletheiaDB| {
        assert!(db.get_node(id).unwrap().get_property("e").is_some());
        assert!(db.list_vector_indexes().is_empty());
    };
    check(&AletheiaDB::restore(&v7_path).unwrap());
    let data_dir = dir.path().join("restored");
    check(&AletheiaDB::restore_to_data_dir(&v7_path, &data_dir).unwrap());
    check(&AletheiaDB::open(&data_dir).unwrap());
}

#[test]
fn failed_entry_does_not_stop_the_others() {
    let configs = VectorIndexConfigs {
        // Zero dimensions fail at enable.
        current: vec![
            entry("bad", &HnswConfig::new(0, DistanceMetric::Cosine)),
            entry("good", &HnswConfig::new(2, DistanceMetric::Cosine)),
        ],
        temporal: vec![
            PersistedEntry::new(
                "bad",
                &TemporalVectorConfig {
                    max_snapshots: 0,
                    ..TemporalVectorConfig::default_with_hnsw(HnswConfig::new(
                        2,
                        DistanceMetric::Cosine,
                    ))
                },
            )
            .unwrap(),
            PersistedEntry::new(
                "good",
                &TemporalVectorConfig::default_with_hnsw(HnswConfig::new(
                    2,
                    DistanceMetric::Cosine,
                )),
            )
            .unwrap(),
        ],
    };
    let db = AletheiaDB::new().unwrap();
    db.restore_vector_index_configs(&configs);
    assert!(db.is_vector_index_enabled_for("good"));
    assert!(!db.is_vector_index_enabled_for("bad"));
    assert_eq!(db.list_temporal_vector_indexes(), vec!["good"]);
}

#[test]
fn persist_now_is_a_no_op_without_persistence() {
    // `new()` uses a private temporary WAL and no index persistence. The
    // default config uses a shared WAL path, which parallel tests lock.
    let db = AletheiaDB::new().unwrap();
    assert!(db.persistence_manager.is_none());
    db.enable_vector_index("e", HnswConfig::new(2, DistanceMetric::Cosine))
        .unwrap();
    db.persist_vector_indexes_now().unwrap();
}
