//! Model-based battle test for the public write/read/time-travel/recovery
//! surface.
//!
//! A random program of transactions (node and edge create, patch, replace,
//! property removal, delete, cascade delete, commit, rollback, reopen) runs
//! against a durable `AletheiaDB` and against a plain in-memory model. After
//! every step the database must agree with the model on:
//!
//! - read-your-writes of entities inside the open transaction (adjacency
//!   reads inside a write transaction are documented as committed-only),
//! - the current state after commit (entities, counts, adjacency),
//! - every earlier committed state, read back through transaction time,
//! - all of the above again after the database is dropped and reopened.

use aletheiadb::core::id::{EdgeId, NodeId};
use aletheiadb::core::property::{PropertyMap, PropertyMapBuilder};
use aletheiadb::{AletheiaDB, GLOBAL_INTERNER, ReadOps, Timestamp, WriteOps, time};
use proptest::prelude::*;
use std::collections::BTreeMap;
use std::path::Path;

type Props = BTreeMap<String, i64>;

#[derive(Debug, Clone, PartialEq)]
struct ModelNode {
    label: String,
    props: Props,
}

#[derive(Debug, Clone, PartialEq)]
struct ModelEdge {
    source: NodeId,
    target: NodeId,
    label: String,
    props: Props,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Model {
    nodes: BTreeMap<NodeId, ModelNode>,
    edges: BTreeMap<EdgeId, ModelEdge>,
}

impl Model {
    fn live_edges_of(&self, node: NodeId) -> Vec<EdgeId> {
        self.edges
            .iter()
            .filter(|(_, e)| e.source == node || e.target == node)
            .map(|(id, _)| *id)
            .collect()
    }

    fn outgoing(&self, node: NodeId) -> Vec<EdgeId> {
        self.edges
            .iter()
            .filter(|(_, e)| e.source == node)
            .map(|(id, _)| *id)
            .collect()
    }

    fn incoming(&self, node: NodeId) -> Vec<EdgeId> {
        self.edges
            .iter()
            .filter(|(_, e)| e.target == node)
            .map(|(id, _)| *id)
            .collect()
    }
}

#[derive(Debug, Clone)]
enum Op {
    CreateNode {
        label: u8,
        props: Vec<(u8, i64)>,
    },
    UpdateNode {
        node: usize,
        props: Vec<(u8, i64)>,
    },
    ReplaceNode {
        node: usize,
        label: u8,
        props: Vec<(u8, i64)>,
    },
    RemoveNodeProp {
        node: usize,
        key: u8,
    },
    DeleteNode {
        node: usize,
    },
    DeleteNodeCascade {
        node: usize,
    },
    CreateEdge {
        source: usize,
        target: usize,
        label: u8,
        props: Vec<(u8, i64)>,
    },
    UpdateEdge {
        edge: usize,
        props: Vec<(u8, i64)>,
    },
    ReplaceEdge {
        edge: usize,
        props: Vec<(u8, i64)>,
    },
    RemoveEdgeProp {
        edge: usize,
        key: u8,
    },
    DeleteEdge {
        edge: usize,
    },
    Commit,
    Rollback,
    Reopen,
}

fn props_strategy() -> impl Strategy<Value = Vec<(u8, i64)>> {
    proptest::collection::vec((0u8..4, -3i64..3), 0..3)
}

fn op_strategy() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0u8..3, props_strategy()).prop_map(|(label, props)| Op::CreateNode { label, props }),
        3 => (any::<usize>(), props_strategy()).prop_map(|(node, props)| Op::UpdateNode { node, props }),
        1 => (any::<usize>(), 0u8..3, props_strategy()).prop_map(|(node, label, props)| Op::ReplaceNode { node, label, props }),
        1 => (any::<usize>(), 0u8..4).prop_map(|(node, key)| Op::RemoveNodeProp { node, key }),
        1 => any::<usize>().prop_map(|node| Op::DeleteNode { node }),
        1 => any::<usize>().prop_map(|node| Op::DeleteNodeCascade { node }),
        4 => (any::<usize>(), any::<usize>(), 0u8..2, props_strategy())
            .prop_map(|(source, target, label, props)| Op::CreateEdge { source, target, label, props }),
        2 => (any::<usize>(), props_strategy()).prop_map(|(edge, props)| Op::UpdateEdge { edge, props }),
        1 => (any::<usize>(), props_strategy()).prop_map(|(edge, props)| Op::ReplaceEdge { edge, props }),
        1 => (any::<usize>(), 0u8..4).prop_map(|(edge, key)| Op::RemoveEdgeProp { edge, key }),
        1 => any::<usize>().prop_map(|edge| Op::DeleteEdge { edge }),
        3 => Just(Op::Commit),
        1 => Just(Op::Rollback),
        1 => Just(Op::Reopen),
    ]
}

fn key(k: u8) -> String {
    format!("k{k}")
}

fn to_props(raw: &[(u8, i64)]) -> Props {
    raw.iter().map(|(k, v)| (key(*k), *v)).collect()
}

fn to_map(props: &Props) -> PropertyMap {
    let mut b = PropertyMapBuilder::new();
    for (k, v) in props {
        b = b.insert(k, *v);
    }
    b.build()
}

fn label_of(interned: aletheiadb::core::interning::InternedString) -> String {
    GLOBAL_INTERNER
        .resolve_with(interned, str::to_string)
        .unwrap_or_default()
}

/// A valid time far in the future: "what did the database believe, at
/// transaction time T, is true now and onwards".
fn far_valid_time() -> Timestamp {
    time::from_secs(4_000_000_000)
}

fn pick<T: Copy>(known: &[T], idx: usize) -> Option<T> {
    if known.is_empty() {
        None
    } else {
        Some(known[idx % known.len()])
    }
}

struct Harness {
    dir: tempfile::TempDir,
    db: Option<AletheiaDB>,
    committed: Model,
    /// Every committed state with the commit timestamp that produced it.
    history: Vec<(Timestamp, Model)>,
    known_nodes: Vec<NodeId>,
    known_edges: Vec<EdgeId>,
}

impl Harness {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = AletheiaDB::open(dir.path()).expect("open");
        Self {
            dir,
            db: Some(db),
            committed: Model::default(),
            history: Vec::new(),
            known_nodes: Vec::new(),
            known_edges: Vec::new(),
        }
    }

    fn db(&self) -> &AletheiaDB {
        self.db.as_ref().expect("db open")
    }

    fn reopen(&mut self) {
        drop(self.db.take());
        // Ids handed out by transactions that never committed are not
        // durable, so a reopened database may hand them out again.
        let history = &self.history;
        self.known_nodes
            .retain(|id| history.iter().any(|(_, snap)| snap.nodes.contains_key(id)));
        self.known_edges
            .retain(|id| history.iter().any(|(_, snap)| snap.edges.contains_key(id)));
        let db = AletheiaDB::open(self.dir.path())
            .unwrap_or_else(|e| panic!("reopen of {} failed: {e}", Path::display(self.dir.path())));
        self.db = Some(db);
    }

    /// Run one transaction worth of ops (up to the next Commit / Rollback /
    /// Reopen) and check the database against the model.
    fn run(&mut self, ops: &[Op]) -> Result<(), TestCaseError> {
        let mut i = 0;
        while i < ops.len() {
            if matches!(ops[i], Op::Reopen) {
                self.reopen();
                self.verify_all("after reopen")?;
                i += 1;
                continue;
            }
            let mut working = self.committed.clone();
            let mut tx = self.db().write_transaction().expect("begin");
            let mut new_nodes = Vec::new();
            let mut new_edges = Vec::new();
            let mut doomed = Vec::new();
            let mut end = None;
            while i < ops.len() {
                let op = ops[i].clone();
                i += 1;
                match op {
                    Op::Commit | Op::Rollback | Op::Reopen => {
                        end = Some(op);
                        break;
                    }
                    _ => {}
                }
                let mut all_nodes = self.known_nodes.clone();
                all_nodes.extend(&new_nodes);
                let mut all_edges = self.known_edges.clone();
                all_edges.extend(&new_edges);
                apply_op(
                    &mut tx,
                    &mut working,
                    &op,
                    &all_nodes,
                    &all_edges,
                    &mut new_nodes,
                    &mut new_edges,
                    &mut doomed,
                )?;
                check_tx_view(&tx, &working, &all_nodes, &op)?;
            }
            match end {
                Some(Op::Rollback) => {
                    tx.rollback().expect("rollback");
                }
                Some(Op::Reopen) => {
                    // Drop an uncommitted transaction, then reopen.
                    drop(tx);
                    new_nodes.clear();
                    new_edges.clear();
                    self.reopen();
                }
                _ if !doomed.is_empty() => {
                    prop_assert!(
                        tx.commit().is_err(),
                        "commit of an edge to a missing endpoint succeeded"
                    );
                }
                _ => {
                    let ts = tx
                        .commit_with_timestamp()
                        .map_err(|e| TestCaseError::fail(format!("commit failed: {e}")))?;
                    if let Some((prev, _)) = self.history.last() {
                        prop_assert!(ts > *prev, "commit timestamps must increase");
                    }
                    self.committed = working;
                    self.history.push((ts, self.committed.clone()));
                    // Ids handed out inside a rolled-back tx are still useful
                    // as "missing" probes; keep them in either case.
                }
            }
            self.known_nodes.extend(new_nodes);
            self.known_edges.extend(new_edges);
            self.verify_all("after transaction")?;
        }
        Ok(())
    }

    fn verify_all(&self, ctx: &str) -> Result<(), TestCaseError> {
        let db = self.db();
        let m = &self.committed;
        prop_assert_eq!(db.node_count(), m.nodes.len(), "{}: node_count", ctx);
        prop_assert_eq!(db.edge_count(), m.edges.len(), "{}: edge_count", ctx);
        for id in &self.known_nodes {
            match (db.get_node(*id), m.nodes.get(id)) {
                (Ok(n), Some(mn)) => {
                    prop_assert_eq!(&label_of(n.label), &mn.label, "{}: label {:?}", ctx, id);
                    prop_assert_eq!(&n.properties, &to_map(&mn.props), "{}: props {:?}", ctx, id);
                }
                (Err(_), None) => {}
                (got, want) => {
                    return Err(TestCaseError::fail(format!(
                        "{ctx}: node {id:?} db={:?} model={want:?}",
                        got.map(|n| n.properties)
                    )));
                }
            }
            let mut out = db.get_outgoing_edges(*id);
            out.sort();
            let mut inc = db.get_incoming_edges(*id);
            inc.sort();
            prop_assert_eq!(out, m.outgoing(*id), "{}: outgoing {:?}", ctx, id);
            prop_assert_eq!(inc, m.incoming(*id), "{}: incoming {:?}", ctx, id);
        }
        for id in &self.known_edges {
            match (db.get_edge(*id), m.edges.get(id)) {
                (Ok(e), Some(me)) => {
                    prop_assert_eq!(e.source, me.source);
                    prop_assert_eq!(e.target, me.target);
                    prop_assert_eq!(&label_of(e.label), &me.label);
                    prop_assert_eq!(
                        &e.properties,
                        &to_map(&me.props),
                        "{}: edge props {:?}",
                        ctx,
                        id
                    );
                }
                (Err(_), None) => {}
                (got, want) => {
                    return Err(TestCaseError::fail(format!(
                        "{ctx}: edge {id:?} db={:?} model={want:?}",
                        got.map(|e| e.properties)
                    )));
                }
            }
        }
        // Time travel: every committed state is still readable at its
        // commit timestamp.
        let vt = far_valid_time();
        for (ts, snap) in &self.history {
            for id in &self.known_nodes {
                let got = db.get_node_at_time(*id, vt, *ts);
                match (got, snap.nodes.get(id)) {
                    (Ok(n), Some(mn)) => {
                        prop_assert_eq!(
                            &n.properties,
                            &to_map(&mn.props),
                            "{}: node {:?} at tx {:?}",
                            ctx,
                            id,
                            ts
                        );
                    }
                    (Err(_), None) => {}
                    (got, want) => {
                        return Err(TestCaseError::fail(format!(
                            "{ctx}: node {id:?} at tx {ts:?} db={:?} model={want:?}",
                            got.map(|n| n.properties)
                        )));
                    }
                }
            }
            for id in &self.known_edges {
                let got = db.get_edge_at_time(*id, vt, *ts);
                match (got, snap.edges.get(id)) {
                    (Ok(e), Some(me)) => {
                        prop_assert_eq!(
                            &e.properties,
                            &to_map(&me.props),
                            "{}: edge {:?} at tx {:?}",
                            ctx,
                            id,
                            ts
                        );
                    }
                    (Err(_), None) => {}
                    (got, want) => {
                        return Err(TestCaseError::fail(format!(
                            "{ctx}: edge {id:?} at tx {ts:?} db={:?} model={want:?}",
                            got.map(|e| e.properties)
                        )));
                    }
                }
            }
            for id in &self.known_nodes {
                let mut out = db.get_outgoing_edges_at_time(*id, vt, *ts);
                out.sort();
                let mut want = snap.outgoing(*id);
                want.sort();
                prop_assert_eq!(out, want, "{}: outgoing {:?} at tx {:?}", ctx, id, ts);
            }
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_op(
    tx: &mut aletheiadb::WriteTransaction,
    m: &mut Model,
    op: &Op,
    nodes: &[NodeId],
    edges: &[EdgeId],
    new_nodes: &mut Vec<NodeId>,
    new_edges: &mut Vec<EdgeId>,
    doomed: &mut Vec<(EdgeId, NodeId, NodeId)>,
) -> Result<(), TestCaseError> {
    match op {
        Op::CreateNode { label, props } => {
            let label = format!("L{label}");
            let props = to_props(props);
            let id = tx
                .create_node(&label, to_map(&props))
                .map_err(|e| TestCaseError::fail(format!("create_node: {e}")))?;
            prop_assert!(!m.nodes.contains_key(&id), "fresh node id reused");
            m.nodes.insert(id, ModelNode { label, props });
            new_nodes.push(id);
        }
        Op::UpdateNode { node, props } => {
            let Some(id) = pick(nodes, *node) else {
                return Ok(());
            };
            let props = to_props(props);
            let r = tx.update_node(id, to_map(&props));
            match m.nodes.get_mut(&id) {
                Some(n) => {
                    prop_assert!(r.is_ok(), "update_node {:?} failed: {:?}", id, r);
                    n.props.extend(props);
                }
                None => prop_assert!(r.is_err(), "update_node on missing {:?} succeeded", id),
            }
        }
        Op::ReplaceNode { node, label, props } => {
            let Some(id) = pick(nodes, *node) else {
                return Ok(());
            };
            let label = format!("L{label}");
            let props = to_props(props);
            let r = tx.replace_node(id, &label, to_map(&props));
            match m.nodes.get_mut(&id) {
                Some(n) => {
                    prop_assert!(r.is_ok(), "replace_node {:?} failed: {:?}", id, r);
                    n.props = props;
                    n.label = label;
                }
                None => prop_assert!(r.is_err(), "replace_node on missing {:?} succeeded", id),
            }
        }
        Op::RemoveNodeProp { node, key: k } => {
            let Some(id) = pick(nodes, *node) else {
                return Ok(());
            };
            let r = tx.remove_node_property(id, &key(*k));
            match m.nodes.get_mut(&id) {
                Some(n) => {
                    prop_assert!(r.is_ok(), "remove_node_property {:?} failed: {:?}", id, r);
                    n.props.remove(&key(*k));
                }
                None => prop_assert!(r.is_err(), "remove_node_property on missing {:?} ok", id),
            }
        }
        Op::DeleteNode { node } => {
            let Some(id) = pick(nodes, *node) else {
                return Ok(());
            };
            if !m.live_edges_of(id).is_empty() {
                // Plain delete would orphan edges by design; covered by the
                // cascade op instead.
                return Ok(());
            }
            let r = tx.delete_node(id);
            if m.nodes.remove(&id).is_some() {
                prop_assert!(r.is_ok(), "delete_node {:?} failed: {:?}", id, r);
            } else {
                prop_assert!(r.is_err(), "delete_node on missing {:?} succeeded", id);
            }
        }
        Op::DeleteNodeCascade { node } => {
            let Some(id) = pick(nodes, *node) else {
                return Ok(());
            };
            let r = tx.delete_node_cascade(id);
            if m.nodes.remove(&id).is_some() {
                prop_assert!(r.is_ok(), "delete_node_cascade {:?} failed: {:?}", id, r);
                doomed.retain(|(_, s, t)| *s != id && *t != id);
                for e in m.live_edges_of(id) {
                    m.edges.remove(&e);
                }
            } else {
                prop_assert!(
                    r.is_err(),
                    "delete_node_cascade on missing {:?} succeeded",
                    id
                );
            }
        }
        Op::CreateEdge {
            source,
            target,
            label,
            props,
        } => {
            let (Some(s), Some(t)) = (pick(nodes, *source), pick(nodes, *target)) else {
                return Ok(());
            };
            let label = format!("E{label}");
            let props = to_props(props);
            let r = tx.create_edge(s, t, &label, to_map(&props));
            if m.nodes.contains_key(&s) && m.nodes.contains_key(&t) {
                let id = r.map_err(|e| TestCaseError::fail(format!("create_edge: {e}")))?;
                prop_assert!(!m.edges.contains_key(&id), "fresh edge id reused");
                m.edges.insert(
                    id,
                    ModelEdge {
                        source: s,
                        target: t,
                        label,
                        props,
                    },
                );
                new_edges.push(id);
            } else if let Ok(id) = r {
                // Endpoint checks run at commit: the whole transaction
                // must now fail to commit, unless a cascade delete of the
                // other endpoint removes the edge first.
                doomed.push((id, s, t));
            }
        }
        Op::UpdateEdge { edge, props } => {
            let Some(id) = pick(edges, *edge) else {
                return Ok(());
            };
            let props = to_props(props);
            let r = tx.update_edge(id, to_map(&props));
            match m.edges.get_mut(&id) {
                Some(e) => {
                    prop_assert!(r.is_ok(), "update_edge {:?} failed: {:?}", id, r);
                    e.props.extend(props);
                }
                None => prop_assert!(r.is_err(), "update_edge on missing {:?} succeeded", id),
            }
        }
        Op::ReplaceEdge { edge, props } => {
            let Some(id) = pick(edges, *edge) else {
                return Ok(());
            };
            let props = to_props(props);
            let r = tx.replace_edge(id, to_map(&props));
            match m.edges.get_mut(&id) {
                Some(e) => {
                    prop_assert!(r.is_ok(), "replace_edge {:?} failed: {:?}", id, r);
                    e.props = props;
                }
                None => prop_assert!(r.is_err(), "replace_edge on missing {:?} succeeded", id),
            }
        }
        Op::RemoveEdgeProp { edge, key: k } => {
            let Some(id) = pick(edges, *edge) else {
                return Ok(());
            };
            let r = tx.remove_edge_property(id, &key(*k));
            match m.edges.get_mut(&id) {
                Some(e) => {
                    prop_assert!(r.is_ok(), "remove_edge_property {:?} failed: {:?}", id, r);
                    e.props.remove(&key(*k));
                }
                None => prop_assert!(r.is_err(), "remove_edge_property on missing {:?} ok", id),
            }
        }
        Op::DeleteEdge { edge } => {
            let Some(id) = pick(edges, *edge) else {
                return Ok(());
            };
            let r = tx.delete_edge(id);
            if m.edges.remove(&id).is_some() {
                prop_assert!(r.is_ok(), "delete_edge {:?} failed: {:?}", id, r);
            } else {
                prop_assert!(r.is_err(), "delete_edge on missing {:?} succeeded", id);
            }
        }
        Op::Commit | Op::Rollback | Op::Reopen => {}
    }
    Ok(())
}

fn check_tx_view(
    tx: &aletheiadb::WriteTransaction,
    m: &Model,
    nodes: &[NodeId],
    op: &Op,
) -> Result<(), TestCaseError> {
    for id in nodes {
        match (tx.get_node(*id), m.nodes.get(id)) {
            (Ok(n), Some(mn)) => {
                prop_assert_eq!(
                    &n.properties,
                    &to_map(&mn.props),
                    "tx view of node {:?} after {:?}",
                    id,
                    op
                );
            }
            (Err(_), None) => {}
            (got, want) => {
                return Err(TestCaseError::fail(format!(
                    "tx view of node {id:?} after {op:?}: db={:?} model={want:?}",
                    got.map(|n| n.properties)
                )));
            }
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 48,
        max_shrink_iters: 2000,
        .. ProptestConfig::default()
    })]

    #[test]
    fn database_matches_model(ops in proptest::collection::vec(op_strategy(), 1..40)) {
        let mut h = Harness::new();
        h.run(&ops)?;
        h.reopen();
        h.verify_all("final reopen")?;
    }
}
