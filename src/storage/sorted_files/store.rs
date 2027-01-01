//! The manifest, commits and reads.

use std::io::Write as _;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bitcode::{Decode, Encode};
use parking_lot::{Mutex, RwLock};

use super::cache::BlockCache;
use super::disk::Disk;
use super::file::{FileReader, FileWriter, file_name, file_number};
use super::frame::{Place, Sealer, Section, unseal};
use super::merge::{MergedScan, keeps, plan, plan_append_only};
use super::record::{Batch, Key, Kind, Record};
use crate::storage::index_persistence::common::IndexKeyring;
use crate::storage::index_persistence::{IndexPersistenceError, Result};

pub(crate) const MANIFEST: &str = "MANIFEST";
const MANIFEST_TMP: &str = "MANIFEST.tmp";
pub(crate) const MAGIC: [u8; 4] = *b"ASRM";
/// Raise it for any change that an older build would misread.
const VERSION: u16 = 1;
const PLACE: Place = Place {
    section: Section::Manifest,
    file: 0,
    offset: 0,
};

/// What the manifest file holds.
#[derive(Clone, Debug, Default, PartialEq, Eq, Encode, Decode)]
pub(super) struct Manifest {
    /// Every commit up to this log position is in the files.
    lsn: u64,
    /// The numbers of the live files, oldest first.
    files: Vec<u64>,
}

/// The live files at one moment. It stays readable during later commits.
#[derive(Clone)]
pub(crate) struct View {
    /// Oldest first.
    files: Arc<[Arc<FileReader>]>,
    cache: Arc<BlockCache>,
    lsn: u64,
    /// Whether [`SortedStore::remove`] ran.
    closed: bool,
}

impl View {
    /// Every commit up to this log position is in the files.
    pub(crate) fn lsn(&self) -> u64 {
        self.lsn
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn key_versions(&self) -> std::collections::BTreeSet<Option<u32>> {
        self.files.iter().map(|file| file.key_version()).collect()
    }

    #[cfg(test)]
    pub(crate) fn file_count(&self) -> usize {
        self.files.len()
    }

    /// The value of `key`, or `None` if it was never written or is deleted.
    pub(crate) fn get(&self, key: Key) -> Result<Option<Vec<u8>>> {
        for file in self.files.iter().rev() {
            if let Some(newest) = file.get(key, &self.cache)? {
                return Ok(newest);
            }
        }
        Ok(None)
    }

    /// A version, found by its version ID alone.
    pub(crate) fn get_version(&self, version: u64) -> Result<Option<(Key, Vec<u8>)>> {
        let Some(key) = self.get(Key::current(Kind::VersionKey, version))? else {
            return Ok(None);
        };
        let key = key.first_chunk().and_then(Key::from_bytes).ok_or_else(|| {
            IndexPersistenceError::Serialization(format!(
                "the lookup record of version {version} is not a key"
            ))
        })?;
        Ok(self.get(key)?.map(|value| (key, value)))
    }

    /// The newest record of each key of `kind`, in key order. Deleted keys are
    /// left out.
    pub(crate) fn scan(&self, kind: Kind) -> impl Iterator<Item = Result<Record>> + use<> {
        merged(&self.files, Key::current(kind, 0))
            .take_while(move |next| next.as_ref().map_or(true, |record| record.key.kind == kind))
            .filter(|next| next.as_ref().map_or(true, |record| record.value.is_some()))
    }
}

fn merged(files: &[Arc<FileReader>], from: Key) -> MergedScan {
    MergedScan::new(files.iter().rev().map(|file| file.scan(from)))
}

/// Sorted files in one directory.
///
/// Locks: `merging` before `committing` before `view` and `keyring`. A merge
/// holds only `merging` while it copies records, so a save does not wait for it.
pub(crate) struct SortedStore {
    disk: Box<dyn Disk>,
    /// The keys of new files. Each open file keeps the keys it was opened with,
    /// so a change here does not stop its readers.
    keyring: RwLock<Option<IndexKeyring>>,
    view: RwLock<View>,
    /// For the reads of every view.
    cache: Arc<BlockCache>,
    next_number: AtomicU64,
    merging: Mutex<()>,
    committing: Mutex<()>,
}

impl SortedStore {
    /// Open the store, or make an empty one. Deletes files that the manifest
    /// does not list: a crash left them before their commit, or after the
    /// merge that replaced them.
    pub(crate) fn open(disk: Box<dyn Disk>, keyring: Option<IndexKeyring>) -> Result<Self> {
        let names = disk.list()?;
        let on_disk: Vec<u64> = names.iter().filter_map(|name| file_number(name)).collect();
        let manifest = if names.iter().any(|name| name == MANIFEST) {
            read_manifest(&*disk, keyring.as_ref())?
        } else if on_disk.is_empty() {
            let empty = Manifest::default();
            // Before any data file, so that files without a manifest always
            // mean that the manifest was lost.
            stage_manifest(&*disk, keyring.as_ref(), &empty)?;
            publish_manifest(&*disk)?;
            empty
        } else {
            return Err(IndexPersistenceError::MissingIndex {
                name: disk.path().join(MANIFEST).display().to_string(),
            });
        };

        let mut files = Vec::with_capacity(manifest.files.len());
        for number in &manifest.files {
            files.push(Arc::new(FileReader::open(
                &*disk,
                *number,
                keyring.clone(),
            )?));
        }
        for number in &on_disk {
            if !manifest.files.contains(number) {
                disk.remove(&file_name(*number))?;
            }
        }
        let cache = Arc::new(BlockCache::new());
        let next = on_disk.iter().max().map_or(1, |last| last + 1);
        Ok(Self {
            disk,
            keyring: RwLock::new(keyring),
            view: RwLock::new(View {
                files: files.into(),
                cache: Arc::clone(&cache),
                lsn: manifest.lsn,
                closed: false,
            }),
            cache,
            next_number: AtomicU64::new(next),
            merging: Mutex::new(()),
            committing: Mutex::new(()),
        })
    }

    pub(crate) fn view(&self) -> View {
        self.view.read().clone()
    }

    /// The keys of new files.
    pub(crate) fn keyring(&self) -> Option<IndexKeyring> {
        self.keyring.read().clone()
    }

    /// Commit the changes up to the log position `lsn`. Returns the size of the
    /// new file. On an error nothing changed, and the caller still has to save
    /// these changes.
    pub(crate) fn save(&self, batch: Batch, lsn: u64) -> Result<u64> {
        let _committing = self.committing.lock();
        let old = self.view();
        if old.closed {
            return Err(IndexPersistenceError::Serialization(
                "the sorted files are closed".into(),
            ));
        }
        if lsn < old.lsn {
            return Err(IndexPersistenceError::Serialization(format!(
                "a save at log position {lsn} is older than the files, at {}",
                old.lsn
            )));
        }
        if batch.is_empty() {
            if lsn != old.lsn {
                self.commit(old.files, lsn, None, self.keyring().as_ref())?;
            }
            return Ok(0);
        }
        let records = batch.into_sorted().into_iter().map(Ok);
        let keyring = self.keyring();
        let Some(file) = self.write_file(records, &|| true, keyring.as_ref())? else {
            return Ok(0);
        };
        let files = old.files.iter().cloned().chain([Arc::clone(&file)]);
        self.commit(files.collect(), lsn, Some(&file), keyring.as_ref())?;
        Ok(file.size())
    }

    /// Merge once if the files need it. Returns whether it did.
    ///
    /// `go_on` is asked before each record; the merge stops without a change
    /// when it says no.
    pub(crate) fn merge(&self, go_on: &dyn Fn() -> bool) -> Result<bool> {
        self.merge_files(plan, go_on)
    }

    /// [`merge`](Self::merge), for a store whose keys are written one time.
    pub(crate) fn merge_append_only(&self, go_on: &dyn Fn() -> bool) -> Result<bool> {
        self.merge_files(plan_append_only, go_on)
    }

    /// Refuse every later save and merge. Waits for those that run.
    pub(crate) fn close(&self) {
        let _merging = self.merging.lock();
        let _committing = self.committing.lock();
        *self.view.write() = View {
            files: Arc::new([]),
            cache: Arc::clone(&self.cache),
            lsn: 0,
            closed: true,
        };
        self.cache.clear();
    }

    /// Write everything again under the keys of `keyring`, or as plaintext, and
    /// use them for each new file. One commit changes all files and the manifest,
    /// so a crash leaves all of the old state or all of the new one.
    ///
    /// Files that already have the current key of `keyring` stay as they are.
    /// Saves wait until it is done. On an error the old keys stay in use.
    pub(crate) fn change_keys(&self, keyring: Option<IndexKeyring>) -> Result<()> {
        let _merging = self.merging.lock();
        let _committing = self.committing.lock();
        let old = self.view();
        let wanted = keyring.as_ref().map(IndexKeyring::current_version);
        let done = old.files.iter().all(|file| file.key_version() == wanted);
        let file = if done {
            None
        } else {
            let first = Key::current(Kind::Node, 0);
            let records = merged(&old.files, first).filter(|next| {
                next.as_ref()
                    .map_or(true, |record| keeps(record.value.is_some(), true))
            });
            self.write_file(records, &|| true, keyring.as_ref())?
        };
        let files = if done {
            Arc::clone(&old.files)
        } else {
            file.iter().cloned().collect()
        };
        self.commit(files, old.lsn, file.as_ref(), keyring.as_ref())?;
        *self.keyring.write() = keyring;
        if !done {
            self.cache.clear();
            for file in old.files.iter() {
                // The next open deletes a file that stays behind.
                let _ = self.disk.remove(&file_name(file.number()));
            }
        }
        Ok(())
    }

    /// Merge all files into one.
    #[cfg(test)]
    pub(crate) fn merge_all(&self, go_on: &dyn Fn() -> bool) -> Result<bool> {
        self.merge_files(|sizes| (sizes.len() > 1).then_some(0..sizes.len()), go_on)
    }

    fn merge_files(
        &self,
        plan: impl Fn(&[u64]) -> Option<Range<usize>>,
        go_on: &dyn Fn() -> bool,
    ) -> Result<bool> {
        let _merging = self.merging.lock();
        let files = self.view().files;
        let sizes: Vec<u64> = files.iter().map(|file| file.size()).collect();
        let range = plan(&sizes);
        let Some(range) = range else {
            return Ok(false);
        };
        let inputs = &files[range.clone()];
        let oldest = range.start == 0;
        let first = Key::current(Kind::Node, 0);
        let records = merged(inputs, first).filter(|next| {
            next.as_ref()
                .map_or(true, |record| keeps(record.value.is_some(), oldest))
        });
        let stopped = std::cell::Cell::new(false);
        // A key change needs `merging`, so these stay the keys until the commit.
        let keyring = self.keyring();
        let go = || {
            let go = go_on();
            stopped.set(!go);
            go
        };
        let output = self.write_file(records, &go, keyring.as_ref())?;
        if stopped.get() {
            return Ok(false);
        }

        let committing = self.committing.lock();
        // Saves may have added files behind the inputs since. Nothing else
        // changes the list, because this merge holds `merging`.
        let now = self.view();
        let after = now.files[..range.start]
            .iter()
            .cloned()
            .chain(output.clone())
            .chain(now.files[range.end..].iter().cloned());
        self.commit(after.collect(), now.lsn, output.as_ref(), keyring.as_ref())?;
        drop(committing);
        for file in inputs {
            // The next open deletes a file that stays behind.
            let _ = self.disk.remove(&file_name(file.number()));
        }
        Ok(true)
    }

    /// Write and open one file. `None` if there was no record to write, or if
    /// `go_on` said no.
    fn write_file(
        &self,
        records: impl Iterator<Item = Result<Record>>,
        go_on: &dyn Fn() -> bool,
        keyring: Option<&IndexKeyring>,
    ) -> Result<Option<Arc<FileReader>>> {
        let number = self.next_number.fetch_add(1, Ordering::Relaxed);
        let written = (|| {
            let mut writer = FileWriter::create(&*self.disk, number, keyring)?;
            for record in records {
                if !go_on() {
                    return Ok(None);
                }
                writer.push(&record?)?;
            }
            let (count, _) = writer.finish()?;
            if count == 0 {
                return Ok(None);
            }
            FileReader::open(&*self.disk, number, keyring.cloned()).map(Some)
        })();
        if !matches!(written, Ok(Some(_))) {
            let _ = self.disk.remove(&file_name(number));
        }
        Ok(written?.map(Arc::new))
    }

    /// Make `files` the live files. The caller holds `committing`. `new` is
    /// the file that this commit adds.
    fn commit(
        &self,
        files: Arc<[Arc<FileReader>]>,
        lsn: u64,
        new: Option<&Arc<FileReader>>,
        keyring: Option<&IndexKeyring>,
    ) -> Result<()> {
        let manifest = Manifest {
            lsn,
            files: files.iter().map(|file| file.number()).collect(),
        };
        if let Err(error) = stage_manifest(&*self.disk, keyring, &manifest) {
            if let Some(file) = new {
                let _ = self.disk.remove(&file_name(file.number()));
            }
            return Err(error);
        }
        // After an error here the new manifest may be in place, so its files
        // stay. The next open settles it.
        publish_manifest(&*self.disk)?;
        *self.view.write() = View {
            files,
            cache: Arc::clone(&self.cache),
            lsn,
            closed: false,
        };
        Ok(())
    }
}

/// Write the manifest next to the live one.
fn stage_manifest(
    disk: &dyn Disk,
    keyring: Option<&IndexKeyring>,
    manifest: &Manifest,
) -> Result<()> {
    let sealed = Sealer::new(keyring)?.seal(&bitcode::encode(manifest), PLACE)?;
    let mut sink = disk.create(MANIFEST_TMP)?;
    sink.write_all(&MAGIC)?;
    sink.write_all(&VERSION.to_le_bytes())?;
    sink.write_all(&sealed)?;
    sink.sync()?;
    Ok(())
}

/// Replace the live manifest with the staged one. This is the commit.
fn publish_manifest(disk: &dyn Disk) -> Result<()> {
    // The names of the files it lists must be on disk before the manifest.
    disk.sync_dir()?;
    disk.rename(MANIFEST_TMP, MANIFEST)?;
    disk.sync_dir()?;
    Ok(())
}

pub(super) fn read_manifest(disk: &dyn Disk, keyring: Option<&IndexKeyring>) -> Result<Manifest> {
    let path = disk.path().join(MANIFEST);
    let source = disk.open(MANIFEST)?;
    let corrupted = |what: &str| IndexPersistenceError::Corrupted {
        path: path.clone(),
        source: what.into(),
    };
    let len = usize::try_from(source.len()?).map_err(|_| corrupted("the manifest is too long"))?;
    let mut bytes = vec![0; len];
    source.read_exact_at(&mut bytes, 0)?;
    let (head, sealed) = bytes
        .split_first_chunk::<6>()
        .ok_or_else(|| corrupted("the manifest is too short"))?;
    if head[..4] != MAGIC {
        return Err(corrupted("this is not a manifest of sorted files"));
    }
    let version = u16::from_le_bytes([head[4], head[5]]);
    if version > VERSION {
        return Err(IndexPersistenceError::UnsupportedVersion {
            found: version,
            supported: VERSION,
        });
    }
    Ok(bitcode::decode(&unseal(sealed, PLACE, keyring, &path)?)?)
}

#[cfg(test)]
mod tests;
