//! End-to-end tests exercising the real write path + `db.belief_revisions`.
use super::*;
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
