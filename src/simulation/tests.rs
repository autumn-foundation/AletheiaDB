use super::*;
use crate::core::temporal::time;
use crate::test_utils::create_test_db;

#[test]
fn new_simulator_seed_accessible() {
    let s = Simulator::new(99);
    assert_eq!(s.seed(), 99);
}

#[test]
fn simulator_auto_injects_clock() {
    let sim = Simulator::new(0);
    // Clock starts at 0 — time::now() must return the simulated value.
    assert_eq!(time::now().wallclock(), 0);
    drop(sim);
}

#[test]
fn advance_time_by_updates_time_now() {
    let mut sim = Simulator::new(0);
    sim.advance_time_by(500_000);
    assert_eq!(time::now().wallclock(), 500_000);
}

#[test]
fn fresh_db_passes_invariants() {
    let s = Simulator::new(0);
    let (_tmp, db) = create_test_db().unwrap();
    let r = s.verify_temporal_invariants(&db);
    assert!(r.passed, "{:?}", r.violations);
}

#[test]
fn invariants_check_real_node_versions() {
    use crate::PropertyMapBuilder;
    use crate::api::WriteOps;

    let s = Simulator::new(1_000_000); // start at 1s
    let (_tmp, db) = create_test_db().unwrap();

    let props = PropertyMapBuilder::new().build();
    let node = db.create_node("Item", props).unwrap();
    db.write(|tx: &mut crate::WriteTransaction| {
        tx.update_node(node, PropertyMapBuilder::new().insert("v", 2_i64).build())
    })
    .unwrap();

    let r = s.verify_temporal_invariants(&db);
    assert_eq!(r.nodes_checked, 1);
    assert!(r.passed, "{:?}", r.violations);
}
