use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::core::temporal::Timestamp;
use crate::core::version::VersionMetadata;
use crate::storage::sorted_files::record::Key;

fn name(text: &str) -> InternedString {
    GLOBAL_INTERNER.intern(text).unwrap()
}

fn node() -> Node {
    Node {
        id: NodeId::new(7).unwrap(),
        label: name("incremental label"),
        properties: PropertyMapBuilder::new()
            .insert("incremental key", "some text")
            .build(),
        current_version: VersionId::new(9).unwrap(),
        metadata: VersionMetadata {
            created_by_tx: crate::core::id::TxId::new(0),
            commit_timestamp: Some(Timestamp::from(0)),
        },
    }
}

/// The record of [`node`], and the names it needs.
fn written() -> (Vec<u8>, Names) {
    let mut names = Names::default();
    let mut writer = RecordWriter {
        names: &mut names,
        buffer: bitcode::Buffer::new(),
    };
    let value = writer.node(&node()).unwrap();
    (value, names)
}

fn read(value: Option<Vec<u8>>, live: HashMap<u32, u32>) -> Result<DecodedChunk<PersistedNode>> {
    let reader = RecordReader {
        live,
        shared: DashSet::new(),
    };
    let key = Key::current(Kind::Node, 7);
    reader.decode_chunk(&[Record { key, value }])
}

fn live_ids(names: &Names) -> HashMap<u32, u32> {
    names.numbers.iter().map(|(live, n)| (*n, *live)).collect()
}

#[test]
fn a_record_reads_back_with_live_name_ids_and_its_own_text() {
    let (value, names) = written();
    // Its numbers are its own, and small.
    assert_eq!((names.next, names.unsaved.len()), (2, 2));
    let chunk = read(Some(value), live_ids(&names)).unwrap();
    let item = &chunk.items[0];
    assert_eq!((item.id, item.version_id), (7, 9));
    assert_eq!(item.label_idx, name("incremental label").as_u32());
    assert_eq!(chunk.texts, [Arc::from("some text")]);
}

#[test]
fn a_record_that_cannot_be_read_is_an_error() {
    let (value, names) = written();
    assert!(read(None, live_ids(&names)).is_err());
    assert!(read(Some(vec![]), live_ids(&names)).is_err());
    assert!(read(Some(value[..value.len() - 1].to_vec()), live_ids(&names)).is_err());
    // It names a label that has no record.
    assert!(read(Some(value.clone()), HashMap::new()).is_err());
    let mut newer = value;
    newer[0] = RECORD_VERSION + 1;
    assert!(matches!(
        read(Some(newer), live_ids(&names)),
        Err(IndexPersistenceError::UnsupportedVersion { .. })
    ));
}

#[test]
fn a_switch_that_would_drop_a_node_is_refused() {
    let copy = |nodes: Vec<(NodeId, Option<Node>)>| ChangesCopy {
        nodes,
        edges: vec![],
        node_versions: vec![],
        edge_versions: vec![],
        counts: (1, 0),
        version_counts: (1, 0),
        marks: None,
    };
    let id = node().id;
    assert!(check_complete(&copy(vec![(id, Some(node()))])).is_ok());
    assert!(check_complete(&copy(vec![(id, None)])).is_err());
    assert!(check_complete(&copy(vec![])).is_err());
}

#[test]
fn each_file_of_a_save_alone_shows_that_there_was_one() {
    let dir = tempfile::tempdir().unwrap();
    let manager = IndexPersistenceManager::new(dir.path());
    assert!(!manager.has_index_files());
    let mut files = vec![
        manager.manifest_path(),
        manager.interner_path(),
        manager.sorted_path().join(MANIFEST),
    ];
    files.extend(manager.full_files());
    for file in files {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"x").unwrap();
        assert!(manager.has_index_files(), "{}", file.display());
        std::fs::remove_file(&file).unwrap();
    }
    assert!(!manager.has_index_files());
}
