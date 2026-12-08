use super::*;

fn real_size(map: &PropertyMap) -> usize {
    map.serialize().expect("serialize").len()
}

#[test]
fn edit_unique_map_does_not_copy() {
    let mut map = PropertyMapBuilder::new().insert("a", 1).build();
    let before = Arc::as_ptr(&map.inner);
    let mut called = false;
    {
        let mut edit = map.edit(|_| {
            called = true;
            0
        });
        edit.insert(GLOBAL_INTERNER.intern("b").unwrap(), PropertyValue::Int(2));
    }
    assert!(!called, "new_keys is for a copy only");
    assert_eq!(Arc::as_ptr(&map.inner), before);
    assert_eq!(map.serialized_size(), real_size(&map));
}

#[test]
fn edit_shared_map_copies_and_keeps_other_handle() {
    let original = PropertyMapBuilder::new()
        .insert("a", 1)
        .insert("b", "x")
        .build();
    let mut copy = original.clone();
    {
        let mut edit = copy.edit(|_| 1);
        edit.insert(GLOBAL_INTERNER.intern("a").unwrap(), PropertyValue::Int(9));
        edit.insert(
            GLOBAL_INTERNER.intern("c").unwrap(),
            PropertyValue::Bool(true),
        );
        edit.remove(&GLOBAL_INTERNER.intern("b").unwrap());
    }
    assert!(!Arc::ptr_eq(&original.inner, &copy.inner));
    assert_eq!(original.get("a").and_then(PropertyValue::as_int), Some(1));
    assert_eq!(original.get("b").and_then(PropertyValue::as_str), Some("x"));
    assert!(original.get("c").is_none());
    assert_eq!(copy.get("a").and_then(PropertyValue::as_int), Some(9));
    assert!(copy.get("b").is_none());
    assert_eq!(copy.get("c").and_then(PropertyValue::as_bool), Some(true));
    assert_eq!(original.serialized_size(), real_size(&original));
    assert_eq!(copy.serialized_size(), real_size(&copy));
}

#[test]
fn edit_shared_map_grows_in_one_table() {
    let original = PropertyMapBuilder::new().insert("a", 1).build();
    let mut copy = original.clone();
    {
        let mut edit = copy.edit(|_| 64);
        for i in 0..64 {
            let key = GLOBAL_INTERNER.intern(format!("grow_3883_{i}")).unwrap();
            edit.insert(key, PropertyValue::Int(i));
        }
    }
    assert!(copy.inner.capacity() >= 65);
    assert_eq!(copy.len(), 65);
    assert_eq!(original.len(), 1);
    assert_eq!(copy.serialized_size(), real_size(&copy));
}

#[test]
fn edit_size_tracks_replace_and_remove_of_absent_key() {
    let mut map = PropertyMapBuilder::new().insert("k", "short").build();
    {
        let mut edit = map.edit(|_| 0);
        let k = GLOBAL_INTERNER.intern("k").unwrap();
        edit.insert(k, PropertyValue::string("a much longer value"));
        edit.remove(&GLOBAL_INTERNER.intern("absent_3883").unwrap());
    }
    assert_eq!(map.serialized_size(), real_size(&map));
}

#[test]
fn serialize_round_trip_idempotent_multi_key() {
    let props = PropertyMapBuilder::new()
        .insert("zebra", 1)
        .insert("alpha", 2)
        .insert("mango", 3)
        .insert("beta", true)
        .build();

    let canonical = props.serialize().expect("serialize must succeed");

    let (props2, consumed) =
        PropertyMap::deserialize(&canonical).expect("deserialize must succeed");
    assert_eq!(consumed, canonical.len());

    let canonical2 = props2.serialize().expect("re-serialize must succeed");
    assert_eq!(
        canonical2, canonical,
        "PropertyMap serialization must be idempotent"
    );
}

/// Issue #3963: a key length near `u32::MAX` is `CorruptedData`, not a panic.
/// On 32-bit targets `offset + key_len` overflowed before the checked add.
#[test]
fn deserialize_rejects_huge_key_length() {
    let mut bytes = 1_u32.to_le_bytes().to_vec(); // count = 1
    bytes.extend_from_slice(&u32::MAX.to_le_bytes()); // key_len
    bytes.extend_from_slice(&[0; 8]);
    let err = PropertyMap::deserialize(&bytes).unwrap_err();
    assert!(
        err.to_string()
            .contains("Buffer too short for property key data"),
        "{err}"
    );
}
