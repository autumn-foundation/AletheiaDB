use super::*;

/// FIX-3: a sidecar whose `version` is not [`SIDECAR_VERSION`] must be
/// quarantined aside (not silently imported) and the registry left empty.
#[test]
fn future_version_sidecar_is_quarantined() {
    let dir = tempfile::tempdir().unwrap();
    let path = sidecar_path(dir.path());

    // Write a well-formed sidecar (valid bitcode + CRC) that merely claims
    // a newer format version than this build supports.
    let future = SchemaConstraintSidecar {
        version: SIDECAR_VERSION + 1,
        constraints: Vec::new(),
    };
    crate::storage::index_persistence::common::save_encoded_with_crc(&future, &path).unwrap();
    assert!(path.exists());

    let registry = ConstraintRegistry::new();
    load_sidecar(&path, &registry);

    // Quarantined aside (renamed), registry left empty — no misread import.
    assert!(
        !path.exists(),
        "future-version sidecar must be renamed aside, not left in place"
    );
    assert!(registry.export_schema_constraints().is_empty());
}

/// A current-version sidecar round-trips normally through the same path.
#[test]
fn current_version_sidecar_loads() {
    let dir = tempfile::tempdir().unwrap();
    let path = sidecar_path(dir.path());

    let sidecar = SchemaConstraintSidecar {
        version: SIDECAR_VERSION,
        constraints: vec![SchemaConstraintDescriptor {
            entity_kind: "node".to_string(),
            label: "Person".to_string(),
            properties: vec![PropertyConstraintDescriptor {
                property: "name".to_string(),
                declared_type: None,
                required: true,
                nullable: true,
            }],
        }],
    };
    crate::storage::index_persistence::common::save_encoded_with_crc(&sidecar, &path).unwrap();

    let registry = ConstraintRegistry::new();
    load_sidecar(&path, &registry);

    assert!(
        path.exists(),
        "a valid current-version sidecar is not moved"
    );
    let listed = registry.export_schema_constraints();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].label, "Person");
}
