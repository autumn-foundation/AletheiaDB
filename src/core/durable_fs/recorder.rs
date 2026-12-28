//! Test only: what each [`fsync_dir`](super::fsync_dir) call on this thread
//! made durable. A test cannot lose power, so it checks the directory's
//! contents at the fsync.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

/// One directory fsync.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DirSync {
    /// The directory, as the caller named it.
    pub(crate) dir: PathBuf,
    /// The sorted names in it at the time of the fsync.
    pub(crate) names: Vec<String>,
}

thread_local! {
    static SYNCS: RefCell<Vec<DirSync>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn record(dir: &Path) {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    SYNCS.with_borrow_mut(|syncs| {
        syncs.push(DirSync {
            dir: dir.to_path_buf(),
            names,
        });
    });
}

/// Take the directory fsyncs of this thread since the last call.
pub(crate) fn take() -> Vec<DirSync> {
    SYNCS.with_borrow_mut(std::mem::take)
}
