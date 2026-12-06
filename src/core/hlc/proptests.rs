use super::*;
use proptest::prelude::*;

/// Strategy for generating valid wallclock values (within MAX_VALID_TIMESTAMP).
fn valid_wallclock() -> impl Strategy<Value = i64> {
    0..=MAX_VALID_TIMESTAMP
}

/// Strategy for generating valid HybridTimestamp instances.
fn valid_timestamp() -> impl Strategy<Value = HybridTimestamp> {
    (valid_wallclock(), any::<u32>()).prop_map(|(w, l)| HybridTimestamp::new(w, l).unwrap())
}

proptest! {
    /// Property: Timestamp ordering is lexicographic (wallclock, then logical).
    #[test]
    fn prop_ordering_lexicographic(
        w1 in valid_wallclock(), l1 in any::<u32>(),
        w2 in valid_wallclock(), l2 in any::<u32>()
    ) {
        let t1 = HybridTimestamp::new(w1, l1).unwrap();
        let t2 = HybridTimestamp::new(w2, l2).unwrap();
        prop_assert_eq!(t1.cmp(&t2), (w1, l1).cmp(&(w2, l2)));
    }

    /// Property: send() always produces a strictly greater timestamp.
    #[test]
    fn prop_send_monotonicity(
        current in valid_timestamp(),
        new_wallclock in valid_wallclock()
    ) {
        // send() might fail if logical overflows, but for random inputs probability is low.
        // However, we should handle the Result explicitly.
        match current.send(new_wallclock) {
            Ok(next) => {
                prop_assert!(next > current);
                prop_assert!(next.wallclock() >= new_wallclock);
                prop_assert!(next.wallclock() >= current.wallclock());
            }
            Err(e) => {
                // Only overflow errors are expected for valid inputs
                prop_assert!(
                    matches!(e, TemporalError::LogicalCounterOverflow { .. }),
                    "Unexpected error: {:?}",
                    e
                );
            }
        }
    }

    /// Property: receive() result is >= local, >= msg, and >= physical (wallclock).
    #[test]
    fn prop_receive_causality(
        local in valid_timestamp(),
        msg in valid_timestamp(),
        physical in valid_wallclock()
    ) {
        match local.receive(msg, physical) {
            Ok(next) => {
                prop_assert!(next > local, "next > local");
                prop_assert!(next > msg, "next > msg");
                prop_assert!(next.wallclock() >= local.wallclock());
                prop_assert!(next.wallclock() >= msg.wallclock());
                prop_assert!(next.wallclock() >= physical);
            }
            Err(e) => {
                // Only overflow errors are expected for valid inputs
                prop_assert!(
                    matches!(e, TemporalError::LogicalCounterOverflow { .. }),
                    "Unexpected error: {:?}",
                    e
                );
            }
        }
    }

    /// Property: Serialization roundtrip preserves equality.
    #[test]
    fn prop_serialization_roundtrip(ts in valid_timestamp()) {
        let bytes = ts.serialize();
        let (deserialized, consumed) = HybridTimestamp::deserialize(&bytes).unwrap();
        prop_assert_eq!(ts, deserialized);
        prop_assert_eq!(consumed, 12);
    }

    /// Property: send() rejects invalid wallclocks.
    #[test]
    fn prop_send_rejects_invalid(
        ts in valid_timestamp(),
        invalid_wc in (MAX_VALID_TIMESTAMP + 1)..i64::MAX
    ) {
        let result = ts.send(invalid_wc);
        let is_invalid = matches!(result, Err(TemporalError::InvalidTimestamp { .. }));
        prop_assert!(is_invalid);
    }

    /// Property: receive() rejects invalid physical clocks.
    #[test]
    fn prop_receive_rejects_invalid_physical(
        local in valid_timestamp(),
        msg in valid_timestamp(),
        invalid_phy in (MAX_VALID_TIMESTAMP + 1)..i64::MAX
    ) {
        let result = local.receive(msg, invalid_phy);
        let is_invalid = matches!(result, Err(TemporalError::InvalidTimestamp { .. }));
        prop_assert!(is_invalid);
    }

    /// Property: receive() preserves causality even when wallclocks collide.
    /// This specifically targets the "logical counter increment" logic when
    /// local.wallclock == msg.wallclock == physical_clock.
    #[test]
    fn prop_receive_causality_collision(
        wallclock in valid_wallclock(),
        local_logical in any::<u32>(),
        msg_logical in any::<u32>(),
    ) {
        let local = HybridTimestamp::new(wallclock, local_logical).unwrap();
        let msg = HybridTimestamp::new(wallclock, msg_logical).unwrap();

        // Force physical clock to match, triggering the collision path
        match local.receive(msg, wallclock) {
            Ok(next) => {
                prop_assert!(next > local, "next > local (collision)");
                prop_assert!(next > msg, "next > msg (collision)");
                prop_assert_eq!(next.wallclock(), wallclock);

                // Specifically verify the logical counter logic: max(l1, l2) + 1
                let expected_logical = local_logical.max(msg_logical).checked_add(1);
                if let Some(expected) = expected_logical {
                    prop_assert_eq!(next.logical(), expected);
                } else {
                    prop_assert!(false, "Expected overflow error, but got Ok");
                }
            }
            Err(e) => {
                // Only overflow errors are expected
                prop_assert!(
                    matches!(e, TemporalError::LogicalCounterOverflow { .. }),
                    "Unexpected error: {:?}",
                    e
                );
            }
        }
    }
}
