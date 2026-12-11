use super::WriteDelta;

#[test]
fn net_counts_saturate() {
    let d = WriteDelta {
        nodes_created: 3,
        nodes_deleted: 1,
        edges_created: 1,
        edges_deleted: 4,
        updates: 0,
    };
    assert_eq!(d.net_nodes_added(), 2);
    assert_eq!(d.net_nodes_removed(), 0);
    assert_eq!(d.net_edges_added(), 0);
    assert_eq!(d.net_edges_removed(), 3);
}

#[test]
fn only_deletes_do_not_grow_storage() {
    let deletes = WriteDelta {
        nodes_deleted: 2,
        edges_deleted: 1,
        ..WriteDelta::default()
    };
    assert!(!deletes.grows_storage());
    assert!(
        WriteDelta {
            updates: 1,
            ..WriteDelta::default()
        }
        .grows_storage()
    );
    assert!(
        WriteDelta {
            edges_created: 1,
            ..WriteDelta::default()
        }
        .grows_storage()
    );
}
