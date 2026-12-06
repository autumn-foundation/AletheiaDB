use super::*;

#[test]
fn new_starts_at_version_1() {
    let mgr = KeyRotationManager::new();
    assert_eq!(mgr.current_version(), 1);
    assert_eq!(mgr.state(), RotationState::Idle);
}

#[test]
fn begin_rotation_transitions_state() {
    let mgr = KeyRotationManager::new();
    let new_ver = mgr.begin_rotation().unwrap();
    assert_eq!(new_ver, 2);
    assert_eq!(
        mgr.state(),
        RotationState::InProgress {
            old_version: 1,
            new_version: 2,
        }
    );
    // Version counter is not advanced until complete.
    assert_eq!(mgr.current_version(), 1);
}

#[test]
fn complete_rotation_advances_version() {
    let mgr = KeyRotationManager::new();
    mgr.begin_rotation().unwrap();
    mgr.complete_rotation().unwrap();

    assert_eq!(mgr.current_version(), 2);
    assert_eq!(mgr.state(), RotationState::Idle);
}

#[test]
fn cancel_rotation_returns_to_idle() {
    let mgr = KeyRotationManager::new();
    mgr.begin_rotation().unwrap();
    mgr.cancel_rotation().unwrap();

    assert_eq!(mgr.current_version(), 1);
    assert_eq!(mgr.state(), RotationState::Idle);
}

#[test]
fn double_begin_fails() {
    let mgr = KeyRotationManager::new();
    mgr.begin_rotation().unwrap();
    let err = mgr.begin_rotation().unwrap_err();
    assert!(
        err.to_string().contains("already in progress"),
        "expected 'already in progress', got: {err}"
    );
}

#[test]
fn complete_without_begin_fails() {
    let mgr = KeyRotationManager::new();
    let err = mgr.complete_rotation().unwrap_err();
    assert!(
        err.to_string().contains("No rotation in progress"),
        "expected 'No rotation in progress', got: {err}"
    );
}

#[test]
fn cancel_without_begin_fails() {
    let mgr = KeyRotationManager::new();
    let err = mgr.cancel_rotation().unwrap_err();
    assert!(
        err.to_string().contains("No rotation in progress"),
        "expected 'No rotation in progress', got: {err}"
    );
}

#[test]
fn multiple_rotation_cycles() {
    let mgr = KeyRotationManager::new();

    // Cycle 1
    mgr.begin_rotation().unwrap();
    mgr.complete_rotation().unwrap();
    assert_eq!(mgr.current_version(), 2);

    // Cycle 2
    mgr.begin_rotation().unwrap();
    mgr.complete_rotation().unwrap();
    assert_eq!(mgr.current_version(), 3);

    // Cycle 3 with cancel
    mgr.begin_rotation().unwrap();
    mgr.cancel_rotation().unwrap();
    assert_eq!(mgr.current_version(), 3);

    // Cycle 4 after cancel
    mgr.begin_rotation().unwrap();
    mgr.complete_rotation().unwrap();
    assert_eq!(mgr.current_version(), 4);
}

#[test]
fn key_version_struct() {
    let kv = KeyVersion {
        version: 42,
        version_id: [0xAA; 16],
    };
    assert_eq!(kv.version, 42);
    assert_eq!(kv.version_id, [0xAA; 16]);

    // Clone works.
    let kv2 = kv.clone();
    assert_eq!(kv2.version, kv.version);
}

#[test]
fn default_creates_same_as_new() {
    let mgr = KeyRotationManager::default();
    assert_eq!(mgr.current_version(), 1);
    assert_eq!(mgr.state(), RotationState::Idle);
}
