use super::*;

#[test]
fn default_role_is_primary() {
    let db = AletheiaDB::new().expect("create db");
    assert_eq!(db.node_role(), NodeRole::Primary);
    assert!(!db.is_replica());
}

#[test]
fn enter_replica_mode_flips_role() {
    let db = AletheiaDB::new().expect("create db");
    db.enter_replica_mode();
    assert_eq!(db.node_role(), NodeRole::Replica);
    assert!(db.is_replica());
}

#[test]
fn promote_to_primary_flips_back_and_is_idempotent() {
    let db = AletheiaDB::new().expect("create db");
    db.enter_replica_mode();
    assert!(db.is_replica());
    db.promote_to_primary().expect("promote");
    assert_eq!(db.node_role(), NodeRole::Primary);
    // Promoting an already-primary node is a no-op success.
    db.promote_to_primary().expect("promote again");
    assert_eq!(db.node_role(), NodeRole::Primary);
}

#[test]
fn node_role_display_and_as_str_are_lowercase() {
    assert_eq!(NodeRole::Primary.as_str(), "primary");
    assert_eq!(NodeRole::Replica.as_str(), "replica");
    assert_eq!(NodeRole::Primary.to_string(), "primary");
    assert_eq!(NodeRole::Replica.to_string(), "replica");
}
