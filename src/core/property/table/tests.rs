use super::*;
use proptest::prelude::*;

fn key(id: u32) -> PropertyKey {
    PropertyKey::from_raw(id)
}

fn table(ids: impl IntoIterator<Item = u32>) -> PropertyTable {
    let mut table = PropertyTable::new();
    for id in ids {
        table.insert(key(id), PropertyValue::Int(i64::from(id)));
    }
    table
}

#[test]
fn small_table_takes_one_slot_per_entry() {
    let mut table = table((0..15).rev());
    table.shrink_to_fit();
    assert!(matches!(table, PropertyTable::Sorted(_)));
    assert_eq!(table.capacity(), 15);
}

#[test]
fn growth_past_the_limit_keeps_every_entry() {
    let limit = MAX_SORTED_ENTRIES as u32;
    let at_limit = table((0..limit).rev());
    assert!(matches!(at_limit, PropertyTable::Sorted(_)));
    let above = table((0..=limit).rev());
    assert!(matches!(above, PropertyTable::Hashed(_)));
    assert_eq!(above.len(), MAX_SORTED_ENTRIES + 1);
    for id in 0..=limit {
        assert_eq!(
            above.get(&key(id)),
            Some(&PropertyValue::Int(i64::from(id)))
        );
    }
}

#[test]
fn replace_at_the_limit_stays_sorted() {
    let limit = MAX_SORTED_ENTRIES as u32;
    let mut table = table(0..limit);
    let old = table.insert(key(3), PropertyValue::Null);
    assert_eq!(old, Some(PropertyValue::Int(3)));
    assert!(matches!(table, PropertyTable::Sorted(_)));
}

#[test]
fn equality_ignores_the_representation() {
    let limit = MAX_SORTED_ENTRIES as u32;
    let mut hashed = table(0..=limit);
    hashed.remove(&key(limit));
    let sorted = table(0..limit);
    assert!(matches!(hashed, PropertyTable::Hashed(_)));
    assert_eq!(hashed, sorted);
    assert_eq!(sorted, hashed);
    hashed.insert(key(0), PropertyValue::Null);
    assert_ne!(hashed, sorted);
    assert_ne!(sorted, hashed);
}

#[test]
fn clone_with_capacity_keeps_the_entries_and_reserves() {
    let small = table(0..4);
    for capacity in [0, 4, 40, MAX_SORTED_ENTRIES + 1] {
        let copy = small.clone_with_capacity(capacity);
        assert_eq!(copy, small);
        assert!(copy.capacity() >= capacity.max(4));
    }
    // A hashed table that shrank fits a sorted copy again.
    let mut hashed = table(0..=MAX_SORTED_ENTRIES as u32);
    for id in 10..=MAX_SORTED_ENTRIES as u32 {
        hashed.remove(&key(id));
    }
    let copy = hashed.clone_with_capacity(10);
    assert!(matches!(copy, PropertyTable::Sorted(_)));
    assert_eq!(copy, hashed);
}

proptest! {
    /// The table does what a `HashMap` does, for each sequence of edits.
    #[test]
    fn matches_a_hash_map(edits in prop::collection::vec((0u32..150, any::<Option<i64>>()), 0..400)) {
        let mut table = PropertyTable::new();
        let mut model = std::collections::HashMap::new();
        for (id, edit) in edits {
            match edit {
                Some(n) => prop_assert_eq!(
                    table.insert(key(id), PropertyValue::Int(n)),
                    model.insert(key(id), PropertyValue::Int(n))
                ),
                None => prop_assert_eq!(table.remove(&key(id)), model.remove(&key(id))),
            }
            prop_assert_eq!(table.len(), model.len());
        }
        for id in 0..150 {
            prop_assert_eq!(table.get(&key(id)), model.get(&key(id)));
        }
        prop_assert_eq!(table.iter().count(), model.len());
        prop_assert!(table.iter().all(|(k, v)| model.get(k) == Some(v)));
    }
}
