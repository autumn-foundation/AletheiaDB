use super::*;

#[test]
fn app_state_clone_shares_db() {
    let db = Arc::new(AletheiaDB::new().unwrap());
    let state = AppState::new(db.clone());
    let state2 = state.clone();
    assert!(Arc::ptr_eq(&state.db_arc(), &state2.db_arc()));
}

#[test]
fn app_state_clone_shares_in_flight_counter() {
    // Every per-request clone must see the same process-wide worker count,
    // otherwise the DoS cap could be bypassed by cloning (Issue #3368).
    let db = Arc::new(AletheiaDB::new().unwrap());
    let state = AppState::new(db);
    let counter = state.in_flight_counter();
    let clone = state.clone();
    let _guard = counter.try_acquire(0).expect("unbounded acquire");
    assert_eq!(
        clone.in_flight_counter().live(),
        1,
        "a slot reserved via one clone is visible through another"
    );
}

#[test]
fn in_flight_cap_rejects_at_limit_and_releases_on_drop() {
    let counter = InFlightCounter::new();
    let g1 = counter.try_acquire(1).expect("first slot");
    assert_eq!(counter.live(), 1);
    // At the cap: no further slot.
    assert!(counter.try_acquire(1).is_none(), "cap reached → rejected");
    drop(g1);
    assert_eq!(counter.live(), 0, "slot released on guard drop");
    assert!(
        counter.try_acquire(1).is_some(),
        "a slot is available again after release"
    );
}

#[test]
fn in_flight_cap_zero_is_unbounded() {
    let counter = InFlightCounter::new();
    let mut guards = Vec::new();
    for _ in 0..1000 {
        guards.push(counter.try_acquire(0).expect("cap 0 always grants"));
    }
    assert_eq!(counter.live(), 1000);
}

#[test]
fn from_arc_db_works() {
    let db = Arc::new(AletheiaDB::new().unwrap());
    let state: AppState = db.clone().into();
    assert!(Arc::ptr_eq(&db, &state.db_arc()));
}
