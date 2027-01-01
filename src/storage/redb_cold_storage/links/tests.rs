use super::*;
use crate::core::hlc::HybridTimestamp;
use crate::core::id::{EdgeId, NodeId};
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::PropertyMapBuilder;
use crate::core::temporal::TimeRange;
use crate::encryption::cipher::Cipher;
use crate::encryption::factory::{Algorithm, create_cipher};
use crate::storage::cold_store::ColdStore;

fn vid(id: u64) -> VersionId {
    VersionId::new(id).unwrap()
}

fn node(id: u64) -> NodeVersion {
    let time = |wallclock, logical| HybridTimestamp::new(wallclock, logical).unwrap();
    let temporal = BiTemporalInterval::new(
        TimeRange::new(time(10, 1), time(20, 2)).unwrap(),
        TimeRange::new(time(30, 3), time(40, 4)).unwrap(),
    );
    let properties = PropertyMapBuilder::new()
        .insert("text", "a long text ".repeat(100))
        .build();
    let mut version = NodeVersion::new_anchor(
        vid(id),
        NodeId::new(7).unwrap(),
        temporal,
        GLOBAL_INTERNER.intern("Linked").unwrap(),
        properties,
    );
    version.prev_version = Some(vid(900));
    version.next_version = Some(vid(901));
    version
}

fn edge(id: u64) -> EdgeVersion {
    let node = node(id);
    EdgeVersion::new_anchor(
        node.id,
        EdgeId::new(8).unwrap(),
        node.temporal,
        node.label,
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        PropertyMapBuilder::new().insert("w", 1).build(),
    )
}

fn open(dir: &tempfile::TempDir) -> RedbColdStorage {
    RedbColdStorage::with_default_config(dir.path().join("cold.redb")).unwrap()
}

fn cipher(key: u8) -> Arc<dyn Cipher> {
    Arc::from(create_cipher(
        Algorithm::default(),
        &zeroize::Zeroizing::new([key; 32]),
    ))
}

fn links(store: &RedbColdStorage) -> (Vec<NodeVersion>, Vec<EdgeVersion>) {
    let mut found = (vec![], vec![]);
    store
        .for_each_link(|v| found.0.push(v), |v| found.1.push(v))
        .unwrap();
    found
}

fn ids(store: &RedbColdStorage) -> (Vec<u64>, Vec<u64>) {
    let (nodes, edges) = links(store);
    (
        nodes.iter().map(|v| v.id.as_u64()).collect(),
        edges.iter().map(|v| v.id.as_u64()).collect(),
    )
}

/// Remove all links, as in a file from an older AletheiaDB.
fn drop_links(store: &RedbColdStorage) {
    let txn = store.db.begin_write().unwrap();
    for table in [NODE_LINKS_TABLE, EDGE_LINKS_TABLE] {
        txn.open_table(table).unwrap().retain(|_, _| false).unwrap();
    }
    txn.commit().unwrap();
}

fn stored_link(store: &RedbColdStorage, id: u64) -> Vec<u8> {
    let txn = store.db.begin_read().unwrap();
    let table = txn.open_table(NODE_LINKS_TABLE).unwrap();
    table.get(id).unwrap().unwrap().value().to_vec()
}

#[test]
fn a_link_has_everything_but_the_content() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    store.store_batch(&[node(1)], &[edge(2)]).unwrap();
    let (nodes, edges) = links(&store);
    let (n, e) = (&nodes[0], &edges[0]);
    let (stored_n, stored_e) = (node(1), edge(2));
    assert_eq!((n.id, n.node_id), (stored_n.id, stored_n.node_id));
    assert_eq!((n.temporal, n.label), (stored_n.temporal, stored_n.label));
    assert_eq!(n.commit_timestamp, stored_n.commit_timestamp);
    assert_eq!(n.prev_version, stored_n.prev_version);
    assert_eq!(n.next_version, stored_n.next_version);
    assert_eq!((e.id, e.edge_id), (stored_e.id, stored_e.edge_id));
    assert_eq!((e.source, e.target), (stored_e.source, stored_e.target));
    assert_eq!((e.temporal, e.label), (stored_e.temporal, stored_e.label));
    assert_eq!((&n.data, &e.data), (&no_data(), &no_data()));
    assert!(stored_link(&store, 1).len() < 150);
}

#[test]
fn every_way_to_store_and_delete_keeps_the_links() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    store.store_node_version(&node(1)).unwrap();
    store.store_edge_version(&edge(2)).unwrap();
    store
        .store_node_versions_batch(&[node(3), node(1)])
        .unwrap();
    store.store_edge_versions_batch(&[edge(4)]).unwrap();
    store
        .store_batch_with_lsn(&[node(5)], &[edge(6)], LSN(1))
        .unwrap();
    assert_eq!(ids(&store), (vec![1, 3, 5], vec![2, 4, 6]));
    assert!(store.delete_node_version(vid(3)).unwrap());
    assert!(store.delete_edge_version(vid(4)).unwrap());
    assert!(!store.delete_edge_version(vid(4)).unwrap());
    assert_eq!(ids(&store), (vec![1, 5], vec![2, 6]));
}

#[test]
fn a_file_without_links_gets_them() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    // More than one batch.
    let count = FILL_BATCH_SIZE as u64 + 10;
    let nodes: Vec<_> = (1..=count).map(node).collect();
    store.store_batch(&nodes, &[edge(1)]).unwrap();
    drop_links(&store);
    // An older AletheiaDB can also add versions to a file with links.
    store.store_node_version(&node(count + 1)).unwrap();
    let (found_nodes, found_edges) = ids(&store);
    assert_eq!(found_nodes, (1..=count + 1).collect::<Vec<_>>());
    assert_eq!(found_edges, [1]);
    assert_eq!(links(&store).0[0].prev_version, Some(vid(900)));
}

#[test]
fn a_key_change_covers_the_links() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    store.store_batch(&[node(1)], &[edge(2)]).unwrap();
    let plain = stored_link(&store, 1);

    store.wrap_plaintext_cold_values(&cipher(1), 1).unwrap();
    store
        .install_cold_keyring(ColdKeyring::single_versioned(cipher(1), 1))
        .unwrap();
    assert_eq!(parse_cold_wrapper(&stored_link(&store, 1)).unwrap().0, 1);
    assert_eq!(ids(&store), (vec![1], vec![2]));

    store.install_cold_generation(2, cipher(2)).unwrap();
    let stats = store.reencrypt_cold_values(2).unwrap();
    assert_eq!(stats.values_rewrapped, 2, "a link is not a version");
    store.retire_cold_generations(2).unwrap();
    assert_eq!(parse_cold_wrapper(&stored_link(&store, 1)).unwrap().0, 2);
    store.store_node_version(&node(3)).unwrap();
    assert_eq!(ids(&store), (vec![1, 3], vec![2]));

    store.unwrap_encrypted_cold_values().unwrap();
    store.uninstall_cold_keyring();
    assert_eq!(stored_link(&store, 1), plain);
    assert_eq!(ids(&store), (vec![1, 3], vec![2]));
}

fn put_link(store: &RedbColdStorage, key: u64, link: &NodeVersion) {
    let txn = store.db.begin_write().unwrap();
    let mut table = txn.open_table(NODE_LINKS_TABLE).unwrap();
    table.insert(key, link.encode().as_slice()).unwrap();
    drop(table);
    txn.commit().unwrap();
}

#[test]
fn a_link_matches_only_its_own_version() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    store.store_batch(&[node(1)], &[edge(2)]).unwrap();
    let cold: &dyn ColdStore = &store;
    assert!(cold.node_link_matches(&node(1)).unwrap());
    assert!(cold.edge_link_matches(&edge(2)).unwrap());
    assert!(!cold.node_link_matches(&node(3)).unwrap(), "no link");
    assert!(!cold.edge_link_matches(&edge(3)).unwrap(), "no link");

    let mut forged = node(1).to_link();
    forged.prev_version = None;
    put_link(&store, 1, &forged);
    assert!(!store.node_link_matches(&node(1)).unwrap());
}

#[test]
fn a_link_under_the_id_of_another_version_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    store.store_batch(&[node(1), node(2)], &[]).unwrap();
    put_link(&store, 2, &node(1).to_link());
    let error = store.for_each_link(|_| {}, |_| {}).unwrap_err();
    assert!(error.to_string().contains("under the id 2"), "{error}");
}
