use super::*;
use crate::core::id::NodeId;

fn nid(v: u64) -> NodeId {
    NodeId::new(v).unwrap()
}

#[test]
fn default_policy_is_snapshot_backward_compat() {
    let reg: SnapshotPolicyRegistry<NodeId> = SnapshotPolicyRegistry::default();
    // No overrides, default default => Snapshot for every entity.
    assert_eq!(reg.resolve(nid(1)), SnapshotPolicy::Snapshot);
    assert!(reg.resolve(nid(999)).should_snapshot());
    assert_eq!(reg.override_count(), 0);
}

#[test]
fn override_beats_default() {
    let mut reg: SnapshotPolicyRegistry<NodeId> = SnapshotPolicyRegistry::default();
    reg.set(nid(1), SnapshotPolicy::Skip);
    assert_eq!(reg.resolve(nid(1)), SnapshotPolicy::Skip);
    assert!(!reg.resolve(nid(1)).should_snapshot());
    // Other entities still follow the default.
    assert_eq!(reg.resolve(nid(2)), SnapshotPolicy::Snapshot);
    assert_eq!(reg.override_count(), 1);
}

#[test]
fn set_default_flips_fallthrough_but_not_overrides() {
    let mut reg: SnapshotPolicyRegistry<NodeId> = SnapshotPolicyRegistry::default();
    reg.set(nid(1), SnapshotPolicy::Snapshot); // explicit opt-in
    reg.set_default(SnapshotPolicy::Skip);
    assert_eq!(reg.default_policy(), SnapshotPolicy::Skip);
    // Opted-in entity keeps Snapshot; everything else follows the new default.
    assert_eq!(reg.resolve(nid(1)), SnapshotPolicy::Snapshot);
    assert_eq!(reg.resolve(nid(2)), SnapshotPolicy::Skip);
}

#[test]
fn clear_reverts_to_default() {
    let mut reg: SnapshotPolicyRegistry<NodeId> = SnapshotPolicyRegistry::default();
    reg.set(nid(1), SnapshotPolicy::Skip);
    assert_eq!(reg.clear(nid(1)), Some(SnapshotPolicy::Skip));
    assert_eq!(reg.resolve(nid(1)), SnapshotPolicy::Snapshot);
    // Clearing an absent key is a no-op.
    assert_eq!(reg.clear(nid(1)), None);
    assert_eq!(reg.override_count(), 0);
}
