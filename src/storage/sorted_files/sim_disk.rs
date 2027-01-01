//! A disk in memory that can lose power before any operation.
//!
//! After a power cut, each file keeps the bytes that were synced and a random
//! part of the rest, with wrong bytes among them. Each create, rename and
//! remove since the last directory sync is kept or lost at random.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

use parking_lot::Mutex;
use rand::rngs::StdRng;
use rand::{Rng as _, SeedableRng as _};

use super::disk::{Disk, Sink, Source};

#[derive(Default)]
struct Bytes {
    data: Vec<u8>,
    synced: usize,
}

type Inode = Arc<Mutex<Bytes>>;

enum DirChange {
    Link(String, Inode),
    Unlink(String),
}

#[derive(Default)]
struct State {
    live: BTreeMap<String, Inode>,
    durable: BTreeMap<String, Inode>,
    pending: Vec<Vec<DirChange>>,
    /// Operations so far.
    count: usize,
    /// The power goes before this operation.
    cut_at: Option<usize>,
}

impl State {
    fn operation(&mut self) -> io::Result<()> {
        if self.cut_at.is_some_and(|at| self.count >= at) {
            return Err(io::Error::other("the power is off"));
        }
        self.count += 1;
        Ok(())
    }

    fn change(&mut self, changes: Vec<DirChange>) {
        for change in &changes {
            apply(&mut self.live, change);
        }
        self.pending.push(changes);
    }
}

fn apply(dir: &mut BTreeMap<String, Inode>, change: &DirChange) {
    match change {
        DirChange::Link(name, inode) => {
            dir.insert(name.clone(), Arc::clone(inode));
        }
        DirChange::Unlink(name) => {
            dir.remove(name);
        }
    }
}

/// Clones are handles on the same disk.
#[derive(Clone, Default)]
pub(crate) struct SimDisk {
    state: Arc<Mutex<State>>,
}

impl SimDisk {
    /// Cut the power before operation number `at`, counted from now.
    pub(crate) fn cut_power_at(&self, at: usize) {
        let mut state = self.state.lock();
        state.cut_at = Some(state.count + at);
    }

    /// Whether an operation was refused because the power is off.
    pub(crate) fn power_is_off(&self) -> bool {
        let state = self.state.lock();
        state.cut_at.is_some_and(|at| state.count >= at)
    }

    /// What is on the disk when the power comes back.
    pub(crate) fn after_power_cut(&self, seed: u64) -> Self {
        let mut rng = StdRng::seed_from_u64(seed);
        let state = self.state.lock();
        let mut dir = state.durable.clone();
        for changes in &state.pending {
            // A rename is one change: it is kept whole or lost whole.
            if rng.random() {
                changes.iter().for_each(|change| apply(&mut dir, change));
            }
        }
        let restored: BTreeMap<_, _> = dir
            .into_iter()
            .map(|(name, inode)| {
                let bytes = inode.lock();
                let kept = rng.random_range(bytes.synced..=bytes.data.len());
                let mut data = bytes.data[..kept].to_vec();
                for byte in &mut data[bytes.synced..] {
                    if rng.random_ratio(1, 8) {
                        *byte = rng.random();
                    }
                }
                let synced = data.len();
                (name, Arc::new(Mutex::new(Bytes { data, synced })))
            })
            .collect();
        Self {
            state: Arc::new(Mutex::new(State {
                live: restored.clone(),
                durable: restored,
                ..State::default()
            })),
        }
    }

    /// Change the bytes of a file, as a bad disk would.
    pub(crate) fn damage(&self, name: &str, change: impl FnOnce(&mut Vec<u8>)) {
        let inode = Arc::clone(&self.state.lock().live[name]);
        change(&mut inode.lock().data);
    }

    pub(crate) fn read(&self, name: &str) -> Vec<u8> {
        self.state.lock().live[name].lock().data.clone()
    }
}

struct SimSink {
    disk: SimDisk,
    inode: Inode,
}

impl Write for SimSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.disk.state.lock().operation()?;
        self.inode.lock().data.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Sink for SimSink {
    fn sync(&mut self) -> io::Result<()> {
        self.disk.state.lock().operation()?;
        let mut bytes = self.inode.lock();
        bytes.synced = bytes.data.len();
        Ok(())
    }
}

struct SimSource(Inode);

impl Source for SimSource {
    fn len(&self) -> io::Result<u64> {
        Ok(self.0.lock().data.len() as u64)
    }

    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        let bytes = self.0.lock();
        let offset = offset as usize;
        let from = bytes
            .data
            .get(offset..offset + buf.len())
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        buf.copy_from_slice(from);
        Ok(())
    }
}

impl Disk for SimDisk {
    fn create(&self, name: &str) -> io::Result<Box<dyn Sink>> {
        let mut state = self.state.lock();
        state.operation()?;
        let inode = Inode::default();
        state.change(vec![DirChange::Link(name.into(), Arc::clone(&inode))]);
        Ok(Box::new(SimSink {
            disk: self.clone(),
            inode,
        }))
    }

    fn open(&self, name: &str) -> io::Result<Arc<dyn Source>> {
        match self.state.lock().live.get(name) {
            Some(inode) => Ok(Arc::new(SimSource(Arc::clone(inode)))),
            None => Err(io::ErrorKind::NotFound.into()),
        }
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let mut state = self.state.lock();
        state.operation()?;
        let inode = state.live.get(from).cloned();
        let inode = inode.ok_or(io::ErrorKind::NotFound)?;
        state.change(vec![
            DirChange::Unlink(from.into()),
            DirChange::Link(to.into(), inode),
        ]);
        Ok(())
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        let mut state = self.state.lock();
        state.operation()?;
        state.change(vec![DirChange::Unlink(name.into())]);
        Ok(())
    }

    fn list(&self) -> io::Result<Vec<String>> {
        Ok(self.state.lock().live.keys().cloned().collect())
    }

    fn sync_dir(&self) -> io::Result<()> {
        let mut state = self.state.lock();
        state.operation()?;
        state.durable = state.live.clone();
        state.pending.clear();
        Ok(())
    }

    fn path(&self) -> &Path {
        Path::new("sim")
    }
}
