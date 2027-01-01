//! The blocks that reads opened a short time ago.
//!
//! Records with keys close to each other are in one block. Without this, a
//! caller that reads them one after the other checks, decrypts and decompresses
//! that block again for each record.

use std::sync::Arc;

use quick_cache::sync::{Cache, DefaultLifecycle};
use quick_cache::{DefaultHashBuilder, OptionsBuilder, Weighter};

/// The most bytes that the blocks of one store take in memory.
const CAPACITY: u64 = 1 << 20;
/// About as many blocks as fit: most are 4 KB.
const BLOCKS: usize = 256;
/// More shards than this would be too small for a block with one long value.
const SHARDS: usize = 8;
/// The part of the space for blocks that were read again after others pushed
/// them out. The library's 0.97 leaves too little for the block in use now.
const HOT: f64 = 0.5;

/// The number of a file, and the offset of a block in it.
type Place = (u64, u64);

#[derive(Clone)]
struct Bytes;

impl Weighter<Place, Arc<Vec<u8>>> for Bytes {
    fn weight(&self, _: &Place, block: &Arc<Vec<u8>>) -> u64 {
        block.len() as u64
    }
}

/// The opened blocks of one store.
///
/// A block here is never out of date: a file does not change after it is
/// written, and its number is not used again.
pub(crate) struct BlockCache {
    blocks: Cache<Place, Arc<Vec<u8>>, Bytes>,
}

impl BlockCache {
    pub(crate) fn new() -> Self {
        let options = OptionsBuilder::new()
            .estimated_items_capacity(BLOCKS)
            .weight_capacity(CAPACITY)
            .shards(SHARDS)
            .hot_allocation(HOT)
            .build();
        let blocks = match options {
            Ok(options) => Cache::with_options(
                options,
                Bytes,
                DefaultHashBuilder::default(),
                DefaultLifecycle::default(),
            ),
            // Only for an option that is missing above.
            Err(_) => Cache::with_weighter(BLOCKS, CAPACITY, Bytes),
        };
        Self { blocks }
    }

    pub(crate) fn get(&self, file: u64, offset: u64) -> Option<Arc<Vec<u8>>> {
        self.blocks.get(&(file, offset))
    }

    /// Keep `block` for later reads. A block that is too large is not kept.
    pub(crate) fn insert(&self, file: u64, offset: u64, block: Arc<Vec<u8>>) {
        self.blocks.insert((file, offset), block);
    }

    pub(crate) fn clear(&self) {
        self.blocks.clear();
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }
}

#[cfg(test)]
mod tests;
