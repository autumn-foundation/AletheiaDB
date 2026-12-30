use super::super::record::Kind;
use super::*;

fn key(entity: u64) -> Key {
    Key::current(Kind::Node, entity)
}

#[test]
fn holds_every_key_and_refuses_most_others() {
    let hashes: Vec<u64> = (0..10_000).map(|n| Bloom::hash(&key(n))).collect();
    let bloom = Bloom::from_bytes(&Bloom::build(&hashes).to_bytes()).unwrap();
    assert!((0..10_000).all(|n| bloom.may_hold(&key(n))));
    let wrong = (10_000..20_000)
        .filter(|n| bloom.may_hold(&key(*n)))
        .count();
    assert!(wrong < 200, "{wrong} of 10,000 absent keys passed");
}

#[test]
fn the_hash_never_changes() {
    // Filters on disk use it. If this fails, the change needs a new file format.
    assert_eq!(Bloom::hash(&key(0)), HASH_0);
    let far = Key {
        kind: Kind::EdgeVersion,
        entity: 3,
        version: 4,
    };
    assert_eq!(Bloom::hash(&far), HASH_FAR);
}

const HASH_0: u64 = 1_702_081_318_012_823_930;
const HASH_FAR: u64 = 3_735_908_589_800_171_831;

#[test]
fn a_filter_of_a_wrong_length_is_refused() {
    assert!(Bloom::from_bytes(&[]).is_none());
    assert!(Bloom::from_bytes(&[0; 9]).is_none());
}
