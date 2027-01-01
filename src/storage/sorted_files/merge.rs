//! Which files to merge, and what a merge may drop.

use std::iter::Peekable;
use std::ops::Range;

use super::file::FileScan;
use super::record::{Key, Record};
use crate::storage::index_persistence::Result;

/// Merge at this many files behind the first one.
const MAX_SMALL_FILES: usize = 8;
/// Merge everything when the files behind the first one hold this fraction of
/// its size.
const FULL_MERGE_FRACTION: u64 = 4;

/// The files to merge next, given the sizes from oldest to newest.
///
/// The first file is the large one. When the others reach a quarter of its
/// size, all of them merge. Before that, 8 small files merge into fewer: from
/// the oldest one that is not larger than all the newer ones together, so a
/// file is not copied again for each few small ones.
pub(crate) fn plan(sizes: &[u64]) -> Option<Range<usize>> {
    let (large, small) = sizes.split_first()?;
    if small.is_empty() {
        return None;
    }
    let total: u64 = small.iter().sum();
    if total >= large / FULL_MERGE_FRACTION {
        return Some(0..sizes.len());
    }
    if small.len() < MAX_SMALL_FILES {
        return None;
    }
    let mut newer = total;
    for (at, size) in small[..small.len() - 1].iter().enumerate() {
        newer -= size;
        if *size <= newer {
            return Some(at + 1..sizes.len());
        }
    }
    Some(sizes.len() - 2..sizes.len())
}

/// A file merges into the newer ones when they hold this many times its size.
const TIER: u64 = 6;

/// Like [`plan`], for files that never replace a record of an older one.
///
/// A merge frees no space there, so it only has to keep the number of files
/// small, and the large file can wait. The merge starts at the oldest file that
/// the newer ones outweigh by [`TIER`].
pub(crate) fn plan_append_only(sizes: &[u64]) -> Option<Range<usize>> {
    let mut newer: u64 = sizes.iter().sum();
    for (at, size) in sizes.iter().enumerate() {
        newer -= size;
        if newer > 0 && size.saturating_mul(TIER) <= newer {
            return Some(at..sizes.len());
        }
    }
    None
}

/// Whether the newest record of a key stays in the merged file.
///
/// A value always stays. A deletion marker stays while an older file, outside
/// the merge, can still hold the record that it hides. Older records of the key
/// never stay: the newest one replaces them.
pub(crate) const fn keeps(is_value: bool, merges_oldest_file: bool) -> bool {
    is_value || !merges_oldest_file
}

/// The newest record of each key in several files, in key order.
pub(crate) struct MergedScan {
    /// Newest file first.
    files: Vec<Peekable<FileScan>>,
}

impl MergedScan {
    /// `files` are ordered from the newest to the oldest.
    pub(crate) fn new(files: impl IntoIterator<Item = FileScan>) -> Self {
        Self {
            files: files.into_iter().map(Iterator::peekable).collect(),
        }
    }

    fn step(&mut self) -> Result<Option<Record>> {
        let mut first: Option<Key> = None;
        for file in &mut self.files {
            match file.peek() {
                None => {}
                Some(Ok(record)) => {
                    first = Some(first.map_or(record.key, |key| key.min(record.key)));
                }
                Some(Err(_)) => return file.next().transpose(),
            }
        }
        let Some(key) = first else {
            return Ok(None);
        };
        let mut newest = None;
        for file in &mut self.files {
            let same_key = file.next_if(|next| next.as_ref().is_ok_and(|r| r.key == key));
            if let Some(record) = same_key.transpose()?
                && newest.is_none()
            {
                newest = Some(record);
            }
        }
        Ok(newest)
    }
}

impl Iterator for MergedScan {
    type Item = Result<Record>;

    fn next(&mut self) -> Option<Self::Item> {
        let step = self.step().transpose();
        if matches!(step, Some(Err(_))) {
            self.files.clear();
        }
        step
    }
}

#[cfg(test)]
mod tests;
