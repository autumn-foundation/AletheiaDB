use super::*;
use crate::api::transaction::WriteOps;
use crate::core::property::PropertyMapBuilder;
use crate::core::temporal::time;

#[test]
fn test_temporal_diff_lifecycle() {
    let db = AletheiaDB::new().unwrap();

    let t0 = time::now();
    // Ensure t1 > t0
    std::thread::sleep(std::time::Duration::from_millis(10));

    // T1: Create Node
    let props1 = PropertyMapBuilder::new()
        .insert("name", "Nova")
        .insert("level", 1)
        .build();
    let node_id = db.create_node("Agent", props1).unwrap();

    std::thread::sleep(std::time::Duration::from_millis(10));
    let t1 = time::now();

    std::thread::sleep(std::time::Duration::from_millis(10));

    // T2: Update Node
    let props2 = PropertyMapBuilder::new()
        .insert("level", 2)
        .insert("status", "Active")
        .build();
    // Update usually merges/replaces properties.
    db.write(|tx| tx.update_node(node_id, props2)).unwrap();

    std::thread::sleep(std::time::Duration::from_millis(10));
    let t2 = time::now();

    std::thread::sleep(std::time::Duration::from_millis(10));

    // T3: Delete Node
    db.write(|tx| tx.delete_node(node_id)).unwrap();

    std::thread::sleep(std::time::Duration::from_millis(10));
    let t3 = time::now();

    let diff_engine = TemporalDiff::new(&db);

    // Diff T0 -> T1 (Added)
    let report_0_1 = diff_engine.compute_diff(t0, t1, None).unwrap();
    assert_eq!(report_0_1.changes.len(), 1, "Should report 1 addition");
    if let EntityChange::Node { id, change } = &report_0_1.changes[0] {
        assert_eq!(*id, node_id);
        assert!(matches!(change, ChangeType::Added));
    } else {
        panic!("Expected Node change");
    }

    // Diff T1 -> T2 (Modified)
    let report_1_2 = diff_engine.compute_diff(t1, t2, None).unwrap();
    assert_eq!(report_1_2.changes.len(), 1, "Should report 1 modification");
    if let EntityChange::Node { id, change } = &report_1_2.changes[0] {
        assert_eq!(*id, node_id);
        match change {
            ChangeType::Modified { diff } => {
                // "level" changed 1 -> 2.
                assert!(diff.changed.contains_key("level"));
                // "status" added.
                assert!(diff.added.contains(&"status".to_string()));
                // "name" unchanged, should NOT be in diff.
                assert!(
                    !diff.changed.contains_key("name"),
                    "Unchanged property 'name' should not be in diff"
                );
                assert!(
                    !diff.removed.contains(&"name".to_string()),
                    "Unchanged property 'name' should not be removed"
                );

                // Explicitly verify is_empty logic by asserting this diff is NOT empty
                assert!(!diff.is_empty(), "PropertyDiff should not be empty");
            }
            _ => panic!("Expected Modified, got {:?}", change),
        }
    } else {
        panic!("Expected Node change");
    }

    // Diff T2 -> T3 (Removed)
    let report_2_3 = diff_engine.compute_diff(t2, t3, None).unwrap();
    assert_eq!(report_2_3.changes.len(), 1, "Should report 1 removal");
    if let EntityChange::Node { id, change } = &report_2_3.changes[0] {
        assert_eq!(*id, node_id);
        assert!(matches!(change, ChangeType::Removed));
    } else {
        panic!("Expected Node change");
    }

    // No-Op Diff: T1 -> T1
    let report_same = diff_engine.compute_diff(t1, t1, None).unwrap();
    assert_eq!(
        report_same.changes.len(),
        0,
        "No changes expected for same timestamp"
    );
}

#[test]
fn test_temporal_diff_limit() {
    let db = AletheiaDB::new().unwrap();

    // Create 10 nodes
    for i in 0..10 {
        let props = PropertyMapBuilder::new().insert("idx", i as i64).build();
        db.create_node("Node", props).unwrap();
    }

    let t1 = time::now();
    let t0 = Timestamp::from(0); // Before creation

    let diff_engine = TemporalDiff::new(&db);

    // Limit = 5
    let report = diff_engine.compute_diff(t0, t1, Some(5)).unwrap();
    assert_eq!(
        report.changes.len(),
        5,
        "Should only report 5 changes due to limit"
    );

    // Limit = None (All)
    let report_all = diff_engine.compute_diff(t0, t1, None).unwrap();
    assert_eq!(
        report_all.changes.len(),
        10,
        "Should report all 10 changes without limit"
    );
}

#[test]
fn test_property_diff_is_empty() {
    let diff = PropertyDiff::default();
    assert!(diff.is_empty(), "Default diff should be empty");

    let diff_added = PropertyDiff {
        added: vec!["key".to_string()],
        ..Default::default()
    };
    assert!(
        !diff_added.is_empty(),
        "Diff with added should not be empty"
    );

    let diff_removed = PropertyDiff {
        removed: vec!["key".to_string()],
        ..Default::default()
    };
    assert!(
        !diff_removed.is_empty(),
        "Diff with removed should not be empty"
    );

    let mut changed = HashMap::new();
    changed.insert("key".to_string(), ("old".to_string(), "new".to_string()));
    let diff_changed = PropertyDiff {
        changed,
        ..Default::default()
    };
    assert!(
        !diff_changed.is_empty(),
        "Diff with changed should not be empty"
    );
}
