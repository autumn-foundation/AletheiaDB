use crate::core::temporal::{Timestamp, time};
use crate::db::AletheiaDB;
use crate::{PropertyMap, PropertyMapBuilder};

fn vector(y: f32) -> PropertyMap {
    PropertyMapBuilder::new()
        .insert_vector("embedding", &[1.0, y])
        .build()
}

/// The vectors of one node after each change, in commit order.
fn timeline(db: &AletheiaDB) -> Vec<Option<Vec<f32>>> {
    let mut changes = db
        .historical
        .read()
        .node_vector_changes("embedding")
        .changes;
    changes.sort_by_key(|c| c.at);
    changes
        .into_iter()
        .map(|c| c.vector.map(|v| v.to_vec()))
        .collect()
}

#[test]
fn update_and_delete_give_changes() {
    let db = AletheiaDB::new().unwrap();
    let id = db.create_node("Doc", vector(0.0)).unwrap();
    db.update_node_with_valid_time(id, vector(1.0), None)
        .unwrap();
    // Same vector again: no change.
    db.update_node_with_valid_time(id, vector(1.0), None)
        .unwrap();
    db.delete_node_with_valid_time(id, None).unwrap();
    assert_eq!(
        timeline(&db),
        vec![Some(vec![1.0, 0.0]), Some(vec![1.0, 1.0]), None]
    );
}

#[test]
fn retract_gives_no_vector() {
    let db = AletheiaDB::new().unwrap();
    let id = db.create_node("Doc", vector(0.0)).unwrap();
    db.retract_node(id, time::now()).unwrap();
    assert_eq!(timeline(&db), vec![Some(vec![1.0, 0.0]), None]);
}

#[test]
fn backdated_update_before_head_keeps_current_vector() {
    // A backfill update (valid_from before the head) re-asserts the head,
    // so current storage keeps the head vector. The timeline must agree.
    let db = AletheiaDB::new().unwrap();
    let now = time::now().wallclock();
    let t0 = Timestamp::from(now - 3_000_000);
    let t1 = Timestamp::from(now - 2_000_000);
    let t2 = Timestamp::from(now - 1_000_000);
    let id = db
        .create_node_with_valid_time("Doc", vector(0.0), Some(t0))
        .unwrap();
    db.update_node_with_valid_time(id, vector(1.0), Some(t2))
        .unwrap();
    db.update_node_with_valid_time(id, vector(2.0), Some(t1))
        .unwrap();
    let current = db.get_node(id).unwrap();
    let live = current
        .properties
        .get("embedding")
        .and_then(|v| v.as_vector());
    assert_eq!(live, Some(&[1.0f32, 1.0][..]), "head is kept");
    let last = timeline(&db).pop().flatten();
    assert_eq!(last.as_deref(), live);
}

#[test]
fn removed_property_gives_no_vector() {
    let db = AletheiaDB::new().unwrap();
    let id = db.create_node("Doc", vector(0.0)).unwrap();
    db.remove_node_property(id, "embedding").unwrap();
    assert_eq!(timeline(&db), vec![Some(vec![1.0, 0.0]), None]);
}

#[test]
fn nodes_without_the_property_give_no_changes() {
    let db = AletheiaDB::new().unwrap();
    db.create_node("Pad", PropertyMapBuilder::new().insert("x", 1i64).build())
        .unwrap();
    assert!(timeline(&db).is_empty());
}

#[test]
fn a_flush_does_not_change_the_timeline() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = crate::config::durable_config_for_data_dir(dir.path());
    config.historical.enable_cold_storage_in(dir.path());
    config.historical.auto_flush = false;
    let db = AletheiaDB::with_unified_config(config).unwrap();
    let id = db.create_node("Doc", vector(0.0)).unwrap();
    for y in [1.0, 2.0, 2.0, 3.0] {
        db.update_node_with_valid_time(id, vector(y), None).unwrap();
    }
    let gone = db.create_node("Doc", vector(9.0)).unwrap();
    db.delete_node_with_valid_time(gone, None).unwrap();

    let before = timeline(&db);
    assert_eq!(before.len(), 6);
    assert!(db.flush_history().unwrap().versions_moved() >= 5);
    assert_eq!(timeline(&db), before);
    let unreadable = db
        .historical
        .read()
        .node_vector_changes("embedding")
        .unreadable;
    assert_eq!(unreadable, 0);
}
