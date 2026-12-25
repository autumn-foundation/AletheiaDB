//! AQL `RETURN`, `ORDER BY` and `COUNT` read the variable they name
//! (Issue #4001).
//!
//! A row used to carry only the last node of the pattern, so
//! `MATCH (a:A)-[:E]->(b:B) RETURN a` answered with `b`.

use aletheiadb::AletheiaDB;
use aletheiadb::api::transaction::WriteOps;
use aletheiadb::core::NodeId;
use aletheiadb::core::error::{Error, QueryError};
use aletheiadb::core::property::{PropertyMapBuilder, PropertyValue};
use aletheiadb::core::temporal::time;
use aletheiadb::index::vector::{DistanceMetric, HnswConfig};
use aletheiadb::query::executor::{EntityResult, QueryRow};
use proptest::prelude::*;

fn rows(db: &AletheiaDB, q: &str) -> Vec<QueryRow> {
    db.execute_aql(q)
        .and_then(|r| r.collect_all())
        .unwrap_or_else(|e| panic!("{q}: {e}"))
}

fn name_of(entity: &EntityResult) -> String {
    let props = match entity {
        EntityResult::Node(n) => &n.properties,
        EntityResult::Edge(e) => &e.properties,
        other => panic!("expected an entity, got {other:?}"),
    };
    match props.get("name") {
        Some(PropertyValue::String(s)) => s.to_string(),
        other => panic!("expected a name, got {other:?}"),
    }
}

/// The `name` of each row's entity.
fn names(db: &AletheiaDB, q: &str) -> Vec<String> {
    rows(db, q)
        .iter()
        .map(|row| {
            assert!(row.bindings.is_none() && row.columns.is_none(), "{q}");
            name_of(&row.entity)
        })
        .collect()
}

/// Each row of a several-variable `RETURN`, as `(output name, value)` pairs.
/// A returned entity shows as its `name`.
fn cells(db: &AletheiaDB, q: &str) -> Vec<Vec<(String, String)>> {
    rows(db, q)
        .iter()
        .map(|row| {
            assert!(row.entity.is_null(), "{q}");
            let bound = row.bindings.iter().flatten();
            let columns = row.columns.iter().flatten();
            bound
                .map(|(k, v)| (k.clone(), name_of(v)))
                .chain(columns.map(|(k, v)| {
                    let v = match v {
                        PropertyValue::String(s) => s.to_string(),
                        PropertyValue::Int(i) => i.to_string(),
                        PropertyValue::Null => "null".to_string(),
                        other => panic!("{other:?}"),
                    };
                    (k.clone(), v)
                }))
                .collect()
        })
        .collect()
}

fn cell(k: &str, v: &str) -> (String, String) {
    (k.to_string(), v.to_string())
}

fn node(db: &AletheiaDB, label: &str, name: &str, pos: i64) -> NodeId {
    let props = PropertyMapBuilder::new()
        .insert("name", name)
        .insert("pos", pos)
        .build();
    db.create_node(label, props).expect("node")
}

fn edge(db: &AletheiaDB, from: NodeId, to: NodeId, label: &str, name: &str, w: i64) {
    let props = PropertyMapBuilder::new()
        .insert("name", name)
        .insert("w", w)
        .build();
    db.create_edge(from, to, label, props).expect("edge");
}

/// The graph of the issue: `(anchor)-[:E]->(target)`.
fn pair() -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    let a = node(&db, "A", "anchor", 1);
    let b = node(&db, "B", "target", 2);
    edge(&db, a, b, "E", "link", 7);
    db
}

/// `a1 -> m1 -> z1`, `a2 -> m1`, `a2 -> m2 -> z2`.
fn chain() -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    let a1 = node(&db, "A", "a1", 1);
    let a2 = node(&db, "A", "a2", 2);
    let m1 = node(&db, "M", "m1", 20);
    let m2 = node(&db, "M", "m2", 10);
    let z1 = node(&db, "Z", "z1", 5);
    let z2 = node(&db, "Z", "z2", 5);
    edge(&db, a1, m1, "E", "a1m1", 3);
    edge(&db, a2, m1, "E", "a2m1", 1);
    edge(&db, a2, m2, "E", "a2m2", 2);
    edge(&db, m1, z1, "F", "m1z1", 1);
    edge(&db, m2, z2, "F", "m2z2", 1);
    db
}

#[test]
fn return_of_the_anchor_is_the_anchor() {
    let db = pair();
    assert_eq!(names(&db, "MATCH (a:A)-[:E]->(b:B) RETURN a"), ["anchor"]);
    assert_eq!(names(&db, "MATCH (a:A)-[:E]->(b:B) RETURN b"), ["target"]);
    // The anchor of an incoming hop is still the first node written.
    assert_eq!(names(&db, "MATCH (b:B)<-[:E]-(a:A) RETURN b"), ["target"]);
    assert_eq!(names(&db, "MATCH (b:B)-[:E]-(a:A) RETURN b"), ["target"]);
}

#[test]
fn return_of_an_anchor_property_keeps_only_that_property() {
    let db = pair();
    let rows = rows(&db, "MATCH (a:A)-[:E]->(b:B) RETURN a.name, a.name");
    let node = rows[0].entity.as_node().expect("node");
    assert_eq!(name_of(&rows[0].entity), "anchor");
    assert_eq!(node.properties.len(), 1);
}

#[test]
fn a_pattern_variable_wins_over_the_row_field_of_the_same_name() {
    let db = pair();
    assert_eq!(
        names(&db, "MATCH (score:A)-[:E]->(b:B) RETURN score"),
        ["anchor"]
    );
    assert_eq!(
        names(&db, "MATCH (a:A)-[score:E]->(b:B) RETURN score"),
        ["link"]
    );
    assert_eq!(
        names(&db, "MATCH (a:A)-[:E]->(b:B) RETURN a, score"),
        ["anchor"]
    );
}

#[test]
fn return_of_several_variables_binds_each_one() {
    let db = pair();
    assert_eq!(
        cells(&db, "MATCH (a:A)-[:E]->(b:B) RETURN a, b"),
        [[cell("a", "anchor"), cell("b", "target")]]
    );
    assert_eq!(
        cells(
            &db,
            "MATCH (a:A)-[:E]->(b:B) RETURN a.name, b.name AS other"
        ),
        [[cell("a.name", "anchor"), cell("other", "target")]]
    );
    assert_eq!(
        cells(&db, "MATCH (a:A)-[:E]->(b:B) RETURN a AS x, b.nope"),
        [[cell("x", "anchor"), cell("b.nope", "null")]]
    );
}

#[test]
fn return_of_the_relationship_is_the_edge() {
    let db = pair();
    let q = "MATCH (a:A)-[r:E]->(b:B) RETURN r";
    assert!(rows(&db, q)[0].entity.as_edge().is_some());
    assert_eq!(names(&db, q), ["link"]);
    assert_eq!(
        cells(&db, "MATCH (a:A)-[r:E]->(b:B) RETURN a, r, b.pos"),
        [[cell("a", "anchor"), cell("r", "link"), cell("b.pos", "2")]]
    );
}

#[test]
fn every_node_of_a_multi_hop_pattern_can_be_returned() {
    let db = chain();
    let q = "MATCH (a:A)-[:E]->(m:M)-[:F]->(z:Z) RETURN a, m, z ORDER BY a.name, m.name";
    let row = |a, m, z| vec![cell("a", a), cell("m", m), cell("z", z)];
    assert_eq!(
        cells(&db, q),
        [
            row("a1", "m1", "z1"),
            row("a2", "m1", "z1"),
            row("a2", "m2", "z2")
        ]
    );
    let q = "MATCH (a:A)-[:E]->(m:M)-[:F]->(z:Z) RETURN DISTINCT m ORDER BY m.name";
    assert_eq!(names(&db, q), ["m1", "m2"]);
}

/// `2` and `2.0` are one value, as they are for `count(DISTINCT ...)`
/// (Issue #4076).
#[test]
fn distinct_merges_equal_int_and_float_columns() {
    let db = AletheiaDB::new().unwrap();
    db.write(|tx| {
        let b = tx.create_node("B", PropertyMapBuilder::new().insert("k", 1i64).build())?;
        for k in [
            PropertyValue::Int(2),
            PropertyValue::Float(2.0),
            PropertyValue::Float(2.5),
        ] {
            let a = tx.create_node("A", PropertyMapBuilder::new().insert("k", k).build())?;
            tx.create_edge(a, b, "E", PropertyMapBuilder::new().build())?;
        }
        Ok::<_, Error>(())
    })
    .unwrap();
    let q = "MATCH (a:A)-[:E]->(b:B) RETURN DISTINCT a.k, b.k";
    assert_eq!(rows(&db, q).len(), 2);
}

#[test]
fn a_variable_length_hop_keeps_its_anchor() {
    let db = chain();
    let q = "MATCH (a:A {name: 'a1'})-[*1..2]->(x) RETURN a.name, x.name ORDER BY x.name";
    let row = |x| vec![cell("a.name", "a1"), cell("x.name", x)];
    assert_eq!(cells(&db, q), [row("m1"), row("z1")]);
}

#[test]
fn order_by_reads_the_variable_it_names() {
    let db = chain();
    let q = |order: &str| {
        format!("MATCH (a:A)-[r:E]->(m:M) RETURN a.name AS a, m.name AS m ORDER BY {order}")
    };
    let row = |a, m| vec![cell("a", a), cell("m", m)];
    let (r11, r21, r22) = (row("a1", "m1"), row("a2", "m1"), row("a2", "m2"));
    // The first key is primary, whichever variables the keys are on.
    let cases = [
        ("a.pos DESC, m.pos", [&r22, &r21, &r11]),
        ("m.pos, a.pos DESC", [&r22, &r21, &r11]),
        ("m.pos DESC, a.pos", [&r11, &r21, &r22]),
        ("a.pos, r.w DESC, m.pos", [&r11, &r22, &r21]),
        ("r.w", [&r21, &r22, &r11]),
        // An alias of a returned property reads that property.
        ("m DESC, a DESC", [&r22, &r21, &r11]),
    ];
    for (order, expected) in cases {
        assert_eq!(
            cells(&db, &q(order)).iter().collect::<Vec<_>>(),
            expected,
            "{order}"
        );
    }
}

#[test]
fn order_by_an_unreturned_variable_does_not_change_what_is_returned() {
    let db = chain();
    let base = "MATCH (a:A)-[:E]->(m:M)";
    assert_eq!(
        names(
            &db,
            &format!("{base} RETURN m ORDER BY a.pos DESC, m.pos LIMIT 2")
        ),
        ["m2", "m1"]
    );
    assert_eq!(
        names(
            &db,
            &format!("{base} RETURN a ORDER BY m.pos SKIP 1 LIMIT 1")
        ),
        ["a1"]
    );
    assert_eq!(
        names(&db, &format!("{base} ORDER BY a.pos DESC, m.pos")),
        ["m2", "m1", "m1"]
    );
    assert_eq!(
        names(&db, "MATCH (a:A)-[:E]->() ORDER BY a.pos DESC LIMIT 1").len(),
        1
    );
}

#[test]
fn distinct_compares_every_returned_variable() {
    let db = chain();
    let base = "MATCH (a:A)-[:E]->(m:M) RETURN DISTINCT";
    assert_eq!(
        names(&db, &format!("{base} a ORDER BY a.pos")),
        ["a1", "a2"]
    );
    assert_eq!(cells(&db, &format!("{base} a, m")).len(), 3);
    let q = "MATCH (a:A)-[:E]->(m:M)-[:F]->(z:Z) RETURN DISTINCT a.pos, z.pos";
    assert_eq!(cells(&db, q).len(), 2);
}

#[test]
fn count_of_a_property_counts_the_named_variable() {
    let db = AletheiaDB::new().expect("db");
    let a = node(&db, "A", "a", 1);
    for _ in 0..3 {
        let b = db
            .create_node("B", PropertyMapBuilder::new().insert("only_b", 1).build())
            .expect("node");
        edge(&db, a, b, "E", "e", 1);
    }
    let count = |arg: &str| {
        let rows = rows(&db, &format!("MATCH (a:A)-[:E]->(b:B) RETURN COUNT({arg})"));
        rows[0].columns.clone().expect("columns")[0].1.clone()
    };
    assert_eq!(count("a.name"), PropertyValue::Int(3));
    assert_eq!(count("a.only_b"), PropertyValue::Int(0));
    assert_eq!(count("b.only_b"), PropertyValue::Int(3));
    assert_eq!(count("b.name"), PropertyValue::Int(0));
    assert_eq!(count("a"), PropertyValue::Int(3));
}

#[test]
fn rank_by_similarity_ranks_the_returned_node() {
    // `docs/query-language-design.md`: documents of a category, ranked.
    let db = AletheiaDB::new().expect("db");
    db.vector_index("embedding")
        .hnsw(HnswConfig::new(2, DistanceMetric::Cosine))
        .enable()
        .expect("index");
    let science = node(&db, "Category", "Science", 1);
    for (name, v) in [("far", [0.0_f32, 1.0]), ("near", [1.0, 0.0])] {
        let props = PropertyMapBuilder::new()
            .insert("name", name)
            .insert_vector("embedding", &v)
            .build();
        let doc = db.create_node("Document", props).expect("doc");
        edge(&db, doc, science, "IN_CATEGORY", "in", 1);
    }
    let q = "MATCH (doc:Document)-[:IN_CATEGORY]->(cat:Category) \
             RANK BY SIMILARITY TO [1.0, 0.0] TOP 10 RETURN doc";
    assert_eq!(names(&db, q), ["near", "far"]);
    assert!(rows(&db, q).iter().all(|row| row.score.is_some()));
}

#[test]
fn as_of_returns_the_anchor_as_it_was_then() {
    let db = AletheiaDB::new().expect("db");
    let a = node(&db, "A", "before", 1);
    let b = node(&db, "B", "target", 2);
    edge(&db, a, b, "E", "link", 1);
    std::thread::sleep(std::time::Duration::from_millis(5));
    let then = time::now().wallclock();
    std::thread::sleep(std::time::Duration::from_millis(5));
    db.write(|tx| tx.update_node(a, PropertyMapBuilder::new().insert("name", "after").build()))
        .expect("update");
    let q = "MATCH (a:A)-[:E]->(b:B) RETURN a";
    assert_eq!(names(&db, q), ["after"]);
    assert_eq!(names(&db, &format!("AS OF {then}, {then} {q}")), ["before"]);
}

#[test]
fn a_variable_no_row_can_answer_for_is_refused() {
    let db = chain();
    let error = |q: &str| match db.execute_aql(q) {
        Err(e) => e,
        Ok(_) => panic!("{q}: expected an error"),
    };
    for q in [
        "MATCH (a:A) RETURN typo",
        "MATCH (a:A)-[:E]->(m:M) RETURN a, typo.name",
        "MATCH (a:A)-[:E]->(m:M) RETURN COUNT(typo.name)",
        "MATCH (a:A)-[:E]->(m:M) RETURN a, source(a)",
    ] {
        let e = error(q);
        assert!(
            matches!(e, Error::Query(QueryError::SyntaxError { .. })),
            "{q}: {e}"
        );
    }
    for q in [
        "MATCH (a:A)-[r:E]->(m:M)-[:F]->(z:Z) RETURN r",
        "MATCH (a:A)-[r*1..2]->(z) RETURN r",
        "MATCH (a:A), (m:M) RETURN a",
        "MATCH (a:A)-[:E]->(m:M) RETURN a, 5",
        "MATCH (a:A)-[:E]->(m:M) RETURN a, other(a)",
    ] {
        let e = error(q);
        assert!(
            matches!(e, Error::Query(QueryError::UnsupportedFeature { .. })),
            "{q}: {e}"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// Each returned variable matches a direct walk of the edge list.
    #[test]
    fn returned_variables_match_a_walk_of_the_edges(
        edges in proptest::collection::btree_set((0_usize..6, 0_usize..6), 0..16)
    ) {
        let db = AletheiaDB::new().expect("db");
        let ids: Vec<_> = (0..6).map(|i| node(&db, "N", &format!("n{i}"), i)).collect();
        let edges: Vec<_> = edges.into_iter().filter(|(from, to)| from != to).collect();
        for &(from, to) in &edges {
            edge(&db, ids[from], ids[to], "E", "e", 1);
        }
        let mut expected = Vec::new();
        for &(a, m) in &edges {
            for &(_, z) in edges.iter().filter(|(from, _)| *from == m) {
                expected.push([a, m, z].map(|i| format!("n{i}")));
            }
        }
        expected.sort();

        let pattern = "MATCH (a:N)-[:E]->(m:N)-[:E]->(z:N)";
        let mut actual: Vec<[String; 3]> = cells(&db, &format!("{pattern} RETURN a, m, z"))
            .into_iter()
            .map(|row| {
                let values: Vec<String> = row.into_iter().map(|(_, v)| v).collect();
                values.try_into().expect("three cells")
            })
            .collect();
        actual.sort();
        prop_assert_eq!(&actual, &expected);

        for (index, var) in ["a", "m", "z"].into_iter().enumerate() {
            let mut column: Vec<_> = expected.iter().map(|row| row[index].clone()).collect();
            column.sort();
            let q = format!("{pattern} RETURN {var} ORDER BY {var}.name");
            prop_assert_eq!(names(&db, &q), column);
        }
    }
}

/// Five nodes in insertion order `5b, 5a, 5c, 3z, 9y`: `name` is the age and
/// the email, so a row shows both sort keys when `RETURN` names neither.
fn people() -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    for (age, email) in [(5, "b"), (5, "a"), (5, "c"), (3, "z"), (9, "y")] {
        let props = PropertyMapBuilder::new()
            .insert("name", format!("{age}{email}").as_str())
            .insert("age", age)
            .insert("email", email)
            .build();
        db.create_node("P", props).expect("node");
    }
    db
}

/// Issue #4084: `RETURN` dropped the property before the sort read it.
#[test]
fn order_by_reads_a_property_that_return_does_not_name() {
    let db = people();
    let sorted = ["9y", "5a", "5b", "5c", "3z"];
    for returned in [
        "n",
        "n.name",
        "n.name, n.age",
        "n.name, n.email",
        "n.name, n.age, n.email",
        "DISTINCT n.name",
        "DISTINCT n.name, n.age",
    ] {
        let q = format!("MATCH (n:P) RETURN {returned} ORDER BY n.age DESC, n.email ASC");
        assert_eq!(names(&db, &q), sorted, "{q}");
        assert_eq!(names(&db, &format!("{q} LIMIT 2")), sorted[..2], "{q}");
        assert_eq!(
            names(&db, &format!("{q} SKIP 1 LIMIT 3")),
            sorted[1..4],
            "{q}"
        );
    }
}

#[test]
fn a_property_read_only_by_order_by_is_not_returned() {
    let db = people();
    for row in rows(&db, "MATCH (n:P) RETURN n.name ORDER BY n.age LIMIT 3") {
        let node = row.entity.as_node().expect("node");
        assert_eq!(node.properties.len(), 1);
        assert!(node.get_property("name").is_some());
    }
}

/// The alias wins over a property of the node with the same name.
#[test]
fn order_by_an_alias_reads_the_returned_property() {
    let db = people();
    let by_name = ["3z", "5a", "5b", "5c", "9y"];
    for alias in ["label", "email"] {
        let q = format!("MATCH (n:P) RETURN n.name AS {alias} ORDER BY {alias}");
        assert_eq!(names(&db, &q), by_name, "{q}");
    }
}

#[test]
fn a_hop_sorts_by_a_property_of_the_last_node_that_return_does_not_name() {
    let db = chain();
    let q = "MATCH (a:A)-[:E]->(m:M) RETURN m.name ORDER BY m.pos";
    assert_eq!(names(&db, q), ["m2", "m1", "m1"]);
    let q = "MATCH (a:A)-[r:E]->(m:M) RETURN m.name ORDER BY r.w";
    assert_eq!(names(&db, q), ["m1", "m2", "m1"]);
}
