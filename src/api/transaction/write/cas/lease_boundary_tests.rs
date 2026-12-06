use super::lease_until_expired_at;

#[test]
fn lease_until_equal_to_commit_is_expired() {
    // Boundary: lease_until == commit wallclock. The code uses `<=`, so this
    // must count as EXPIRED (claim admitted).
    assert!(
        lease_until_expired_at(Some(1_000), 1_000),
        "lease_until == commit must be EXPIRED (inclusive boundary)"
    );
}

#[test]
fn lease_until_one_micro_after_commit_is_held() {
    // lease_until == commit + 1 microsecond -> still HELD.
    assert!(
        !lease_until_expired_at(Some(1_001), 1_000),
        "lease_until == commit + 1us must be HELD"
    );
}

#[test]
fn lease_until_before_commit_is_expired() {
    assert!(lease_until_expired_at(Some(999), 1_000));
}

#[test]
fn absent_or_non_integer_lease_is_unclaimed() {
    // `None` models both a missing key and a non-integer value (e.g. a
    // String `lease_until`, which `as_int()` yields `None` for): unclaimed.
    assert!(
        lease_until_expired_at(None, 1_000),
        "absent / non-integer lease must be treated as unclaimed (expired)"
    );
}
