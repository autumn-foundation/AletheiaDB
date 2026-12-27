//! Issue #4235: a namespace-scoped traversal of the past follows an edge that
//! existed at the requested time and was deleted later.
//!
//! The fixture, with every node in `default` unless noted:
//!
//! ```text
//! far_in -R-> in -R-> hub -R-> out -R-> far_out
//!                     hub -S-> other
//!                     hub -R-> hidden            (edge and node in agent:b)
//!                     hub -R-> behind            (edge in agent:b)
//! ```
//!
//! The scope is `default` and `agent:a`, so `hidden` and `behind` are never
//! reachable.

use aletheiadb::api::transaction::WriteOps;
use aletheiadb::core::id::{EdgeId, NodeId};
use aletheiadb::core::temporal::{Timestamp, time};
use aletheiadb::{AletheiaDB, Namespace, NamespaceScope, PropertyMapBuilder, TraverseDirection};

const DIRECTIONS: [TraverseDirection; 3] = [
    TraverseDirection::Outgoing,
    TraverseDirection::Incoming,
    TraverseDirection::Both,
];

struct Fixture {
    db: AletheiaDB,
    hub: NodeId,
    out: NodeId,
    far_out: NodeId,
    inc: NodeId,
    far_in: NodeId,
    other: NodeId,
    nodes: Vec<NodeId>,
    edges: Vec<EdgeId>,
    /// After the last create and before any later write.
    then: Timestamp,
}

/// A time after every commit so far and before every later one.
fn instant() -> Timestamp {
    let step = || std::thread::sleep(std::time::Duration::from_millis(2));
    step();
    let now = time::now();
    step();
    now
}

fn scope() -> NamespaceScope {
    let ns = |name| Namespace::new(name).expect("namespace");
    NamespaceScope::list(vec![ns("default"), ns("agent:a")]).expect("scope")
}

impl Fixture {
    fn new() -> Self {
        let db = AletheiaDB::new().expect("db");
        let empty = || PropertyMapBuilder::new().build();
        db.create_node_in_namespace("N", empty(), "agent:a")
            .expect("agent:a exists");
        let node = |ns| db.create_node_in_namespace("N", empty(), ns).expect("node");
        let edge = |from, to, label, ns| {
            db.create_edge_in_namespace(from, to, label, empty(), ns)
                .expect("edge")
        };
        let [hub, out, far_out, inc, far_in, other, behind] = [(); 7].map(|()| node("default"));
        let hidden = node("agent:b");
        let edges = vec![
            edge(hub, out, "R", "default"),
            edge(out, far_out, "R", "default"),
            edge(inc, hub, "R", "default"),
            edge(far_in, inc, "R", "default"),
            edge(hub, other, "S", "default"),
            edge(hub, hidden, "R", "agent:b"),
            edge(hub, behind, "R", "agent:b"),
        ];
        let then = instant();
        Self {
            hub,
            out,
            far_out,
            inc,
            far_in,
            other,
            nodes: vec![out, far_out, inc, far_in, other, behind, hidden],
            edges,
            then,
            db,
        }
    }

    /// Delete every edge, and every node but the hub.
    fn delete_all(&self) {
        self.db
            .write(|tx| {
                for &edge in &self.edges {
                    tx.delete_edge(edge)?;
                }
                for &node in &self.nodes {
                    tx.delete_node(node)?;
                }
                Ok::<_, aletheiadb::Error>(())
            })
            .expect("delete");
    }

    fn reach(
        &self,
        label: Option<&str>,
        direction: TraverseDirection,
        depth: usize,
        at: Timestamp,
    ) -> Vec<NodeId> {
        self.db
            .traverse_scoped_as_of_directed(self.hub, label, direction, depth, at, at, &scope())
            .expect("traverse")
    }

    /// The nodes that a traversal at `then` must reach.
    fn expected(
        &self,
        label: Option<&str>,
        direction: TraverseDirection,
        depth: usize,
    ) -> Vec<NodeId> {
        let mut nodes = Vec::new();
        if direction.follows_outgoing() {
            nodes.push(self.out);
            if label.is_none() {
                nodes.push(self.other);
            }
            if depth > 1 {
                nodes.push(self.far_out);
            }
        }
        if direction.follows_incoming() {
            nodes.push(self.inc);
            if depth > 1 {
                nodes.push(self.far_in);
            }
        }
        nodes.sort_unstable();
        nodes
    }

    fn assert_past_is_whole(&self, when: &str) {
        for direction in DIRECTIONS {
            for label in [None, Some("R")] {
                for depth in [1, 2] {
                    assert_eq!(
                        self.reach(label, direction, depth, self.then),
                        self.expected(label, direction, depth),
                        "{when}: {direction:?} {label:?} depth {depth}"
                    );
                }
            }
        }
    }
}

#[test]
fn past_scoped_traverse_follows_edges_deleted_later() {
    let graph = Fixture::new();
    graph.assert_past_is_whole("before the delete");
    graph.delete_all();
    graph.assert_past_is_whole("after the delete");
}

#[test]
fn past_scoped_traverse_after_the_delete_finds_nothing() {
    let graph = Fixture::new();
    graph.delete_all();
    let after = instant();
    for direction in DIRECTIONS {
        for label in [None, Some("R")] {
            assert_eq!(graph.reach(label, direction, 2, after), []);
        }
    }
}

#[test]
fn past_scoped_traverse_with_an_unknown_label_finds_nothing() {
    let graph = Fixture::new();
    graph.delete_all();
    for direction in DIRECTIONS {
        let found = graph.reach(Some("NeverWritten4235"), direction, 2, graph.then);
        assert_eq!(found, []);
    }
}

#[test]
fn outgoing_shorthand_follows_edges_deleted_later() {
    let graph = Fixture::new();
    graph.delete_all();
    let found = graph
        .db
        .traverse_scoped_as_of(graph.hub, Some("R"), 1, graph.then, graph.then, &scope())
        .expect("traverse");
    assert_eq!(found, [graph.out]);
}
