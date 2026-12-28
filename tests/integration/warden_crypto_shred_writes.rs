//! Writes to a crypto-shredded entity keep the guarantee that the subject key
//! gives.
//!
//! The operator follows `docs/guides/crypto-shred.md`: encryption on, the
//! user's node designated before personal data is written. Then:
//!
//! - After `erase_subject`, a writer (a sync job that does not know about the
//!   erasure) sends the personal data again. The write must be refused. It must
//!   not store the data in clear, where a `reader` key gets it.
//! - Before the erasure, a write of one property must not damage the sealed
//!   values of the others.
//! - `erase_subject` must not return a signed attestation while the key is
//!   still on disk.

use std::path::Path;
use std::sync::Arc;

use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::property::{PropertyMap, PropertyMapBuilder, PropertyValue};
use aletheiadb::db::DesignationTarget;
use aletheiadb::encryption::FileKeyProvider;
use aletheiadb::encryption::config::EncryptionConfig;
use aletheiadb::storage::index_persistence::PersistenceConfig;
use aletheiadb::{AletheiaDB, NodeId, WriteOps};

const EMAIL: &str = "warden-subject@sentinel.invalid";

fn enc_db(root: &Path) -> AletheiaDB {
    let key_file = root.join("mek.key");
    if !key_file.exists() {
        FileKeyProvider::generate_key_file(&key_file).unwrap();
    }
    AletheiaDB::with_unified_config(
        AletheiaDBConfig::builder()
            .wal(WalConfigBuilder::new().wal_dir(root.join("wal")).build())
            .persistence(PersistenceConfig {
                enabled: true,
                data_dir: root.join("data"),
                load_on_startup: true,
                ..Default::default()
            })
            .encryption(EncryptionConfig::file_based(&key_file))
            .build(),
    )
    .unwrap()
}

fn props(key: &str, value: &str) -> PropertyMap {
    PropertyMapBuilder::new().insert(key, value).build()
}

fn patch(db: &AletheiaDB, node: NodeId, key: &str, value: &str) -> aletheiadb::Result<()> {
    db.write(|tx| tx.update_node(node, props(key, value)))
}

fn email_only(node: NodeId) -> DesignationTarget {
    DesignationTarget::NodeProperties(node.as_u64(), vec!["email".to_string()])
}

/// A user designated under `subject` before the email is written.
fn seed_user(
    db: &AletheiaDB,
    subject: &str,
    target: impl Fn(NodeId) -> DesignationTarget,
) -> NodeId {
    let user = db.create_node("User", PropertyMap::new()).unwrap();
    db.designate_subject(subject, vec![target(user)]).unwrap();
    patch(db, user, "email", EMAIL).unwrap();
    user
}

fn node_property(db: &AletheiaDB, node: NodeId, key: &str) -> Option<PropertyValue> {
    db.get_node(node).unwrap().properties.get(key).cloned()
}

fn assert_refused(result: aletheiadb::Result<()>) {
    assert!(
        matches!(result, Err(aletheiadb::Error::FailedPrecondition(_))),
        "a write of an erased subject's property must be refused, got {result:?}"
    );
}

#[cfg(feature = "mcp-server")]
#[test]
fn a_writer_key_cannot_store_an_erased_subjects_data_in_clear() {
    use aletheiadb::auth::{AuthMode, AuthStore, Role, SecretString};
    use aletheiadb::mcp::{AletheiaMcpServer, McpAuthConfig};
    use serde_json::{Value, json};

    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(enc_db(dir.path()));
    let user = seed_user(&db, "user-42", email_only);
    db.erase_subject("user-42").unwrap();

    let store = Arc::new(AuthStore::new());
    let session = |role| {
        let (_, key) = store.create_key("session", role).unwrap();
        AletheiaMcpServer::with_auth(
            Arc::clone(&db),
            McpAuthConfig::new(AuthMode::Required, Arc::clone(&store))
                .with_credential(SecretString::new(key.as_str())),
        )
    };
    let sync_job = session(Role::Writer).dispatch_tool_json(
        "update_node",
        json!({ "node_id": user.as_u64(), "properties": { "email": EMAIL } }),
    );
    let read =
        session(Role::Reader).dispatch_tool_json("get_node", json!({ "node_id": user.as_u64() }));

    assert!(
        !read.contains(EMAIL),
        "a reader gets the data of an erased subject: {read}"
    );
    let sync_job: Value = serde_json::from_str(&sync_job).unwrap();
    assert_eq!(
        sync_job.pointer("/error/code"),
        Some(&json!("FAILED_PRECONDITION")),
        "{sync_job}"
    );
}

/// The refusal must not depend on whether some other subject is active, or on
/// a restart.
#[test]
fn an_erased_property_is_refused_with_and_without_another_active_subject() {
    let dir = tempfile::tempdir().unwrap();
    let db = enc_db(dir.path());
    let user = seed_user(&db, "user-42", email_only);
    db.erase_subject("user-42").unwrap();
    assert_refused(patch(&db, user, "email", EMAIL));

    drop(db);
    let db = enc_db(dir.path());
    assert_refused(patch(&db, user, "email", EMAIL));

    seed_user(&db, "user-43", email_only);
    assert_refused(patch(&db, user, "email", EMAIL));
    assert_eq!(db.node_shred_status(user).unwrap().len(), 1);
}

/// A property outside the designation stays writable after the erasure, and the
/// erased one keeps its marker.
#[test]
fn an_erased_node_takes_writes_of_its_other_properties() {
    let dir = tempfile::tempdir().unwrap();
    let db = enc_db(dir.path());
    let user = seed_user(&db, "user-42", email_only);
    let sealed_by = |subject| {
        seed_user(&db, subject, email_only);
    };
    sealed_by("user-43");
    db.erase_subject("user-42").unwrap();

    patch(&db, user, "status", "closed").unwrap();
    db.erase_subject("user-43").unwrap();
    patch(&db, user, "status", "archived").unwrap();

    assert_eq!(
        node_property(&db, user, "status"),
        Some(PropertyValue::from("archived"))
    );
    assert!(
        db.node_shred_status(user).unwrap().contains_key("email"),
        "the erased property lost its marker"
    );
}

/// Data written before the designation is outside the erasure (limit 1 of the
/// guide). It is no reason to refuse a write of another property.
#[test]
fn an_unchanged_value_from_before_the_designation_does_not_block_a_patch() {
    let dir = tempfile::tempdir().unwrap();
    let db = enc_db(dir.path());
    let user = db.create_node("User", props("email", EMAIL)).unwrap();
    db.designate_subject("user-42", vec![email_only(user)])
        .unwrap();
    db.erase_subject("user-42").unwrap();

    patch(&db, user, "status", "closed").unwrap();
    assert_refused(patch(&db, user, "email", "new@sentinel.invalid"));
}

/// While the subject is active, its data stays readable whatever else changes.
#[test]
fn a_patch_keeps_the_other_sealed_properties_readable() {
    let dir = tempfile::tempdir().unwrap();
    let db = enc_db(dir.path());
    let user = seed_user(&db, "user-42", |n| DesignationTarget::WholeNode(n.as_u64()));
    for status in ["new", "open", "closed"] {
        patch(&db, user, "status", status).unwrap();
    }
    // Two updates in one transaction.
    db.write(|tx| {
        tx.update_node(user, props("status", "archived"))?;
        tx.update_node(user, props("tier", "gold"))
    })
    .unwrap();

    let check = |db: &AletheiaDB| {
        for (key, value) in [("email", EMAIL), ("status", "archived"), ("tier", "gold")] {
            assert_eq!(
                node_property(db, user, key),
                Some(PropertyValue::from(value)),
                "{key}"
            );
        }
    };
    check(&db);
    drop(db);
    let db = enc_db(dir.path());
    check(&db);

    db.erase_subject("user-42").unwrap();
    assert_eq!(db.node_shred_status(user).unwrap().len(), 3);
}

/// The same rules for an edge.
#[test]
fn an_edge_keeps_sealed_properties_readable_and_refuses_erased_ones() {
    let dir = tempfile::tempdir().unwrap();
    let db = enc_db(dir.path());
    let user = db.create_node("User", PropertyMap::new()).unwrap();
    let edge = db
        .create_edge(user, user, "KNOWS", PropertyMap::new())
        .unwrap();
    db.designate_subject("user-42", vec![DesignationTarget::WholeEdge(edge.as_u64())])
        .unwrap();
    for (key, value) in [("note", EMAIL), ("weight", "1")] {
        db.write(|tx| tx.update_edge(edge, props(key, value)))
            .unwrap();
    }
    assert_eq!(
        db.get_edge(edge).unwrap().properties.get("note"),
        Some(&PropertyValue::from(EMAIL))
    );

    db.erase_subject("user-42").unwrap();
    assert_refused(db.write(|tx| tx.update_edge(edge, props("note", EMAIL))));
}

/// Writes that replace the whole property map follow the same rules: the opaque
/// value that a read of an erased property gives can go back, a new one cannot.
#[test]
fn a_replacing_write_can_keep_an_erased_value_but_not_set_one() {
    let dir = tempfile::tempdir().unwrap();
    let db = enc_db(dir.path());
    let user = seed_user(&db, "user-42", email_only);
    db.erase_subject("user-42").unwrap();

    let read = db.get_node(user).unwrap();
    let with_status = PropertyMapBuilder::from_map(read.properties.clone())
        .insert("status", "closed")
        .build();
    db.write(|tx| tx.compare_and_set_node(user, read.current_version, with_status.clone()))
        .unwrap();
    db.replace_node(user, "User", with_status).unwrap();
    assert!(db.node_shred_status(user).unwrap().contains_key("email"));

    let version = db.get_node(user).unwrap().current_version;
    assert_refused(db.write(|tx| {
        tx.compare_and_set_node(user, version, props("email", EMAIL))
            .map(|_| ())
    }));
    assert_refused(db.replace_node(user, "User", props("email", EMAIL)));
}

/// An erasure that could not rewrite the keyring reports an error. So does a
/// retry, until the key is gone from the disk.
#[test]
fn no_attestation_while_the_key_is_still_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let db = enc_db(dir.path());
    seed_user(&db, "user-42", email_only);
    let keyring = dir.path().join("subject_keyring.dat");
    let with_key = std::fs::read(&keyring).unwrap();

    // A directory at the path of the temporary file makes the save fail.
    let blocker = keyring.with_extension("state.tmp");
    std::fs::create_dir(&blocker).unwrap();
    assert!(db.erase_subject("user-42").is_err());
    let retry = db.erase_subject("user-42").map(|_| "attestation");
    assert_eq!(
        std::fs::read(&keyring).unwrap(),
        with_key,
        "the save must fail"
    );
    assert!(
        retry.is_err(),
        "a signed attestation says that the key is destroyed, but it is on disk: {retry:?}"
    );

    std::fs::remove_dir(&blocker).unwrap();
    db.erase_subject("user-42").unwrap();
    assert_ne!(std::fs::read(&keyring).unwrap(), with_key);
    assert!(!dir.path().join("subject_erase.breadcrumb").exists());
}
