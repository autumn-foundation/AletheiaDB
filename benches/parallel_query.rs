//! One large query on one core and on all cores.
//!
//! Each query reads every node.
//!
//! ```text
//! cargo bench --bench parallel_query --features cypher
//! ```

use aletheiadb::api::transaction::WriteOps;
use aletheiadb::config::{AletheiaDBConfig, QueryParallelism, WalConfigBuilder};
use aletheiadb::{AletheiaDB, NodeId, PropertyMapBuilder};
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use tempfile::TempDir;

const NODES: usize = 100_000;
const EDGES_PER_NODE: usize = 4;

const QUERIES: [(&str, &str); 7] = [
    ("filter", "MATCH (n:Person) WHERE n.age > 78 RETURN n"),
    (
        "count_hop",
        "MATCH (n:Person)-[:KNOWS]->(m) RETURN COUNT(*)",
    ),
    (
        "count_two_hops",
        "MATCH (n:Person)-[:KNOWS]->(m)-[:KNOWS]->(o) RETURN COUNT(*)",
    ),
    (
        "hop_filter",
        "MATCH (n:Person)-[:KNOWS]->(m) WHERE m.age = 30 RETURN m",
    ),
    (
        "hop_group",
        "MATCH (n:Person)-[:KNOWS]->(m) RETURN m.age, COUNT(*)",
    ),
    ("hop_rows", "MATCH (n:Person)-[:KNOWS]->(m) RETURN m"),
    (
        "hop_top_10",
        "MATCH (n:Person)-[:KNOWS]->(m) RETURN m ORDER BY m.age LIMIT 10",
    ),
];

fn open(parallelism: QueryParallelism) -> (AletheiaDB, TempDir) {
    let dir = TempDir::new().expect("temporary directory");
    let config = AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(dir.path().join("wal"))
                .build(),
        )
        .query_parallelism(parallelism)
        .build();
    let db = AletheiaDB::with_unified_config(config).expect("open database");
    let mut nodes: Vec<NodeId> = Vec::with_capacity(NODES);
    for batch in 0..NODES / 1_000 {
        let created = db.write(|tx| {
            (0..1_000)
                .map(|i| {
                    let n = batch * 1_000 + i;
                    let props = PropertyMapBuilder::new()
                        .insert("name", format!("Person{n}"))
                        .insert("age", (n % 80) as i64)
                        .build();
                    tx.create_node("Person", props)
                })
                .collect::<Result<Vec<_>, _>>()
        });
        nodes.extend(created.expect("create nodes"));
    }
    for batch in nodes.chunks(1_000) {
        db.write(|tx| {
            for node in batch {
                for k in 1..=EDGES_PER_NODE {
                    let target = nodes[(node.as_u64() as usize * 7 + k * 7_919) % NODES];
                    tx.create_edge(*node, target, "KNOWS", Default::default())?;
                }
            }
            Ok::<_, aletheiadb::Error>(())
        })
        .expect("create edges");
    }
    db.compact_adjacency();
    (db, dir)
}

fn rows(db: &AletheiaDB, query: &str) -> usize {
    let results = if query.starts_with("AS OF") {
        db.execute_aql(query)
    } else {
        db.execute_cypher(query)
    };
    results
        .expect("run query")
        .try_fold(0, |count, row| row.map(|_| count + 1))
        .expect("query row")
}

fn parallel_query(c: &mut Criterion) {
    let (one_core, _one_core_dir) = open(QueryParallelism::Off);
    let (all_cores, _all_cores_dir) = open(QueryParallelism::Auto);
    let now = aletheiadb::core::temporal::time::now().wallclock();
    let as_of = format!("AS OF {now}, {now} MATCH (n:Person) WHERE n.age > 78 RETURN n");

    let mut group = c.benchmark_group("parallel_query");
    group.sample_size(10);
    for (name, query) in QUERIES
        .into_iter()
        .chain([("as_of_filter", as_of.as_str())])
    {
        assert_eq!(rows(&one_core, query), rows(&all_cores, query), "{name}");
        for (cores, db) in [("one_core", &one_core), ("all_cores", &all_cores)] {
            group.bench_function(BenchmarkId::new(name, cores), |b| {
                b.iter(|| rows(db, query));
            });
        }
    }
    group.finish();
}

criterion_group!(benches, parallel_query);
criterion_main!(benches);
