//! `ORDER BY` resolves a name against the `RETURN` aliases, and refuses a name
//! that nothing defines, in Cypher and AQL (Issue #4074).
//!
//! A bare name used to become a sort on an entity property of that name, so
//! `RETURN n.age AS a ORDER BY a` kept insertion order, and
//! `RETURN n.age AS name ORDER BY name` sorted by `n.name`.

#![cfg(feature = "cypher")]

use aletheiadb::AletheiaDB;
use aletheiadb::api::transaction::WriteRequestOptions;
use aletheiadb::core::property::{PropertyMapBuilder, PropertyValue};
use aletheiadb::core::provenance::Provenance;
use aletheiadb::query::executor::QueryRow;
use proptest::prelude::*;

type Run = fn(&AletheiaDB, &str) -> Result<Vec<QueryRow>, String>;

fn cypher(db: &AletheiaDB, q: &str) -> Result<Vec<QueryRow>, String> {
    db.execute_cypher(q)
        .and_then(|rows| rows.collect_all())
        .map_err(|e| e.to_string())
}

fn aql(db: &AletheiaDB, q: &str) -> Result<Vec<QueryRow>, String> {
    db.execute_aql(q)
        .and_then(|rows| rows.collect_all())
        .map_err(|e| e.to_string())
}

const BOTH: [(&str, Run); 2] = [("cypher", cypher), ("aql", aql)];

/// Insertion order, `name` order and `age` order all differ. Each node has one
/// `KNOWS` edge to a `Q` node.
fn people() -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    for (name, age) in [("Cy", 20), ("Al", 50), ("Bo", 35)] {
        let person = PropertyMapBuilder::new()
            .insert("name", name)
            .insert("age", age)
            .build();
        let person = db.create_node("P", person).expect("person");
        let pet = PropertyMapBuilder::new().insert("grade", 100 - age).build();
        let pet = db.create_node("Q", pet).expect("pet");
        db.create_edge(person, pet, "KNOWS", PropertyMapBuilder::new().build())
            .expect("edge");
    }
    db
}

fn int(value: Option<&PropertyValue>) -> i64 {
    match value {
        Some(PropertyValue::Int(i)) => *i,
        other => panic!("expected an integer, got {other:?}"),
    }
}

/// `key` of each row's node.
fn ints(run: Run, db: &AletheiaDB, q: &str, key: &str) -> Vec<i64> {
    run(db, q)
        .unwrap_or_else(|e| panic!("`{q}`: {e}"))
        .iter()
        .map(|row| int(row.entity.as_node().expect("node").properties.get(key)))
        .collect()
}

/// The computed column `name` of each row.
fn column(run: Run, db: &AletheiaDB, q: &str, name: &str) -> Vec<i64> {
    run(db, q)
        .unwrap_or_else(|e| panic!("`{q}`: {e}"))
        .iter()
        .map(|row| {
            let columns = row.columns.as_ref().expect("columns");
            int(columns.iter().find(|(k, _)| k == name).map(|(_, v)| v))
        })
        .collect()
}

#[test]
fn an_alias_sorts_by_what_it_names() {
    let db = people();
    for (language, run) in BOTH {
        for (tail, expected) in [
            ("RETURN n.age ORDER BY n.age DESC", vec![50, 35, 20]),
            ("RETURN n.age AS a ORDER BY a DESC", vec![50, 35, 20]),
            ("RETURN n.age AS a ORDER BY a", vec![20, 35, 50]),
            ("RETURN n.age AS a ORDER BY a DESC LIMIT 1", vec![50]),
            ("RETURN n.age AS a ORDER BY a SKIP 1 LIMIT 1", vec![35]),
            // The alias wins over a property, a variable and a built-in key
            // of the same name.
            ("RETURN n.age AS name ORDER BY name DESC", vec![50, 35, 20]),
            ("RETURN n.age AS n ORDER BY n DESC", vec![50, 35, 20]),
            (
                "RETURN n.age AS score ORDER BY score DESC",
                vec![50, 35, 20],
            ),
            // Two keys, one of them an alias.
            (
                "RETURN n.age AS a, n.name AS b ORDER BY b, a",
                vec![50, 35, 20],
            ),
            (
                "RETURN DISTINCT n.age AS a ORDER BY a DESC",
                vec![50, 35, 20],
            ),
            // An alias of the entity itself.
            ("RETURN n AS p ORDER BY p.age DESC", vec![50, 35, 20]),
        ] {
            let q = format!("MATCH (n:P) {tail}");
            assert_eq!(ints(run, &db, &q, "age"), expected, "{language}: {q}");
        }
    }
}

#[test]
fn a_name_that_nothing_defines_is_refused() {
    let db = people();
    for (language, run) in BOTH {
        for (tail, named) in [
            ("RETURN n ORDER BY age", "age"),
            ("RETURN n.age ORDER BY age DESC", "age"),
            ("RETURN n.age AS a ORDER BY b", "'b'"),
            ("RETURN n ORDER BY zz.age DESC", "zz"),
            ("RETURN n ORDER BY confidence(zz)", "zz"),
            // An alias with two meanings.
            ("RETURN n.age AS x, n.name AS x ORDER BY x", "more than one"),
            ("RETURN n AS x, n.name AS x ORDER BY x.age", "more than one"),
            // A whole entity has no order.
            ("RETURN n ORDER BY n DESC", "n.<key>"),
            ("RETURN n AS p ORDER BY p", "n.<key>"),
        ] {
            let q = format!("MATCH (n:P) {tail}");
            let Err(message) = run(&db, &q) else {
                panic!("{language}: `{q}` should be refused");
            };
            assert!(message.contains(named), "{language}: `{q}`: {message}");
        }
    }
}

#[test]
fn an_alias_of_a_provenance_accessor_sorts_by_it() {
    let db = AletheiaDB::new().expect("db");
    for (age, confidence) in [(1, 0.5), (2, 0.9), (3, 0.7)] {
        let provenance = Provenance::builder()
            .confidence(confidence)
            .build()
            .expect("provenance");
        db.create_node_with_options(
            "P",
            PropertyMapBuilder::new().insert("age", age).build(),
            WriteRequestOptions::new().with_provenance(provenance),
        )
        .expect("node");
    }
    for (language, run) in BOTH {
        let q = "MATCH (n:P) RETURN n, confidence(n) AS c ORDER BY c DESC LIMIT 2";
        let ages: Vec<i64> = run(&db, q)
            .unwrap_or_else(|e| panic!("{language}: {e}"))
            .iter()
            .map(|row| {
                let bound = row.bindings.as_ref().expect("bindings");
                int(bound[0].1.as_node().expect("node").properties.get("age"))
            })
            .collect();
        assert_eq!(ages, [2, 3], "{language}");
    }
}

#[test]
fn cypher_aggregates_sort_by_output_columns_only() {
    let db = people();
    let q = "MATCH (n:P) RETURN n.age AS a, count(*) AS c ORDER BY";
    for order in ["a DESC", "n.age DESC", "c, a DESC", "COUNT(*), a DESC"] {
        let q = format!("{q} {order}");
        assert_eq!(column(cypher, &db, &q, "a"), [50, 35, 20], "{q}");
    }
    for order in ["zz", "n.name", "sum(n.age)"] {
        let q = format!("{q} {order}");
        assert!(cypher(&db, &q).is_err(), "{q}");
    }
}

#[test]
fn cypher_with_and_optional_match_sort_by_the_variable_they_name() {
    let db = people();
    for (q, expected) in [
        (
            "MATCH (n:P) WITH n AS m ORDER BY m.age DESC LIMIT 2 RETURN m.age AS a ORDER BY a",
            vec![35, 50],
        ),
        // `n` left scope at the WITH, and RETURN defines it again.
        (
            "MATCH (n:P) WITH n AS m RETURN m.age AS n ORDER BY n",
            vec![20, 35, 50],
        ),
    ] {
        assert_eq!(ints(cypher, &db, q, "age"), expected, "{q}");
    }
    let q = "MATCH (n:P) OPTIONAL MATCH (n)-[:KNOWS]->(x) RETURN x.grade AS r ORDER BY r";
    assert_eq!(ints(cypher, &db, q, "grade"), [50, 65, 80]);

    for q in [
        "MATCH (n:P) WITH n ORDER BY age LIMIT 1 RETURN n",
        "MATCH (n:P) WITH n ORDER BY n LIMIT 1 RETURN n",
        "MATCH (n:P) WITH n ORDER BY zz.age LIMIT 1 RETURN n",
        // The row holds `x`, so `n.age` cannot be read from it.
        "MATCH (n:P) OPTIONAL MATCH (n)-[:KNOWS]->(x) RETURN x ORDER BY n.age",
    ] {
        assert!(cypher(&db, q).is_err(), "{q}");
    }
}

#[test]
fn several_variables_sort_by_an_alias() {
    let db = people();
    for (language, run) in BOTH {
        let base = "MATCH (n:P)-[:KNOWS]->(q:Q)";
        for (tail, name) in [
            ("RETURN n.age AS a, q.grade AS r ORDER BY a DESC", "a"),
            ("RETURN n.age AS a, q.grade AS r ORDER BY r", "a"),
            ("RETURN n.age AS q, q.grade AS n ORDER BY n", "q"),
            ("RETURN n AS x, q AS n, n.age AS a ORDER BY x.age DESC", "a"),
        ] {
            let q = format!("{base} {tail}");
            assert_eq!(column(run, &db, &q, name), [50, 35, 20], "{language}: {q}");
        }
        let q = format!("{base} RETURN n.age AS a, q.grade AS r ORDER BY zz");
        let message = run(&db, &q).expect_err("undefined name");
        assert!(message.contains("'zz'"), "{language}: {message}");
        assert!(!message.contains("bare entity"), "{language}: {message}");
    }
}

#[test]
fn a_vector_search_has_no_variable_so_a_bare_name_is_a_property() {
    use aletheiadb::index::vector::{DistanceMetric, HnswConfig};
    let db = AletheiaDB::new().expect("db");
    db.enable_vector_index("embedding", HnswConfig::new(2, DistanceMetric::Cosine))
        .expect("index");
    for (age, x) in [(2, 1.0_f32), (3, 0.9), (1, 0.8)] {
        let props = PropertyMapBuilder::new()
            .insert("age", age)
            .insert_vector("embedding", &[x, 1.0 - x])
            .build();
        db.create_node("P", props).expect("node");
    }
    let base = "SIMILAR TO [1.0, 0.0] LIMIT 3";
    for tail in ["ORDER BY age", "RETURN n.age AS a ORDER BY a"] {
        let q = format!("{base} {tail}");
        assert_eq!(ints(aql, &db, &q, "age"), [1, 2, 3], "{q}");
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// Sorting by an alias gives the rows that sorting by its expression gives.
    #[test]
    fn an_alias_and_its_expression_sort_alike(
        ages in proptest::collection::vec(0_i64..6, 0..12),
        alias in "(a|age|pos|n)",
        descending: bool,
        skip in 0_usize..4,
        limit in 1_usize..6,
    ) {
        let db = AletheiaDB::new().expect("db");
        for (pos, age) in ages.iter().enumerate() {
            let props = PropertyMapBuilder::new()
                .insert("age", *age)
                .insert("pos", i64::try_from(pos).expect("small"))
                .build();
            db.create_node("P", props).expect("node");
        }
        let direction = if descending { "DESC" } else { "ASC" };
        let tail = format!("{direction} SKIP {skip} LIMIT {limit}");
        for (language, run) in BOTH {
            let base = format!("MATCH (n:P) RETURN n.age AS {alias} ORDER BY");
            let by_alias = ints(run, &db, &format!("{base} {alias} {tail}"), "age");
            let mut expected = ages.clone();
            expected.sort_unstable();
            if descending {
                expected.reverse();
            }
            let expected: Vec<i64> = expected.into_iter().skip(skip).take(limit).collect();
            prop_assert_eq!(by_alias, expected, "{}", language);
        }
    }
}
