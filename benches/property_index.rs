//! Secondary property-index benchmark: scan vs indexed equality lookup.
//!
//! Builds a 100K-node store and measures a **selective** equality lookup
//! (`find_nodes_by_property`) two ways:
//!
//! - `scan`: no index enabled — the pre-existing O(nodes-per-label) full scan.
//! - `indexed`: the same lookup with a secondary equality index enabled — an
//!   O(matches) `DashMap` probe.
//!
//! The point is the asymptotic gap: the scan cost grows with the label
//! population while the indexed probe does not, so the indexed path should be
//! orders of magnitude faster at 100K nodes.
//!
//! It also runs a range query and an `ORDER BY ... LIMIT` with and without an
//! ordered index, and measures what each kind of index adds to an update.

use std::hint::black_box;
use std::sync::Arc;

use aletheiadb::core::property::PropertyValue;
use aletheiadb::core::temporal::time;
use aletheiadb::storage::current::CurrentStorage;
use aletheiadb::{AletheiaDB, PropertyMapBuilder, WriteOps};
use criterion::{Criterion, criterion_group, criterion_main};

const N: usize = 100_000;

/// Build a store of `N` `Person` nodes, each with a unique `email` and a
/// low-cardinality `city`. Returns the store; the index is enabled by the caller
/// so the `scan` and `indexed` cases share identical data.
fn build_store() -> Arc<CurrentStorage> {
    let current = Arc::new(CurrentStorage::new());
    for i in 0..N {
        current
            .create_node(
                "Person",
                PropertyMapBuilder::new()
                    .insert("email", format!("user{i}@example.com"))
                    .insert("city", if i % 2 == 0 { "NYC" } else { "SF" })
                    .build(),
            )
            .expect("create_node");
    }
    current
}

fn bench_property_lookup(c: &mut Criterion) {
    // A selective lookup: exactly one of the 100K nodes matches.
    let needle = PropertyValue::from("user50000@example.com".to_string());

    let scan_store = build_store();

    let indexed_store = build_store();
    indexed_store
        .enable_property_index("Person", "email")
        .expect("enable index");

    let mut group = c.benchmark_group("property_lookup_selective_100k");

    group.bench_function("scan", |b| {
        b.iter(|| {
            black_box(scan_store.find_nodes_by_property(
                black_box("Person"),
                black_box("email"),
                black_box(&needle),
            ))
        });
    });

    group.bench_function("indexed", |b| {
        b.iter(|| {
            black_box(indexed_store.find_nodes_by_property(
                black_box("Person"),
                black_box("email"),
                black_box(&needle),
            ))
        });
    });

    group.finish();
}

/// `N` nodes with a unique `score`, with or without an ordered index on it.
fn build_db(indexed: bool) -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    for chunk in 0..(N / 1_000) {
        db.write(|tx| {
            for i in 0..1_000 {
                // An odd factor spreads the scores over the ids.
                let score = ((chunk * 1_000 + i) * 7_919) % N;
                let props = PropertyMapBuilder::new()
                    .insert("score", i64::try_from(score).unwrap_or(i64::MAX))
                    .build();
                tx.create_node("Item", props)?;
            }
            Ok::<_, aletheiadb::Error>(())
        })
        .expect("create nodes");
    }
    if indexed {
        db.property_index("Item", "score")
            .ordered()
            .enable()
            .expect("enable index");
    }
    db
}

/// A range that keeps 100 nodes, and a top 10, through the whole query path.
fn bench_ordered_queries(c: &mut Criterion) {
    let scan_db = build_db(false);
    let indexed_db = build_db(true);
    let queries = [
        (
            "range_100_of_100k",
            "MATCH (n:Item) WHERE n.score >= 50000 AND n.score < 50100 RETURN n",
        ),
        (
            "top_10_of_100k",
            "MATCH (n:Item) RETURN n ORDER BY n.score DESC LIMIT 10",
        ),
    ];
    for (name, query) in queries {
        let mut group = c.benchmark_group(name);
        group.sample_size(20);
        for (case, db) in [("scan", &scan_db), ("indexed", &indexed_db)] {
            group.bench_function(case, |b| {
                b.iter(|| {
                    db.execute_aql(black_box(query))
                        .and_then(|rows| rows.collect_all())
                        .expect("query")
                });
            });
        }
        group.finish();
    }
}

/// The price of an index: one property update of a node, by index kind.
fn bench_update_cost(c: &mut Criterion) {
    let mut group = c.benchmark_group("indexed_property_update_100k");
    for case in ["none", "equality", "ordered"] {
        let store = build_store();
        match case {
            "equality" => store.enable_property_index("Person", "email"),
            "ordered" => store.enable_ordered_property_index("Person", "email"),
            _ => Ok(()),
        }
        .expect("enable index");
        let id = store.find_nodes_by_property("Person", "email", &"user5@example.com".into())[0];
        let mut i = 0_u64;
        group.bench_function(case, |b| {
            b.iter(|| {
                i += 1;
                let mut node = store.get_node(id).expect("node");
                node.properties = PropertyMapBuilder::new()
                    .insert("email", format!("user{i}@example.org"))
                    .build();
                store.update_node_direct(node, time::now()).expect("update");
            });
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_property_lookup,
    bench_ordered_queries,
    bench_update_cost
);
criterion_main!(benches);
