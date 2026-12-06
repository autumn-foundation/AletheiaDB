use super::*;
use std::collections::BTreeSet;
use std::hash::BuildHasher;

/// Mirrors `DashMap::determine_shard`, which is `pub(crate)` upstream:
///
/// ```ignore
/// // dashmap-6.1.0/src/lib.rs
/// pub(crate) fn determine_shard(&self, hash: usize) -> usize {
///     // Leave the high 7 bits for the HashBrown SIMD tag.
///     (hash << 7) >> self.shift
/// }
/// ```
///
/// `shard_amount` is `available_parallelism() * 4` rounded up to a power of
/// two, and `shift = 64 - log2(shard_amount)`. Reproduced here rather than
/// called so the invariant is pinned even though the real function is
/// private; if DashMap ever changes this formula, these tests describe the
/// property we relied on and should be revisited.
fn determine_shard(hash: u64, shard_amount: usize) -> usize {
    let shift = usize::BITS as usize - shard_amount.trailing_zeros() as usize;
    ((hash as usize) << 7) >> shift
}

fn hash_with<S: BuildHasher>(build: &S, id: u64) -> u64 {
    let mut h = build.build_hasher();
    h.write_u64(id);
    h.finish()
}

fn shards_touched<S: BuildHasher>(build: &S, ids: impl Iterator<Item = u64>, n: usize) -> usize {
    ids.map(|id| determine_shard(hash_with(build, id), n))
        .collect::<BTreeSet<_>>()
        .len()
}

/// The regression this whole change exists to prevent: sequential ids must
/// reach more than one `DashMap` shard. With a pass-through hash they all
/// land in shard 0 and every operation on the map serializes on one lock.
#[test]
fn sequential_ids_spread_across_dashmap_shards() {
    let ids = || 1u64..=10_000;
    let fixed = BuildHasherDefault::<IdHasher>::default();
    let broken = BuildHasherDefault::<IdentityHasher>::default();

    // Checked across every plausible machine size, since `shard_amount`
    // is derived from the core count at runtime. Bigger boxes allocate
    // *more* shards, which made the old behavior worse, not better.
    for shard_amount in [4usize, 16, 64, 256, 1024] {
        let used = shards_touched(&fixed, ids(), shard_amount);
        assert_eq!(
            used, shard_amount,
            "IdHasher should reach every one of {shard_amount} shards, reached {used}"
        );

        // Pin the bug itself, so this test explains what it is defending.
        let used_broken = shards_touched(&broken, ids(), shard_amount);
        assert_eq!(
            used_broken, 1,
            "a pass-through hash is expected to collapse to a single shard \
                 (that is the bug IdHasher fixes); it reached {used_broken}"
        );
    }
}

/// The finalizer multiplies by an odd constant, which is a bijection on
/// `u64` — so it can never turn two distinct ids into one hash.
#[test]
fn finalizer_introduces_no_collisions() {
    let build = BuildHasherDefault::<IdHasher>::default();
    let seen: BTreeSet<u64> = (0u64..50_000).map(|id| hash_with(&build, id)).collect();
    assert_eq!(seen.len(), 50_000, "IdHasher collided on distinct ids");
}

/// `hashbrown` derives its per-entry SIMD control byte from the top 7 bits.
/// Under a pass-through hash every sequential id shares the tag 0, so every
/// probe group false-matches and falls through to a full key comparison.
#[test]
fn sequential_ids_vary_the_hashbrown_control_byte() {
    let fixed = BuildHasherDefault::<IdHasher>::default();
    let broken = BuildHasherDefault::<IdentityHasher>::default();

    fn distinct_tags<S: BuildHasher>(build: &S) -> usize {
        (1u64..=1000)
            .map(|id| hash_with(build, id) >> 57)
            .collect::<BTreeSet<_>>()
            .len()
    }

    let fixed_tags = distinct_tags(&fixed);
    assert!(
        fixed_tags > 100,
        "expected the control byte to vary widely, got {fixed_tags} distinct tags"
    );
    assert_eq!(
        distinct_tags(&broken),
        1,
        "pass-through hashing is expected to produce a single control byte"
    );
}

/// The finalizer must not *cost* us the property identity hashing was good
/// at: multiplying by an odd constant is bijective modulo any power of two,
/// so the low bits that drive the bucket index still cover every bucket.
#[test]
fn low_bits_still_cover_every_bucket() {
    let build = BuildHasherDefault::<IdHasher>::default();
    for bucket_bits in [4u32, 8, 12] {
        let buckets = 1usize << bucket_bits;
        let mask = (buckets - 1) as u64;
        let used: BTreeSet<u64> = (0..buckets as u64)
            .map(|id| hash_with(&build, id) & mask)
            .collect();
        assert_eq!(
            used.len(),
            buckets,
            "expected {buckets} distinct bucket indexes, got {}",
            used.len()
        );
    }
}

/// The finalizer is applied exactly once, at the end, and leaves the
/// composite mixing `IdHasher` inherits from `IdentityHasher` untouched.
#[test]
fn finalizer_is_applied_once_over_inherited_mixing() {
    let mut composite = IdHasher::default();
    composite.write_u64(1);
    composite.write_u64(2);

    let mut inherited = IdentityHasher::default();
    inherited.write_u64(1);
    inherited.write_u64(2);

    assert_eq!(
        composite.finish(),
        inherited.finish().wrapping_mul(FIB_MULTIPLIER),
        "IdHasher must be exactly IdentityHasher plus one finalizing multiply"
    );

    // And it still mixes rather than letting the last write win.
    let mut single = IdHasher::default();
    single.write_u64(2);
    assert_ne!(composite.finish(), single.finish());
}

/// **Known limitation, pre-dating `IdHasher` and deliberately not changed
/// here.** `IdentityHasher::update_state` assigns on the first write and
/// then XOR-mixes, and XOR is commutative — so a two-field composite key
/// hashes the same in either field order, contradicting `update_state`'s
/// own doc comment ("ensures that `hash((1, 2))` is not the same as
/// `hash((2, 1))`"). `IdHasher` inherits this.
///
/// It is latent rather than live: no map in the crate is both tuple-keyed
/// *and* id-hashed (`prop_index`'s tuple-keyed outer `DashMap` uses the
/// default `RandomState`), so nothing currently collides. This test pins
/// the behavior so a future fix is a deliberate, visible change rather than
/// an accidental one.
#[test]
fn known_limitation_two_field_composites_ignore_field_order() {
    let mut a = IdHasher::default();
    a.write_u64(1);
    a.write_u64(2);

    let mut b = IdHasher::default();
    b.write_u64(2);
    b.write_u64(1);

    assert_eq!(
        a.finish(),
        b.finish(),
        "if this now differs, the inherited XOR mixing was fixed -- update \
             this test and IdentityHasher::update_state's doc comment together"
    );
}

/// Equal keys must hash equally — the contract every `HashMap` depends on.
#[test]
fn equal_keys_hash_equally() {
    let build = BuildHasherDefault::<IdHasher>::default();
    for id in [0u64, 1, 42, u64::MAX] {
        assert_eq!(hash_with(&build, id), hash_with(&build, id));
    }
}
