use super::*;
use crate::core::temporal::time;

#[test]
fn clock_new_starts_at_given_time() {
    let c = SimulatedClock::new(999);
    assert_eq!(c.now_micros(), 999);
}

#[test]
fn clock_advance_by_accumulates() {
    let mut c = SimulatedClock::new(0);
    c.advance_by(100);
    c.advance_by(50);
    assert_eq!(c.now_micros(), 150);
}

#[test]
fn clock_jump_to_allows_backwards() {
    let mut c = SimulatedClock::new(1000);
    c.jump_to(1);
    assert_eq!(c.now_micros(), 1);
}

#[test]
fn inject_overrides_time_now() {
    let c = SimulatedClock::new(7_777_777);
    let _g = c.inject();
    assert_eq!(time::now().wallclock(), 7_777_777);
}

#[test]
fn guard_drop_restores_real_clock() {
    {
        let c = SimulatedClock::new(1);
        let _g = c.inject();
    }
    // After drop, thread-local must be cleared (no outer injection was active).
    assert!(thread_local_now().is_none());
}

#[test]
fn inject_resets_read_count() {
    let first = SimulatedClock::new(1_000);
    {
        let _g = first.inject();
        let _ = time::now();
        let _ = time::now();
        assert_eq!(simulated_read_count(), 2);
    }

    // A fresh injection must not inherit the previous injection's count.
    let second = SimulatedClock::new(2_000);
    let _g = second.inject();
    assert_eq!(
        simulated_read_count(),
        0,
        "read counter must reset at injection time"
    );
    let _ = time::now();
    assert_eq!(simulated_read_count(), 1);
}

#[test]
fn nested_injections_restore_outer_on_inner_drop() {
    let outer = SimulatedClock::new(1_000);
    let inner = SimulatedClock::new(2_000);

    let _outer_guard = outer.inject();
    assert_eq!(time::now().wallclock(), 1_000);

    {
        let _inner_guard = inner.inject();
        assert_eq!(time::now().wallclock(), 2_000);
    }
    // Inner guard dropped — outer value is restored, not None.
    assert_eq!(time::now().wallclock(), 1_000);
}
