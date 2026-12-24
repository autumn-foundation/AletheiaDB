//! AQL `RETURN COUNT(...)` answers one `count` row.
//!
//! `docs/query-language-design.md` lowers `RETURN COUNT(*)` to
//! `QueryOp::Count`. The converter used to drop the call, so the query
//! returned every matched node instead of the number. The oracle here is the
//! same statement with `RETURN n`: a count must equal its row count, under
//! every namespace scope and at every `AS OF` time.

use aletheiadb::AletheiaDB;
use aletheiadb::core::namespace::{Namespace, NamespaceScope};
use aletheiadb::core::property::{PropertyMapBuilder, PropertyValue};
use aletheiadb::core::temporal::{Timestamp, time};
use aletheiadb::query::executor::{EntityResult, QueryRow};
use proptest::prelude::*;

const NS: &str = "agent_a";

fn run(db: &AletheiaDB, q: &str, scope: Option<&NamespaceScope>) -> Vec<QueryRow> {
    match scope {
        None => db.execute_aql(q),
        Some(s) => db.execute_aql_scoped(q, s.clone()),
    }
    .and_then(|r| r.collect_all())
    .unwrap_or_else(|e| panic!("{q}: {e}"))
}

/// The `count` of a one-row answer; panics on any other shape.
fn count(rows: &[QueryRow]) -> i64 {
    let [row] = rows else {
        panic!("a count answers one row, got {}", rows.len());
    };
    assert!(
        matches!(row.entity, EntityResult::Null),
        "a count row has no entity"
    );
    let cols = row.columns.as_deref().unwrap_or_default();
    match cols {
        [(name, PropertyValue::Int(n))] if name == "count" => *n,
        other => panic!("a count row has one Int `count` column, got {other:?}"),
    }
}

fn non_null(rows: &[QueryRow], key: &str) -> i64 {
    rows.iter()
        .filter(|r| match &r.entity {
            EntityResult::Node(n) => n
                .properties
                .get(key)
                .is_some_and(|v| !matches!(v, PropertyValue::Null)),
            _ => false,
        })
        .count() as i64
}

fn small_graph() -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    for i in 0..10_i64 {
        let mut p = PropertyMapBuilder::new().insert("i", i);
        if i % 3 != 0 {
            p = p.insert("city", format!("c{}", i % 2));
        }
        db.create_node("Person", p.build()).expect("node");
    }
    db.create_node("Company", PropertyMapBuilder::new().build())
        .expect("node");
    db
}

#[test]
fn count_star_answers_one_row_with_the_number_of_matches() {
    let db = small_graph();
    assert_eq!(
        count(&run(&db, "MATCH (n:Person) RETURN COUNT(*)", None)),
        10
    );
    assert_eq!(count(&run(&db, "MATCH (n) RETURN COUNT(*)", None)), 11);
    assert_eq!(
        count(&run(
            &db,
            "MATCH (n:Person) WHERE n.i > 6 RETURN COUNT(*)",
            None
        )),
        3
    );
    assert_eq!(
        count(&run(&db, "MATCH (n:Person) RETURN COUNT(n)", None)),
        10
    );
}

#[test]
fn count_of_a_property_skips_absent_and_null_values() {
    let db = small_graph();
    let id = db
        .create_node(
            "Person",
            PropertyMapBuilder::new()
                .insert("city", PropertyValue::Null)
                .build(),
        )
        .expect("node");
    assert!(id.as_u64() > 0);
    // 11 people: six store a city, four never had one (i = 0, 3, 6, 9) and
    // one stores an explicit null.
    let rows = run(&db, "MATCH (n:Person) RETURN n", None);
    let want = non_null(&rows, "city");
    assert_eq!(want, 6);
    assert_eq!(
        count(&run(&db, "MATCH (n:Person) RETURN COUNT(n.city)", None)),
        want
    );
    assert_eq!(
        count(&run(&db, "MATCH (n:Person) RETURN COUNT(n.missing)", None)),
        0
    );
}

#[test]
fn an_empty_match_counts_zero() {
    let db = small_graph();
    assert_eq!(count(&run(&db, "MATCH (n:Nope) RETURN COUNT(*)", None)), 0);
    assert_eq!(
        count(&run(
            &db,
            "MATCH (n:Person) WHERE n.i > 99 RETURN COUNT(*)",
            None
        )),
        0
    );
}

#[test]
fn skip_and_limit_page_the_count_row() {
    let db = small_graph();
    assert_eq!(
        count(&run(&db, "MATCH (n:Person) RETURN COUNT(*) LIMIT 3", None)),
        10
    );
    assert!(run(&db, "MATCH (n:Person) RETURN COUNT(*) SKIP 1", None).is_empty());
}

#[test]
fn a_traversal_counts_its_rows() {
    let db = small_graph();
    let a = db
        .create_node(
            "Person",
            PropertyMapBuilder::new().insert("hub", true).build(),
        )
        .expect("node");
    let targets: Vec<_> = (0..4)
        .map(|_| {
            db.create_node("Doc", PropertyMapBuilder::new().build())
                .expect("node")
        })
        .collect();
    for t in &targets {
        db.create_edge(a, *t, "WROTE", PropertyMapBuilder::new().build())
            .expect("edge");
    }
    let q = "MATCH (a:Person {hub: true})-[:WROTE]->(d) RETURN";
    let rows = run(&db, &format!("{q} d"), None).len() as i64;
    assert_eq!(rows, 4);
    assert_eq!(count(&run(&db, &format!("{q} COUNT(*)"), None)), rows);
}

#[test]
fn as_of_counts_what_was_there_then() {
    let db = AletheiaDB::new().expect("db");
    let t0 = time::now();
    std::thread::sleep(std::time::Duration::from_millis(2));
    for _ in 0..3 {
        db.create_node("Person", PropertyMapBuilder::new().build())
            .expect("node");
    }
    let mid: Timestamp = time::now();
    std::thread::sleep(std::time::Duration::from_millis(2));
    db.create_node("Person", PropertyMapBuilder::new().build())
        .expect("node");
    for (at, want) in [(t0, 0), (mid, 3)] {
        let at = at.wallclock();
        let q = format!("AS OF '{at}' MATCH (n:Person) RETURN COUNT(*)");
        let rows = run(
            &db,
            &format!("AS OF '{at}' MATCH (n:Person) RETURN n"),
            None,
        );
        assert_eq!(rows.len() as i64, want, "{q}");
        assert_eq!(count(&run(&db, &q, None)), want, "{q}");
    }
}

#[test]
fn refused_count_arguments_are_errors_not_rows() {
    let db = small_graph();
    for q in [
        "MATCH (n:Person) RETURN COUNT(1)",
        "MATCH (n:Person) RETURN COUNT(m)",
    ] {
        assert!(db.execute_aql(q).is_err(), "{q} should be refused");
    }
}

/// One node of a generated graph.
#[derive(Debug, Clone)]
struct GenNode {
    person: bool,
    k: Option<PropertyValue>,
    in_ns: bool,
    deleted: bool,
}

fn gen_value() -> impl Strategy<Value = Option<PropertyValue>> {
    prop_oneof![
        Just(None),
        Just(Some(PropertyValue::Null)),
        (0_i64..4).prop_map(|i| Some(PropertyValue::Int(i))),
        (0_i64..4).prop_map(|i| Some(PropertyValue::Float(i as f64))),
        (0_u8..3).prop_map(|c| Some(PropertyValue::from(format!("s{c}")))),
    ]
}

fn gen_node() -> impl Strategy<Value = GenNode> {
    (any::<bool>(), gen_value(), any::<bool>(), 0_u8..5).prop_map(|(person, k, in_ns, d)| GenNode {
        person,
        k,
        in_ns,
        deleted: d == 0,
    })
}

const WHERES: [&str; 6] = [
    "",
    "WHERE n.k = 1 ",
    "WHERE n.k > 1 ",
    "WHERE n.k = 's1' ",
    "WHERE n.k IS NULL ",
    "WHERE n.k IS NOT NULL ",
];

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Every count form equals what the same statement's `RETURN n` rows
    /// say, under each namespace scope, with deleted nodes, explicit nulls
    /// and `Int`/`Float`/`String` values in the counted key.
    #[test]
    fn count_matches_the_rows_it_counts(
        nodes in proptest::collection::vec(gen_node(), 0..24),
        label_person in any::<bool>(),
        where_idx in 0..WHERES.len(),
    ) {
        let db = AletheiaDB::new().expect("db");
        db.create_namespace(NS, None).expect("namespace");
        for g in &nodes {
            let label = if g.person { "Person" } else { "Doc" };
            let mut p = PropertyMapBuilder::new().insert("x", 1_i64);
            if let Some(v) = &g.k {
                p = p.insert("k", v.clone());
            }
            let id = if g.in_ns {
                db.create_node_in_namespace(label, p.build(), NS)
            } else {
                db.create_node(label, p.build())
            }
            .expect("node");
            if g.deleted {
                db.delete_node_with_valid_time(id, None).expect("delete");
            }
        }
        let pattern = if label_person { "(n:Person)" } else { "(n)" };
        let head = format!("MATCH {pattern} {}RETURN", WHERES[where_idx]);
        let scopes = [
            None,
            Some(NamespaceScope::Single(Namespace::new(NS).expect("ns"))),
            Some(NamespaceScope::All),
        ];
        for scope in &scopes {
            let rows = run(&db, &format!("{head} n"), scope.as_ref());
            let n = rows.len() as i64;
            prop_assert_eq!(count(&run(&db, &format!("{head} COUNT(*)"), scope.as_ref())), n);
            prop_assert_eq!(count(&run(&db, &format!("{head} COUNT(n)"), scope.as_ref())), n);
            prop_assert_eq!(
                count(&run(&db, &format!("{head} COUNT(n.k)"), scope.as_ref())),
                non_null(&rows, "k")
            );
        }
    }
}
