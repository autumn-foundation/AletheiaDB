use super::*;
use crate::core::version::{FastHashMap, FastHashSet};
use std::cell::Cell;
use std::hash::{BuildHasher, Hash};

thread_local! {
    static COMPARISONS: Cell<usize> = const { Cell::new(0) };
}

/// An id that counts how often a map compares it.
#[derive(Clone, Copy)]
struct CountedId(u64);

impl Hash for CountedId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.0);
    }
}

impl PartialEq for CountedId {
    fn eq(&self, other: &Self) -> bool {
        COMPARISONS.set(COMPARISONS.get() + 1);
        self.0 == other.0
    }
}

impl Eq for CountedId {}

fn hash_of(id: u64) -> u64 {
    DenseIdHashBuilder::default().hash_one(CountedId(id))
}

/// A lookup of an id that is not in the map, whose bucket is inside a long
/// full run (Issue #4290). Nodes, then edges, then updates of the nodes give
/// this: all versions take ids from one counter.
#[test]
fn a_missing_id_is_not_compared_with_a_whole_run_of_ids() {
    let nodes = 14_000; // just under 7/8 of 16,384 buckets
    let mut map: FastHashMap<CountedId, ()> = FastHashMap::default();
    let mut set: FastHashSet<CountedId> = FastHashSet::default();
    for id in 0..nodes {
        map.insert(CountedId(id), ());
        set.insert(CountedId(id));
    }

    COMPARISONS.set(0);
    let lookups = 100;
    for id in 0..lookups {
        let missing = CountedId(16_384 + 1_000 + id);
        assert!(!map.contains_key(&missing));
        assert!(!set.contains(&missing));
    }
    let per_lookup = COMPARISONS.get() as f64 / (2 * lookups) as f64;
    assert!(per_lookup < 16.0, "{per_lookup} comparisons per lookup");
}

/// Ids next to each other stay in buckets next to each other, so a read of
/// many ids in order stays in the CPU cache.
#[test]
fn the_bucket_bits_are_the_id() {
    for id in [0, 1, 2, 1_000_003, (1 << 57) - 1] {
        assert_eq!(hash_of(id) & !DenseIdHasher::TAG_BITS, id);
    }
}

#[test]
fn sequential_ids_get_all_tags() {
    let tags: std::collections::BTreeSet<u64> = (0..1_000).map(|id| hash_of(id) >> 57).collect();
    assert_eq!(tags.len(), 128);
}

/// The other integer widths and byte slices go through the same finish.
#[test]
fn every_write_method_agrees_with_write_u64() {
    let finish = |write: &dyn Fn(&mut DenseIdHasher)| {
        let mut hasher = DenseIdHasher::default();
        write(&mut hasher);
        hasher.finish()
    };
    let expected = hash_of(77);
    assert_eq!(finish(&|h| h.write_u8(77)), expected);
    assert_eq!(finish(&|h| h.write_u16(77)), expected);
    assert_eq!(finish(&|h| h.write_u32(77)), expected);
    assert_eq!(finish(&|h| h.write_usize(77)), expected);
    assert_eq!(finish(&|h| h.write(&77u64.to_le_bytes())), expected);
}
