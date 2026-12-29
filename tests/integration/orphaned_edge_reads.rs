//! Issue #4263: a read next to an orphaned edge skips the deleted node.
//!
//! A plain `delete_node` keeps the edges of the node. The fixture deletes
//! `gone`:
//!
//! ```text
//! hub -K-> gone -K-> behind
//! hub -K-> live -K-> far
//! ```
//!
//! The oracle is the same statement `AS OF` now.

use aletheiadb::api::transaction::WriteOps;
use aletheiadb::core::id::NodeId;
use aletheiadb::core::property::{PropertyMapBuilder, PropertyValue};
use aletheiadb::core::temporal::{Timestamp, time};
use aletheiadb::query::QueryBuilder;
use aletheiadb::query::executor::QueryRow;
use aletheiadb::{AletheiaDB, Namespace};

struct Fixture {
    db: AletheiaDB,
    hub: NodeId,
    gone: NodeId,
    live: NodeId,
    behind: NodeId,
    far: NodeId,
    /// After the creates and before the delete.
    before: Timestamp,
}

/// A time after every commit so far and before every later one.
fn instant() -> Timestamp {
    let step = || std::thread::sleep(std::time::Duration::from_millis(2));
    step();
    let now = time::now();
    step();
    now
}

impl Fixture {
    fn new() -> Self {
        let db = AletheiaDB::new().expect("db");
        let node = |label: &str| {
            db.create_node(label, PropertyMapBuilder::new().build())
                .expect("node")
        };
        let [hub, gone, live, behind, far] = ["Hub", "N", "N", "N", "N"].map(node);
        for (source, target) in [(hub, gone), (hub, live), (gone, behind), (live, far)] {
            let props = PropertyMapBuilder::new().insert("w", 1i64).build();
            db.create_edge(source, target, "K", props).expect("edge");
        }
        let before = instant();
        db.write(|tx| tx.delete_node(gone)).expect("delete");
        Self {
            db,
            hub,
            gone,
            live,
            behind,
            far,
            before,
        }
    }

    fn aql(&self, query: &str) -> Vec<QueryRow> {
        self.db
            .execute_aql(query)
            .and_then(|rows| rows.collect_all())
            .unwrap_or_else(|e| panic!("{query}: {e}"))
    }
}

fn nodes(rows: &[QueryRow]) -> Vec<NodeId> {
    let mut ids: Vec<NodeId> = rows.iter().filter_map(|r| r.entity.node_id()).collect();
    ids.sort_unstable();
    ids
}

fn as_of(at: Timestamp) -> String {
    format!("AS OF '{}'", time::to_iso8601(at))
}

#[test]
fn a_hop_skips_the_deleted_node_and_agrees_with_as_of_now() {
    let f = Fixture::new();
    let now = as_of(instant());
    let cases = [
        ("MATCH (x:Hub)-[:K]->(y) RETURN y", vec![f.live]),
        ("MATCH (x:Hub)-[]->(y) RETURN y", vec![f.live]),
        ("MATCH (x:Hub)-[:K]-(y) RETURN y", vec![f.live]),
        (
            "MATCH (x:N)<-[:K]-(y) RETURN y",
            vec![f.hub, f.live], // into `live` and into `far`, not into `behind`
        ),
        (
            "MATCH (x:Hub)-[e:K]->(y) WHERE e.w = 1 RETURN y",
            vec![f.live],
        ),
        ("MATCH (x:Hub)-[:K]->(y)-[:K]->(z) RETURN z", vec![f.far]),
        // The far side of a deleted node is not reached through it.
        ("MATCH (x:Hub)-[:K*1..2]->(y) RETURN y", vec![f.live, f.far]),
        ("MATCH (x:Hub)-[:K*2..2]->(y) RETURN y", vec![f.far]),
        (
            "MATCH (x:Hub)-[:K*0..2]->(y) RETURN y",
            vec![f.hub, f.live, f.far],
        ),
    ];
    for (query, want) in cases {
        assert_eq!(nodes(&f.aql(query)), want, "{query}");
        let past = format!("{now} {query}");
        assert_eq!(nodes(&f.aql(&past)), want, "{past}");
    }
}

#[test]
fn a_count_leaves_out_the_deleted_node() {
    let f = Fixture::new();
    let rows = f.aql("MATCH (x:Hub)-[:K]->(y) RETURN COUNT(*)");
    let Some([(_, PropertyValue::Int(count))]) = rows[0].columns.as_deref() else {
        panic!("not a count row: {:?}", rows[0]);
    };
    assert_eq!(*count, 1);
}

#[test]
fn a_read_before_the_delete_still_reaches_everything() {
    let f = Fixture::new();
    let hops = |depth| {
        let query = QueryBuilder::new()
            .start(f.hub)
            .traverse_n("K", depth)
            .as_of(f.before, f.before)
            .build();
        nodes(
            &f.db
                .execute_query(query)
                .and_then(|rows| rows.collect_all())
                .expect("query"),
        )
    };
    assert_eq!(hops(1), vec![f.gone, f.live]);
    assert_eq!(hops(2), vec![f.behind, f.far]);
}

#[test]
fn a_wider_namespace_does_not_turn_rows_into_an_error() {
    let f = Fixture::new();
    let hop = |depth| QueryBuilder::new().start(f.hub).traverse_n("K", depth);
    let run = |query| {
        nodes(
            &f.db
                .execute_query(query)
                .and_then(|rows| rows.collect_all())
                .expect("query"),
        )
    };
    for (depth, want) in [(1, vec![f.live]), (2, vec![f.far])] {
        let default = Namespace::new("default").expect("namespace");
        assert_eq!(run(hop(depth).in_namespace(default).build()), want);
        assert_eq!(run(hop(depth).in_all_namespaces().build()), want);
        assert_eq!(run(hop(depth).parallel().build()), want);
    }
}

#[cfg(feature = "cypher")]
#[test]
fn cypher_skips_the_deleted_node() {
    let f = Fixture::new();
    for (query, want) in [
        ("MATCH (x:Hub)-[:K]->(y) RETURN y", vec![f.live]),
        ("MATCH (x:Hub)-[:K*1..2]->(y) RETURN y", vec![f.live, f.far]),
        (
            "MATCH (x:Hub) OPTIONAL MATCH (x)-[:K]->(y) RETURN y",
            vec![f.live],
        ),
    ] {
        let rows =
            f.db.execute_cypher(query)
                .and_then(|rows| rows.collect_all())
                .unwrap_or_else(|e| panic!("{query}: {e}"));
        assert_eq!(nodes(&rows), want, "{query}");
    }
}
