//! End-to-end tests exercising the real write path + `db.belief_revisions`.
use super::*;
use crate::api::transaction::WriteOps;
use crate::core::PropertyMapBuilder;
use crate::core::id::NodeId;

#[test]
fn single_version_is_initial() {
    let db = AletheiaDB::new().unwrap();
    let id = db
        .create_node(
            "Person",
            PropertyMapBuilder::new().insert("name", "Alice").build(),
        )
        .unwrap();
    let log = db
        .belief_revisions(EntityId::Node(id), &RevisionOptions::default())
        .unwrap();
    assert_eq!(log.revisions.len(), 1);
    assert_eq!(log.revisions[0].class, RevisionClass::InitialAssertion);
    assert!(!log.has_more);
}

#[test]
fn unknown_entity_not_found() {
    let db = AletheiaDB::new().unwrap();
    let missing = EntityId::Node(NodeId::new(999_999).unwrap());
    let err = db
        .belief_revisions(missing, &RevisionOptions::default())
        .unwrap_err();
    assert!(
        matches!(err, Error::Storage(_)),
        "unknown entity must be a storage NOT_FOUND, got {err:?}"
    );
}

#[test]
fn unknown_property_key_rejected() {
    let db = AletheiaDB::new().unwrap();
    let id = db
        .create_node(
            "Person",
            PropertyMapBuilder::new().insert("name", "Alice").build(),
        )
        .unwrap();
    let err = db
        .belief_revisions(
            EntityId::Node(id),
            &RevisionOptions::new().with_property_key("nonexistent"),
        )
        .unwrap_err();
    assert!(
        matches!(err, Error::Query(QueryError::InvalidParameter { .. })),
        "unknown property key must be INVALID_ARGUMENT, got {err:?}"
    );
}

#[test]
fn end_to_end_correction_and_world_change() {
    use crate::api::transaction::WriteRequestOptions;
    let db = AletheiaDB::new().unwrap();
    // Capture a single base so the "correction" write reuses the *exact*
    // same valid_from as the create (equal valid_from => correction).
    let base = crate::core::temporal::time::now().wallclock();
    let vt_early = Timestamp::new(base - 10_000_000, 0).unwrap();
    let vt_late = Timestamp::new(base - 1_000_000, 0).unwrap();
    // Initial assertion, valid from an early real-world time.
    let id = db
        .create_node_with_options(
            "Person",
            PropertyMapBuilder::new().insert("city", "Paris").build(),
            WriteRequestOptions::new().with_valid_from(vt_early),
        )
        .unwrap();
    // Correction: same valid_from, fix the recorded value later in tx-time.
    db.update_node_with_options(
        id,
        PropertyMapBuilder::new().insert("city", "Lyon").build(),
        WriteRequestOptions::new().with_valid_from(vt_early),
    )
    .unwrap();
    // World-change: a later valid_from (the fact changed).
    db.update_node_with_options(
        id,
        PropertyMapBuilder::new().insert("city", "Nice").build(),
        WriteRequestOptions::new().with_valid_from(vt_late),
    )
    .unwrap();

    let log = db
        .belief_revisions(EntityId::Node(id), &RevisionOptions::default())
        .unwrap();
    assert_eq!(log.revisions.len(), 3);
    assert_eq!(log.revisions[0].class, RevisionClass::InitialAssertion);
    assert_eq!(log.revisions[1].class, RevisionClass::Correction);
    assert_eq!(log.revisions[2].class, RevisionClass::WorldChange);
}

#[test]
fn end_to_end_retraction() {
    let db = AletheiaDB::new().unwrap();
    let id = db
        .create_node(
            "Person",
            PropertyMapBuilder::new().insert("name", "Bob").build(),
        )
        .unwrap();
    // Retract (close valid time) — Bob has no edges.
    db.retract_node(id, crate::core::temporal::time::now())
        .unwrap();
    let log = db
        .belief_revisions(EntityId::Node(id), &RevisionOptions::default())
        .unwrap();
    assert!(log.revisions.len() >= 2);
    assert_eq!(
        log.revisions.last().unwrap().class,
        RevisionClass::Retraction
    );
}

#[test]
fn reretraction_no_extra_revision() {
    let db = AletheiaDB::new().unwrap();
    let id = db
        .create_node(
            "Person",
            PropertyMapBuilder::new().insert("name", "Cara").build(),
        )
        .unwrap();
    let t = crate::core::temporal::time::now();
    db.retract_node(id, t).unwrap();
    let after_first = db
        .belief_revisions(EntityId::Node(id), &RevisionOptions::default())
        .unwrap()
        .revisions
        .len();
    // Idempotent re-retraction: no new version appended.
    db.retract_node(id, t).unwrap();
    let after_second = db
        .belief_revisions(EntityId::Node(id), &RevisionOptions::default())
        .unwrap()
        .revisions
        .len();
    assert_eq!(after_first, after_second, "re-retraction adds no revision");
}

#[test]
fn edge_belief_revisions() {
    let db = AletheiaDB::new().unwrap();
    let a = db
        .create_node("Person", PropertyMapBuilder::new().insert("n", "a").build())
        .unwrap();
    let b = db
        .create_node("Person", PropertyMapBuilder::new().insert("n", "b").build())
        .unwrap();
    let e = db
        .create_edge(
            a,
            b,
            "KNOWS",
            PropertyMapBuilder::new().insert("since", 2020).build(),
        )
        .unwrap();
    db.update_edge_with_valid_time(
        e,
        PropertyMapBuilder::new().insert("since", 2021).build(),
        None,
    )
    .unwrap();
    let log = db
        .belief_revisions(EntityId::Edge(e), &RevisionOptions::default())
        .unwrap();
    assert!(log.revisions.len() >= 2);
    assert_eq!(log.revisions[0].class, RevisionClass::InitialAssertion);
}

fn city(name: &str) -> PropertyMap {
    PropertyMapBuilder::new().insert("city", name).build()
}

/// `count` instants a second apart, all in the past.
fn past_seconds(count: i64) -> Vec<Timestamp> {
    let base = time::now().wallclock() - 1_000_000_000;
    (0..count)
        .map(|i| Timestamp::new(base + i * 1_000_000, 0).unwrap())
        .collect()
}

fn audit(db: &AletheiaDB, entity: EntityId) -> Vec<Revision> {
    db.belief_revisions(entity, &RevisionOptions::default())
        .unwrap()
        .revisions
}

fn classes(revisions: &[Revision]) -> Vec<RevisionClass> {
    revisions.iter().map(|r| r.class).collect()
}

fn change(prior: Option<&str>, new: Option<&str>) -> Vec<PropertyChange> {
    vec![PropertyChange {
        key: "city".to_string(),
        prior: prior.map(PropertyValue::from),
        new: new.map(PropertyValue::from),
    }]
}

#[test]
fn backdated_correction_before_a_later_value_is_a_correction() {
    use RevisionClass::*;
    let db = AletheiaDB::new().unwrap();
    let t = past_seconds(6);
    let id = db
        .create_node_with_valid_time("Place", city("a"), Some(t[0]))
        .unwrap();
    db.update_node_with_valid_time(id, city("c"), Some(t[5]))
        .unwrap();
    db.update_node_with_valid_time(id, city("b"), Some(t[0]))
        .unwrap();
    db.update_node_with_valid_time(id, city("b2"), Some(t[2]))
        .unwrap();

    let log = audit(&db, EntityId::Node(id));
    assert_eq!(
        classes(&log),
        [InitialAssertion, WorldChange, Correction, Correction]
    );
    assert_eq!(log[2].valid_to, Some(t[5]));
    assert_eq!(log[2].changes, change(Some("c"), Some("b")));

    // As of the correction itself, the answer is the same.
    let scoped = RevisionOptions::new().with_as_of_transaction_time(log[2].transaction_time);
    let then = db.belief_revisions(EntityId::Node(id), &scoped).unwrap();
    assert_eq!(
        classes(&then.revisions),
        [InitialAssertion, WorldChange, Correction]
    );
}

#[test]
fn backdated_edge_correction_is_a_correction() {
    use RevisionClass::*;
    let db = AletheiaDB::new().unwrap();
    let t = past_seconds(6);
    let a = db
        .create_node_with_valid_time("Place", city("a"), Some(t[0]))
        .unwrap();
    let b = db
        .create_node_with_valid_time("Place", city("b"), Some(t[0]))
        .unwrap();
    let e = db
        .create_edge_with_valid_time(a, b, "ROAD", city("x"), Some(t[0]))
        .unwrap();
    db.update_edge_with_valid_time(e, city("z"), Some(t[5]))
        .unwrap();
    db.update_edge_with_valid_time(e, city("y"), Some(t[0]))
        .unwrap();
    assert_eq!(
        classes(&audit(&db, EntityId::Edge(e))),
        [InitialAssertion, WorldChange, Correction]
    );
}

#[test]
fn writes_after_a_backdated_correction_compare_with_the_current_value() {
    use RevisionClass::*;
    let db = AletheiaDB::new().unwrap();
    let t = past_seconds(8);
    let nodes: Vec<_> = (0..3)
        .map(|_| {
            let id = db
                .create_node_with_valid_time("Place", city("a"), Some(t[0]))
                .unwrap();
            db.update_node_with_valid_time(id, city("c"), Some(t[5]))
                .unwrap();
            db.update_node_with_valid_time(id, city("b"), Some(t[0]))
                .unwrap();
            id
        })
        .collect();
    db.update_node_with_valid_time(nodes[0], city("d"), Some(t[6]))
        .unwrap();
    db.retract_node(nodes[1], t[7]).unwrap();
    db.write(|tx| tx.delete_node(nodes[2])).unwrap();

    for (id, last, new) in [
        (nodes[0], WorldChange, Some("d")),
        (nodes[1], Retraction, None),
        (nodes[2], Retraction, None),
    ] {
        let log = audit(&db, EntityId::Node(id));
        assert_eq!(
            classes(&log),
            [InitialAssertion, WorldChange, Correction, last]
        );
        assert_eq!(log[3].changes, change(Some("c"), new));
    }
}
