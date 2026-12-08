//! `AS OF` / `BETWEEN` with a property-equality `WHERE` reads the
//! properties the node had at that time, not its current ones.
//!
//! The planner's filter-scan fusion turned `Filter(n.k = v)` over a label
//! scan into a current-state `PropertyScan` even when the query carried a
//! temporal clause, so the clause was dropped and the query answered from
//! present-day data: a renamed node matched its new name before the rename
//! and not its old one.

use aletheiadb::AletheiaDB;
use aletheiadb::core::property::{PropertyMapBuilder, PropertyValue};
use aletheiadb::core::temporal::{Timestamp, time};
use aletheiadb::query::executor::{EntityResult, QueryRow};

const DAY_SECS: i64 = 86_400;
/// 2020-01-01T00:00:00Z.
const BASE_SECS: i64 = 1_577_836_800;

fn day(d: i64) -> Timestamp {
    time::from_secs(BASE_SECS + d * DAY_SECS)
}

fn micros(d: i64) -> i64 {
    (BASE_SECS + d * DAY_SECS) * 1_000_000
}

fn ids(rows: &[QueryRow]) -> Vec<u64> {
    let mut out: Vec<u64> = rows
        .iter()
        .filter_map(|r| match &r.entity {
            EntityResult::Node(n) => Some(n.id.as_u64()),
            _ => None,
        })
        .collect();
    out.sort_unstable();
    out
}

fn aql(db: &AletheiaDB, q: &str) -> Vec<QueryRow> {
    db.execute_aql(q)
        .and_then(|r| r.collect_all())
        .unwrap_or_else(|e| panic!("`{q}`: {e}"))
}

/// Ids of `Person` nodes with `key = value` at valid time `d`, from the
/// independent `find_nodes_by_property_at` oracle.
fn oracle(db: &AletheiaDB, key: &str, value: PropertyValue, d: i64) -> Vec<u64> {
    let mut out: Vec<u64> = db
        .find_nodes_by_property_at("Person", key, &value, day(d), time::now())
        .expect("oracle")
        .nodes
        .iter()
        .map(|n| n.id.as_u64())
        .collect();
    out.sort_unstable();
    out
}

/// alice: renamed to "alicia" on day 2, age 30 -> 31 on day 3, gains a city
/// on day 4. bob: age 31 throughout. A `Company` named "alice" exists too.
fn fixture() -> (AletheiaDB, u64, u64) {
    let db = AletheiaDB::new().expect("db");
    let alice = db
        .create_node_with_valid_time(
            "Person",
            PropertyMapBuilder::new()
                .insert("name", "alice")
                .insert("age", 30_i64)
                .build(),
            Some(day(0)),
        )
        .expect("alice");
    let bob = db
        .create_node_with_valid_time(
            "Person",
            PropertyMapBuilder::new()
                .insert("name", "bob")
                .insert("age", 31_i64)
                .build(),
            Some(day(0)),
        )
        .expect("bob");
    db.create_node_with_valid_time(
        "Company",
        PropertyMapBuilder::new().insert("name", "alice").build(),
        Some(day(0)),
    )
    .expect("company");
    db.update_node_with_valid_time(
        alice,
        PropertyMapBuilder::new().insert("name", "alicia").build(),
        Some(day(2)),
    )
    .expect("rename");
    db.update_node_with_valid_time(
        alice,
        PropertyMapBuilder::new().insert("age", 31_i64).build(),
        Some(day(3)),
    )
    .expect("birthday");
    db.update_node_with_valid_time(
        alice,
        PropertyMapBuilder::new().insert("city", "Oslo").build(),
        Some(day(4)),
    )
    .expect("move");
    (db, alice.as_u64(), bob.as_u64())
}

#[test]
fn as_of_name_lookup_sees_the_name_at_that_time() {
    let (db, alice, _) = fixture();
    let t = micros(1);
    assert_eq!(
        ids(&aql(
            &db,
            &format!("AS OF '{t}' MATCH (n:Person) WHERE n.name = 'alice' RETURN n")
        )),
        vec![alice],
        "before the rename, alice is found by her old name"
    );
    assert!(
        aql(
            &db,
            &format!("AS OF '{t}' MATCH (n:Person) WHERE n.name = 'alicia' RETURN n")
        )
        .is_empty(),
        "before the rename, nobody is called alicia yet"
    );
    // The current state is unchanged.
    assert_eq!(
        ids(&aql(
            &db,
            "MATCH (n:Person) WHERE n.name = 'alicia' RETURN n"
        )),
        vec![alice]
    );
    assert!(aql(&db, "MATCH (n:Person) WHERE n.name = 'alice' RETURN n").is_empty());
}

#[test]
fn as_of_inline_property_map_sees_the_name_at_that_time() {
    let (db, alice, _) = fixture();
    let t = micros(1);
    assert_eq!(
        ids(&aql(
            &db,
            &format!("AS OF '{t}' MATCH (n:Person {{name: 'alice'}}) RETURN n")
        )),
        vec![alice]
    );
}

#[test]
fn as_of_projection_returns_the_historical_value() {
    let (db, _, _) = fixture();
    let rows = aql(
        &db,
        &format!(
            "AS OF '{}' MATCH (n:Person) WHERE n.name = 'alice' RETURN n",
            micros(1)
        ),
    );
    let [row] = rows.as_slice() else {
        panic!("expected one row, got {rows:?}");
    };
    let EntityResult::Node(node) = &row.entity else {
        panic!("expected a node row, got {row:?}");
    };
    assert_eq!(
        node.properties.get("age").and_then(|v| v.as_int()),
        Some(30)
    );
}

#[test]
fn as_of_matches_the_oracle_at_every_boundary() {
    let (db, _, _) = fixture();
    let probes = [
        ("name", PropertyValue::from("alice"), "'alice'"),
        ("name", PropertyValue::from("alicia"), "'alicia'"),
        ("name", PropertyValue::from("bob"), "'bob'"),
        ("age", PropertyValue::from(30_i64), "30"),
        ("age", PropertyValue::from(31_i64), "31"),
        ("city", PropertyValue::from("Oslo"), "'Oslo'"),
    ];
    for d in 0..=5 {
        for (key, value, literal) in &probes {
            let q = format!(
                "AS OF '{}' MATCH (n:Person) WHERE n.{key} = {literal} RETURN n",
                micros(d)
            );
            assert_eq!(
                ids(&aql(&db, &q)),
                oracle(&db, key, value.clone(), d),
                "day {d}: {q}"
            );
        }
    }
}

#[test]
fn as_of_label_still_filters_a_same_named_other_label() {
    let (db, alice, _) = fixture();
    // The Company called "alice" never matches a Person query.
    assert_eq!(
        ids(&aql(
            &db,
            &format!(
                "AS OF '{}' MATCH (n:Person) WHERE n.name = 'alice' RETURN n",
                micros(0)
            )
        )),
        vec![alice]
    );
}

#[test]
fn between_filter_sees_values_valid_in_the_range() {
    let (db, alice, bob) = fixture();
    // Days 0..1: alice is 30 and bob is 31; the current age of both is 31.
    let rows = aql(
        &db,
        &format!(
            "BETWEEN '{}' AND '{}' MATCH (n:Person) WHERE n.age = 30 RETURN n",
            micros(0),
            micros(1)
        ),
    );
    assert_eq!(ids(&rows), vec![alice], "bob ({bob}) was never 30");
}

#[cfg(feature = "cypher")]
#[test]
fn cypher_for_valid_time_as_of_sees_the_name_at_that_time() {
    let (db, alice, _) = fixture();
    let q = format!(
        "FOR VALID_TIME AS OF '{}' MATCH (n:Person) WHERE n.name = 'alice' RETURN n",
        micros(1)
    );
    let rows = db
        .execute_cypher(&q)
        .and_then(|r| r.collect_all())
        .expect("cypher");
    assert_eq!(ids(&rows), vec![alice]);
}

#[cfg(feature = "cypher")]
#[test]
fn explain_as_of_property_filter_uses_a_temporal_scan() {
    let (db, _, _) = fixture();
    let q = format!(
        "EXPLAIN FOR VALID_TIME AS OF '{}' MATCH (n:Person) WHERE n.name = 'alice' RETURN n",
        micros(1)
    );
    let plan = format!(
        "{:?}",
        db.execute_cypher(&q)
            .and_then(|r| r.collect_all())
            .expect("explain")
    );
    assert!(plan.contains("TemporalNodeScan"), "{plan}");
    assert!(!plan.contains("PropertyScan"), "{plan}");

    // Without a temporal clause the current-state index path is kept.
    let plan = format!(
        "{:?}",
        db.execute_cypher("EXPLAIN MATCH (n:Person) WHERE n.name = 'alice' RETURN n")
            .and_then(|r| r.collect_all())
            .expect("explain")
    );
    assert!(plan.contains("PropertyScan"), "{plan}");
}
