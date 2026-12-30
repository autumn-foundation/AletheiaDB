//! Saves that write only what changed.
//!
//! With `PersistenceConfig::incremental_saves`, the sorted files in
//! `indexes/sorted/` take the place of `graph/adjacency.idx` and
//! `temporal/versions.idx`. The index manifest keeps its job: it holds the log
//! position that recovery replays from, and it is written after the files.
//!
//! # What changed
//!
//! [`HistoricalStorage`] notes the versions that changed. Every write to a node
//! or edge makes or closes a version of it, and its newest version is always in
//! memory. So the changed nodes and edges are those of the changed versions.
//!
//! # Strings
//!
//! A record carries the text of its string properties. Labels and property keys
//! are [`Kind::Name`] records, which it names by number. So the files need no
//! other file to be read.
//!
//! # Switching
//!
//! [`IndexPersistenceManager::settle_layout`] moves a directory to the layout
//! that the configuration asks for, at open. When both layouts are on disk, a
//! crash stopped a switch. The sorted files are then the complete ones.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use bitcode::{Decode, Encode};
use dashmap::DashSet;
use parking_lot::{Mutex, RwLock, RwLockWriteGuard};
use rayon::prelude::*;

use super::MANIFEST_VERSION_SORTED;
use super::error::{IndexPersistenceError, Result};
use super::formats::{
    GraphIndexData, IndexManifest, PersistedEdge, PersistedNode, TemporalIndexData,
};
use super::graph::{new_graph_index_data, persist_property_map_in};
use super::loader::IndexPersistenceManager;
use super::manifest::load_manifest_with_keyring;
use super::operations::{
    LoadedSnapshot, StateCopy, copy_state, persist_graph_index_from_snapshot,
    persist_temporal_index_from_snapshot,
};
use super::strings::{IdUse, StringIdFields};
use super::temporal::{
    convert_edge_version_in, convert_node_version_in, materialize_version_data_for_persistence,
    needs_sparse_vector_materialization, new_temporal_index_data,
};
use super::texts::{TextTable, text_id, text_position};
use super::tracker::{IndexPart, PersistenceTracker, SaveMark};
use crate::core::error::StorageError;
use crate::core::graph::{Edge, Node};
use crate::core::id::{EdgeId, NodeId, VersionId};
use crate::core::version::{EdgeVersion, FastHashSet, NodeVersion};
use crate::core::{GLOBAL_INTERNER, InternedString};
use crate::storage::current::CurrentStorage;
use crate::storage::historical::HistoricalStorage;
use crate::storage::sorted_files::disk::RealDisk;
use crate::storage::sorted_files::record::{Batch, Kind, Record};
use crate::storage::sorted_files::store::{MANIFEST, SortedStore, View};

/// The format of a record value, in its first byte.
const RECORD_VERSION: u8 = 1;

/// What a record of a node, an edge or a version holds.
#[derive(Encode, Decode)]
struct Stored<T> {
    item: T,
    /// The text of the string properties of `item`.
    texts: Vec<Arc<str>>,
}

/// Which layout this process writes.
#[derive(Default)]
pub(crate) enum Layout {
    /// One graph file and one history file.
    #[default]
    Full,
    /// Sorted files.
    Incremental(Arc<IncrementalSaves>),
    /// Sorted files are on disk, and the next full save replaces them. Until
    /// then no other manifest may be written: it would be ahead of them. `None`
    /// when this process never opened them.
    Leaving(Option<Arc<IncrementalSaves>>),
}

/// The names that records refer to by number.
#[derive(Default)]
struct Names {
    /// The number of each live interner id.
    numbers: HashMap<u32, u32>,
    next: u32,
    /// Names that no save has written yet.
    unsaved: Vec<(u32, Arc<str>)>,
}

impl Names {
    fn number_of(&mut self, live: u32) -> Result<u32> {
        if let Some(number) = self.numbers.get(&live) {
            return Ok(*number);
        }
        let text = GLOBAL_INTERNER
            .resolve_with(InternedString::from_raw(live), |text| {
                Arc::<str>::from(text)
            })
            .ok_or_else(|| {
                IndexPersistenceError::Serialization(format!("no string has the id {live}"))
            })?;
        let number = self.next;
        self.next += 1;
        self.numbers.insert(live, number);
        self.unsaved.push((number, text));
        Ok(number)
    }
}

/// What changed since the last save that succeeded.
#[derive(Default)]
struct Unsaved {
    node_versions: FastHashSet<VersionId>,
    edge_versions: FastHashSet<VersionId>,
}

/// The changes of one save, copied under the locks.
pub(crate) struct ChangesCopy {
    nodes: Vec<(NodeId, Option<Node>)>,
    edges: Vec<(EdgeId, Option<Edge>)>,
    node_versions: Vec<(VersionId, Option<NodeVersion>)>,
    edge_versions: Vec<(VersionId, Option<EdgeVersion>)>,
    /// Nodes and edges in the current state.
    counts: (usize, usize),
    /// Node and edge versions in memory.
    version_counts: (usize, usize),
    marks: Option<[SaveMark; 2]>,
}

/// The sorted files of one directory, and what they lack.
///
/// The caller of [`copy`](Self::copy) and [`save`](Self::save) holds
/// [`IndexPersistenceManager::lock_saves`] from before the one until after the
/// other. The mutexes here are leaves.
pub(crate) struct IncrementalSaves {
    store: SortedStore,
    names: Mutex<Names>,
    unsaved: Mutex<Unsaved>,
}

fn storage_error(what: &str, e: &IndexPersistenceError) -> crate::core::error::Error {
    StorageError::PersistenceError(format!("{what}: {e}")).into()
}

impl IncrementalSaves {
    fn new(store: SortedStore, names: Names) -> Arc<Self> {
        Arc::new(Self {
            store,
            names: Mutex::new(names),
            unsaved: Mutex::default(),
        })
    }

    /// Copy what changed since the last save.
    ///
    /// Readers and writers wait while this takes the list of changes. Only
    /// writers wait for the copy.
    pub(crate) fn copy(
        &self,
        current: &CurrentStorage,
        mut historical: RwLockWriteGuard<'_, HistoricalStorage>,
        tracker: Option<&PersistenceTracker>,
    ) -> crate::core::error::Result<ChangesCopy> {
        let marks = tracker.map(|t| {
            [
                t.start_save(IndexPart::Graph),
                t.start_save(IndexPart::Temporal),
            ]
        });
        let mut unsaved = self.unsaved.lock();
        let (nodes, edges) = historical.take_changes();
        // Keep them until the save is done, so that a failed save loses none.
        unsaved.node_versions.extend(nodes);
        unsaved.edge_versions.extend(edges);
        let history = RwLockWriteGuard::downgrade(historical);
        let _commits = current.snapshot_lock.write();

        let mut nodes = FastHashSet::default();
        let mut node_versions = Vec::with_capacity(unsaved.node_versions.len());
        for id in &unsaved.node_versions {
            let mut version = history.get_node_version(*id).cloned();
            if let Some(version) = &mut version {
                nodes.insert(version.node_id);
                if needs_sparse_vector_materialization(&version.data) {
                    let base = version.prev_version.ok_or_else(|| lacks_base(*id))?;
                    let base = history.reconstruct_node_properties(base)?;
                    version.data =
                        materialize_version_data_for_persistence(&version.data, &base)
                            .map_err(|e| storage_error("Failed to complete a vector change", &e))?;
                }
            }
            node_versions.push((*id, version));
        }
        let mut edges = FastHashSet::default();
        let mut edge_versions = Vec::with_capacity(unsaved.edge_versions.len());
        for id in &unsaved.edge_versions {
            let mut version = history.get_edge_version(*id).cloned();
            if let Some(version) = &mut version {
                edges.insert(version.edge_id);
                if needs_sparse_vector_materialization(&version.data) {
                    let base = version.prev_version.ok_or_else(|| lacks_base(*id))?;
                    let base = history.reconstruct_edge_properties(base)?;
                    version.data =
                        materialize_version_data_for_persistence(&version.data, &base)
                            .map_err(|e| storage_error("Failed to complete a vector change", &e))?;
                }
            }
            edge_versions.push((*id, version));
        }
        Ok(ChangesCopy {
            nodes: nodes
                .into_iter()
                .map(|id| (id, current.node_for_save(id)))
                .collect(),
            edges: edges
                .into_iter()
                .map(|id| (id, current.edge_for_save(id)))
                .collect(),
            node_versions,
            edge_versions,
            counts: (current.node_count(), current.edge_count()),
            version_counts: (
                history.get_node_versions().len(),
                history.get_edge_versions().len(),
            ),
            marks,
        })
    }

    /// Write a copy to one new file.
    pub(crate) fn save(
        &self,
        copy: &ChangesCopy,
        tracker: Option<&PersistenceTracker>,
        lsn: u64,
    ) -> crate::core::error::Result<()> {
        self.write(copy, lsn)
            .map_err(|e| e.into_persist_storage_error("Failed to save the changes"))?;
        *self.unsaved.lock() = Unsaved::default();
        self.names.lock().unsaved.clear();
        if let (Some(tracker), Some(marks)) = (tracker, copy.marks) {
            let (nodes, edges) = copy.counts;
            tracker.update_last_persisted_counts(nodes as u64, edges as u64);
            let (nodes, edges) = copy.version_counts;
            tracker.set_saved_versions(nodes, edges);
            for mark in marks {
                tracker.finish_save(mark, lsn);
            }
        }
        Ok(())
    }

    fn write(&self, copy: &ChangesCopy, lsn: u64) -> Result<()> {
        let mut names = self.names.lock();
        let mut writer = RecordWriter {
            names: &mut names,
            buffer: bitcode::Buffer::new(),
        };
        let mut batch = Batch::default();
        for (id, node) in &copy.nodes {
            let id = id.as_u64();
            match node {
                Some(node) => batch.put_current(Kind::Node, id, writer.node(node)?),
                None => batch.delete_current(Kind::Node, id),
            }
        }
        for (id, edge) in &copy.edges {
            let id = id.as_u64();
            match edge {
                Some(edge) => batch.put_current(Kind::Edge, id, writer.edge(edge)?),
                None => batch.delete_current(Kind::Edge, id),
            }
        }
        for (id, version) in &copy.node_versions {
            match version {
                Some(version) => {
                    let value = writer.record(|texts| convert_node_version_in(version, texts))?;
                    let entity = version.node_id.as_u64();
                    batch.put_version(Kind::NodeVersion, entity, id.as_u64(), value);
                }
                None => self.delete_version(&mut batch, *id)?,
            }
        }
        for (id, version) in &copy.edge_versions {
            match version {
                Some(version) => {
                    let value = writer.record(|texts| convert_edge_version_in(version, texts))?;
                    let entity = version.edge_id.as_u64();
                    batch.put_version(Kind::EdgeVersion, entity, id.as_u64(), value);
                }
                None => self.delete_version(&mut batch, *id)?,
            }
        }
        for (number, text) in &names.unsaved {
            batch.put_name(*number, text);
        }
        // A replica records its position in the log of the primary, and a
        // promotion can put the local position below it. Recovery uses the LSN
        // of the index manifest, so this one only has to grow.
        self.store
            .save(batch, lsn.max(self.store.view().lsn()))
            .map(|_size| ())
    }

    /// A version that left memory is in the cold tier now.
    fn delete_version(&self, batch: &mut Batch, id: VersionId) -> Result<()> {
        // A version that no save wrote needs no marker.
        if let Some((key, _)) = self.store.view().get_version(id.as_u64())? {
            batch.delete_version(key);
        }
        Ok(())
    }

    /// Merge files until there are few. Stops when `go_on` says no.
    pub(crate) fn merge(&self, go_on: &dyn Fn() -> bool) {
        loop {
            match self.store.merge(go_on) {
                Ok(true) => {}
                Ok(false) => return,
                Err(e) => {
                    // The files stay as they are, and the next cycle tries again.
                    return crate::storage::wal::log_wal_diagnostic(&format!(
                        "Background persistence: failed to merge the sorted index files: {e}"
                    ));
                }
            }
        }
    }

    /// Read every record, in the form that the other layout has.
    fn load(store: SortedStore) -> Result<(Arc<Self>, GraphIndexData, TemporalIndexData)> {
        let view = store.view();
        let mut names = Names::default();
        let mut live = HashMap::new();
        for record in view.scan(Kind::Name) {
            let record = record?;
            let bad =
                |_| IndexPersistenceError::Serialization(format!("{:?} is not a name", record.key));
            let number = u32::try_from(record.key.entity).map_err(|e| bad(e.to_string()))?;
            let text = String::from_utf8(record.value.unwrap_or_default())
                .map_err(|e| bad(e.to_string()))?;
            let id = GLOBAL_INTERNER
                .intern(&text)
                .map_err(|e| bad(e.to_string()))?
                .as_u32();
            live.insert(number, id);
            names.numbers.entry(id).or_insert(number);
            names.next = names.next.max(number + 1);
        }

        let reader = RecordReader {
            live,
            shared: DashSet::new(),
        };
        let (graph, history) = rayon::join(
            || -> Result<GraphIndexData> {
                let mut data = new_graph_index_data();
                data.nodes = reader.read(&view, Kind::Node, &mut data.texts)?;
                data.edges = reader.read(&view, Kind::Edge, &mut data.texts)?;
                data.node_count = data.nodes.len() as u64;
                data.edge_count = data.edges.len() as u64;
                Ok(data)
            },
            || -> Result<TemporalIndexData> {
                let mut data = new_temporal_index_data();
                data.node_versions = reader.read(&view, Kind::NodeVersion, &mut data.texts)?;
                data.edge_versions = reader.read(&view, Kind::EdgeVersion, &mut data.texts)?;
                Ok(data)
            },
        );
        let (graph, history) = (graph?, history?);
        Ok((Self::new(store, names), graph, history))
    }
}

fn lacks_base(id: VersionId) -> StorageError {
    StorageError::PersistenceError(format!("version {id} changes a vector of no version"))
}

/// Turns live objects into record values.
struct RecordWriter<'a> {
    names: &'a mut Names,
    buffer: bitcode::Buffer,
}

impl RecordWriter<'_> {
    fn node(&mut self, node: &Node) -> Result<Vec<u8>> {
        self.record(|texts| {
            Ok(PersistedNode {
                id: node.id.as_u64(),
                label_idx: node.label.as_u32(),
                version_id: node.current_version.as_u64(),
                properties: persist_property_map_in(&node.properties, texts)?,
            })
        })
    }

    fn edge(&mut self, edge: &Edge) -> Result<Vec<u8>> {
        self.record(|texts| {
            Ok(PersistedEdge {
                id: edge.id.as_u64(),
                source_id: edge.source.as_u64(),
                target_id: edge.target.as_u64(),
                label_idx: edge.label.as_u32(),
                version_id: edge.current_version.as_u64(),
                properties: persist_property_map_in(&edge.properties, texts)?,
            })
        })
    }

    fn record<T: StringIdFields + Encode>(
        &mut self,
        convert: impl FnOnce(&mut TextTable) -> Result<T>,
    ) -> Result<Vec<u8>> {
        let mut texts = TextTable::default();
        let mut item = convert(&mut texts)?;
        let mut failed = None;
        item.for_each_id(&mut |id_use, id| {
            if id_use == IdUse::Name {
                match self.names.number_of(*id) {
                    Ok(number) => *id = number,
                    Err(e) => failed = Some(e),
                }
            }
        });
        if let Some(e) = failed {
            return Err(e);
        }
        let texts = texts.into_file();
        let encoded = self.buffer.encode(&Stored { item, texts });
        let mut value = Vec::with_capacity(1 + encoded.len());
        value.push(RECORD_VERSION);
        value.extend_from_slice(encoded);
        Ok(value)
    }
}

/// Records that one task decodes.
const DECODE_CHUNK: usize = 2048;

/// Turns record values into the entries of an index file, on several cores.
struct RecordReader {
    /// The live interner id of each name number.
    live: HashMap<u32, u32>,
    /// One allocation for each distinct text.
    shared: DashSet<Arc<str>>,
}

impl RecordReader {
    /// Every item of `kind`, in key order. Adds their texts to `texts`.
    fn read<T: StringIdFields + for<'a> Decode<'a> + Send>(
        &self,
        view: &View,
        kind: Kind,
        texts: &mut Vec<Arc<str>>,
    ) -> Result<Vec<T>> {
        let mut records = view.scan(kind);
        let mut items = Vec::new();
        loop {
            // A few chunks at a time, so that the encoded and the decoded
            // records are not both in memory in full.
            let window: Vec<Record> = records
                .by_ref()
                .take(DECODE_CHUNK * 4 * rayon::current_num_threads())
                .collect::<Result<_>>()?;
            if window.is_empty() {
                return Ok(items);
            }
            let mut chunks = window
                .par_chunks(DECODE_CHUNK)
                .map(|chunk| self.decode_chunk::<T>(chunk))
                .collect::<Result<Vec<_>>>()?;
            // Each chunk counts its texts from 0.
            let mut first = texts.len();
            for chunk in &mut chunks {
                chunk.first_text = first;
                first += chunk.texts.len();
            }
            chunks.par_iter_mut().try_for_each(DecodedChunk::settle)?;
            for chunk in chunks {
                items.extend(chunk.items);
                texts.extend(chunk.texts);
            }
        }
    }

    fn decode_chunk<T: StringIdFields + for<'a> Decode<'a>>(
        &self,
        records: &[Record],
    ) -> Result<DecodedChunk<T>> {
        let mut buffer = bitcode::Buffer::new();
        let mut chunk = DecodedChunk {
            items: Vec::with_capacity(records.len()),
            texts: Vec::new(),
            first_text: 0,
        };
        for record in records {
            self.decode(record, &mut buffer, &mut chunk)?;
        }
        Ok(chunk)
    }

    fn decode<T: StringIdFields + for<'a> Decode<'a>>(
        &self,
        record: &Record,
        buffer: &mut bitcode::Buffer,
        chunk: &mut DecodedChunk<T>,
    ) -> Result<()> {
        let bad = |what: String| {
            IndexPersistenceError::Serialization(format!("{:?}: {what}", record.key))
        };
        let (version, bytes) = record
            .value
            .as_deref()
            .and_then(<[u8]>::split_first)
            .ok_or_else(|| bad("the record is empty".into()))?;
        if *version != RECORD_VERSION {
            return Err(IndexPersistenceError::UnsupportedVersion {
                found: u16::from(*version),
                supported: u16::from(RECORD_VERSION),
            });
        }
        let Stored { mut item, texts } = buffer
            .decode::<Stored<T>>(bytes)
            .map_err(|e| bad(e.to_string()))?;
        let first = chunk.texts.len();
        let mut failed = false;
        item.for_each_id(&mut |id_use, id| {
            let found = match id_use {
                IdUse::Name => self.live.get(id).copied(),
                IdUse::Value => text_position(*id)
                    .filter(|position| *position < texts.len())
                    .and_then(|position| text_id(first + position).ok()),
            };
            match found {
                Some(found) => *id = found,
                None => failed = true,
            }
        });
        if failed {
            return Err(bad("the record names a string that is not there".into()));
        }
        chunk.items.push(item);
        chunk
            .texts
            .extend(texts.into_iter().map(|text| self.share(text)));
        Ok(())
    }

    fn share(&self, text: Arc<str>) -> Arc<str> {
        if let Some(shared) = self.shared.get(&text) {
            return Arc::clone(&shared);
        }
        // Another task can add it in between. Then both keep their own copy.
        self.shared.insert(Arc::clone(&text));
        text
    }
}

struct DecodedChunk<T> {
    items: Vec<T>,
    texts: Vec<Arc<str>>,
    /// The position of the first of `texts` among all texts.
    first_text: usize,
}

impl<T: StringIdFields> DecodedChunk<T> {
    /// Count the text positions of the items from the start of all texts.
    fn settle(&mut self) -> Result<()> {
        let mut result = Ok(());
        for item in &mut self.items {
            item.for_each_id(&mut |id_use, id| {
                if let (IdUse::Value, Some(position)) = (id_use, text_position(*id)) {
                    match text_id(self.first_text + position) {
                        Ok(moved) => *id = moved,
                        Err(e) => result = Err(e),
                    }
                }
            });
        }
        result
    }
}

/// The current state and the history of a directory, as loaded from sorted
/// files. Their string ids are live ones.
pub(crate) struct LoadedLayout {
    pub(crate) graph: GraphIndexData,
    pub(crate) history: TemporalIndexData,
}

impl IndexPersistenceManager {
    fn sorted_path(&self) -> PathBuf {
        self.indexes_path().join("sorted")
    }

    fn manifest_on_disk(&self) -> Option<IndexManifest> {
        let path = self.manifest_path();
        path.exists()
            .then(|| load_manifest_with_keyring(&path, self.keyring().as_ref()).ok())
            .flatten()
    }

    fn full_files(&self) -> [PathBuf; 3] {
        [
            self.graph_path().join("adjacency.idx"),
            self.temporal_path().join("versions.idx"),
            // Rebuilt from the edge versions at open.
            self.base_path()
                .join("temporal_adjacency")
                .join("adjacency.idx"),
        ]
    }

    /// Whether the directory has any file that a save wrote.
    pub(crate) fn has_index_files(&self) -> bool {
        self.manifest_path().exists()
            || self.interner_path().exists()
            || self.sorted_path().join(MANIFEST).exists()
            || self.full_files().iter().any(|file| file.exists())
    }

    /// The sorted files, if this process saves to them.
    pub(crate) fn incremental(&self) -> Option<Arc<IncrementalSaves>> {
        match &*self.layout.read() {
            Layout::Incremental(saves) => Some(Arc::clone(saves)),
            Layout::Full | Layout::Leaving(_) => None,
        }
    }

    /// Whether a manifest may be written after a save of some parts only.
    pub(crate) fn allows_partial_saves(&self) -> bool {
        !matches!(&*self.layout.read(), Layout::Leaving(_))
    }

    /// Load the sorted files, if they are the layout on disk.
    ///
    /// An error is final: the log no longer has what the files hold, so an open
    /// without them would lose data.
    pub(crate) fn load_sorted_files(&self) -> Result<Option<LoadedLayout>> {
        let path = self.sorted_path();
        let full_exists = self.full_files()[..2].iter().any(|file| file.exists());
        let manifest = self.manifest_on_disk();
        let names_sorted = manifest
            .as_ref()
            .is_some_and(|manifest| manifest.version == MANIFEST_VERSION_SORTED);
        if !path.join(MANIFEST).exists() {
            if !full_exists && names_sorted {
                return Err(IndexPersistenceError::MissingIndex {
                    name: path.join(MANIFEST).display().to_string(),
                });
            }
            // Either never used, or a switch back that a crash cut short after
            // the full files were complete.
            self.remove_sorted_files()?;
            return Ok(None);
        }
        let store = SortedStore::open(Box::new(RealDisk::new(path)?), self.keyring())?;
        if store.view().is_empty() && full_exists {
            // A crash cut the switch short before the first save.
            self.remove_sorted_files()?;
            return Ok(None);
        }
        // A switch leaves both layouts at one LSN, or a manifest that names the
        // sorted files. Anything else is a save by a version of AletheiaDB that
        // does not know them, and each layout lacks writes of the other.
        if full_exists
            && !names_sorted
            && manifest.is_some_and(|manifest| manifest.lsn > store.view().lsn())
        {
            return Err(IndexPersistenceError::Serialization(format!(
                "an older version of AletheiaDB saved to this directory while it had incremental \
                 saves. Move {} away to keep what the older version saved, or \
                 graph/adjacency.idx and temporal/versions.idx to keep what was saved before it",
                self.sorted_path().display()
            )));
        }
        let (saves, graph, history) = IncrementalSaves::load(store)?;
        *self.layout.write() = Layout::Incremental(saves);
        Ok(Some(LoadedLayout { graph, history }))
    }

    /// Move the directory to the layout that the configuration asks for.
    ///
    /// Call it after the load and before the replay, so that every later change
    /// is noted. `fresh` says that there was nothing to load.
    pub(crate) fn settle_layout(
        self: &Arc<Self>,
        incremental: bool,
        current: &CurrentStorage,
        historical: &RwLock<HistoricalStorage>,
        loaded: Option<LoadedSnapshot>,
        fresh: bool,
    ) -> crate::core::error::Result<()> {
        match (self.incremental(), incremental) {
            (Some(_), true) => {
                historical.write().track_changes();
                self.remove_full_files();
            }
            (Some(saves), false) => {
                *self.layout.write() = Layout::Leaving(Some(saves));
                let lsn = loaded.map_or(0, |snapshot| snapshot.lsn);
                let copy =
                    copy_state(
                        current,
                        historical,
                        None,
                        lsn,
                        (true, true),
                        None,
                        || Ok(()),
                    )?;
                self.write_full(&copy, historical, lsn)?;
                self.finish_leaving()?;
                self.save_manifest(&IndexManifest::new(lsn))
                    .map_err(|e| storage_error("Failed to save manifest", &e))?;
            }
            (None, true) => {
                let complete = loaded.filter(|snapshot| snapshot.records_loaded);
                if complete.is_none() && !fresh {
                    crate::storage::wal::log_wal_diagnostic(
                        "Incremental saves stay off until the next open, because some index \
                         files did not load in full.",
                    );
                    return Ok(());
                }
                self.enter_incremental(current, historical, complete.map(|s| s.lsn))?;
            }
            (None, false) => {}
        }
        Ok(())
    }

    /// Write everything to sorted files, and then remove the full files.
    fn enter_incremental(
        &self,
        current: &CurrentStorage,
        historical: &RwLock<HistoricalStorage>,
        loaded: Option<u64>,
    ) -> crate::core::error::Result<()> {
        let error = |e: IndexPersistenceError| storage_error("Failed to open the sorted files", &e);
        let path = self.sorted_path();
        self.ensure_directories().map_err(error)?;
        let disk = RealDisk::new(path).map_err(|e| error(e.into()))?;
        let store = SortedStore::open(Box::new(disk), self.keyring()).map_err(error)?;
        let saves = IncrementalSaves::new(store, Names::default());
        let mut guard = historical.write();
        guard.track_changes();
        if let Some(lsn) = loaded {
            {
                let mut unsaved = saves.unsaved.lock();
                unsaved.node_versions = guard.get_node_versions().keys().copied().collect();
                unsaved.edge_versions = guard.get_edge_versions().keys().copied().collect();
            }
            let copy = saves.copy(current, guard, None)?;
            check_complete(&copy)?;
            saves.save(&copy, None, lsn)?;
            *self.layout.write() = Layout::Incremental(saves);
            // Its version names the sorted files.
            self.save_manifest(&IndexManifest::new(lsn))
                .map_err(|e| storage_error("Failed to save manifest", &e))?;
        } else {
            drop(guard);
            *self.layout.write() = Layout::Incremental(saves);
        }
        self.remove_full_files();
        Ok(())
    }

    /// Stop writing sorted files. The next full save replaces them.
    pub(crate) fn leave_incremental(&self) {
        let mut layout = self.layout.write();
        *layout = match std::mem::take(&mut *layout) {
            Layout::Incremental(saves) => Layout::Leaving(Some(saves)),
            other => other,
        };
    }

    /// Remove the sorted files that a full save replaced. Call it between the
    /// two files of the full save and its manifest.
    pub(crate) fn finish_leaving(&self) -> crate::core::error::Result<()> {
        let mut layout = self.layout.write();
        if let Layout::Leaving(saves) = &*layout {
            if let Some(saves) = saves {
                saves.store.close();
            }
            self.remove_sorted_files()
                .map_err(|e| storage_error("Failed to remove the sorted files", &e))?;
            *layout = Layout::Full;
        }
        Ok(())
    }

    /// The manifest goes first. Then a crash leaves either all of them or files
    /// that no open reads.
    fn remove_sorted_files(&self) -> Result<()> {
        let path = self.sorted_path();
        let manifest = path.join(MANIFEST);
        if manifest.exists() {
            std::fs::remove_file(&manifest)?;
            crate::core::durable_fs::fsync_parent_dir(&manifest);
        }
        if path.exists() {
            std::fs::remove_dir_all(&path)?;
        }
        Ok(())
    }

    /// For an open that loads nothing: the first full save replaces the sorted
    /// files, if there are any.
    pub(crate) fn skip_sorted_files(&self) {
        if self.sorted_path().join(MANIFEST).exists() {
            *self.layout.write() = Layout::Leaving(None);
        }
    }

    /// Stop the worker that a simulated crash leaves behind from writing.
    pub(crate) fn close_for_crash_test(&self) {
        if let Layout::Incremental(saves) = &*self.layout.read() {
            saves.store.close();
        }
    }

    fn write_full(
        self: &Arc<Self>,
        copy: &StateCopy,
        historical: &RwLock<HistoricalStorage>,
        lsn: u64,
    ) -> crate::core::error::Result<()> {
        if let Some(graph) = &copy.graph {
            persist_graph_index_from_snapshot(graph, self, None, lsn)?;
        }
        if let Some(history) = &copy.history {
            persist_temporal_index_from_snapshot(history, historical, self, None, lsn)?;
        }
        Ok(())
    }

    /// The next open ignores them, so a failure costs only disk space.
    fn remove_full_files(&self) {
        for file in self.full_files() {
            if file.exists() && std::fs::remove_file(&file).is_ok() {
                crate::core::durable_fs::fsync_parent_dir(&file);
            }
        }
    }
}

/// The first save finds nodes and edges through their versions. Refuse to
/// switch if some have none: the switch would drop them.
fn check_complete(copy: &ChangesCopy) -> crate::core::error::Result<()> {
    let nodes = copy.nodes.iter().filter(|(_, node)| node.is_some()).count();
    let edges = copy.edges.iter().filter(|(_, edge)| edge.is_some()).count();
    if (nodes, edges) == copy.counts {
        return Ok(());
    }
    Err(StorageError::PersistenceError(format!(
        "cannot switch to incremental saves: {nodes} of {} nodes and {edges} of {} edges have a \
         version in memory. Open with incremental_saves off.",
        copy.counts.0, copy.counts.1
    ))
    .into())
}

#[cfg(test)]
mod tests;
