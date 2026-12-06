use super::fence_beats_stored;

#[test]
fn fence_equal_to_stored_is_rejected() {
    // Boundary: new_fence == stored. The gate is strict `>`, so an equal
    // fence must NOT beat the stored one — this is what makes the
    // stale-fence steal collision impossible (two stealers computing the
    // same value cannot both commit).
    assert!(
        !fence_beats_stored(8, 8),
        "new_fence == stored must be rejected (strict > boundary)"
    );
}

#[test]
fn fence_greater_than_stored_is_accepted() {
    assert!(
        fence_beats_stored(9, 8),
        "new_fence strictly greater than stored must be accepted"
    );
}

#[test]
fn any_fence_beats_absent_stored() {
    // `node_stored_fence` maps a missing / non-integer / absent-node fence
    // to `i64::MIN`, so a first claim's fence always beats it.
    assert!(
        fence_beats_stored(1, i64::MIN),
        "a positive fence must beat the i64::MIN 'no fence held' sentinel"
    );
    assert!(
        fence_beats_stored(0, i64::MIN),
        "even fence 0 must beat the i64::MIN 'no fence held' sentinel"
    );
}
