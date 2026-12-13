//! Warden: a crypto-shredded value must not stay reachable through the
//! uniqueness-constraint index.
//!
//! Threat model: an attacker holding a `writer` key (MCP `create_node` /
//! `update_node`, HTTP `POST /nodes`, or the Rust API) can confirm the erased
//! value of a crypto-shredded property, and learn which node held it, after an
//! admin erased the subject. The operator followed the crypto-shred guide:
//! encryption on, a unique constraint on `User.email`, the user's node
//! designated as an erasure subject before the email was written (so the email
//! is inside the erasure boundary), then `erase_subject`. No restart.
//!
//! Mechanism: the constraint check runs on the plaintext buffer before the
//! seal, so the reservation index keeps `(User, email, <plaintext>) -> node`.
//! Erasure destroys the subject key but never touches the reservation index,
//! so a write of the guessed value is refused with a `UniqueViolation` naming
//! the erased node (`details.existing_node_id` on MCP). The guide promises the
//! payload is "permanently undecryptable"; this index answers it in clear.
//!
//! Each test seeds the erased subject with a sentinel, then drives the probe
//! through a public entry point and requires that it does not reveal the
//! erased node.

#![cfg(feature = "audit-export")]

use std::path::Path;

use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::error::{ConstraintError, Error};
use aletheiadb::core::property::PropertyMapBuilder;
use aletheiadb::db::DesignationTarget;
use aletheiadb::encryption::FileKeyProvider;
use aletheiadb::encryption::config::EncryptionConfig;
use aletheiadb::storage::index_persistence::PersistenceConfig;
use aletheiadb::{AletheiaDB, NodeId, WriteOps};

/// The erased user's email. A writer who guesses it must learn nothing.
const SENTINEL_EMAIL: &str = "warden-erased-user@sentinel.invalid";

fn enc_db(root: &Path) -> AletheiaDB {
    let key_file = root.join("mek.key");
    if !key_file.exists() {
        FileKeyProvider::generate_key_file(&key_file).expect("generate MEK");
    }
    let config = AletheiaDBConfig::builder()
        .wal(WalConfigBuilder::new().wal_dir(root.join("wal")).build())
        .persistence(PersistenceConfig {
            enabled: true,
            data_dir: root.join("data"),
            load_on_startup: true,
            ..Default::default()
        })
        .encryption(EncryptionConfig::file_based(&key_file))
        .build();
    AletheiaDB::with_unified_config(config).expect("open encrypted db")
}

fn email_props(email: &str) -> aletheiadb::core::property::PropertyMap {
    PropertyMapBuilder::new().insert("email", email).build()
}

/// Seed the documented flow: unique `User.email`, a user designated at
/// creation, the email written under the designation, then erased.
fn seed_erased_user(db: &AletheiaDB, target: impl Fn(u64) -> DesignationTarget) -> NodeId {
    db.unique_constraint("User", "email")
        .enable()
        .expect("enable unique constraint");
    let user = db
        .create_node(
            "User",
            PropertyMapBuilder::new().insert("stage", "new").build(),
        )
        .expect("create user");
    db.designate_subject("user-42", vec![target(user.as_u64())])
        .expect("designate");
    db.replace_node(user, "User", email_props(SENTINEL_EMAIL))
        .expect("write the designated email");
    db.erase_subject("user-42").expect("erase");
    user
}

fn assert_probe_reveals_nothing(result: aletheiadb::core::error::Result<NodeId>, erased: NodeId) {
    match result {
        Ok(_) => {}
        Err(Error::Constraint(ConstraintError::UniqueViolation {
            existing_node_id, ..
        })) => panic!(
            "erased value still reserved: a writer's guess {SENTINEL_EMAIL:?} is refused as \
             owned by node {existing_node_id:?} (erased node {erased:?})"
        ),
        Err(other) => panic!("unexpected error from the probe write: {other}"),
    }
}

/// Whole-node designation, probe with `create_node`.
#[test]
fn erased_whole_node_value_is_not_confirmed_by_create() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = enc_db(dir.path());
    let erased = seed_erased_user(&db, DesignationTarget::WholeNode);

    assert_probe_reveals_nothing(db.create_node("User", email_props(SENTINEL_EMAIL)), erased);
}

/// Property-key designation, probe with an update of another node.
#[test]
fn erased_property_value_is_not_confirmed_by_update() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = enc_db(dir.path());
    let erased = seed_erased_user(&db, |id| {
        DesignationTarget::NodeProperties(id, vec!["email".to_string()])
    });
    let attacker = db
        .create_node("User", email_props("attacker@sentinel.invalid"))
        .expect("attacker node");

    let probe = db
        .replace_node(attacker, "User", email_props(SENTINEL_EMAIL))
        .map(|()| attacker);
    assert_probe_reveals_nothing(probe, erased);
}

/// The GDPR flow "delete the user, then erase the subject" leaves nothing
/// behind either.
#[test]
fn deleted_then_erased_value_is_not_confirmed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = enc_db(dir.path());
    db.unique_constraint("User", "email")
        .enable()
        .expect("enable unique constraint");
    let user = db
        .create_node(
            "User",
            PropertyMapBuilder::new().insert("stage", "new").build(),
        )
        .expect("create user");
    db.designate_subject("user-7", vec![DesignationTarget::WholeNode(user.as_u64())])
        .expect("designate");
    db.replace_node(user, "User", email_props(SENTINEL_EMAIL))
        .expect("write the designated email");
    db.write(|tx| tx.delete_node(user))
        .expect("delete the user");
    db.erase_subject("user-7").expect("erase");

    assert_probe_reveals_nothing(db.create_node("User", email_props(SENTINEL_EMAIL)), user);
}

/// The same probe through the MCP `create_node` tool a writer key reaches.
#[cfg(feature = "mcp-server")]
#[test]
fn erased_value_is_not_confirmed_through_mcp_create_node() {
    use aletheiadb::mcp::AletheiaMcpServer;
    use serde_json::{Value, json};
    use std::sync::Arc;

    let dir = tempfile::tempdir().expect("tempdir");
    let db = Arc::new(enc_db(dir.path()));
    let server = AletheiaMcpServer::new(Arc::clone(&db));
    let erased = seed_erased_user(&db, DesignationTarget::WholeNode);

    let text = server.dispatch_tool_json(
        "create_node",
        json!({ "label": "User", "properties": { "email": SENTINEL_EMAIL } }),
    );
    let resp: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text }));
    let leaked = resp.pointer("/error/details/existing_node_id").cloned();
    assert!(
        leaked.is_none() && resp.get("error").is_none(),
        "MCP create_node of the erased value must not be refused as owned by the erased node \
         {erased:?}; got {resp}"
    );
}

/// A still-active subject keeps its uniqueness guarantee: the fix must not
/// drop reservations of subjects that were not erased.
#[test]
fn active_subject_value_stays_unique() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = enc_db(dir.path());
    db.unique_constraint("User", "email")
        .enable()
        .expect("enable unique constraint");
    let user = db
        .create_node(
            "User",
            PropertyMapBuilder::new().insert("stage", "new").build(),
        )
        .expect("create user");
    db.designate_subject("user-9", vec![DesignationTarget::WholeNode(user.as_u64())])
        .expect("designate");
    db.replace_node(user, "User", email_props(SENTINEL_EMAIL))
        .expect("write the designated email");

    let dup = db.create_node("User", email_props(SENTINEL_EMAIL));
    assert!(
        matches!(
            dup,
            Err(Error::Constraint(ConstraintError::UniqueViolation { .. }))
        ),
        "an active subject's value must stay unique, got {dup:?}"
    );
}

/// Erasure releases only what the erased key sealed: a key the designation
/// does not name, and another subject's value, stay unique.
#[test]
fn erase_releases_only_the_erased_subjects_sealed_keys() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = enc_db(dir.path());
    db.unique_constraint("User", "email")
        .enable()
        .expect("enable email constraint");
    db.unique_constraint("User", "ssn")
        .enable()
        .expect("enable ssn constraint");
    let a = db
        .create_node(
            "User",
            PropertyMapBuilder::new().insert("stage", "new").build(),
        )
        .expect("create a");
    let b = db
        .create_node(
            "User",
            PropertyMapBuilder::new().insert("stage", "new").build(),
        )
        .expect("create b");
    db.designate_subject(
        "subject-a",
        vec![DesignationTarget::NodeProperties(
            a.as_u64(),
            vec!["ssn".to_string()],
        )],
    )
    .expect("designate a");
    db.designate_subject("subject-b", vec![DesignationTarget::WholeNode(b.as_u64())])
        .expect("designate b");
    db.replace_node(
        a,
        "User",
        PropertyMapBuilder::new()
            .insert("email", "a@sentinel.invalid")
            .insert("ssn", "000-00-0001")
            .build(),
    )
    .expect("write a");
    db.replace_node(
        b,
        "User",
        PropertyMapBuilder::new()
            .insert("email", "b@sentinel.invalid")
            .insert("ssn", "000-00-0002")
            .build(),
    )
    .expect("write b");

    db.erase_subject("subject-a").expect("erase a");

    let is_dup = |props| {
        matches!(
            db.create_node("User", props),
            Err(Error::Constraint(ConstraintError::UniqueViolation { .. }))
        )
    };
    assert!(
        is_dup(email_props("a@sentinel.invalid")),
        "a's email was never sealed, so it must stay unique"
    );
    assert!(
        is_dup(email_props("b@sentinel.invalid")),
        "subject b is active: its email must stay unique"
    );
    assert!(
        is_dup(
            PropertyMapBuilder::new()
                .insert("ssn", "000-00-0002")
                .build()
        ),
        "subject b is active: its ssn must stay unique"
    );
    assert!(
        !is_dup(
            PropertyMapBuilder::new()
                .insert("ssn", "000-00-0001")
                .build()
        ),
        "a's erased ssn must no longer be reserved"
    );
}

/// A value written before the designation is stored in clear and outside the
/// erasure boundary (crypto-shred guide, "forward-only sealing"): erasing the
/// subject must not drop its uniqueness.
#[test]
fn erase_keeps_a_value_still_stored_in_clear() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = enc_db(dir.path());
    db.unique_constraint("User", "email")
        .enable()
        .expect("enable unique constraint");
    let user = db
        .create_node("User", email_props("clear@sentinel.invalid"))
        .expect("create user with a pre-designation email");
    db.designate_subject("late", vec![DesignationTarget::WholeNode(user.as_u64())])
        .expect("late designation");
    db.erase_subject("late").expect("erase");

    let dup = db.create_node("User", email_props("clear@sentinel.invalid"));
    assert!(
        matches!(
            dup,
            Err(Error::Constraint(ConstraintError::UniqueViolation { .. }))
        ),
        "a value still stored in clear must stay unique after the erase, got {dup:?}"
    );
}
