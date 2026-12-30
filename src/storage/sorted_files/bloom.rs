//! A bloom filter: tells a read which files cannot hold its key.

use super::record::Key;

const BITS_PER_KEY: usize = 10;
const PROBES: u32 = 7;

/// About 1% of the keys that are not in the file pass the filter.
#[derive(Debug)]
pub(crate) struct Bloom {
    words: Vec<u64>,
}

/// A stable hash: the filter is on disk, so its result can never change.
fn hash(key: &Key) -> u64 {
    fn mix(mut x: u64) -> u64 {
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^ (x >> 31)
    }
    let kind = mix(0x9e37_79b9_7f4a_7c15 ^ key.kind as u64);
    mix(mix(kind ^ key.entity).wrapping_add(key.version))
}

impl Bloom {
    pub(crate) fn hash(key: &Key) -> u64 {
        hash(key)
    }

    /// Build the filter from the hashes of all keys.
    pub(crate) fn build(hashes: &[u64]) -> Self {
        let words = (hashes.len() * BITS_PER_KEY).div_ceil(64).max(1);
        let mut bloom = Self {
            words: vec![0; words],
        };
        for hash in hashes {
            for bit in bloom.bits(*hash) {
                bloom.words[(bit / 64) as usize] |= 1 << (bit % 64);
            }
        }
        bloom
    }

    fn bits(&self, hash: u64) -> impl Iterator<Item = u64> + use<> {
        let bits = self.words.len() as u64 * 64;
        let step = hash.rotate_left(32) | 1;
        (0..PROBES).map(move |probe| hash.wrapping_add(step.wrapping_mul(u64::from(probe))) % bits)
    }

    /// `false` only if the file does not hold the key.
    pub(crate) fn may_hold(&self, key: &Key) -> bool {
        self.bits(hash(key))
            .all(|bit| self.words[(bit / 64) as usize] & (1 << (bit % 64)) != 0)
    }

    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        self.words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    pub(crate) fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let (words, rest) = bytes.as_chunks::<8>();
        if words.is_empty() || !rest.is_empty() {
            return None;
        }
        Some(Self {
            words: words.iter().map(|w| u64::from_le_bytes(*w)).collect(),
        })
    }
}

#[cfg(test)]
mod tests;
