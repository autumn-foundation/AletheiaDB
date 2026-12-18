use super::*;

#[test]
fn test_new_validation() {
    // Valid timestamp
    assert!(HybridTimestamp::new(1000, 0).is_ok());

    // Edge case: Exact MAX_VALID_TIMESTAMP
    assert!(HybridTimestamp::new(MAX_VALID_TIMESTAMP, 0).is_ok());

    // Invalid: Exceeds MAX_VALID_TIMESTAMP
    let result = HybridTimestamp::new(MAX_VALID_TIMESTAMP + 1, 0);
    assert!(result.is_err());
    match result {
        Err(TemporalError::InvalidTimestamp { .. }) => (),
        _ => panic!("Expected InvalidTimestamp error"),
    }
}

#[test]
fn test_receive_collision_oracle() {
    // Oracle Test: Hardcoded scenario to verify collision logic without reconstructing the formula
    // Scenario: Local(1000, 10) receives Msg(1000, 20) with physical clock 1000.
    // Rule: max(1000, 1000, 1000) -> 1000.
    // Logical: max(10, 20) + 1 = 21.
    let local = HybridTimestamp::new(1000, 10).unwrap();
    let msg = HybridTimestamp::new(1000, 20).unwrap();
    let next = local.receive(msg, 1000).unwrap();

    assert_eq!(next.wallclock(), 1000);
    assert_eq!(next.logical(), 21);

    // Scenario: Local(1000, 20) receives Msg(1000, 10) with physical clock 1000.
    // Rule: max(1000, 1000, 1000) -> 1000.
    // Logical: max(20, 10) + 1 = 21.
    let local = HybridTimestamp::new(1000, 20).unwrap();
    let msg = HybridTimestamp::new(1000, 10).unwrap();
    let next = local.receive(msg, 1000).unwrap();

    assert_eq!(next.wallclock(), 1000);
    assert_eq!(next.logical(), 21);
}

#[test]
fn test_send_logic() {
    let ts = HybridTimestamp::new(1000, 5).unwrap();

    // Case 1: Wallclock advanced -> reset logical
    let next = ts.send(1001).unwrap();
    assert_eq!(next.wallclock(), 1001);
    assert_eq!(next.logical(), 0);

    // Case 2: Wallclock same -> increment logical
    let next = ts.send(1000).unwrap();
    assert_eq!(next.wallclock(), 1000);
    assert_eq!(next.logical(), 6);

    // Case 3: Wallclock regression (clock skew) -> increment logical, keep old wallclock
    let next = ts.send(999).unwrap();
    assert_eq!(next.wallclock(), 1000);
    assert_eq!(next.logical(), 6);
}

#[test]
fn test_send_overflow() {
    let ts = HybridTimestamp::new(1000, u32::MAX).unwrap();

    // Should error on overflow when wallclock doesn't advance
    let result = ts.send(1000);
    assert!(matches!(
        result,
        Err(TemporalError::LogicalCounterOverflow { .. })
    ));

    // Should NOT error if wallclock advances (logical resets)
    let result = ts.send(1001);
    assert!(result.is_ok());
    assert_eq!(result.unwrap().logical(), 0);
}

#[test]
fn test_evaluate_clock_skew_backward_violation_without_self_heal() {
    let current_wallclock = 1_000_000;
    let frontier_wallclock = current_wallclock + MAX_BACKWARD_DRIFT_US + 1;

    let result = evaluate_clock_skew(
        current_wallclock,
        frontier_wallclock,
        Some(MAX_FORWARD_JUMP_US),
        false,
    );

    assert!(matches!(
        result,
        Err(ClockSkewViolation {
            direction: ClockSkewDirection::Backward,
            ..
        })
    ));
}

#[test]
fn test_evaluate_clock_skew_allows_unbounded_forward_drift() {
    let current_wallclock = 10_000_000;
    let frontier_wallclock = 1_000;

    let result = evaluate_clock_skew(current_wallclock, frontier_wallclock, None, false)
        .expect("forward drift should be ignored when no forward bound is provided");

    assert_eq!(result.effective_wallclock, current_wallclock);
    assert!(result.healed_direction.is_none());
}

#[test]
fn test_send_with_overflow_self_heal_uses_fallback_wallclock() {
    let ts = HybridTimestamp::new(1000, u32::MAX).unwrap();

    let next = send_with_overflow_self_heal(&ts, 1000, true, |error| error)
        .expect("self-heal should bump wallclock and recover from logical overflow");

    assert_eq!(next.wallclock(), 1001);
    assert_eq!(next.logical(), 0);
}

#[test]
fn test_send_with_overflow_self_heal_reports_initial_error_when_disabled() {
    let ts = HybridTimestamp::new(1000, u32::MAX).unwrap();

    let err = send_with_overflow_self_heal(&ts, 1000, false, |error| error)
        .expect_err("overflow should fail when self-heal is disabled");

    assert!(matches!(
        err,
        SendWithSelfHealError::InitialSend(TemporalError::LogicalCounterOverflow { .. })
    ));
}

#[test]
fn test_send_with_overflow_self_heal_reports_fallback_wallclock_overflow() {
    let ts = HybridTimestamp::new_unchecked(i64::MAX, u32::MAX);

    let err = send_with_overflow_self_heal(&ts, MAX_VALID_TIMESTAMP, true, |error| error)
        .expect_err("fallback wallclock increment should fail at i64::MAX");

    assert!(matches!(
        err,
        SendWithSelfHealError::FallbackWallclockOverflow {
            wallclock: i64::MAX,
            current_logical: u32::MAX
        }
    ));
}

#[test]
fn test_receive_logic() {
    let local = HybridTimestamp::new(1000, 10).unwrap();

    // Case 1: Physical clock advanced beyond both -> reset logical
    let msg = HybridTimestamp::new(1000, 20).unwrap();
    let next = local.receive(msg, 2000).unwrap();
    assert_eq!(next.wallclock(), 2000);
    assert_eq!(next.logical(), 0);

    // Case 2: Wallclocks match -> max(logical) + 1
    let msg = HybridTimestamp::new(1000, 20).unwrap();
    let next = local.receive(msg, 1000).unwrap();
    assert_eq!(next.wallclock(), 1000);
    assert_eq!(next.logical(), 21); // 20 + 1

    // Case 3: Local wallclock chosen -> local.logical + 1
    let msg = HybridTimestamp::new(900, 5).unwrap();
    let next = local.receive(msg, 950).unwrap();
    assert_eq!(next.wallclock(), 1000);
    assert_eq!(next.logical(), 11); // 10 + 1

    // Case 4: Message wallclock chosen -> msg.logical + 1
    let msg = HybridTimestamp::new(1500, 5).unwrap();
    let next = local.receive(msg, 1200).unwrap();
    assert_eq!(next.wallclock(), 1500);
    assert_eq!(next.logical(), 6); // 5 + 1
}

#[test]
fn test_receive_overflow() {
    let local = HybridTimestamp::new(1000, u32::MAX).unwrap();
    let msg = HybridTimestamp::new(1000, 5).unwrap();

    // Overflow on local branch
    let result = local.receive(msg, 1000);
    assert!(matches!(
        result,
        Err(TemporalError::LogicalCounterOverflow { .. })
    ));
}

#[test]
fn test_serialization() {
    let ts = HybridTimestamp::new(123456789, 42).unwrap();
    let bytes = ts.serialize();
    assert_eq!(bytes.len(), 12);

    let (deserialized, consumed) = HybridTimestamp::deserialize(&bytes).unwrap();
    assert_eq!(deserialized, ts);
    assert_eq!(consumed, 12);
}

#[test]
fn test_deserialize_validation() {
    // Buffer too short
    let bytes = vec![0u8; 11];
    assert!(matches!(
        HybridTimestamp::deserialize(&bytes),
        Err(StorageError::CorruptedData(_))
    ));

    // Invalid wallclock
    let invalid_ts = HybridTimestamp::new_unchecked(MAX_VALID_TIMESTAMP + 1, 0);
    let bytes = invalid_ts.serialize();
    assert!(matches!(
        HybridTimestamp::deserialize(&bytes),
        Err(StorageError::CorruptedData(_))
    ));

    // Sentinel value i64::MAX is allowed
    let sentinel = HybridTimestamp::new_unchecked(i64::MAX, 0);
    let bytes = sentinel.serialize();
    assert!(HybridTimestamp::deserialize(&bytes).is_ok());
}

#[test]
fn test_as_secs_and_millis() {
    // Test basic conversion
    let secs = 1234567890;
    let ts = HybridTimestamp::new(secs * 1_000_000, 0).unwrap();
    assert_eq!(ts.as_secs(), secs);
    assert_eq!(ts.as_millis(), secs * 1000);

    // Test with milliseconds precision
    let millis = 1234567890123;
    let ts = HybridTimestamp::new(millis * 1000, 0).unwrap();
    assert_eq!(ts.as_secs(), millis / 1000);
    assert_eq!(ts.as_millis(), millis);

    // Test with microseconds precision (should truncate)
    let micros = 1234567890123456;
    let ts = HybridTimestamp::new(micros, 0).unwrap();
    assert_eq!(ts.as_secs(), micros / 1_000_000);
    assert_eq!(ts.as_millis(), micros / 1000);
}

#[test]
fn test_receive_when_physical_equals_local_and_ahead_of_msg() {
    // Scenario: Physical clock catches up to local clock, and both are ahead of message.
    // HLC should increment logical counter, not reset it.
    // This targets the specific gap where `new_wallclock == self.wallclock` but strict `>` was mutated to `>=`.

    let local = HybridTimestamp::new(1000, 5).unwrap();
    let msg = HybridTimestamp::new(900, 0).unwrap();
    let physical = 1000; // Equals local.wallclock

    // Expected: new_wallclock = 1000.
    // Logic should fall through to "new_wallclock == self.wallclock" branch.
    // Result logical should be local.logical + 1 = 6.

    let result = local.receive(msg, physical).unwrap();

    assert_eq!(result.wallclock(), 1000);
    assert_eq!(
        result.logical(),
        6,
        "Logical counter should increment, not reset"
    );
    assert!(
        result > local,
        "Result should be strictly greater than local"
    );
}

#[test]
fn test_evaluate_clock_skew_self_heal_backward() {
    let current_wallclock = 1_000_000;
    let frontier_wallclock = current_wallclock + MAX_BACKWARD_DRIFT_US + 1;

    let result = evaluate_clock_skew(
        current_wallclock,
        frontier_wallclock,
        None,
        true, // self_heal = true
    )
    .expect("backward drift should be healed");

    assert_eq!(result.effective_wallclock, frontier_wallclock);
    assert_eq!(result.healed_direction, Some(ClockSkewDirection::Backward));
}

#[test]
fn test_evaluate_clock_skew_self_heal_forward() {
    let current_wallclock = 1_000_000;
    let max_jump = 10_000;
    let frontier_wallclock = current_wallclock - max_jump - 1;
    // drift = current - frontier = max_jump + 1 > max_jump

    let result = evaluate_clock_skew(
        current_wallclock,
        frontier_wallclock,
        Some(max_jump),
        true, // self_heal = true
    )
    .expect("forward drift should be healed");

    assert_eq!(result.effective_wallclock, frontier_wallclock);
    assert_eq!(result.healed_direction, Some(ClockSkewDirection::Forward));
}

#[test]
fn test_send_with_overflow_self_heal_fallback_send_error() {
    // Trigger FallbackSend error:
    // 1. Initial send fails with LogicalCounterOverflow.
    // 2. Fallback (wallclock + 1) fails with InvalidTimestamp (because wallclock + 1 > MAX_VALID_TIMESTAMP).

    // Setup:
    // wallclock = MAX_VALID_TIMESTAMP
    // logical = u32::MAX
    // send(MAX_VALID_TIMESTAMP) -> LogicalCounterOverflow
    // fallback = MAX_VALID_TIMESTAMP + 1 -> send(MAX_VALID_TIMESTAMP + 1) -> InvalidTimestamp

    let ts = HybridTimestamp::new_unchecked(MAX_VALID_TIMESTAMP, u32::MAX);

    let err = send_with_overflow_self_heal(&ts, MAX_VALID_TIMESTAMP, true, |error| error)
        .expect_err("should return FallbackSend error");

    assert!(matches!(
        err,
        SendWithSelfHealError::FallbackSend(TemporalError::InvalidTimestamp { .. })
    ));
}

#[test]
fn test_receive_ignores_msg_logical_when_wallclock_behind() {
    // Scenario: Local clock is ahead of message clock, but message has a huge logical counter.
    // We must ensure that we don't accidentally pick up the message's logical counter.
    //
    // This targets a mutant that replaces `&&` with `||` in the collision check:
    // `if new_wallclock == self.wallclock && new_wallclock == msg.wallclock`
    // vs
    // `if new_wallclock == self.wallclock || new_wallclock == msg.wallclock`

    let local = HybridTimestamp::new(1000, 10).unwrap();
    let msg = HybridTimestamp::new(900, 999).unwrap(); // Wallclock behind, but logical huge
    let physical = 1000;

    // new_wallclock should be 1000 (local).
    // It matches local.wallclock, but NOT msg.wallclock.
    // Should increment local.logical (10 -> 11).
    // Should NOT consider msg.logical (999).

    let result = local.receive(msg, physical).unwrap();

    assert_eq!(result.wallclock(), 1000);
    assert_eq!(
        result.logical(),
        11,
        "Should increment local logical, ignoring msg logical"
    );
}

#[test]
fn test_evaluate_clock_skew_exact_boundaries() {
    // Test exact boundaries for clock skew checks.
    // Targets mutants changing `>` to `>=`.

    let current = 1_000_000;

    // Forward boundary: drift == max_jump
    let max_jump = 100;
    let frontier_forward = current - max_jump; // drift = 100
    let result_forward = evaluate_clock_skew(current, frontier_forward, Some(max_jump), false);
    assert!(
        result_forward.is_ok(),
        "Exact max forward jump should be allowed"
    );

    // Backward boundary: drift == -MAX_BACKWARD_DRIFT_US
    // drift = -MAX_BACKWARD_DRIFT_US
    let frontier_backward = current + MAX_BACKWARD_DRIFT_US;
    let result_backward = evaluate_clock_skew(current, frontier_backward, None, false);
    assert!(
        result_backward.is_ok(),
        "Exact max backward drift should be allowed"
    );
}

#[test]
fn test_evaluate_clock_skew_overflow_protection() {
    // 🛡️ Security Test: Reproduce arithmetic overflow vulnerability.
    // Ensure massive forward jumps (e.g. i64::MAX - i64::MIN) are rejected
    // instead of wrapping around to small negative numbers.
    let current = i64::MAX;
    let frontier = i64::MIN;
    let max_forward = Some(MAX_FORWARD_JUMP_US);

    // This should be rejected as an extreme forward jump.
    let result = evaluate_clock_skew(current, frontier, max_forward, false);

    assert!(
        result.is_err(),
        "Should reject extreme clock jump that wraps around arithmetic limits. Got: {:?} with drift {}",
        result,
        result.as_ref().map(|d| d.drift_us).unwrap_or(0)
    );
}

#[test]
fn test_is_clock_skew_self_heal_enabled_override() {
    // Default might be false based on env
    let default = is_clock_skew_self_heal_enabled();

    // Override to true
    let _guard_true = ClockSkewAutoHealTestGuard::force(true);
    assert!(is_clock_skew_self_heal_enabled());
    drop(_guard_true);

    // Override to false
    let _guard_false = ClockSkewAutoHealTestGuard::force(false);
    assert!(!is_clock_skew_self_heal_enabled());
    drop(_guard_false);

    // Reverted
    assert_eq!(is_clock_skew_self_heal_enabled(), default);
}

#[test]
fn test_clock_skew_direction_as_str() {
    assert_eq!(ClockSkewDirection::Backward.as_str(), "backward");
    assert_eq!(ClockSkewDirection::Forward.as_str(), "forward");
}

#[test]
fn test_hybrid_timestamp_display() {
    let ts = HybridTimestamp::new(123456789, 42).unwrap();
    assert_eq!(ts.to_string(), "123456789.42");
}

#[test]
fn test_hybrid_timestamp_as_secs_millis_exact() {
    let ts = HybridTimestamp::new(5_000_000, 0).unwrap();
    // Exact operators for `as_secs` (/ 1_000_000) and `as_millis` (/ 1_000)
    assert_eq!(ts.as_secs(), 5);
    assert_eq!(ts.as_millis(), 5_000);

    // Prevent * or % mutant survival
    let ts2 = HybridTimestamp::new(1_234_567, 0).unwrap();
    assert_eq!(ts2.as_secs(), 1); // Not 1_234_567 * 1_000_000 or % 1_000_000
    assert_eq!(ts2.as_millis(), 1_234);
}

#[test]
fn test_hybrid_timestamp_receive_exact_wallclock_logic() {
    // Targets the complex `receive` `if/else if` chain specifically `>` and `==` boundaries.
    // `if new_wallclock > self.wallclock && new_wallclock > msg.wallclock` -> reset to 0
    let local1 = HybridTimestamp::new(1000, 10).unwrap();
    let msg1 = HybridTimestamp::new(1000, 20).unwrap();
    let next1 = local1.receive(msg1, 2000).unwrap();
    assert_eq!(next1.wallclock(), 2000);
    assert_eq!(next1.logical(), 0); // physical won

    // `else if new_wallclock == self.wallclock && new_wallclock == msg.wallclock` -> max logical + 1
    let local2 = HybridTimestamp::new(1000, 10).unwrap();
    let msg2 = HybridTimestamp::new(1000, 20).unwrap();
    let next2 = local2.receive(msg2, 1000).unwrap();
    assert_eq!(next2.wallclock(), 1000);
    assert_eq!(next2.logical(), 21); // match both

    // `else if new_wallclock == self.wallclock` -> local + 1
    let local3 = HybridTimestamp::new(2000, 10).unwrap();
    let msg3 = HybridTimestamp::new(1000, 20).unwrap();
    let next3 = local3.receive(msg3, 1000).unwrap();
    assert_eq!(next3.wallclock(), 2000);
    assert_eq!(next3.logical(), 11); // matched local

    // `else` (msg wallclock was chosen) -> msg + 1
    let local4 = HybridTimestamp::new(1000, 10).unwrap();
    let msg4 = HybridTimestamp::new(2000, 20).unwrap();
    let next4 = local4.receive(msg4, 1000).unwrap();
    assert_eq!(next4.wallclock(), 2000);
    assert_eq!(next4.logical(), 21); // matched msg

    // Target specifically the mutant `if new_wallclock == self.wallclock || new_wallclock == msg.wallclock`
    // We need a case where ONE is true, but NOT BOTH.
    // If the mutant is active, `||` will incorrectly drop into the `match both -> max logical + 1` logic.
    // Let local=2000, msg=1000, phy=2000 -> new_wallclock=2000.
    // `new == local (2000==2000) T` AND `new == msg (2000==1000) F`.
    // If `||` mutant: evaluates T, returns max(10, 20) + 1 = 21.
    // Actual `&&` code: evaluates F, moves to `new == local` -> returns local.logical + 1 = 11.
    assert_eq!(next3.logical(), 11);
}

#[test]
fn just_before_is_the_greatest_earlier_instant() {
    let t = HybridTimestamp::new_unchecked(100, 3);
    assert_eq!(t.just_before(), HybridTimestamp::new_unchecked(100, 2));
    let t = HybridTimestamp::new_unchecked(100, 0);
    assert_eq!(
        t.just_before(),
        HybridTimestamp::new_unchecked(99, u32::MAX)
    );
    let origin = HybridTimestamp::new_unchecked(0, 0);
    assert_eq!(origin.just_before(), origin);
    for t in [
        HybridTimestamp::new_unchecked(7, 0),
        HybridTimestamp::new_unchecked(7, 1),
        HybridTimestamp::new_unchecked(7, u32::MAX),
    ] {
        let before = t.just_before();
        assert!(before < t);
        // Nothing sits strictly between them.
        let after_before = if before.logical() == u32::MAX {
            HybridTimestamp::new_unchecked(before.wallclock() + 1, 0)
        } else {
            HybridTimestamp::new_unchecked(before.wallclock(), before.logical() + 1)
        };
        assert_eq!(after_before, t);
    }
}
