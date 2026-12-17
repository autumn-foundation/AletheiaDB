//! `node_fact_version` / `edge_fact_version` (Issue #4043): every version on
//! an entity's chain, structural ones included, resolves to a write that
//! history lists and that carries the same fact.

use proptest::prelude::*;

use crate::core::hlc::HybridTimestamp;
use crate::core::id::{EdgeId, NodeId, VersionId};
use crate::core::property::{PropertyMap, PropertyMapBuilder};
use crate::db::AletheiaDB;

/// 2024-01-01T00:00:00Z in microseconds.
const BASE_MICROS: i64 = 1_704_067_200_000_000;
const DAY_MICROS: i64 = 86_400_000_000;

fn day(n: i64) -> HybridTimestamp {
    HybridTimestamp::new(BASE_MICROS + n * DAY_MICROS, 0).expect("valid timestamp")
}

fn props(n: i64) -> PropertyMap {
    PropertyMapBuilder::new().insert("n", n).build()
}

/// Every version on a chain, newest first.
fn node_chain(db: &AletheiaDB, id: NodeId) -> Vec<VersionId> {
    let historical = db.historical.read();
    let mut out = Vec::new();
    let mut cursor = historical.get_current_node_version(id);
    while let Some(v) = cursor {
        out.push(v);
        cursor = historical
            .get_node_version(v)
            .and_then(|nv| nv.prev_version);
    }
    out
}

fn edge_chain(db: &AletheiaDB, id: EdgeId) -> Vec<VersionId> {
    let historical = db.historical.read();
    let mut out = Vec::new();
    let mut cursor = historical.get_current_edge_version(id);
    while let Some(v) = cursor {
        out.push(v);
        cursor = historical
            .get_edge_version(v)
            .and_then(|ev| ev.prev_version);
    }
    out
}

/// Check the contract for every version of node `id`.
fn assert_node_versions_resolve(db: &AletheiaDB, id: NodeId) -> Result<(), TestCaseError> {
    let listed: Vec<VersionId> = db
        .get_node_history(id)
        .expect("history")
        .versions
        .iter()
        .map(|v| v.version_id)
        .collect();
    for version in node_chain(db, id) {
        let fact = db.node_fact_version(version);
        prop_assert!(fact.is_some(), "{version:?} resolves");
        let fact = fact.expect("checked");
        prop_assert!(!fact.is_structural(), "{version:?} -> {fact:?}");
        prop_assert!(listed.contains(&fact), "{fact:?} in {listed:?}");
        if !version.is_structural() {
            prop_assert_eq!(fact, version);
        }
        let historical = db.historical.read();
        prop_assert_eq!(
            historical
                .reconstruct_node_properties(version)
                .expect("props"),
            historical.reconstruct_node_properties(fact).expect("props"),
            "{:?} restates {:?}",
            version,
            fact
        );
        let (v, f) = (
            historical.get_node_version(version).expect("hot"),
            historical.get_node_version(fact).expect("hot"),
        );
        prop_assert_eq!(
            v.temporal.valid_time().start(),
            f.temporal.valid_time().start()
        );
        prop_assert_eq!(v.label, f.label);
    }
    Ok(())
}

fn assert_edge_versions_resolve(db: &AletheiaDB, id: EdgeId) -> Result<(), TestCaseError> {
    let listed: Vec<VersionId> = db
        .get_edge_history(id)
        .expect("history")
        .versions
        .iter()
        .map(|v| v.version_id)
        .collect();
    for version in edge_chain(db, id) {
        let fact = db.edge_fact_version(version);
        prop_assert!(fact.is_some(), "{version:?} resolves");
        let fact = fact.expect("checked");
        prop_assert!(!fact.is_structural(), "{version:?} -> {fact:?}");
        prop_assert!(listed.contains(&fact), "{fact:?} in {listed:?}");
        let historical = db.historical.read();
        prop_assert_eq!(
            historical
                .reconstruct_edge_properties(version)
                .expect("props"),
            historical.reconstruct_edge_properties(fact).expect("props"),
            "{:?} restates {:?}",
            version,
            fact
        );
    }
    Ok(())
}

#[test]
fn an_ordinary_version_is_its_own_fact_version() {
    let db = AletheiaDB::new().expect("db");
    let id = db.create_node("Doc", props(0)).expect("create");
    let head = db
        .historical
        .read()
        .get_current_node_version(id)
        .expect("head");
    assert!(!head.is_structural());
    assert_eq!(db.node_fact_version(head), Some(head));
}

#[test]
fn a_carry_forward_resolves_to_the_write_it_shortens() {
    let db = AletheiaDB::new().expect("db");
    let id = db
        .create_node_with_valid_time("Doc", props(0), Some(day(0)))
        .expect("create");
    let first = db
        .historical
        .read()
        .get_current_node_version(id)
        .expect("head");
    db.update_node_with_valid_time(id, props(1), Some(day(10)))
        .expect("update");
    let carry = node_chain(&db, id)
        .into_iter()
        .find(|v| v.is_structural())
        .expect("an update at a later valid time appends a carry-forward");
    assert_eq!(db.node_fact_version(carry), Some(first));
}

#[test]
fn an_unknown_structural_version_resolves_to_nothing() {
    let db = AletheiaDB::new().expect("db");
    let unknown = VersionId::structural(123).expect("structural id");
    assert_eq!(db.node_fact_version(unknown), None);
    assert_eq!(db.edge_fact_version(unknown), None);
}

/// One write: `(valid day, n)`. Valid days are offsets from creation, so a
/// write never precedes the entity; smaller days than an earlier write are
/// backfills.
fn writes() -> impl Strategy<Value = Vec<(i64, i64)>> {
    prop::collection::vec((0_i64..40, 0_i64..1_000), 1..10)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn every_node_version_resolves_to_a_listed_write_with_the_same_fact(ws in writes()) {
        let db = AletheiaDB::new().expect("db");
        let id = db
            .create_node_with_valid_time("Doc", props(-1), Some(day(0)))
            .expect("create");
        for (valid_day, n) in ws {
            db.update_node_with_valid_time(id, props(n), Some(day(valid_day)))
                .expect("update");
        }
        assert_node_versions_resolve(&db, id)?;
    }

    #[test]
    fn every_edge_version_resolves_to_a_listed_write_with_the_same_fact(ws in writes()) {
        let db = AletheiaDB::new().expect("db");
        let a = db.create_node_with_valid_time("Doc", props(0), Some(day(0))).expect("a");
        let b = db.create_node_with_valid_time("Doc", props(0), Some(day(0))).expect("b");
        let id = db
            .create_edge_with_valid_time(a, b, "CITES", props(-1), Some(day(0)))
            .expect("edge");
        for (valid_day, n) in ws {
            db.update_edge_with_valid_time(id, props(n), Some(day(valid_day)))
                .expect("update");
        }
        assert_edge_versions_resolve(&db, id)?;
    }
}
