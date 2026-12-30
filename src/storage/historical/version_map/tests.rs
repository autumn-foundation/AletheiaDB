use super::*;

fn id(raw: u64) -> VersionId {
    VersionId::new(raw).unwrap()
}

fn changes(map: &mut VersionMap<u32>) -> Vec<u64> {
    let mut ids: Vec<u64> = map.take_changes().iter().map(|id| id.as_u64()).collect();
    ids.sort_unstable();
    ids
}

#[test]
fn every_change_is_noted_once() {
    let mut map = VersionMap::default();
    map.insert(id(1), 10);
    assert_eq!(changes(&mut map), [0u64; 0], "nobody asked yet");

    map.track_changes();
    map.insert(id(2), 20);
    *map.get_mut(&id(2)).unwrap() += 1;
    *map.get_mut(&id(1)).unwrap() += 1;
    assert_eq!(changes(&mut map), [1, 2]);
    assert_eq!(changes(&mut map), [0u64; 0]);

    assert_eq!(map.remove(&id(1)), Some(11));
    assert_eq!(changes(&mut map), [1]);
    assert_eq!((map.get(&id(1)), map.get(&id(2))), (None, Some(&21)));
}

#[test]
fn a_read_or_a_miss_is_not_a_change() {
    let mut map = VersionMap::default();
    map.insert(id(1), 10);
    map.track_changes();
    assert!(map.get(&id(1)).is_some());
    assert!(map.get_mut(&id(9)).is_none());
    assert_eq!(changes(&mut map), [0u64; 0]);
}

#[test]
fn shrink_gives_memory_back_only_when_most_is_unused() {
    let mut map = VersionMap::default();
    for n in 0..1000 {
        map.insert(id(n), 0);
    }
    let full = map.capacity();
    map.shrink();
    assert_eq!(map.capacity(), full);
    for n in 10..1000 {
        map.remove(&id(n));
    }
    map.shrink();
    assert!(map.capacity() < full / 4);
}
