use std::cell::Cell;
use std::time::{Duration, Instant};

use super::*;
use crate::AletheiaDB;
use crate::api::transaction::WriteOps;
use crate::core::namespace::{Namespace, NamespaceScope};
use crate::core::property::PropertyMapBuilder;
use crate::core::vector::DistanceMetric as VectorMetric;
use crate::query::limits::{LimitCounters, QueryResourceLimits};
use crate::query::planner::physical::PhysicalPlan;
use crate::query::{Query, QueryPlanner};

thread_local! {
    /// Trips to the pool that queries of this thread made.
    static POOL_RUNS: Cell<usize> = const { Cell::new(0) };
}

pub(super) fn count_pool_run() {
    POOL_RUNS.with(|runs| runs.set(runs.get() + 1));
}

/// Enough nodes for several rounds on the pool.
const NODES: usize = 40 * CHUNK_IDS;

/// People and a few companies. Values repeat, so sorts and vector searches
/// have ties, and some properties and nodes are missing.
fn graph() -> AletheiaDB {
    let db = AletheiaDB::new().expect("open database");
    let mut nodes = Vec::with_capacity(NODES);
    db.write(|tx| {
        for i in 0..NODES {
            let mut props = PropertyMapBuilder::new()
                .insert("age", (i * 7 % 80) as i64)
                .insert("weight", 0.1 + (i % 1_013) as f64 / 7.0)
                .insert("team", (i % 2) as i64)
                .insert("name", format!("n{}", i % 500));
            if i % 3 == 0 {
                props = props.insert_vector("embedding", &[(i % 17) as f32, 1.0, 2.0]);
            }
            if i % 5 != 0 {
                props = props.insert("grade", (i % 11) as i64);
            }
            let label = if i % 10 == 9 { "Company" } else { "Person" };
            nodes.push(tx.create_node(label, props.build())?);
        }
        Ok::<_, crate::Error>(())
    })
    .expect("create nodes");
    // A transaction holds a limited number of operations.
    for start in (0..NODES).step_by(10_000) {
        db.write(|tx| {
            for i in start..NODES.min(start + 10_000) {
                for k in 0..i % 4 {
                    let target = nodes[(i * 31 + k * 977) % NODES];
                    let props = PropertyMapBuilder::new().insert("since", (i % 30) as i64);
                    tx.create_edge(nodes[i], target, "KNOWS", props.build())?;
                }
            }
            Ok::<_, crate::Error>(())
        })
        .expect("create edges");
    }
    db.write(|tx| {
        for node in nodes.iter().skip(3).step_by(97) {
            tx.delete_node_cascade(*node)?;
        }
        Ok::<_, crate::Error>(())
    })
    .expect("delete nodes");
    // Background compaction must not change the edge order between two reads.
    db.compact_adjacency();
    db
}

fn plan(db: &AletheiaDB, query: Query, parallel: bool) -> PhysicalPlan {
    let mut plan = QueryPlanner::new(Arc::clone(&db.stats), Arc::clone(&db.current))
        .plan(query)
        .expect("plan");
    plan.parallel = parallel;
    plan
}

fn executor(db: &AletheiaDB) -> QueryExecutor {
    QueryExecutor::new(Arc::clone(&db.current), Arc::clone(&db.historical))
}

fn rows(executor: &QueryExecutor, plan: PhysicalPlan) -> Vec<String> {
    executor
        .execute(plan)
        .expect("execute")
        .map(|row| format!("{row:?}"))
        .collect()
}

/// Run `query` on one core and on all, and compare the rows. Returns how many
/// there are.
fn same_rows(db: &AletheiaDB, name: &str, query: &Query, scope: &NamespaceScope) -> usize {
    let run = |parallel| {
        let executor = executor(db).with_namespace_scope(scope.clone());
        let before = POOL_RUNS.get();
        let rows = rows(&executor, plan(db, query.clone(), parallel));
        (rows, POOL_RUNS.get() - before)
    };
    let (expected, serial_runs) = run(false);
    let (found, parallel_runs) = run(true);
    assert_eq!(serial_runs, 0, "{name}");
    assert!(parallel_runs > 0, "{name} did not use the pool");
    assert_eq!(found.len(), expected.len(), "{name}");
    if let Some(i) = (0..found.len()).find(|i| found[*i] != expected[*i]) {
        panic!("{name}, row {i}:\n{}\nnot\n{}", found[i], expected[i]);
    }
    expected.len()
}

fn aql(text: &str) -> Query {
    crate::query::parse_query(text).unwrap_or_else(|e| panic!("{text}: {e}"))
}

#[test]
fn a_query_gives_the_same_rows_in_the_same_order() {
    let db = graph();
    let now = crate::core::temporal::time::now().wallclock();
    let queries = [
        "MATCH (n:Person) WHERE n.age < 30 RETURN n".to_string(),
        "MATCH (n:Person) WHERE n.team = 1 RETURN n ORDER BY n.age".to_string(),
        "MATCH (n:Person)-[:KNOWS]->(m) WHERE n.team = 1 RETURN m".to_string(),
        "MATCH (n:Person) WHERE n.team = 1 AND n.age > 20 RETURN n".to_string(),
        "MATCH (n) WHERE n.age > 70 RETURN n".to_string(),
        "MATCH (n:Person)-[:KNOWS]->(m) RETURN m".to_string(),
        "MATCH (n:Person)<-[:KNOWS]-(m:Company) RETURN m".to_string(),
        "MATCH (n:Person)-[:KNOWS]->(m)-[:KNOWS]->(o) RETURN o".to_string(),
        "MATCH (n:Company)-[:KNOWS*1..3]->(m) RETURN m".to_string(),
        "MATCH (n:Person)-[e:KNOWS]->(m) WHERE e.since > 25 RETURN m".to_string(),
        "MATCH (n:Person)-[:KNOWS]->(m) RETURN m ORDER BY m.age LIMIT 25".to_string(),
        "MATCH (n:Person)-[:KNOWS]->(m) RETURN m ORDER BY m.grade DESC SKIP 7 LIMIT 5000"
            .to_string(),
        "MATCH (n:Person)-[:KNOWS]->(m) RETURN m ORDER BY m.name".to_string(),
        "MATCH (n:Person)-[:KNOWS]->(m) RETURN m SKIP 3000 LIMIT 9000".to_string(),
        "MATCH (n:Person)-[:KNOWS]->(m) RETURN COUNT(*)".to_string(),
        "MATCH (n:Person) WHERE n.age > 1000 RETURN COUNT(*)".to_string(),
        format!("AS OF {now}, {now} MATCH (n:Person) RETURN n"),
        format!("AS OF {now}, {now} MATCH (n:Person)-[:KNOWS]->(m) RETURN m"),
        format!("BETWEEN 0 AND {now} MATCH (n:Person) WHERE n.age = 30 RETURN n"),
    ];
    for text in &queries {
        same_rows(&db, text, &aql(text), &NamespaceScope::All);
    }

    let nodes = db.current.get_all_node_ids();
    let from_list = db.query().start_from(nodes).traverse("KNOWS").build();
    same_rows(&db, "start list", &from_list, &NamespaceScope::All);
}

/// A range of an ordered index splits as the label scan does, so an index does
/// not make a wide range slower.
#[test]
fn an_indexed_range_gives_the_same_rows() {
    let db = graph();
    let queries = [
        "MATCH (n:Person) WHERE n.age < 60 RETURN n",
        "MATCH (n:Person) WHERE n.age >= 70 AND n.team = 1 RETURN n ORDER BY n.name",
        "MATCH (n:Person)-[:KNOWS]->(m) WHERE n.age < 60 RETURN m",
        "MATCH (n:Person) WHERE n.age < 60 RETURN COUNT(*)",
    ];
    let serial = |text: &str| rows(&executor(&db), plan(&db, aql(text), false));
    let scanned = queries.map(serial);
    db.property_index("Person", "age")
        .ordered()
        .enable()
        .expect("index");
    for (text, scanned) in queries.iter().zip(scanned) {
        let explain = plan(&db, aql(text), true).explain();
        assert!(explain.contains("PropertyRangeScan"), "{explain}");
        same_rows(&db, text, &aql(text), &NamespaceScope::All);
        assert_eq!(serial(text), scanned, "{text}");
    }
}

/// The nodes of a value list split in the same way.
#[test]
fn an_indexed_value_list_gives_the_same_rows() {
    let db = graph();
    let grades = "n.grade IN [0, 1, 2, 3, 4, 5]";
    let queries = [
        format!("MATCH (n:Person) WHERE {grades} RETURN n"),
        format!("MATCH (n:Person) WHERE {grades} AND n.team = 1 RETURN n ORDER BY n.name"),
        format!("MATCH (n:Person)-[:KNOWS]->(m) WHERE {grades} RETURN m"),
        format!("MATCH (n:Person) WHERE {grades} RETURN COUNT(*)"),
    ];
    let serial = |text: &str| rows(&executor(&db), plan(&db, aql(text), false));
    let scanned: Vec<_> = queries.iter().map(|text| serial(text)).collect();
    db.property_index("Person", "grade")
        .enable()
        .expect("index");
    for (text, scanned) in queries.iter().zip(scanned) {
        same_rows(&db, text, &aql(text), &NamespaceScope::All);
        assert_eq!(serial(text), scanned, "{text}");
    }
    let explain = plan(&db, aql(&queries[0]), true).explain();
    assert!(explain.contains("PropertyValuesScan"), "{explain}");
}

/// The first nodes that the index of a later node leads to split in the same
/// way, and so does the label scan of a walk that gives up.
#[test]
fn a_pattern_from_a_later_node_gives_the_same_rows() {
    let db = graph();
    let grades = "m.grade IN [1, 2, 3, 4]";
    let queries = [
        format!("MATCH (n:Person)-[:KNOWS]->(m:Company) WHERE {grades} RETURN n, m"),
        format!("MATCH (n)-[:KNOWS]->(m:Company) WHERE {grades} RETURN n ORDER BY n.name LIMIT 9"),
        format!("MATCH (n:Person)-[:KNOWS]->(m:Company) WHERE {grades} RETURN COUNT(*)"),
        "MATCH (n:Person)-[:KNOWS]->(m:Company) WHERE m.team = 1 RETURN n".to_string(),
    ];
    let serial = |text: &str| rows(&executor(&db), plan(&db, aql(text), false));
    let scanned = queries.each_ref().map(|text| serial(text));
    for key in ["team", "grade"] {
        db.property_index("Company", key).enable().expect("index");
    }
    for (text, scanned) in queries.iter().zip(scanned) {
        let explain = plan(&db, aql(text), true).explain();
        assert!(explain.contains("PatternEndScan"), "{explain}");
        same_rows(&db, text, &aql(text), &NamespaceScope::All);
        assert_eq!(serial(text), scanned, "{text}");
    }
}

#[cfg(feature = "cypher")]
#[test]
fn an_aggregate_gives_the_same_values() {
    let db = graph();
    let queries = [
        "MATCH (n:Person) RETURN count(n), sum(n.weight), avg(n.weight), min(n.weight), max(n.grade)",
        "MATCH (n:Person) RETURN n.age, count(*), sum(n.weight), avg(n.age), collect(n.name)",
        "MATCH (n:Person)-[:KNOWS]->(m) RETURN m.grade, count(DISTINCT m.name), sum(DISTINCT m.weight)",
        "MATCH (n:Person)-[:KNOWS]->(m) RETURN m.name, count(*) ORDER BY m.name LIMIT 9",
        "MATCH (n:Person) WHERE n.age > 1000 RETURN sum(n.age), min(n.age)",
        "MATCH (n:Person) WHERE n.age > 1000 RETURN n.age, count(*)",
        "MATCH (n:Person)-[:KNOWS]->(m) RETURN DISTINCT m",
        "MATCH (n:Person) OPTIONAL MATCH (n)-[:KNOWS]->(m:Company) RETURN m",
    ];
    for text in queries {
        let crate::cypher::CypherExecution::Query(query) =
            crate::cypher::plan_cypher(text).unwrap_or_else(|e| panic!("{text}: {e}"))
        else {
            panic!("{text} is not a query");
        };
        same_rows(&db, text, &query, &NamespaceScope::All);
    }
}

/// Vector rankings over a scan, with ties in the score.
#[test]
fn a_vector_ranking_gives_the_same_rows() {
    let db = graph();
    let scan = || {
        Box::new(PhysicalOp::NodeScan {
            label: Some("Person".to_string()),
            estimated_rows: 0,
        })
    };
    let embedding: Arc<[f32]> = Arc::from([3.0, 1.0, 2.0]);
    let rankings = [
        PhysicalOp::ExactVectorSearch {
            input: scan(),
            embedding: Arc::clone(&embedding),
            k: 40,
            property_key: "embedding".to_string(),
            metric: VectorMetric::Cosine,
        },
        PhysicalOp::VectorRerank {
            input: scan(),
            embedding,
            k: 40,
            property_key: Some("embedding".to_string()),
            metric: VectorMetric::Euclidean,
            threshold: None,
            score_alias: Some("score".to_string()),
        },
    ];
    for root in rankings {
        let run = |parallel| {
            let plan = PhysicalPlan {
                root: root.clone(),
                estimated_cost: Default::default(),
                temporal_context: None,
                parallel,
                include_provenance: true,
            };
            rows(&executor(&db), plan)
        };
        let expected = run(false);
        assert_eq!(expected.len(), 40);
        let before = POOL_RUNS.get();
        assert_eq!(run(true), expected, "{}", root.name());
        assert!(POOL_RUNS.get() > before);
    }
}

#[test]
fn a_namespace_scope_holds_in_every_chunk() {
    let db = graph();
    for _ in 0..200 {
        let props = || PropertyMapBuilder::new().insert("age", 100_i64).build();
        db.create_node_in_namespace("Person", props(), "agent")
            .expect("create node");
        db.create_node("Person", props()).expect("create node");
    }
    let scope = NamespaceScope::single(Namespace::new("agent").expect("namespace"));
    let query = aql("MATCH (n:Person) WHERE n.age >= 100 RETURN n");
    assert_eq!(same_rows(&db, "scoped", &query, &scope), 200);
}

/// A caller that reads few rows does not reach the pool.
#[test]
fn a_small_read_stays_on_the_calling_thread() {
    let db = graph();
    let before = POOL_RUNS.get();
    let query = "MATCH (n:Person)-[:KNOWS]->(m) RETURN m LIMIT 10";
    assert_eq!(rows(&executor(&db), plan(&db, aql(query), true)).len(), 10);

    let small = AletheiaDB::new().expect("open database");
    for _ in 0..50 {
        small
            .create_node("Person", Default::default())
            .expect("create node");
    }
    let query = "MATCH (n:Person) WHERE n.age = 1 RETURN COUNT(*)";
    assert_eq!(
        rows(&executor(&small), plan(&small, aql(query), true)).len(),
        1
    );
    let nodes = small.current.get_all_node_ids();
    let from_list = small.query().start_from(nodes).build();
    assert_eq!(
        rows(&executor(&small), plan(&small, from_list, true)).len(),
        50
    );
    assert_eq!(POOL_RUNS.get(), before);
}

/// The cost rule: chunks go to the pool when they take long enough, and when
/// their rows cost more to compute than to pass on.
#[test]
fn cheap_rows_stay_on_the_calling_thread() {
    let db = graph();
    let chunks = |always| {
        let mut plan = plan(&db, aql("MATCH (n:Person)-[]->(m) RETURN m"), always);
        plan.parallel = always;
        let root = plan.root.clone();
        executor(&db)
            .chunks(&root, RowNeeds::of(&plan))
            .expect("in time")
            .expect("chunks")
    };
    let auto = chunks(false);
    assert!(!auto.worth_pool(MIN_CHUNK_TIME - Duration::from_nanos(1), 0));
    assert!(auto.worth_pool(MIN_CHUNK_TIME, 0));
    assert!(auto.worth_pool(MIN_ROW_TIME * 2_000, 2_000));
    assert!(!auto.worth_pool(MIN_ROW_TIME * 2_000, 2_001));
    assert!(chunks(true).worth_pool(Duration::ZERO, 1));
}

/// A missed deadline ends the query with one error and counts once, whatever
/// the number of chunks that noticed it.
#[test]
fn a_missed_deadline_ends_the_query_once() {
    let db = graph();
    for text in [
        "MATCH (n:Person)-[:KNOWS]->(m) WHERE m.age = 1000 RETURN m",
        "MATCH (n:Person)-[:KNOWS]->(m) RETURN COUNT(*)",
        "MATCH (n:Person)-[:KNOWS]->(m) RETURN m ORDER BY m.age LIMIT 5",
    ] {
        let counters = Arc::new(LimitCounters::default());
        let mut executor = executor(&db);
        executor.config.counters = Some(Arc::clone(&counters));
        executor.config.limits = QueryResourceLimits {
            deadline: Some(Instant::now() + Duration::from_millis(2)),
            ..QueryResourceLimits::unlimited()
        };
        let results: Vec<_> = executor
            .execute(plan(&db, aql(text), true))
            .expect("execute")
            .collect();
        assert_eq!(results.len(), 1, "{text}");
        assert!(
            results[0].as_ref().is_err_and(is_resource_exhausted),
            "{text}: {results:?}"
        );
        assert_eq!(counters.snapshot().wall_clock_timeout, 1, "{text}");
    }
}

/// Writers and queries on the pool take turns on the historical lock.
#[test]
fn queries_run_during_writes() {
    let db = graph();
    let now = crate::core::temporal::time::now().wallclock();
    let query = aql(&format!(
        "AS OF {now}, {now} MATCH (n:Person)-[:KNOWS]->(m) RETURN COUNT(*)"
    ));
    let expected = rows(&executor(&db), plan(&db, query.clone(), false));
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| {
                for _ in 0..5 {
                    let found = rows(&executor(&db), plan(&db, query.clone(), true));
                    assert_eq!(found, expected);
                }
            });
        }
        for _ in 0..500 {
            db.create_node("Person", Default::default())
                .expect("create node");
        }
    });
}

#[test]
fn chunks_cover_every_start_node_once() {
    let size = CHUNK_IDS as u64;
    let ranges = StartIds::Range(5..5 + 2 * size + 1).into_chunks();
    let ranges: Vec<_> = ranges
        .into_iter()
        .map(|chunk| match chunk {
            StartIds::Range(ids) => ids,
            StartIds::List(_) => panic!("a range splits into ranges"),
        })
        .collect();
    assert_eq!(
        ranges,
        [
            5..5 + size,
            5 + size..5 + 2 * size,
            5 + 2 * size..6 + 2 * size
        ]
    );
    assert_eq!(StartIds::List(Vec::new()).into_chunks().len(), 1);
}

/// The database setting decides, and one query can ask for the pool anyway.
#[test]
fn the_database_setting_turns_the_pool_off() {
    let mut db = graph();
    let pool_runs = |db: &AletheiaDB, parallel: bool| {
        let mut query = aql("MATCH (n:Person)-[:KNOWS]->(m)-[:KNOWS]->(o) RETURN COUNT(*)");
        query.hints.parallel = parallel;
        let before = POOL_RUNS.get();
        assert_eq!(db.execute_query(query).expect("execute").count(), 1);
        POOL_RUNS.get() - before
    };
    assert!(pool_runs(&db, false) > 0);
    db.query_parallelism = crate::config::QueryParallelism::Off;
    assert_eq!(pool_runs(&db, false), 0);
    assert!(pool_runs(&db, true) > 0);
}
