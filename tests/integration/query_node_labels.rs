//! Issues #4116 and #4121: a label (and, in AQL, an inline property) on any
//! node of a `MATCH` pattern restricts that node, and a label filter that runs
//! after the scan keeps the nodes with that label.

use aletheiadb::AletheiaDB;
use aletheiadb::api::transaction::WriteOps;
use aletheiadb::core::id::NodeId;
use aletheiadb::core::property::{PropertyMap, PropertyMapBuilder, PropertyValue};
use aletheiadb::query::executor::{EntityResult, QueryResults};
use aletheiadb::query::ir::Predicate;

/// People Alice, Bob, Carol and companies Acme, Beta.
///
/// Alice KNOWS Bob and Acme. Acme KNOWS Carol. Bob KNOWS Beta.
struct Graph {
    db: AletheiaDB,
    alice: NodeId,
    bob: NodeId,
    acme: NodeId,
}

fn graph() -> Graph {
    let db = AletheiaDB::new().expect("db");
    let node = |label, n: &str| {
        let props = PropertyMapBuilder::new().insert("n", n).build();
        db.create_node(label, props).expect("node")
    };
    let (alice, bob, carol) = (
        node("Person", "Alice"),
        node("Person", "Bob"),
        node("Person", "Carol"),
    );
    let (acme, beta) = (node("Company", "Acme"), node("Company", "Beta"));
    for (from, to) in [(alice, bob), (alice, acme), (acme, carol), (bob, beta)] {
        db.create_edge(from, to, "KNOWS", PropertyMap::new())
            .expect("edge");
    }
    Graph {
        db,
        alice,
        bob,
        acme,
    }
}

/// The sorted `n` of each row. An unmatched optional row is `"null"`.
fn names(results: QueryResults) -> Vec<String> {
    let mut out: Vec<String> = results
        .collect_all()
        .expect("rows")
        .iter()
        .map(|row| match &row.entity {
            EntityResult::Node(node) => match node.properties.get("n") {
                Some(PropertyValue::String(s)) => s.to_string(),
                other => panic!("n is {other:?}"),
            },
            entity if entity.is_null() => "null".to_string(),
            other => panic!("not a node: {other:?}"),
        })
        .collect();
    out.sort_unstable();
    out
}

fn assert_aql(db: &AletheiaDB, q: &str, want: &[&str]) {
    let got = names(db.execute_aql(q).unwrap_or_else(|e| panic!("{q}: {e}")));
    assert_eq!(got, want, "AQL {q}");
}

#[cfg(feature = "cypher")]
fn assert_cypher(db: &AletheiaDB, q: &str, want: &[&str]) {
    let got = names(db.execute_cypher(q).unwrap_or_else(|e| panic!("{q}: {e}")));
    assert_eq!(got, want, "Cypher {q}");
}

/// Patterns that AQL and Cypher both accept and must answer alike.
const SHARED: &[(&str, &[&str])] = &[
    (
        "MATCH (a:Person)-[:KNOWS]->(b:Company) RETURN b",
        &["Acme", "Beta"],
    ),
    ("MATCH (a:Person)-[:KNOWS]->(b:Person) RETURN b", &["Bob"]),
    ("MATCH (a:Person)-[:KNOWS]->(b:Nope) RETURN b", &[]),
    ("MATCH (b:Person)<-[:KNOWS]-(a:Company) RETURN a", &["Acme"]),
    ("MATCH (a:Company)-[:KNOWS]-(b:Company) RETURN b", &[]),
    (
        "MATCH (a {n: 'Alice'})-[:KNOWS*1..2]->(b:Company) RETURN b",
        &["Acme", "Beta"],
    ),
    // A label on a middle node.
    (
        "MATCH (a)-[:KNOWS]->(b:Company)-[:KNOWS]->(c) RETURN c",
        &["Carol"],
    ),
    (
        "MATCH (a)-[:KNOWS]->(:Person)-[:KNOWS]->(c:Company) RETURN c",
        &["Beta"],
    ),
    (
        "MATCH (a:Person)-[:KNOWS]->(b:Company {n: 'Acme'}) RETURN b",
        &["Acme"],
    ),
];

#[test]
fn aql_applies_the_label_of_every_node() {
    let g = graph();
    for (q, want) in SHARED {
        assert_aql(&g.db, q, want);
    }
}

#[cfg(feature = "cypher")]
#[test]
fn cypher_applies_the_label_of_every_node() {
    let g = graph();
    for (q, want) in SHARED {
        assert_cypher(&g.db, q, want);
    }
}

#[cfg(feature = "cypher")]
#[test]
fn cypher_optional_match_applies_the_target_label() {
    let g = graph();
    // Bob and Acme are reached from Alice, but only Acme is a Company. Carol
    // reaches nothing, so she keeps one null row.
    assert_cypher(
        &g.db,
        "MATCH (a:Person) OPTIONAL MATCH (a)-[:KNOWS]->(b:Company) RETURN b",
        &["Acme", "Beta", "null"],
    );
    // A label that no target has leaves the null row, not the wrong node.
    assert_cypher(
        &g.db,
        "MATCH (a {n: 'Alice'}) OPTIONAL MATCH (a)-[:KNOWS]->(b:Nope) RETURN b",
        &["null"],
    );
    assert_cypher(
        &g.db,
        "OPTIONAL MATCH (a:Person)-[:KNOWS]->(b:Nope) RETURN b",
        &["null"],
    );
    assert_cypher(
        &g.db,
        "OPTIONAL MATCH (a:Person)-[:KNOWS]->(b:Company) RETURN b",
        &["Acme", "Beta"],
    );
}

#[cfg(feature = "cypher")]
#[test]
fn cypher_requires_every_label_of_a_target() {
    // A node has one label, so two different labels match nothing.
    let g = graph();
    assert_cypher(
        &g.db,
        "MATCH (a:Person)-[:KNOWS]->(b:Company:Person) RETURN b",
        &[],
    );
}

#[test]
fn aql_count_respects_the_target_label() {
    let g = graph();
    for (label, want) in [("Company", 2), ("Person", 1), ("Nope", 0)] {
        let q = format!("MATCH (a:Person)-[:KNOWS]->(b:{label}) RETURN COUNT(*)");
        let rows = g.db.execute_aql(&q).unwrap().collect_all().unwrap();
        let columns = rows[0].columns.as_ref().expect("columns");
        let want = vec![("count".to_string(), PropertyValue::Int(want))];
        assert_eq!(columns, &want, "{q}");
    }
}

#[test]
fn aql_applies_inline_properties_of_later_nodes() {
    let g = graph();
    assert_aql(
        &g.db,
        "MATCH (a)-[:KNOWS]->(b {n: 'Acme'}) RETURN b",
        &["Acme"],
    );
    assert_aql(
        &g.db,
        "MATCH (a)-[:KNOWS]->(b {n: 'Acme'})-[:KNOWS]->(c) RETURN c",
        &["Carol"],
    );
}

/// `id` means the node id on every node of an AQL pattern.
#[test]
fn aql_inline_id_of_a_later_node_is_the_node_id() {
    let g = graph();
    let acme = g.acme.as_u64();
    assert_aql(
        &g.db,
        &format!("MATCH (a:Person)-[:KNOWS]->(b {{id: {acme}}}) RETURN b"),
        &["Acme"],
    );
    assert_aql(
        &g.db,
        &format!("MATCH (a:Person)-[:KNOWS]->(b:Person {{id: {acme}}}) RETURN b"),
        &[],
    );
}

#[test]
fn aql_refuses_an_inline_id_that_is_not_a_node_id() {
    let g = graph();
    for q in [
        "MATCH (a {id: 'x'}) RETURN a",
        "MATCH (a {id: $unbound}) RETURN a",
        "MATCH (a)-[:KNOWS]->(b {id: 'x'}) RETURN b",
        "MATCH (a)-[:KNOWS]->(b {id: $unbound}) RETURN b",
        "MATCH (a)-[:KNOWS]->(b {id: -1}) RETURN b",
    ] {
        assert!(g.db.execute_aql(q).is_err(), "{q} must be refused");
    }
}

/// `WHERE`, `RETURN` and `ORDER BY` find each node's place in the pipeline,
/// also when labels and inline properties put filters between the hops.
#[test]
fn aql_labels_combine_with_clauses_on_every_node() {
    let g = graph();
    let pattern = "MATCH (a:Person)-[:KNOWS]->(b:Company {n: 'Acme'})-[:KNOWS]->(c:Person)";
    assert_aql(
        &g.db,
        &format!("{pattern} WHERE a.n = 'Alice' AND b.n = 'Acme' AND c.n = 'Carol' RETURN c"),
        &["Carol"],
    );
    for unmatched in ["a.n = 'Bob'", "b.n = 'Beta'", "c.n = 'Bob'"] {
        assert_aql(&g.db, &format!("{pattern} WHERE {unmatched} RETURN c"), &[]);
    }
    assert_aql(&g.db, &format!("{pattern} RETURN a"), &["Alice"]);
    assert_aql(&g.db, &format!("{pattern} RETURN b"), &["Acme"]);
    assert_aql(
        &g.db,
        "MATCH (a:Person)-[:KNOWS]->(b:Company) WHERE a.n = 'Bob' RETURN a ORDER BY b.n",
        &["Bob"],
    );
}

#[test]
fn aql_first_node_with_a_label_and_an_id() {
    let g = graph();
    let alice = g.alice.as_u64();
    assert_aql(
        &g.db,
        &format!("MATCH (n:Person {{id: {alice}}}) RETURN n"),
        &["Alice"],
    );
    assert_aql(
        &g.db,
        &format!("MATCH (n:Company {{id: {alice}}}) RETURN n"),
        &[],
    );
    assert_aql(
        &g.db,
        &format!("MATCH (n:Person {{id: {alice}}})-[:KNOWS]->(b:Company) RETURN b"),
        &["Acme"],
    );
}

#[test]
fn query_builder_with_label_keeps_nodes_with_that_label() {
    let g = graph();
    let hop = |label: &str| {
        names(
            g.db.query()
                .start(g.alice)
                .traverse("KNOWS")
                .with_label(label)
                .execute(&g.db)
                .unwrap(),
        )
    };
    assert_eq!(hop("Person"), ["Bob"]);
    assert_eq!(hop("Company"), ["Acme"]);
    assert!(hop("Nope").is_empty());

    let scan = g.db.query().scan(None).with_label("Company");
    assert_eq!(names(scan.execute(&g.db).unwrap()), ["Acme", "Beta"]);
}

/// A stored property named `_label` is an ordinary property.
#[test]
fn a_property_named_label_is_not_the_label() {
    let g = graph();
    let props = PropertyMapBuilder::new()
        .insert("n", "Decoy")
        .insert("_label", "Company")
        .build();
    let decoy = g.db.create_node("Person", props).unwrap();
    g.db.create_edge(g.bob, decoy, "KNOWS", PropertyMap::new())
        .unwrap();

    let hop = || g.db.query().start(g.bob).traverse("KNOWS");
    assert_eq!(
        names(hop().with_label("Company").execute(&g.db).unwrap()),
        ["Beta"]
    );
    assert_eq!(
        names(
            hop()
                .filter(Predicate::eq("_label", "Company"))
                .execute(&g.db)
                .unwrap()
        ),
        ["Decoy"]
    );
}

/// Labels are checked on the version that the query coordinate selects.
#[test]
fn aql_target_label_as_of_a_past_time() {
    let g = graph();
    let then = aletheiadb::core::temporal::time::now().wallclock();
    g.db.write(|tx| tx.delete_node_cascade(g.acme)).unwrap();
    assert_aql(
        &g.db,
        "MATCH (a:Person)-[:KNOWS]->(b:Company) RETURN b",
        &["Beta"],
    );
    assert_aql(
        &g.db,
        &format!("AS OF {then}, {then} MATCH (a:Person)-[:KNOWS]->(b:Company) RETURN b"),
        &["Acme", "Beta"],
    );
}

/// A SQL vector search over a table keeps only nodes with the table's label.
/// (SQL lowercases table names, so the label is lowercase.)
#[cfg(feature = "sql")]
#[test]
fn sql_knn_keeps_nodes_of_the_table() {
    use aletheiadb::index::vector::{DistanceMetric, HnswConfig};
    use aletheiadb::sql::{SqlParameterValue, parse_sql_with_params};

    let db = AletheiaDB::new().expect("db");
    db.enable_vector_index("embedding", HnswConfig::new(2, DistanceMetric::Cosine))
        .unwrap();
    for (label, n) in [("documents", "Doc"), ("images", "Image")] {
        let props = PropertyMapBuilder::new()
            .insert("n", n)
            .insert_vector("embedding", &[1.0, 0.0])
            .build();
        db.create_node(label, props).unwrap();
    }
    let query = parse_sql_with_params(
        "SELECT * FROM KNN('documents', 'embedding', $q, 10)",
        [(
            "q".to_string(),
            SqlParameterValue::Embedding([1.0f32, 0.0].as_slice().into()),
        )]
        .into(),
    )
    .unwrap();
    assert_eq!(names(db.execute_query(query).unwrap()), ["Doc"]);
}
