use super::*;
use crate::api::transaction::WriteOps;
use crate::core::property::PropertyMapBuilder;
use crate::core::temporal::time;

#[test]
fn test_sherlock_detects_sequence() {
    let db = AletheiaDB::new().unwrap();
    let t0 = time::from_millis(1_000);
    let t1 = time::from_millis(1_050);
    let t2 = time::from_millis(1_100);

    // 1. Create Node (Status: Pending)
    let props = PropertyMapBuilder::new()
        .insert("status", "Pending")
        .build();
    let node_id = db
        .write(|tx| tx.create_node_with_valid_time("Order", props, Some(t0)))
        .unwrap();

    // 2. Update to "Shipped" at explicit valid time.
    db.write(|tx| {
        let p = PropertyMapBuilder::new()
            .insert("status", "Shipped")
            .build();
        tx.update_node_with_valid_time(node_id, p, Some(t1))
    })
    .unwrap();

    // 3. Update to "Delivered" at explicit valid time.
    db.write(|tx| {
        let p = PropertyMapBuilder::new()
            .insert("status", "Delivered")
            .build();
        tx.update_node_with_valid_time(node_id, p, Some(t2))
    })
    .unwrap();

    let sherlock = Sherlock::new(&db);

    // Mystery: Pending -> Delivered (skipping Shipped is allowed if order preserved? No, we just look for A then B)
    // Let's look for Pending -> Shipped -> Delivered
    let mystery = Mystery::new(Duration::from_secs(1))
        .add_clue(Clue::PropertyState {
            key: "status".to_string(),
            value: Some(PropertyValue::from("Pending")),
        })
        .add_clue(Clue::PropertyState {
            key: "status".to_string(),
            value: Some(PropertyValue::from("Shipped")),
        })
        .add_clue(Clue::PropertyState {
            key: "status".to_string(),
            value: Some(PropertyValue::from("Delivered")),
        });

    let results = sherlock.investigate(node_id, &mystery).unwrap();

    assert_eq!(results.len(), 1);
    assert_eq!(results[0].node_id, node_id);
    assert_eq!(results[0].event_times, vec![t0, t1, t2]);
}

#[test]
fn test_sherlock_time_window_constraint() {
    let db = AletheiaDB::new().unwrap();
    let t0 = time::from_millis(10_000);
    let t1 = time::from_millis(10_100); // 100ms after t0

    // 1. Create Node (State A)
    let props = PropertyMapBuilder::new().insert("state", "A").build();
    let node_id = db
        .write(|tx| tx.create_node_with_valid_time("Machine", props, Some(t0)))
        .unwrap();

    // 3. Update to State B
    db.write(|tx| {
        let p = PropertyMapBuilder::new().insert("state", "B").build();
        tx.update_node_with_valid_time(node_id, p, Some(t1))
    })
    .unwrap();

    let sherlock = Sherlock::new(&db);

    // Mystery: A -> B within 10ms (Should Fail)
    let impossible_mystery = Mystery::new(Duration::from_millis(10))
        .add_clue(Clue::PropertyState {
            key: "state".to_string(),
            value: Some(PropertyValue::from("A")),
        })
        .add_clue(Clue::PropertyState {
            key: "state".to_string(),
            value: Some(PropertyValue::from("B")),
        });

    let results = sherlock.investigate(node_id, &impossible_mystery).unwrap();
    assert!(
        results.is_empty(),
        "Should not match due to time constraint"
    );

    // Mystery: A -> B within 500ms (Should Pass)
    let possible_mystery = Mystery::new(Duration::from_millis(500))
        .add_clue(Clue::PropertyState {
            key: "state".to_string(),
            value: Some(PropertyValue::from("A")),
        })
        .add_clue(Clue::PropertyState {
            key: "state".to_string(),
            value: Some(PropertyValue::from("B")),
        });

    let results_pass = sherlock.investigate(node_id, &possible_mystery).unwrap();
    assert_eq!(results_pass.len(), 1, "Should match within 500ms");
    assert_eq!(results_pass[0].node_id, node_id);
    assert_eq!(results_pass[0].event_times, vec![t0, t1]);
}
