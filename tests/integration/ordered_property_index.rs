//! An index changes how fast a query runs, never what it returns. Each test
//! runs the same queries with and without property indexes, in AQL
//! and Cypher, and compares the rows and their order.

use aletheiadb::core::NodeId;
use aletheiadb::core::namespace::Namespace;
use aletheiadb::core::property::{PropertyMapBuilder, PropertyValue};
use aletheiadb::query::QueryRow;
use aletheiadb::storage::index_persistence::PersistenceConfig;
use aletheiadb::{AletheiaDB, AletheiaDBConfig, NamespaceScope, PropertyIndexKind};
use proptest::prelude::*;

#[derive(Debug, Clone)]
enum Op {
    Create(PropertyValue, u8),
    Set(usize, PropertyValue),
    Delete(usize),
}

/// Values that tie, that compare across `Int` and `Float`, and that do not
/// compare at all. `Null` stands for a node without the property.
fn value() -> impl Strategy<Value = PropertyValue> {
    prop_oneof![
        2 => Just(PropertyValue::Null),
        6 => (-2i64..5).prop_map(PropertyValue::Int),
        3 => (-2i32..5).prop_map(|i| PropertyValue::Float(f64::from(i) / 2.0)),
        1 => Just(PropertyValue::Float(f64::NAN)),
        3 => "[ab]{0,2}".prop_map(|s| PropertyValue::from(s.as_str())),
        1 => any::<bool>().prop_map(PropertyValue::Bool),
        1 => Just(PropertyValue::array(vec![PropertyValue::Int(1)])),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (value(), 0u8..3).prop_map(|(v, g)| Op::Create(v, g)),
        2 => (any::<prop::sample::Index>(), value()).prop_map(|(i, v)| Op::Set(i.index(64), v)),
        1 => any::<prop::sample::Index>().prop_map(|i| Op::Delete(i.index(64))),
    ]
}

fn props(value: &PropertyValue, group: Option<u8>) -> aletheiadb::core::property::PropertyMap {
    let mut props = PropertyMapBuilder::new();
    if !value.is_null() {
        props = props.insert("v", value.clone());
    }
    if let Some(group) = group {
        props = props.insert("g", i64::from(group));
    }
    props.build()
}

fn apply(db: &AletheiaDB, ids: &mut Vec<NodeId>, op: &Op) {
    match op {
        Op::Create(value, group) => {
            ids.push(
                db.create_node("P", props(value, Some(*group)))
                    .expect("create"),
            );
        }
        // A deleted node refuses the write. That is fine here.
        Op::Set(at, value) => {
            if let Some(id) = ids.get(*at) {
                let _ = db.update_node_with_valid_time(*id, props(value, None), None);
            }
        }
        Op::Delete(at) => {
            if let Some(id) = ids.get(*at) {
                let _ = db.delete_node_with_valid_time(*id, None);
            }
        }
    }
}

fn node_ids(rows: Vec<QueryRow>) -> Vec<u64> {
    rows.iter()
        .filter_map(QueryRow::as_node)
        .map(|n| n.id.as_u64())
        .collect()
}

fn run(db: &AletheiaDB, query: &str) -> Vec<u64> {
    let aql = db
        .execute_aql(query)
        .and_then(|rows| rows.collect_all())
        .unwrap_or_else(|e| panic!("AQL {query}: {e}"));
    node_ids(aql)
}

#[cfg(feature = "cypher")]
fn run_cypher(db: &AletheiaDB, query: &str) -> Vec<u64> {
    let rows = db
        .execute_cypher(query)
        .and_then(|rows| rows.collect_all())
        .unwrap_or_else(|e| panic!("Cypher {query}: {e}"));
    node_ids(rows)
}

/// Every query shape an ordered index can answer, and some it must not.
fn queries(literal: &str, limit: usize) -> Vec<String> {
    let mut queries = Vec::new();
    for op in ["<", "<=", ">", ">=", "="] {
        queries.push(format!("MATCH (n:P) WHERE n.v {op} {literal} RETURN n"));
        queries.push(format!(
            "MATCH (n:P) WHERE n.g = 1 AND n.v {op} {literal} RETURN n"
        ));
        queries.push(format!("MATCH (n:P) WHERE NOT n.v {op} {literal} RETURN n"));
        for direction in ["ASC", "DESC"] {
            queries.push(format!(
                "MATCH (n:P) WHERE n.v {op} {literal} RETURN n ORDER BY n.v {direction} LIMIT {limit}"
            ));
        }
    }
    queries.push("MATCH (n:P) WHERE n.v > 0 AND n.v < 2 AND n.v >= 0.5 RETURN n".to_string());
    for direction in ["ASC", "DESC"] {
        for filter in ["", "WHERE n.g = 1 ", "WHERE n.g > 0 "] {
            queries.push(format!(
                "MATCH (n:P) {filter}RETURN n ORDER BY n.v {direction} LIMIT {limit}"
            ));
            queries.push(format!(
                "MATCH (n:P) {filter}RETURN n ORDER BY n.v {direction} SKIP 2 LIMIT {limit}"
            ));
            queries.push(format!(
                "MATCH (n:P) {filter}RETURN n ORDER BY n.v {direction}, n.g DESC LIMIT {limit}"
            ));
        }
    }
    queries
}

/// Lists of values, which both kinds of index answer.
fn list_queries(literal: &str, limit: usize) -> Vec<String> {
    let filters = [
        "n.v IN []".to_string(),
        "n.v IN [null]".to_string(),
        format!("n.v IN [{literal}]"),
        format!("n.v IN [{literal}, 1, 1.0, 0, {literal}]"),
        format!("n.v IN ['b', null, {literal}, true]"),
        format!("NOT n.v IN [{literal}, 'b']"),
        format!("n.v = {literal} OR n.v = 2 OR n.v IN ['a', 0.5]"),
        format!("n.v = {literal} OR n.v IS NULL"),
        format!("n.v = {literal} OR n.g = 2"),
        format!("n.g = 1 AND n.v IN [{literal}, 0]"),
        format!("n.v IN [{literal}, 0, 1] AND n.v IN [1, 2] AND n.v > 0"),
    ];
    let mut queries = Vec::new();
    for filter in filters {
        let start = format!("MATCH (n:P) WHERE {filter} RETURN n");
        queries.push(format!("{start} LIMIT {limit}"));
        queries.push(format!("{start} ORDER BY n.v DESC LIMIT {limit}"));
        queries.push(format!("{start} ORDER BY n.g ASC LIMIT {limit}"));
        queries.push(start);
    }
    queries
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn an_index_does_not_change_the_rows_of_a_value_list(
        before in prop::collection::vec(op(), 0..25),
        after in prop::collection::vec(op(), 0..25),
        literal in prop_oneof![Just("1"), Just("0.5"), Just("-1"), Just("'a'"), Just("true")],
        limit in 0usize..4,
    ) {
        let filled = |kind: Option<PropertyIndexKind>| {
            let db = AletheiaDB::new().expect("db");
            let mut ids = Vec::new();
            for op in &before {
                apply(&db, &mut ids, op);
            }
            match kind {
                Some(PropertyIndexKind::Ordered) => {
                    db.property_index("P", "v").ordered().enable().expect("v");
                    db.property_index("P", "g").ordered().enable().expect("g");
                }
                Some(PropertyIndexKind::Equality) => {
                    db.property_index("P", "v").enable().expect("v");
                }
                None => {}
            }
            for op in &after {
                apply(&db, &mut ids, op);
            }
            db
        };
        let plain = filled(None);
        for kind in [PropertyIndexKind::Equality, PropertyIndexKind::Ordered] {
            let indexed = filled(Some(kind));
            for query in list_queries(literal, limit) {
                prop_assert_eq!(run(&plain, &query), run(&indexed, &query), "AQL {:?} {}", kind, query);
                #[cfg(feature = "cypher")]
                prop_assert_eq!(run_cypher(&plain, &query), run_cypher(&indexed, &query), "Cypher {:?} {}", kind, query);
            }
        }
    }

    #[test]
    fn an_index_does_not_change_the_rows(
        before in prop::collection::vec(op(), 0..25),
        after in prop::collection::vec(op(), 0..25),
        literal in prop_oneof![
            Just("1"), Just("0.5"), Just("-1"), Just("'a'"), Just("'ab'"), Just("true")
        ],
        limit in 0usize..6,
    ) {
        let (plain, indexed) = (AletheiaDB::new().expect("db"), AletheiaDB::new().expect("db"));
        for (db, with_index) in [(&plain, false), (&indexed, true)] {
            let mut ids = Vec::new();
            for op in &before {
                apply(db, &mut ids, op);
            }
            // Half of the writes come before the index and half after.
            if with_index {
                db.property_index("P", "v").ordered().enable().expect("index");
            }
            for op in &after {
                apply(db, &mut ids, op);
            }
        }
        for query in queries(literal, limit) {
            prop_assert_eq!(run(&plain, &query), run(&indexed, &query), "AQL {}", query);
            #[cfg(feature = "cypher")]
            prop_assert_eq!(run_cypher(&plain, &query), run_cypher(&indexed, &query), "Cypher {}", query);
        }
        #[cfg(feature = "cypher")]
        for filter in ["n.v > 0", "n.v <= 1", "1 < n.v", "n.v = 1", "n.v STARTS WITH 'a'"] {
            // Two variables go to the other Cypher evaluator.
            let pairs = format!("MATCH (n:P), (m:P) WHERE {filter} AND m.g = 1 RETURN n.v AS a, m.v AS b");
            let columns = |db: &AletheiaDB| -> Vec<String> {
                db.execute_cypher(&pairs)
                    .and_then(|rows| rows.collect_all())
                    .expect("pairs")
                    .iter()
                    .map(|row| format!("{:?}", row.columns))
                    .collect()
            };
            prop_assert_eq!(columns(&plain), columns(&indexed), "{}", pairs);
        }
    }
}

fn aged(db: &AletheiaDB, ages: impl IntoIterator<Item = i64>) -> Vec<NodeId> {
    ages.into_iter()
        .map(|age| db.create_node("P", props(&age.into(), None)).expect("node"))
        .collect()
}

#[test]
fn a_past_read_does_not_use_the_index() {
    let db = AletheiaDB::new().expect("db");
    let ids = aged(&db, [10, 20, 30]);
    db.property_index("P", "v")
        .ordered()
        .enable()
        .expect("index");
    std::thread::sleep(std::time::Duration::from_millis(5));
    let then = aletheiadb::core::temporal::time::now().wallclock();
    std::thread::sleep(std::time::Duration::from_millis(5));
    db.update_node_with_valid_time(ids[0], props(&99i64.into(), None), None)
        .expect("update");
    let past = |rest: &str| run(&db, &format!("AS OF '{then}' MATCH (n:P) {rest}"));
    assert_eq!(
        past("WHERE n.v > 15 RETURN n"),
        [ids[1].as_u64(), ids[2].as_u64()]
    );
    assert_eq!(past("RETURN n ORDER BY n.v ASC LIMIT 1"), [ids[0].as_u64()]);
    assert_eq!(past("WHERE n.v IN [10, 99] RETURN n"), [ids[0].as_u64()]);
}

#[test]
fn a_limit_counts_rows_of_the_namespace_only() {
    let db = AletheiaDB::new().expect("db");
    aged(&db, 0..50);
    db.property_index("P", "v")
        .ordered()
        .enable()
        .expect("index");
    let own = db
        .create_node_in_namespace("P", props(&40i64.into(), None), "agent")
        .expect("node");
    let rows = db
        .execute_aql_scoped(
            "MATCH (n:P) RETURN n ORDER BY n.v ASC LIMIT 5",
            NamespaceScope::single(Namespace::new("agent").expect("namespace")),
        )
        .and_then(|rows| rows.collect_all())
        .expect("rows");
    assert_eq!(node_ids(rows), [own.as_u64()]);
    let rows = db
        .execute_aql_scoped(
            "MATCH (n:P) WHERE n.v IN [39, 40] RETURN n",
            NamespaceScope::single(Namespace::new("agent").expect("namespace")),
        )
        .and_then(|rows| rows.collect_all())
        .expect("rows");
    assert_eq!(node_ids(rows), [own.as_u64()]);
}

/// The scope filter and the profiler wrap the scan. Neither can say that an
/// unsorted scan is sorted, or hide that a sorted one is.
#[test]
fn a_wrapped_scan_still_gives_the_top_rows() {
    let db = AletheiaDB::new().expect("db");
    // Descending, so the first rows by id are the wrong ones.
    let ids = aged(&db, (0..50).rev());
    let query = "MATCH (n:P) WHERE n.v >= 0 RETURN n ORDER BY n.v ASC LIMIT 2";
    let expected = [ids[49].as_u64(), ids[48].as_u64()];
    for indexed in [false, true] {
        if indexed {
            db.property_index("P", "v")
                .ordered()
                .enable()
                .expect("index");
        }
        let scoped = db
            .execute_aql_scoped(query, NamespaceScope::single(Namespace::default()))
            .and_then(|rows| rows.collect_all())
            .expect("rows");
        assert_eq!(node_ids(scoped), expected, "indexed: {indexed}");
    }
}

/// A `PROFILE` shows that the sort stops the scan.
#[cfg(feature = "cypher")]
#[test]
fn a_profiled_order_scan_stops_early() {
    let db = AletheiaDB::new().expect("db");
    aged(&db, 0..500);
    db.property_index("P", "v")
        .ordered()
        .enable()
        .expect("index");
    let rows = db
        .execute_cypher("PROFILE MATCH (n:P) RETURN n ORDER BY n.v DESC LIMIT 3")
        .and_then(|rows| rows.collect_all())
        .expect("profile");
    let text = format!("{rows:?}");
    assert!(text.contains("PropertyOrderScan"), "{text}");
    assert!(!text.contains("500"), "{text}");
}

fn persistent(dir: &std::path::Path) -> AletheiaDB {
    let mut config = AletheiaDBConfig::default();
    config.wal.wal_dir = dir.join("wal");
    config.persistence = PersistenceConfig {
        enabled: true,
        data_dir: dir.join("indexes"),
        ..PersistenceConfig::default()
    };
    AletheiaDB::with_unified_config(config).expect("open")
}

fn kinds(db: &AletheiaDB) -> Vec<(String, PropertyIndexKind)> {
    let mut kinds: Vec<_> = db
        .list_property_indexes()
        .into_iter()
        .map(|i| (i.property, i.kind))
        .collect();
    kinds.sort_by(|a, b| a.0.cmp(&b.0));
    kinds
}

#[test]
fn indexes_are_there_again_after_a_reopen() {
    let dir = tempfile::tempdir().expect("dir");
    let query = "MATCH (n:P) WHERE n.v > 15 RETURN n ORDER BY n.v DESC LIMIT 5";
    let expected = {
        let db = persistent(dir.path());
        aged(&db, [10, 20, 30]);
        db.property_index("P", "v").ordered().enable().expect("v");
        db.property_index("P", "g").enable().expect("g");
        db.property_index("P", "x").enable().expect("x");
        db.drop_property_index("P", "x").expect("drop");
        // This node is in the WAL only.
        aged(&db, [40]);
        run(&db, query)
    };
    assert_eq!(expected.len(), 3);
    let db = persistent(dir.path());
    let saved = [
        ("g".to_string(), PropertyIndexKind::Equality),
        ("v".to_string(), PropertyIndexKind::Ordered),
    ];
    assert_eq!(kinds(&db), saved);
    assert_eq!(run(&db, query), expected);
    // An application that enables its indexes at each start still works, and
    // does not lose the ordered index.
    db.property_index("P", "v").enable().expect("again");
    assert_eq!(kinds(&db), saved);
}

#[test]
fn a_damaged_list_does_not_stop_the_open() {
    let dir = tempfile::tempdir().expect("dir");
    {
        let db = persistent(dir.path());
        db.property_index("P", "v").enable().expect("index");
    }
    let list = dir.path().join("indexes/property_indexes.dat");
    std::fs::write(&list, b"damaged").expect("write");
    let db = persistent(dir.path());
    assert!(kinds(&db).is_empty());
    assert!(!list.exists(), "the bad list is moved aside");
    db.property_index("P", "v").enable().expect("again");
    assert!(list.exists());
}

#[test]
fn an_index_that_cannot_be_saved_is_not_enabled() {
    let dir = tempfile::tempdir().expect("dir");
    let db = persistent(dir.path());
    db.property_index("P", "v").enable().expect("index");
    // A directory in the place of the list makes the save fail.
    let list = dir.path().join("indexes/property_indexes.dat");
    std::fs::remove_file(&list).expect("remove");
    std::fs::create_dir(&list).expect("block");
    assert!(db.property_index("P", "v").ordered().enable().is_err());
    assert!(db.property_index("P", "g").enable().is_err());
    assert_eq!(kinds(&db), [("v".to_string(), PropertyIndexKind::Equality)]);
}
