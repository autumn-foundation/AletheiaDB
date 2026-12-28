//! A process that dies while it saves a vector index.
//!
//! The save writes the usearch file, then the id mappings. A process that dies
//! between the two leaves vectors that no mapping names. The next vector then
//! took the key of such an orphan, usearch refused it, and
//! `rebuild_vector_index` failed on every open.

use aletheiadb::index::vector::{DistanceMetric, HnswConfig};
use aletheiadb::{AletheiaDB, PropertyMapBuilder};
use std::path::{Path, PathBuf};

const DIMENSIONS: usize = 8;
const SAVED: usize = 40;
const ADDED: usize = 10;

fn vector(i: usize) -> Vec<f32> {
    (0..DIMENSIONS)
        .map(|j| ((i * 31 + j * 17) % 97) as f32 / 97.0 + 0.01)
        .collect()
}

/// Opens `dir`, turns its index on, then adds the nodes of `range`.
fn session(dir: &Path, range: std::ops::Range<usize>) -> AletheiaDB {
    let db = AletheiaDB::open(dir).unwrap();
    db.rebuild_vector_index(
        "embedding",
        HnswConfig::new(DIMENSIONS, DistanceMetric::Cosine),
    )
    .unwrap();
    for i in range {
        let properties = PropertyMapBuilder::new()
            .insert_vector("embedding", &vector(i))
            .build();
        db.create_node("N", properties).unwrap();
    }
    db
}

/// The mapping files of the vector indexes under `dir`.
fn mappings(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else if path
                .file_name()
                .is_some_and(|name| name == "current.usearch.mappings" || name == "mappings.idx")
            {
                found.push(path);
            }
        }
    }
    found
}

/// Saves an index, saves it again with more nodes, then calls `damage` with
/// each mapping file and its bytes from the first save.
fn reopens_after(damage: impl Fn(&Path, &[u8])) {
    let dir = tempfile::tempdir().unwrap();
    drop(session(dir.path(), 0..SAVED));
    let first: Vec<_> = mappings(dir.path())
        .into_iter()
        .map(|path| (std::fs::read(&path).unwrap(), path))
        .collect();
    assert!(!first.is_empty(), "the save writes its mappings");
    drop(session(dir.path(), SAVED..SAVED + ADDED));
    for (bytes, path) in &first {
        damage(path, bytes);
    }

    // The second open reads what the first one saved.
    for _ in 0..2 {
        let db = session(dir.path(), 0..0);
        for i in 0..SAVED + ADDED {
            let hits = db.search_vectors_in("embedding", &vector(i), 1).unwrap();
            let node = db.get_node(hits[0].0).unwrap();
            let found = node.properties.get("embedding").unwrap();
            assert_eq!(found.as_vector().unwrap(), vector(i), "node {i}");
        }
    }
}

#[test]
fn an_index_with_the_mappings_of_an_earlier_save_opens() {
    reopens_after(|path, bytes| std::fs::write(path, bytes).unwrap());
}

#[test]
fn an_index_without_its_mappings_opens() {
    reopens_after(|path, _| std::fs::remove_file(path).unwrap());
}
