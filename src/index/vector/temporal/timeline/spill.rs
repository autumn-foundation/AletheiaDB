//! The disk tier: an append-only spill file of snapshot change records.
//!
//! # File format (little endian)
//!
//! - Header: `ATVS`, `u32` version, `u32` dimensions.
//! - Payload: one vector, `dimensions` × `f32`. Its offset is its location.
//! - Change block: `u64` count, then count × (`u64` node, `u64` location).
//!   Location `u64::MAX` means "no vector".
//! - Checkpoint block: `u64` count, then count × (`u64` node, `u64` location).
//!
//! The file holds each vector one time. A checkpoint holds locations, not
//! vectors. Memory holds one small directory entry for each snapshot and the
//! location maps `tail` and `base`, each with one entry for each live node.
//!
//! The file is scratch data. The history is the source of truth, so an open
//! makes a new file.

use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::hash::BuildHasherDefault;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;

use super::{ChangeSet, SnapshotMeta, VectorMap};
use crate::core::error::{Result, StorageError};
use crate::core::hasher::IdentityHasher;
use crate::core::id::NodeId;

type Locations = HashMap<NodeId, u64, BuildHasherDefault<IdentityHasher>>;
type SharedFile = Arc<Mutex<File>>;

const MAGIC: &[u8; 4] = b"ATVS";
const VERSION: u32 = 1;
const HEADER_LEN: u64 = 12;
const ABSENT: u64 = u64::MAX;
const ENTRY_LEN: u64 = 16;
/// Do not compact a file smaller than this.
const COMPACT_MIN_BYTES: u64 = 8 * 1024 * 1024;

/// File extension of a spill file.
pub(crate) const SPILL_EXTENSION: &str = "spill";

static NEXT_FILE_ID: AtomicU64 = AtomicU64::new(0);

/// One snapshot in the disk tier.
#[derive(Debug, Clone, Copy)]
struct DiskRecord {
    meta: SnapshotMeta,
    changes_at: u64,
    checkpoint_at: Option<u64>,
    /// Bytes of the change and checkpoint blocks.
    block_bytes: u64,
}

/// The vector locations of one snapshot. [`DiskState::load`] reads the
/// vectors and needs no lock on the store.
pub(crate) struct DiskState {
    file: SharedFile,
    dims: usize,
    locations: Vec<(NodeId, u64)>,
}

impl DiskState {
    /// Read the vectors from the file, in file order.
    pub(crate) fn load(mut self) -> Result<VectorMap> {
        self.locations.sort_unstable_by_key(|(_, loc)| *loc);
        let mut state =
            VectorMap::with_capacity_and_hasher(self.locations.len(), Default::default());
        let mut file = self.file.lock();
        for (node, loc) in self.locations {
            state.insert(node, read_payload(&mut file, self.dims, loc)?);
        }
        Ok(state)
    }
}

/// The disk tier of one temporal vector index.
pub(crate) struct SpillStore {
    dir: PathBuf,
    file_id: u64,
    generation: u64,
    /// Shared with [`DiskState`] readers. A compaction makes a new handle;
    /// a reader keeps the old one until it is done.
    file: SharedFile,
    dims: usize,
    len: u64,
    records: VecDeque<DiskRecord>,
    /// Locations of the state at the newest snapshot on disk (or the newest
    /// removed one). `None` before the first write, or after the memory tier
    /// removed a snapshot that the disk tier never had.
    tail: Option<Locations>,
    /// Locations of the state at `records[0]`. `None` means "the same as
    /// `tail`", which is true when at most one record is on disk.
    base: Option<Locations>,
    /// Records and change entries since the last checkpoint.
    since_checkpoint: usize,
    entries_since_checkpoint: usize,
    max_replay_records: usize,
    garbage: u64,
    /// Declared after `file`: the file closes before its directory goes.
    _temp: Option<tempfile::TempDir>,
}

impl SpillStore {
    /// Create an empty spill file in `dir`, or in a new temporary directory.
    ///
    /// A read of a snapshot replays at most `max_replay_records` change
    /// records after a checkpoint.
    pub(crate) fn create(
        dir: Option<&Path>,
        dims: usize,
        max_replay_records: usize,
    ) -> Result<Self> {
        let (dir, temp) = match dir {
            Some(dir) => {
                std::fs::create_dir_all(dir).map_err(io_error)?;
                (dir.to_path_buf(), None)
            }
            None => {
                let temp = tempfile::tempdir().map_err(io_error)?;
                (temp.path().to_path_buf(), Some(temp))
            }
        };
        let file_id = NEXT_FILE_ID.fetch_add(1, Ordering::Relaxed);
        let file = create_file(&file_path(&dir, file_id, 0), dims)?;
        Ok(Self {
            dir,
            file_id,
            generation: 0,
            file: Arc::new(Mutex::new(file)),
            dims,
            len: HEADER_LEN,
            records: VecDeque::new(),
            tail: None,
            base: None,
            since_checkpoint: 0,
            entries_since_checkpoint: 0,
            max_replay_records: max_replay_records.max(1),
            garbage: 0,
            _temp: temp,
        })
    }

    /// Number of snapshots on disk.
    pub(crate) fn len(&self) -> usize {
        self.records.len()
    }

    /// Size of the file in bytes.
    pub(crate) fn bytes(&self) -> u64 {
        self.len
    }

    /// The snapshot at `index`.
    pub(crate) fn meta(&self, index: usize) -> Option<SnapshotMeta> {
        self.records.get(index).map(|r| r.meta)
    }

    /// The snapshots on disk, oldest first.
    pub(crate) fn metas(&self) -> impl DoubleEndedIterator<Item = SnapshotMeta> + '_ {
        self.records.iter().map(|r| r.meta)
    }

    /// Forget the tail state. The next append writes the full state.
    ///
    /// The memory tier calls this when it removes a snapshot that is not on
    /// disk: the tail is then not the state before the next append.
    pub(crate) fn forget_tail(&mut self) {
        if self.records.is_empty() {
            self.tail = None;
            self.base = None;
        }
    }

    /// Append the newest snapshot.
    ///
    /// `changes` is relative to the tail state. `full` is the state at this
    /// snapshot. The store writes `full` only when it knows no tail state.
    /// Else the cost is O(changes), plus O(nodes) at a checkpoint. A write
    /// error changes nothing.
    pub(crate) fn append(
        &mut self,
        meta: SnapshotMeta,
        changes: &ChangeSet,
        full: &VectorMap,
    ) -> Result<()> {
        let fresh = self.tail.is_none();
        let start = if fresh { HEADER_LEN } else { self.len };
        let mut buf = Vec::new();

        // New locations of the written vectors.
        let mut written = Locations::default();
        let payloads: Box<dyn Iterator<Item = (&NodeId, &Arc<[f32]>)>> = if fresh {
            Box::new(full.iter())
        } else {
            Box::new(
                changes
                    .iter()
                    .filter_map(|(node, v)| v.as_ref().map(|v| (node, v))),
            )
        };
        for (node, vector) in payloads {
            written.insert(*node, start + buf.len() as u64);
            self.push_payload(&mut buf, vector)?;
        }
        let location = |node: &NodeId| written.get(node).copied().unwrap_or(ABSENT);

        let changes_at = start + buf.len() as u64;
        let entries: Vec<(NodeId, u64)> = changes.keys().map(|n| (*n, location(n))).collect();
        push_block(&mut buf, &entries);
        let mut block_bytes = block_len(entries.len());

        let tail_len = self.tail.as_ref().map_or(0, HashMap::len);
        let since = if fresh { 0 } else { self.since_checkpoint + 1 };
        let entries_since = if fresh {
            0
        } else {
            self.entries_since_checkpoint + changes.len()
        };
        let checkpoint = !fresh
            && !self.records.is_empty()
            && (since >= self.max_replay_records || entries_since >= tail_len.max(1));
        let checkpoint_at = if checkpoint {
            let at = start + buf.len() as u64;
            let entries: Vec<(NodeId, u64)> = self
                .tail
                .iter()
                .flatten()
                .filter(|(node, _)| !changes.contains_key(node))
                .map(|(n, l)| (*n, *l))
                .chain(written.iter().map(|(n, l)| (*n, *l)))
                .collect();
            push_block(&mut buf, &entries);
            block_bytes += block_len(entries.len());
            Some(at)
        } else {
            None
        };

        self.write_at(start, &buf)?;
        self.len = start + buf.len() as u64;
        match self.tail.as_mut() {
            None => {
                self.garbage = 0;
                self.tail = Some(written);
                self.base = None;
                self.file.lock().set_len(self.len).map_err(io_error)?;
            }
            Some(tail) => {
                // Keep the base of the oldest record before the tail moves.
                if self.records.len() == 1 && self.base.is_none() {
                    self.base = Some(tail.clone());
                }
                for (node, vector) in changes {
                    let old = match written.get(node) {
                        Some(loc) if vector.is_some() => tail.insert(*node, *loc),
                        _ => tail.remove(node),
                    };
                    // No record keeps a replaced vector of an empty tier.
                    if self.records.is_empty() && old.is_some() {
                        self.garbage += self.dims as u64 * 4;
                    }
                }
            }
        }
        if checkpoint {
            self.since_checkpoint = 0;
            self.entries_since_checkpoint = 0;
        } else {
            self.since_checkpoint = since;
            self.entries_since_checkpoint = entries_since;
        }
        self.records.push_back(DiskRecord {
            meta,
            changes_at,
            checkpoint_at,
            block_bytes,
        });
        Ok(())
    }

    /// Remove the oldest snapshot. The next snapshot becomes the base.
    pub(crate) fn drop_oldest(&mut self) -> Result<Option<SnapshotMeta>> {
        let Some(head) = self.records.front().copied() else {
            return Ok(None);
        };
        if let Some(next) = self.records.get(1).copied() {
            let changes = self.read_block(next.changes_at)?;
            let payload = self.dims as u64 * 4;
            if let Some(base) = self.base.as_mut() {
                for (node, loc) in changes {
                    let old = if loc == ABSENT {
                        base.remove(&node)
                    } else {
                        base.insert(node, loc)
                    };
                    if old.is_some_and(|old| old != loc) {
                        self.garbage += payload;
                    }
                }
            }
        }
        self.records.pop_front();
        self.garbage += head.block_bytes;
        if self.records.len() <= 1 {
            // The base is the tail now.
            self.base = None;
        }
        Ok(Some(head.meta))
    }

    /// Rewrite the file when more than half of it is garbage.
    pub(crate) fn compact_if_needed(&mut self) -> Result<()> {
        if self.len < COMPACT_MIN_BYTES || self.garbage.saturating_mul(2) < self.len {
            return Ok(());
        }
        self.compact()
    }

    /// The vector locations of the snapshot at `index`.
    pub(crate) fn state_at(&self, index: usize) -> Result<DiskState> {
        Ok(DiskState {
            file: Arc::clone(&self.file),
            dims: self.dims,
            locations: self.locations_at(index)?.into_iter().collect(),
        })
    }

    /// The changes of the snapshot at `index`, relative to the snapshot
    /// before it.
    pub(crate) fn changes_at(&self, index: usize) -> Result<ChangeSet> {
        let record = self.record(index)?;
        let entries = self.read_block(record.changes_at)?;
        let mut changes = ChangeSet::with_capacity_and_hasher(entries.len(), Default::default());
        let mut file = self.file.lock();
        for (node, loc) in entries {
            let vector = if loc == ABSENT {
                None
            } else {
                Some(read_payload(&mut file, self.dims, loc)?)
            };
            changes.insert(node, vector);
        }
        Ok(changes)
    }

    /// What the snapshot at `index` did to `node`, relative to the snapshot
    /// before it. `None` means "nothing"; `Some(None)` means "no vector now".
    ///
    /// Reads the change list and at most one vector.
    pub(crate) fn node_change_at(
        &self,
        index: usize,
        node: NodeId,
    ) -> Result<Option<Option<Arc<[f32]>>>> {
        let record = self.record(index)?;
        self.location_in_block(record.changes_at, node)?
            .map(|loc| self.read_vector(loc))
            .transpose()
    }

    /// The vector of `node` in the snapshot at `index`, if it has one.
    ///
    /// Goes back from `index` to the last checkpoint, and stops at the first
    /// change of `node`. Reads change lists and at most one vector.
    pub(crate) fn node_vector_at(&self, index: usize, node: NodeId) -> Result<Option<Arc<[f32]>>> {
        self.record(index)?;
        for record in self.records.range(1..=index).rev() {
            if let Some(at) = record.checkpoint_at {
                // The state after this record: a node that is not in it has
                // no vector.
                let loc = self.location_in_block(at, node)?;
                return self.read_vector(loc.unwrap_or(ABSENT));
            }
            if let Some(loc) = self.location_in_block(record.changes_at, node)? {
                return self.read_vector(loc);
            }
        }
        let loc = self.base_locations().and_then(|base| base.get(&node));
        self.read_vector(loc.copied().unwrap_or(ABSENT))
    }

    /// The location of `node` in the change or checkpoint block at `at`.
    fn location_in_block(&self, at: u64, node: NodeId) -> Result<Option<u64>> {
        let entries = self.read_block(at)?;
        Ok(entries
            .iter()
            .find(|(n, _)| *n == node)
            .map(|(_, loc)| *loc))
    }

    fn read_vector(&self, loc: u64) -> Result<Option<Arc<[f32]>>> {
        if loc == ABSENT {
            return Ok(None);
        }
        read_payload(&mut self.file.lock(), self.dims, loc).map(Some)
    }

    fn base_locations(&self) -> Option<&Locations> {
        self.base.as_ref().or(self.tail.as_ref())
    }

    fn locations_at(&self, index: usize) -> Result<Locations> {
        self.record(index)?;
        let checkpoint = (1..=index)
            .rev()
            .find_map(|i| self.records[i].checkpoint_at.map(|at| (i, at)));
        let (mut locations, from) = match checkpoint {
            Some((i, at)) => (self.read_block(at)?.into_iter().collect(), i + 1),
            None => (self.base_locations().cloned().unwrap_or_default(), 1),
        };
        for record in self.records.range(from..=index) {
            for (node, loc) in self.read_block(record.changes_at)? {
                if loc == ABSENT {
                    locations.remove(&node);
                } else {
                    locations.insert(node, loc);
                }
            }
        }
        Ok(locations)
    }

    fn record(&self, index: usize) -> Result<DiskRecord> {
        self.records.get(index).copied().ok_or_else(|| {
            StorageError::CorruptedData(format!("no spilled snapshot at {index}")).into()
        })
    }

    fn push_payload(&self, buf: &mut Vec<u8>, vector: &[f32]) -> Result<()> {
        if vector.len() != self.dims {
            return Err(StorageError::CorruptedData(format!(
                "spill vector has {} dimensions, expected {}",
                vector.len(),
                self.dims
            ))
            .into());
        }
        #[cfg(target_endian = "little")]
        buf.extend_from_slice(bytemuck::cast_slice(vector));
        #[cfg(not(target_endian = "little"))]
        for x in vector {
            buf.extend_from_slice(&x.to_le_bytes());
        }
        Ok(())
    }

    fn read_block(&self, at: u64) -> Result<Vec<(NodeId, u64)>> {
        read_block(&mut self.file.lock(), self.len, at)
    }

    fn write_at(&self, at: u64, buf: &[u8]) -> Result<()> {
        let mut file = self.file.lock();
        file.seek(SeekFrom::Start(at)).map_err(io_error)?;
        file.write_all(buf).map_err(io_error)
    }

    /// Write the live data to a new file and delete the old file.
    pub(crate) fn compact(&mut self) -> Result<()> {
        let generation = self.generation + 1;
        let path = file_path(&self.dir, self.file_id, generation);
        let mut file = create_file(&path, self.dims)?;
        let (records, base, tail, len) = match self.copy_live(&mut file) {
            Ok(parts) => parts,
            Err(e) => {
                drop(file);
                let _ = std::fs::remove_file(&path);
                return Err(e);
            }
        };
        let old = file_path(&self.dir, self.file_id, self.generation);
        self.file = Arc::new(Mutex::new(file));
        let _ = std::fs::remove_file(old);
        self.generation = generation;
        self.records = records;
        self.base = base;
        self.tail = tail;
        self.len = len;
        self.garbage = 0;
        Ok(())
    }

    #[allow(clippy::type_complexity)]
    fn copy_live(
        &self,
        out: &mut File,
    ) -> Result<(
        VecDeque<DiskRecord>,
        Option<Locations>,
        Option<Locations>,
        u64,
    )> {
        let Some(old_base) = self.base_locations() else {
            return Ok((VecDeque::new(), None, None, HEADER_LEN));
        };
        let mut source = self.file.lock();
        let mut writer = std::io::BufWriter::new(out);
        let mut pos = HEADER_LEN;
        let mut moved: HashMap<u64, u64> = HashMap::new();
        let mut copy = |loc: u64,
                        source: &mut File,
                        writer: &mut std::io::BufWriter<&mut File>,
                        pos: &mut u64|
         -> Result<u64> {
            if let Some(new) = moved.get(&loc) {
                return Ok(*new);
            }
            let mut bytes = vec![0u8; self.dims * 4];
            read_exact_at(source, loc, &mut bytes)?;
            writer.write_all(&bytes).map_err(io_error)?;
            let new = *pos;
            *pos += bytes.len() as u64;
            moved.insert(loc, new);
            Ok(new)
        };

        let mut base = Locations::default();
        for (node, loc) in old_base {
            base.insert(*node, copy(*loc, &mut source, &mut writer, &mut pos)?);
        }
        let mut running = base.clone();
        let mut records = VecDeque::with_capacity(self.records.len());
        for (i, record) in self.records.iter().enumerate() {
            let mut entries = read_block(&mut source, self.len, record.changes_at)?;
            for entry in &mut entries {
                if entry.1 != ABSENT {
                    entry.1 = if i == 0 {
                        base.get(&entry.0).copied().unwrap_or(ABSENT)
                    } else {
                        copy(entry.1, &mut source, &mut writer, &mut pos)?
                    };
                }
                if i > 0 {
                    if entry.1 == ABSENT {
                        running.remove(&entry.0);
                    } else {
                        running.insert(entry.0, entry.1);
                    }
                }
            }
            let mut buf = Vec::new();
            let changes_at = pos;
            push_block(&mut buf, &entries);
            let mut block_bytes = block_len(entries.len());
            let checkpoint_at = if record.checkpoint_at.is_some() && i > 0 {
                let at = pos + buf.len() as u64;
                let entries: Vec<(NodeId, u64)> = running.iter().map(|(n, l)| (*n, *l)).collect();
                push_block(&mut buf, &entries);
                block_bytes += block_len(entries.len());
                Some(at)
            } else {
                None
            };
            writer.write_all(&buf).map_err(io_error)?;
            pos += buf.len() as u64;
            records.push_back(DiskRecord {
                meta: record.meta,
                changes_at,
                checkpoint_at,
                block_bytes,
            });
        }
        writer.flush().map_err(io_error)?;
        let base = (records.len() > 1).then_some(base);
        Ok((records, base, Some(running), pos))
    }
}

impl Drop for SpillStore {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(file_path(&self.dir, self.file_id, self.generation));
    }
}

fn file_path(dir: &Path, file_id: u64, generation: u64) -> PathBuf {
    dir.join(format!(
        "tvs-{}-{file_id}-{generation}.{SPILL_EXTENSION}",
        std::process::id()
    ))
}

fn create_file(path: &Path, dims: usize) -> Result<File> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .map_err(io_error)?;
    let dims = u32::try_from(dims)
        .map_err(|_| StorageError::CorruptedData("too many dimensions".into()))?;
    let mut header = Vec::with_capacity(HEADER_LEN as usize);
    header.extend_from_slice(MAGIC);
    header.extend_from_slice(&VERSION.to_le_bytes());
    header.extend_from_slice(&dims.to_le_bytes());
    file.write_all(&header).map_err(io_error)?;
    Ok(file)
}

fn push_block(buf: &mut Vec<u8>, entries: &[(NodeId, u64)]) {
    buf.extend_from_slice(&(entries.len() as u64).to_le_bytes());
    for (node, loc) in entries {
        buf.extend_from_slice(&node.as_u64().to_le_bytes());
        buf.extend_from_slice(&loc.to_le_bytes());
    }
}

fn block_len(entries: usize) -> u64 {
    8 + entries as u64 * ENTRY_LEN
}

/// Read the block at `at`. `len` is the end of the valid data.
fn read_block(file: &mut File, len: u64, at: u64) -> Result<Vec<(NodeId, u64)>> {
    let corrupt = || StorageError::CorruptedData("bad spill block length".into());
    let mut count = [0u8; 8];
    read_exact_at(file, at, &mut count)?;
    let bytes_len = u64::from_le_bytes(count)
        .checked_mul(ENTRY_LEN)
        .filter(|n| {
            at.checked_add(8)
                .and_then(|s| s.checked_add(*n))
                .is_some_and(|end| end <= len)
        })
        .ok_or_else(corrupt)?;
    let mut bytes = vec![0u8; usize::try_from(bytes_len).map_err(|_| corrupt())?];
    read_exact_at(file, at + 8, &mut bytes)?;
    let (entries, _) = bytes.as_chunks::<{ ENTRY_LEN as usize }>();
    entries
        .iter()
        .map(|c| {
            let mut node = [0u8; 8];
            let mut loc = [0u8; 8];
            node.copy_from_slice(&c[..8]);
            loc.copy_from_slice(&c[8..]);
            let node = NodeId::new(u64::from_le_bytes(node)).map_err(|_| {
                crate::core::error::Error::from(StorageError::CorruptedData(
                    "bad node id in spill block".into(),
                ))
            })?;
            Ok((node, u64::from_le_bytes(loc)))
        })
        .collect()
}

fn read_payload(file: &mut File, dims: usize, loc: u64) -> Result<Arc<[f32]>> {
    let mut vector = vec![0f32; dims];
    #[cfg(target_endian = "little")]
    read_exact_at(file, loc, bytemuck::cast_slice_mut(&mut vector))?;
    #[cfg(not(target_endian = "little"))]
    {
        let mut bytes = vec![0u8; dims * 4];
        read_exact_at(file, loc, &mut bytes)?;
        for (x, c) in vector.iter_mut().zip(bytes.as_chunks::<4>().0) {
            *x = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
        }
    }
    Ok(Arc::from(vector))
}

fn read_exact_at(file: &mut File, at: u64, buf: &mut [u8]) -> Result<()> {
    file.seek(SeekFrom::Start(at)).map_err(io_error)?;
    file.read_exact(buf).map_err(io_error)
}

fn io_error(e: std::io::Error) -> crate::core::error::Error {
    crate::core::error::Error::Io(e)
}

#[cfg(test)]
mod tests;
