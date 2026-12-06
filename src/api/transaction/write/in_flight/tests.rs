use super::*;

#[test]
fn empty_tracker_has_no_min() {
    let t = InFlightLsns::new();
    assert_eq!(t.min(), None);
}

#[test]
fn register_exposes_min_and_guard_deregisters() {
    let t = Arc::new(InFlightLsns::new());
    {
        let _g1 = t.register(10);
        let _g2 = t.register(5);
        let _g3 = t.register(7);
        assert_eq!(t.min(), Some(5));
        drop(_g2);
        assert_eq!(t.min(), Some(7));
    }
    assert_eq!(t.min(), None);
}

#[test]
fn min_falls_back_to_none_after_all_dropped() {
    let t = Arc::new(InFlightLsns::new());
    let g = t.register(42);
    assert_eq!(t.min(), Some(42));
    drop(g);
    assert_eq!(t.min(), None);
}
