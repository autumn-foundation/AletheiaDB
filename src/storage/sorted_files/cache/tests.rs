use super::*;

fn block(len: usize, byte: u8) -> Arc<Vec<u8>> {
    Arc::new(vec![byte; len])
}

#[test]
fn a_block_is_found_by_its_file_and_offset() {
    let cache = BlockCache::new();
    cache.insert(1, 6, block(10, 1));
    cache.insert(1, 90, block(10, 2));
    cache.insert(2, 6, block(10, 3));
    assert_eq!(cache.get(1, 6), Some(block(10, 1)));
    assert_eq!(cache.get(1, 90), Some(block(10, 2)));
    assert_eq!(cache.get(2, 6), Some(block(10, 3)));
    assert_eq!(cache.get(2, 90), None);
    cache.clear();
    assert!(cache.is_empty());
    assert_eq!(cache.get(1, 6), None);
}

#[test]
fn the_blocks_stay_under_the_capacity() {
    let cache = BlockCache::new();
    for offset in 0..2000 {
        cache.insert(1, offset, block(4000, 0));
        assert!(cache.blocks.weight() <= CAPACITY);
        // The block in use now is always there for the next read.
        assert!(cache.get(1, offset).is_some());
    }
    assert!(cache.blocks.weight() > CAPACITY / 2);
}

#[test]
fn a_block_larger_than_the_cache_is_not_kept() {
    let cache = BlockCache::new();
    cache.insert(1, 0, block(CAPACITY as usize + 1, 0));
    assert!(cache.is_empty());
}
