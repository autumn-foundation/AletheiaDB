use super::*;
use crate::auth::Role;

#[test]
fn validate_auth_startup_rejects_required_with_no_keys() {
    let store = AuthStore::new();
    let err = validate_auth_startup(AuthMode::Required, &store)
        .expect_err("empty store + required mode must refuse startup");
    assert!(err.contains("ALETHEIADB_BOOTSTRAP_ADMIN_KEY"));
    assert!(err.contains("anonymous"));
}

#[test]
fn validate_auth_startup_accepts_required_with_a_key() {
    let store = AuthStore::new();
    store
        .insert_bootstrap_key("bootstrap-admin", Role::Admin, "some-key")
        .expect("bootstrap");
    assert!(validate_auth_startup(AuthMode::Required, &store).is_ok());
}

#[test]
fn validate_auth_startup_accepts_anonymous_with_no_keys() {
    let store = AuthStore::new();
    assert!(validate_auth_startup(AuthMode::Anonymous, &store).is_ok());
}
