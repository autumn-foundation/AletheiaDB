//! The scoped and parameterised query entry points of `AletheiaDB`
//! (Issue #3948): each kind of Cypher plan (query, rows, multi-pattern,
//! mutation, EXPLAIN, PROFILE) through the parameterised and the scoped
//! paths, AQL with a programmatic scope, and the hybrid time-travel helpers.

#![cfg(feature = "cypher")]

use std::collections::HashMap;

use aletheiadb::AletheiaDB;
use aletheiadb::core::error::Error;
use aletheiadb::core::namespace::{Namespace, NamespaceError, NamespaceScope};
use aletheiadb::core::property::PropertyMapBuilder;
use aletheiadb::core::temporal::time;
use aletheiadb::cypher::CypherParameterValue;
use aletheiadb::index::vector::temporal::{
    RetentionPolicy, SnapshotStrategy, TemporalVectorConfig,
};
use aletheiadb::index::vector::{DistanceMetric, HnswConfig};
use aletheiadb::query::executor::{EntityResult, QueryResults};

fn person(name: &str) -> aletheiadb::core::property::PropertyMap {
    PropertyMapBuilder::new().insert("name", name).build()
}

/// Rows of a result, failing the test on an execution error.
fn rows(results: QueryResults) -> Vec<aletheiadb::query::executor::QueryRow> {
    results.collect_all().expect("collect rows")
}

/// The `name` of each node row, sorted.
fn names(results: QueryResults) -> Vec<String> {
    let mut out: Vec<String> = rows(results)
        .into_iter()
        .filter_map(|row| match row.entity {
            EntityResult::Node(n) => n
                .get_property("name")
                .and_then(|v| v.as_str().map(str::to_owned)),
            _ => None,
        })
        .collect();
    out.sort();
    out
}

fn err(result: aletheiadb::core::error::Result<QueryResults>) -> Error {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(e) => e,
    }
}

fn scope(name: &str) -> NamespaceScope {
    NamespaceScope::Single(Namespace::new(name).expect("namespace"))
}

/// Alice and Bob in `team`, Carol in the default namespace.
fn team_db() -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    db.create_node_in_namespace("Person", person("Alice"), "team")
        .expect("alice");
    db.create_node_in_namespace("Person", person("Bob"), "team")
        .expect("bob");
    db.create_node("Person", person("Carol")).expect("carol");
    db
}

#[test]
fn aql_scoped_reads_only_the_scope_and_rejects_a_conflicting_clause() {
    let db = team_db();
    let all = names(
        db.execute_aql_scoped("MATCH (n:Person) RETURN n", NamespaceScope::All)
            .expect("all"),
    );
    assert_eq!(all, ["Alice", "Bob", "Carol"]);
    let team = names(
        db.execute_aql_scoped("MATCH (n:Person) RETURN n", scope("team"))
            .expect("team"),
    );
    assert_eq!(team, ["Alice", "Bob"]);

    // An explicit scope is a ceiling that an in-query clause must match.
    let conflict = err(db.execute_aql_scoped(
        "USE NAMESPACE 'other' MATCH (n:Person) RETURN n",
        scope("team"),
    ));
    assert!(
        matches!(conflict, Error::Namespace(NamespaceError::ScopeConflict)),
        "{conflict:?}"
    );
    let unknown = err(db.execute_aql_scoped("MATCH (n:Person) RETURN n", scope("nope")));
    assert!(
        matches!(unknown, Error::Namespace(NamespaceError::NotFound { .. })),
        "{unknown:?}"
    );
}

#[test]
fn cypher_with_params_runs_every_plan_kind() {
    let db = team_db();
    let mut params = HashMap::new();
    params.insert(
        "name".to_string(),
        CypherParameterValue::String("Alice".into()),
    );

    // Query.
    let found = names(
        db.execute_cypher_with_params(
            "MATCH (n:Person) WHERE n.name = $name RETURN n",
            params.clone(),
        )
        .expect("query"),
    );
    assert_eq!(found, ["Alice"]);

    // Rows: a scalar UNWIND carries no entity.
    let unwound = rows(
        db.execute_cypher_with_params("UNWIND [1, 2, 3] AS x RETURN x", HashMap::new())
            .expect("unwind"),
    );
    assert_eq!(unwound.len(), 3);

    // Mutation, then the created node reads back.
    let mut create = HashMap::new();
    create.insert(
        "name".to_string(),
        CypherParameterValue::String("Dave".into()),
    );
    db.execute_cypher_with_params("CREATE (n:Person {name: $name})", create)
        .expect("create");
    assert!(
        names(
            db.execute_cypher("MATCH (n:Person) RETURN n")
                .expect("read")
        )
        .contains(&"Dave".to_string())
    );

    // EXPLAIN and PROFILE each return one plan row.
    for prefix in ["EXPLAIN", "PROFILE"] {
        let plan = rows(
            db.execute_cypher_with_params(
                &format!("{prefix} MATCH (n:Person) WHERE n.name = $name RETURN n"),
                params.clone(),
            )
            .expect("plan"),
        );
        assert_eq!(plan.len(), 1, "{prefix}");
    }

    // Multi-pattern: two bound variables.
    let alice = db.create_node("Person", person("Eve")).expect("eve");
    let frank = db.create_node("Person", person("Frank")).expect("frank");
    db.create_edge(alice, frank, "KNOWS", PropertyMapBuilder::new().build())
        .expect("edge");
    let pairs = rows(
        db.execute_cypher_with_params(
            "MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.name = $name RETURN a, b",
            {
                let mut p = HashMap::new();
                p.insert(
                    "name".to_string(),
                    CypherParameterValue::String("Eve".into()),
                );
                p
            },
        )
        .expect("multi-pattern"),
    );
    assert_eq!(pairs.len(), 1);
}

#[test]
fn cypher_scoped_entry_points_apply_and_police_the_scope() {
    let db = team_db();
    let mut params = HashMap::new();
    params.insert(
        "label".to_string(),
        CypherParameterValue::String("x".into()),
    );

    let team = names(
        db.execute_cypher_with_params_scoped(
            "MATCH (n:Person) RETURN n",
            params.clone(),
            scope("team"),
        )
        .expect("scoped"),
    );
    assert_eq!(team, ["Alice", "Bob"]);

    // Rows still validate the scope.
    let unknown = err(db.execute_cypher_with_params_scoped(
        "UNWIND [1] AS x RETURN x",
        HashMap::new(),
        scope("nope"),
    ));
    assert!(
        matches!(unknown, Error::Namespace(NamespaceError::NotFound { .. })),
        "{unknown:?}"
    );
    let unwound = rows(
        db.execute_cypher_scoped("UNWIND [1, 2] AS x RETURN x", scope("team"))
            .expect("rows in a known scope"),
    );
    assert_eq!(unwound.len(), 2);

    // A restricting scope is refused for mutations and multi-pattern reads,
    // and allowed with `All`.
    let mutation = err(db.execute_cypher_scoped("CREATE (n:Person {name: 'Zed'})", scope("team")));
    assert!(
        mutation.to_string().contains("mutating Cypher statement"),
        "{mutation}"
    );
    let multi = err(db.execute_cypher_scoped(
        "MATCH (a:Person)-[:KNOWS]->(b:Person) RETURN a, b",
        scope("team"),
    ));
    assert!(
        multi.to_string().contains("multi-variable pattern"),
        "{multi}"
    );
    db.execute_cypher_scoped("CREATE (n:Person {name: 'Zed'})", NamespaceScope::All)
        .expect("unscoped mutation");
    rows(
        db.execute_cypher_scoped(
            "MATCH (a:Person)-[:KNOWS]->(b:Person) RETURN a, b",
            NamespaceScope::All,
        )
        .expect("unscoped multi-pattern"),
    );
}

#[test]
fn hybrid_time_travel_helpers_rank_what_existed_at_the_time() {
    let db = AletheiaDB::new().expect("db");
    let hnsw = HnswConfig::new(3, DistanceMetric::Cosine);
    db.vector_index("embedding")
        .hnsw(hnsw.clone())
        .temporal(TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepN(100),
            max_snapshots: 100,
            full_snapshot_interval: 5,
            hnsw_config: Some(hnsw),
        })
        .enable()
        .expect("vector index");
    let doc = |name: &str, v: [f32; 3]| {
        PropertyMapBuilder::new()
            .insert("name", name)
            .insert_vector("embedding", &v)
            .build()
    };
    let alice = db
        .create_node("Person", doc("Alice", [1.0, 0.0, 0.0]))
        .expect("a");
    let bob = db
        .create_node("Person", doc("Bob", [0.9, 0.1, 0.0]))
        .expect("b");
    db.create_edge(alice, bob, "KNOWS", PropertyMapBuilder::new().build())
        .expect("edge");
    let then = time::now();
    let carol = db
        .create_node("Person", doc("Carol", [1.0, 0.0, 0.0]))
        .expect("c");
    db.create_edge(alice, carol, "KNOWS", PropertyMapBuilder::new().build())
        .expect("edge");

    let similar = names(
        db.find_similar_at_time(&[1.0, 0.0, 0.0], 5, then, then)
            .expect("similar"),
    );
    assert!(similar.contains(&"Alice".to_string()), "{similar:?}");
    assert!(
        !similar.contains(&"Carol".to_string()),
        "Carol did not exist yet: {similar:?}"
    );

    let known = names(
        db.traverse_and_rank_at_time(alice, "KNOWS", &[1.0, 0.0, 0.0], 5, then, then)
            .expect("traverse"),
    );
    assert_eq!(known, ["Bob"]);
    let now = time::now();
    let known_now = names(
        db.traverse_and_rank_at_time(alice, "KNOWS", &[1.0, 0.0, 0.0], 5, now, now)
            .expect("traverse now"),
    );
    assert_eq!(known_now, ["Bob", "Carol"]);
}

/// An `AS OF` traversal follows only the edges that existed at that time,
/// in every direction, with and without a type.
#[test]
fn as_of_traversal_follows_edges_that_existed_then() {
    let db = AletheiaDB::new().expect("db");
    let a = db.create_node("Person", person("a")).expect("a");
    let b = db.create_node("Person", person("b")).expect("b");
    let c = db.create_node("Person", person("c")).expect("c");
    db.create_edge(a, b, "KNOWS", PropertyMapBuilder::new().build())
        .expect("a->b");
    std::thread::sleep(std::time::Duration::from_millis(2));
    let then = time::now().wallclock();
    std::thread::sleep(std::time::Duration::from_millis(2));
    // Created after `then`: invisible to the AS OF traversal.
    db.create_edge(c, b, "KNOWS", PropertyMapBuilder::new().build())
        .expect("c->b");

    for (pattern, past, now) in [
        ("(n)<-[]-(m)", vec!["a"], vec!["a", "c"]),
        ("(n)-[]-(m)", vec!["a", "b"], vec!["a", "b", "b", "c"]),
        ("(n)<-[:KNOWS]-(m)", vec!["a"], vec!["a", "c"]),
        ("(n)-[:KNOWS]-(m)", vec!["a", "b"], vec!["a", "b", "b", "c"]),
    ] {
        let rows = db
            .execute_aql(&format!("AS OF {then} MATCH {pattern} RETURN m"))
            .unwrap_or_else(|e| panic!("`{pattern}`: {e}"));
        assert_eq!(names(rows), past, "`{pattern}` as of before c->b");

        let rows = db
            .execute_aql(&format!("MATCH {pattern} RETURN m"))
            .unwrap_or_else(|e| panic!("`{pattern}`: {e}"));
        assert_eq!(names(rows), now, "`{pattern}` now");
    }
}

/// A label filter reads the node's label at any point of a query. It used to
/// match no node, because the label was looked up as a property (Issue #4118).
#[test]
fn with_label_keeps_the_nodes_with_the_label() {
    let db = AletheiaDB::new().unwrap();
    // A property with the old internal name of the label must not count.
    let decoy = PropertyMapBuilder::new().insert("_label", "A").build();
    let hub = db.create_node("Hub", decoy.clone()).unwrap();
    let a = db
        .create_node("A", PropertyMapBuilder::new().build())
        .unwrap();
    let b = db.create_node("B", decoy).unwrap();
    for target in [a, b] {
        db.create_edge(hub, target, "HAS", PropertyMapBuilder::new().build())
            .unwrap();
    }
    let ids = |rows: aletheiadb::query::executor::QueryResults| -> Vec<_> {
        rows.map(|row| row.unwrap().entity.node_id().unwrap())
            .collect()
    };

    let scan = db.query().scan(None).with_label("A").execute(&db).unwrap();
    assert_eq!(ids(scan), [a]);
    let hop = |label: &str| {
        db.query()
            .start(hub)
            .traverse("HAS")
            .with_label(label)
            .execute(&db)
            .unwrap()
    };
    assert_eq!(ids(hop("A")), [a]);
    assert_eq!(ids(hop("B")), [b]);
    assert!(ids(hop("never written")).is_empty());

    // AQL turns an inline id into a start node plus a label filter.
    for (label, expected) in [("A", vec![a]), ("B", vec![])] {
        let aql = format!("MATCH (n:{label} {{id: {}}}) RETURN n", a.as_u64());
        assert_eq!(ids(db.execute_aql(&aql).unwrap()), expected, "{aql}");
    }
}
