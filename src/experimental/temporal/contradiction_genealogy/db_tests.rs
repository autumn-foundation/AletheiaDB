//! End-to-end tests exercising the real write path + the convenience API.
use super::*;
use crate::api::transaction::WriteRequestOptions;
use crate::core::PropertyMapBuilder;
use crate::core::id::NodeId;
use crate::core::temporal::time;

fn backdated(base_offset_secs: i64) -> Timestamp {
    let base = time::now().wallclock();
    Timestamp::new(base - base_offset_secs * 1_000_000, 0).unwrap()
}

#[test]
fn end_to_end_contemporaneous_disagreement() {
    let db = AletheiaDB::new().unwrap();
    let vt_early = backdated(1000);
    let vt_late = backdated(500);
    let id = db
        .create_node_with_options(
            "Company",
            PropertyMapBuilder::new().insert("ceo", "Alice").build(),
            WriteRequestOptions::new().with_valid_from(vt_early),
        )
        .unwrap();
    // Forward, unretracted change => both remain asserted over the overlap.
    db.update_node_with_options(
        id,
        PropertyMapBuilder::new().insert("ceo", "Bob").build(),
        WriteRequestOptions::new().with_valid_from(vt_late),
    )
    .unwrap();

    let g = db
        .contradiction_genealogy(
            ContradictionTarget::EntityProperty {
                entity: EntityId::Node(id),
                property: "ceo".to_string(),
            },
            &GenealogyOptions::default(),
        )
        .unwrap();
    assert!(g.has_contradiction());
    assert_eq!(g.pairs[0].kind, DivergenceKind::ContemporaneousDisagreement);
}

#[test]
fn unknown_entity_not_found() {
    let db = AletheiaDB::new().unwrap();
    let err = db
        .contradiction_genealogy(
            ContradictionTarget::EntityProperty {
                entity: EntityId::Node(NodeId::new(999_999).unwrap()),
                property: "ceo".to_string(),
            },
            &GenealogyOptions::default(),
        )
        .unwrap_err();
    assert!(matches!(err, Error::Storage(_)), "got {err:?}");
}

#[test]
fn unknown_property_invalid_argument() {
    let db = AletheiaDB::new().unwrap();
    let id = db
        .create_node(
            "Company",
            PropertyMapBuilder::new().insert("ceo", "Alice").build(),
        )
        .unwrap();
    let err = db
        .contradiction_genealogy(
            ContradictionTarget::EntityProperty {
                entity: EntityId::Node(id),
                property: "never".to_string(),
            },
            &GenealogyOptions::default(),
        )
        .unwrap_err();
    assert!(
        matches!(err, Error::Query(QueryError::InvalidParameter { .. })),
        "got {err:?}"
    );
}

#[test]
fn empty_claims_invalid_argument() {
    let db = AletheiaDB::new().unwrap();
    let err = db
        .contradiction_genealogy(
            ContradictionTarget::Claims(vec![]),
            &GenealogyOptions::default(),
        )
        .unwrap_err();
    assert!(
        matches!(err, Error::Query(QueryError::InvalidParameter { .. })),
        "got {err:?}"
    );
}

#[test]
fn edge_property_contradiction_parity() {
    let db = AletheiaDB::new().unwrap();
    let a = db
        .create_node("P", PropertyMapBuilder::new().insert("n", "a").build())
        .unwrap();
    let b = db
        .create_node("P", PropertyMapBuilder::new().insert("n", "b").build())
        .unwrap();
    let vt_early = backdated(1000);
    let e = db
        .create_edge_with_options(
            a,
            b,
            "ROLE",
            PropertyMapBuilder::new().insert("title", "CEO").build(),
            WriteRequestOptions::new().with_valid_from(vt_early),
        )
        .unwrap();
    db.update_edge_with_options(
        e,
        PropertyMapBuilder::new().insert("title", "Chair").build(),
        WriteRequestOptions::new().with_valid_from(vt_early),
    )
    .unwrap();
    let g = db
        .contradiction_genealogy(
            ContradictionTarget::EntityProperty {
                entity: EntityId::Edge(e),
                property: "title".to_string(),
            },
            &GenealogyOptions::default(),
        )
        .unwrap();
    assert!(
        g.has_contradiction(),
        "edge-property contradictions detected"
    );
}

#[test]
fn find_contradictions_recall_precision() {
    let db = AletheiaDB::new().unwrap();
    let vt_early = backdated(1000);
    // 8 nodes; seed exactly 2 with contradictions.
    let mut seeded = Vec::new();
    for i in 0..8 {
        let id = db
            .create_node_with_options(
                "Company",
                PropertyMapBuilder::new()
                    .insert("ceo", format!("Person{i}"))
                    .build(),
                WriteRequestOptions::new().with_valid_from(vt_early),
            )
            .unwrap();
        if i == 2 || i == 5 {
            // Unretracted overlapping change => contradiction.
            db.update_node_with_options(
                id,
                PropertyMapBuilder::new()
                    .insert("ceo", format!("Other{i}"))
                    .build(),
                WriteRequestOptions::new().with_valid_from(vt_early),
            )
            .unwrap();
            seeded.push(EntityId::Node(id));
        }
    }
    let scan = db
        .find_contradictions(&ContradictionScope::new().with_label("Company"))
        .unwrap();
    assert_eq!(
        scan.contradictions.len(),
        2,
        "exactly the 2 seeded conflicts"
    );
    let found: std::collections::HashSet<EntityId> =
        scan.contradictions.iter().map(|c| c.entity).collect();
    for s in seeded {
        assert!(found.contains(&s), "seeded contradiction {s} must be found");
    }
}

#[test]
fn find_contradictions_pagination() {
    let db = AletheiaDB::new().unwrap();
    let vt_early = backdated(1000);
    for i in 0..5 {
        let id = db
            .create_node_with_options(
                "Company",
                PropertyMapBuilder::new()
                    .insert("ceo", format!("P{i}"))
                    .build(),
                WriteRequestOptions::new().with_valid_from(vt_early),
            )
            .unwrap();
        db.update_node_with_options(
            id,
            PropertyMapBuilder::new()
                .insert("ceo", format!("Q{i}"))
                .build(),
            WriteRequestOptions::new().with_valid_from(vt_early),
        )
        .unwrap();
    }
    let page1 = db
        .find_contradictions(
            &ContradictionScope::new()
                .with_label("Company")
                .with_page(2, 0),
        )
        .unwrap();
    assert_eq!(page1.contradictions.len(), 2);
    assert!(page1.has_more);
    assert_eq!(page1.next_offset, Some(2));
    let page3 = db
        .find_contradictions(
            &ContradictionScope::new()
                .with_label("Company")
                .with_page(2, 4),
        )
        .unwrap();
    assert_eq!(page3.contradictions.len(), 1, "5 total => last page has 1");
    assert!(!page3.has_more);
}

#[test]
fn claims_target_spanning_two_entities() {
    let db = AletheiaDB::new().unwrap();
    let a = db
        .create_node(
            "Company",
            PropertyMapBuilder::new().insert("ceo", "Alice").build(),
        )
        .unwrap();
    let b = db
        .create_node(
            "Company",
            PropertyMapBuilder::new().insert("ceo", "Bob").build(),
        )
        .unwrap();
    let va = db.get_node_history(a).unwrap().versions[0].version_id;
    let vb = db.get_node_history(b).unwrap().versions[0].version_id;
    let g = db
        .contradiction_genealogy(
            ContradictionTarget::Claims(vec![
                ClaimRef {
                    entity: EntityId::Node(a),
                    version: va,
                },
                ClaimRef {
                    entity: EntityId::Node(b),
                    version: vb,
                },
            ]),
            &GenealogyOptions::default(),
        )
        .unwrap();
    assert!(
        g.has_contradiction(),
        "two entities' competing ceo claims conflict"
    );
    assert_eq!(g.entity, None, "multi-entity target has no single entity");
    assert_eq!(g.property.as_deref(), Some("ceo"));
}

#[test]
fn backdated_correction_is_the_origin_of_its_claim() {
    let (first, second) = (backdated(100), backdated(50));
    let db = AletheiaDB::new().unwrap();
    let city = |name: &str| PropertyMapBuilder::new().insert("city", name).build();
    let id = db
        .create_node_with_valid_time("Place", city("a"), Some(first))
        .unwrap();
    db.update_node_with_valid_time(id, city("c"), Some(second))
        .unwrap();
    db.update_node_with_valid_time(id, city("b"), Some(first))
        .unwrap();

    let genealogy = db
        .contradiction_genealogy(
            ContradictionTarget::EntityProperty {
                entity: EntityId::Node(id),
                property: "city".to_string(),
            },
            &GenealogyOptions::default(),
        )
        .unwrap();
    let origin = genealogy
        .claims
        .iter()
        .find(|c| c.value_display.contains('b'))
        .map(|c| c.origin);
    assert_eq!(origin, Some(RevisionClass::Correction));
}
