use super::*;
use crate::AletheiaDB;
use crate::api::transaction::WriteOps;
use crate::core::NodeId;
use crate::core::property::{PropertyMap, PropertyMapBuilder};
use crate::storage::index_persistence::IndexPersistenceManager;
use crate::storage::index_persistence::strings::load_string_interner;
use std::path::Path;

fn text(s: &str) -> Arc<str> {
    Arc::from(s)
}

#[test]
fn each_text_has_one_id() {
    let mut table = TextTable::default();
    let a = table.id_of(&text("a")).unwrap();
    let b = table.id_of(&text("b")).unwrap();
    assert_ne!(a, b);
    assert_eq!(table.id_of(&text("a")).unwrap(), a);
    let texts = table.into_file();
    assert_eq!(texts, [text("a"), text("b")]);
    assert_eq!(text_of(&texts, b), Some(&text("b")));
    assert!(is_text_id(a) && is_text_id(b));
}

#[test]
fn an_id_of_the_string_table_or_a_bad_id_has_no_text() {
    let mut table = TextTable::default();
    let last = table.id_of(&text("a")).unwrap();
    let texts = table.into_file();
    assert_eq!(text_of(&texts, 0), None);
    assert_eq!(text_of(&texts, last + 1), None);
    // The id for "no such string" of the string table.
    assert_eq!(text_of(&texts, u32::MAX), None);
    assert!(!is_text_id(u32::MAX) && !is_text_id(0));
}

#[test]
fn a_table_from_a_file_keeps_its_ids_and_can_grow() {
    let mut table = TextTable::from_file(vec![text("a"), text("b"), text("a")]);
    let a = table.id_of(&text("a")).unwrap();
    let c = table.id_of(&text("c")).unwrap();
    assert_eq!(table.id_of(&text("c")).unwrap(), c);
    let texts = table.into_file();
    assert_eq!(texts.len(), 4);
    assert_eq!(text_of(&texts, a), texts.first());
    assert_eq!(text_of(&texts, c), Some(&text("c")));
}

#[test]
fn texts_with_one_hash_keep_their_own_ids() {
    let mut table = TextTable::default();
    // The second text goes past the last hash, to 0. The fourth text has the
    // hash where the second one is.
    let asked = [(u64::MAX, "a"), (u64::MAX, "b"), (u64::MAX, "c"), (0, "d")];
    for _ in 0..2 {
        for (position, (hash, asked)) in asked.iter().enumerate() {
            let id = table.id_with_hash(*hash, &text(asked)).unwrap();
            assert_eq!(text_position(id), Some(position), "{asked}");
        }
    }
    assert_eq!(table.into_file(), asked.map(|(_, asked)| text(asked)));
}

proptest::proptest! {
    /// A table gives each text the position of its first occurrence, as a search
    /// of the whole list does.
    #[test]
    fn a_table_agrees_with_a_search_of_the_list(
        file in proptest::collection::vec("[ab]{0,4}", 0..40),
        asked in proptest::collection::vec("[abc]{0,4}", 0..200),
    ) {
        let mut expected: Vec<Arc<str>> = file.iter().map(|s| text(s)).collect();
        let mut table = TextTable::from_file(expected.clone());
        for asked in asked {
            let asked = text(&asked);
            let position = expected.iter().position(|known| *known == asked);
            let position = position.unwrap_or_else(|| {
                expected.push(Arc::clone(&asked));
                expected.len() - 1
            });
            proptest::prop_assert_eq!(table.id_of(&asked).unwrap(), text_id(position).unwrap());
            proptest::prop_assert_eq!(table.len(), expected.len());
        }
        proptest::prop_assert_eq!(table.into_file(), expected);
    }
}

#[test]
fn a_table_has_no_place_for_the_id_that_means_no_string() {
    assert_eq!(text_id(TEXT_BIT as usize - 2).unwrap(), u32::MAX - 1);
    assert!(text_id(TEXT_BIT as usize - 1).is_err());
}

#[test]
fn equal_texts_share_one_allocation() {
    let known = [text("a"), text("b")];
    let mut texts = [text("b"), text("c")];
    share_texts(&mut texts, &known);
    assert!(Arc::ptr_eq(&texts[0], &known[1]));
    assert_eq!(texts[1].as_ref(), "c");
}

fn with_body(body: &str) -> PropertyMap {
    PropertyMapBuilder::new().insert("body", body).build()
}

fn body(properties: &PropertyMap) -> Option<&str> {
    properties.get("body").and_then(|value| value.as_str())
}

/// Whether the string table of the database in `dir` holds `text`.
fn string_table_holds(dir: &Path, text: &str) -> bool {
    let path = IndexPersistenceManager::new(dir.join("indexes")).interner_path();
    let table = load_string_interner(&path).expect("a string table");
    table.strings.iter().any(|string| string == text)
}

/// Checks the two versions of `node`, that `old` and `new` are not in the live
/// string table, and that the two versions do not hold a text two times.
fn check(db: &AletheiaDB, node: NodeId, old: &str, new: &str) {
    let current = db.get_node(node).unwrap();
    assert_eq!(body(&current.properties), Some(new));
    let history = db.get_node_history(node).unwrap();
    let bodies: Vec<_> = history
        .versions
        .iter()
        .filter_map(|version| body(&version.properties))
        .collect();
    assert!(bodies.contains(&old) && bodies.contains(&new), "{bodies:?}");
    for text in [old, new] {
        assert!(GLOBAL_INTERNER.get_id(text).is_none(), "{text} is interned");
    }
}

/// The text of a property goes in the index files and not in the string table,
/// which would keep it in memory for good.
#[test]
fn a_restart_does_not_put_the_text_of_properties_in_the_string_table() {
    let dir = tempfile::tempdir().unwrap();
    let (old, new) = ("text-table old body", "text-table new body");
    let db = AletheiaDB::open(dir.path()).unwrap();
    let node = db.create_node("TextTableDoc", with_body(old)).unwrap();
    db.write(|tx| tx.update_node(node, with_body(new))).unwrap();
    db.persist_indexes().unwrap();
    drop(db);

    for _ in 0..2 {
        let db = AletheiaDB::open(dir.path()).unwrap();
        check(&db, node, old, new);
        drop(db);
        assert!(!string_table_holds(dir.path(), old));
        assert!(!string_table_holds(dir.path(), new));
    }
}

/// A restore writes index files without a text table, as versions before
/// ADR-0089 did. Their text leaves the string table once the files are saved
/// again and loaded.
#[test]
fn the_text_of_an_older_directory_leaves_the_string_table() {
    let dir = tempfile::tempdir().unwrap();
    let artifact = dir.path().join("backup.albk");
    let (old, new) = ("older-dir old body", "older-dir new body");
    let source = AletheiaDB::new().unwrap();
    let node = source.create_node("OlderDirDoc", with_body(old)).unwrap();
    source
        .write(|tx| tx.update_node(node, with_body(new)))
        .unwrap();
    source.backup(&artifact).unwrap();
    drop(source);

    let target = dir.path().join("restored");
    let db = AletheiaDB::restore_to_data_dir(&artifact, &target).unwrap();
    check(&db, node, old, new);
    db.persist_indexes().unwrap();
    drop(db);

    // The open that loads the new files finds the text unused.
    let db = AletheiaDB::open(&target).unwrap();
    check(&db, node, old, new);
    db.persist_indexes().unwrap();
    drop(db);
    assert!(!string_table_holds(&target, old));
    assert!(!string_table_holds(&target, new));
    let db = AletheiaDB::open(&target).unwrap();
    check(&db, node, old, new);
}
