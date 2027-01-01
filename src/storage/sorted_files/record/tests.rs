use super::*;
use proptest::prelude::*;

fn key() -> impl Strategy<Value = Key> {
    (1u8..=11, any::<u64>(), any::<u64>()).prop_map(|(kind, entity, version)| Key {
        kind: Kind::from_byte(kind).unwrap(),
        entity,
        version,
    })
}

proptest! {
    #[test]
    fn key_bytes_sort_as_keys_do(a in key(), b in key()) {
        prop_assert_eq!(a.to_bytes().cmp(&b.to_bytes()), a.cmp(&b));
        prop_assert_eq!(Key::from_bytes(&a.to_bytes()), Some(a));
    }
}

#[test]
fn an_unknown_kind_is_refused() {
    assert_eq!(Key::from_bytes(&[0; Key::LEN]), None);
    assert_eq!(Key::from_bytes(&[12; Key::LEN]), None);
}

#[test]
fn a_batch_is_sorted_and_keeps_the_last_write_of_a_key() {
    let mut batch = Batch::default();
    batch.put_current(Kind::Node, 9, vec![1]);
    batch.put_current(Kind::Node, 2, vec![2]);
    batch.put_current(Kind::Node, 9, vec![3]);
    batch.delete_current(Kind::Node, 2);
    let records = batch.into_sorted();
    assert_eq!(
        records,
        [
            Record {
                key: Key::current(Kind::Node, 2),
                value: None
            },
            Record {
                key: Key::current(Kind::Node, 9),
                value: Some(vec![3])
            },
        ]
    );
}
