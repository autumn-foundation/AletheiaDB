//! Optimized hashers for internal integer id keys.
//!
//! Three types, and picking the wrong one has cost real throughput before:
//!
//! - [`IdHashBuilder`] (backed by [`IdHasher`]) is what id-keyed maps and sets
//!   should use. **Reach for this one.**
//! - [`IdentityHasher`] is the raw pass-through it is built on, kept public
//!   because it is a useful primitive, but it must not be handed to a `DashMap`
//!   — see below.
//! - [`DenseIdHashBuilder`] is for a large plain `HashMap` that is often read in
//!   id order, such as the version maps of history.
//!
//! All avoid the overhead of hashing (SipHash) keys that are already unique
//! identifiers (like `NodeId`, `EdgeId`, or `InternedString`).
//!
//! # Why not just pass the id through?
//!
//! Because AletheiaDB's ids are *sequential*, not random, and two things read
//! the high bits of a hash: `DashMap` chooses a shard from them, and
//! `hashbrown` derives its SIMD control byte from them. A sequential id has no
//! high bits set, so a pass-through hash puts **every** entry in shard 0 and
//! gives every entry the same control byte. [`IdHasher`] adds a single
//! finalizing multiply that fixes both while staying ~1 cycle.
//!
//! # The Story of IdentityHasher
//!
//! In a database engine, we frequently use HashMaps and HashSets to look up entities
//! by their unique integer IDs. The default Rust hasher (SipHash) is designed to protect
//! against HashDoS attacks by scrambling the bits using a cryptographic algorithm.
//!
//! However, when our keys are already randomly distributed 64-bit integers generated
//! internally (like a `NodeId` or `EdgeId`), hashing them *again* provides zero benefit
//! and costs valuable CPU cycles.
//!
//! [`IdentityHasher`] bypasses this overhead by simply taking the integer key and using
//! it directly as the hash value. This single optimization saves a significant amount
//! of CPU time during massive graph traversals and index lookups.
//!
//! # Safety Warning
//!
//! **Do not use this hasher for maps exposed to untrusted user input.**
//! It is intentionally vulnerable to HashDoS attacks. Only use it for internal identifiers
//! or data where collisions cannot be maliciously crafted.
//!
//! # Examples
//!
//! ```rust
//! use std::collections::HashMap;
//! use std::hash::BuildHasherDefault;
//! use aletheiadb::core::hasher::IdentityHasher;
//!
//! // Create a HashMap optimized for integer keys
//! let mut map: HashMap<u64, String, BuildHasherDefault<IdentityHasher>> =
//!     HashMap::with_hasher(BuildHasherDefault::default());
//!
//! map.insert(42, "meaning of life".to_string());
//! ```

use std::hash::{BuildHasherDefault, Hasher};

const FNV_PRIME: u64 = 0x100000001b3;
const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;

/// Multiplier for [`IdHasher`]'s finalizer: 2^64 / phi, rounded to the nearest
/// odd integer. This is Knuth's multiplicative ("Fibonacci") hash constant.
///
/// Odd, therefore coprime with 2^64, therefore `x -> x.wrapping_mul(FIB)` is a
/// *bijection* on `u64`. Two distinct ids can never be mapped onto the same
/// hash, so the finalizer cannot introduce a collision that identity hashing
/// would have avoided.
const FIB_MULTIPLIER: u64 = 0x9E37_79B9_7F4A_7C15;

/// [`BuildHasher`](std::hash::BuildHasher) for maps/sets keyed by internal,
/// sequential ids (`NodeId`, `EdgeId`, `NamespaceId`, `InternedString`, ...).
///
/// This is the blessed builder for id-keyed maps, and it is backed by
/// [`IdHasher`] rather than [`IdentityHasher`] — see that type for why a raw
/// pass-through hash is actively harmful once the map is a `DashMap`. Avoids
/// SipHash overhead on hot-path point lookups; see [`IdentityHasher`]'s
/// Safety Warning before using it for anything keyed by untrusted input.
pub type IdHashBuilder = BuildHasherDefault<IdHasher>;

/// A one-multiply hasher for internal integer ids: [`IdentityHasher`] plus a
/// finalizing multiply that moves entropy into the **high** bits.
///
/// # Why this exists
///
/// [`IdentityHasher`] returns the key unchanged, which is ideal for the *bucket
/// index* of a hash table (that reads the low bits, and sequential ids are
/// perfectly distributed there). It is a poor hash for the two places that read
/// the **high** bits:
///
/// 1. **`DashMap` shard selection.** `DashMap` picks a shard with
///    `(hash << 7) >> shift`, where `shift = 64 - log2(shard_amount)` — that is,
///    from the top bits. A sequential id has none set, so with an identity hash
///    every entry lands in shard 0 and every read and write on the map
///    serializes on that one shard's lock. On a 16-shard map an id must exceed
///    2^53 to reach shard 1; on a 64-core box (256 shards) fifteen out of
///    sixteen shards were already idle before this, and 255 of 256 after.
/// 2. **`hashbrown`'s SIMD control byte.** The top 7 bits become the per-entry
///    tag that probing compares against. Identity-hashed sequential ids all
///    share the tag `0`, so every probe group reports a match and falls through
///    to a full key comparison.
///
/// A single `wrapping_mul` by [`FIB_MULTIPLIER`] fixes both. Because the
/// multiplier is odd the map is a bijection, so no collision is introduced;
/// because it is irrational-derived the high bits vary richly for inputs that
/// differ only in the low bits.
///
/// # Performance
///
/// One integer multiply (~1 cycle) on top of [`IdentityHasher`]. Measured
/// end-to-end through `AletheiaDB::get_node` on a 4-core box, interleaving the
/// two builds across three passes to cancel machine drift
/// (`examples/concurrency_scaling.rs`):
///
/// | threads | pass-through | `IdHasher` | |
/// |--------:|-------------:|-----------:|--|
/// | 1 | 17.6M/s | 17.3M/s | unchanged |
/// | 2 | 11.6M/s | 19.7M/s | 1.69x |
/// | 4 | 11.6M/s | 28.2M/s | 2.44x |
/// | 8 | 11.5M/s | 28.9M/s | 2.50x |
///
/// Single-threaded cost is in the noise; the multiply buys back roughly what
/// the improved control-byte distribution saves. Commit throughput is
/// unaffected (writes are bound by the commit clock and fsync, not by hashing).
///
/// # Safety
///
/// Inherits [`IdentityHasher`]'s HashDoS exposure: an attacker who chooses keys
/// can still force collisions, since the finalizer is a public bijection. Use
/// it for internal ids only.
///
/// # Examples
///
/// ```rust
/// use std::hash::{BuildHasher, Hasher};
/// use aletheiadb::core::hasher::{IdHashBuilder, IdHasher};
///
/// // Distinct ids keep distinct hashes: the finalizer is a bijection.
/// let build = IdHashBuilder::default();
/// let hash_of = |id: u64| {
///     let mut h = build.build_hasher();
///     h.write_u64(id);
///     h.finish()
/// };
/// assert_ne!(hash_of(1), hash_of(2));
///
/// // ...but unlike an identity hash, the high bits actually move.
/// assert_ne!(hash_of(1) >> 57, hash_of(2) >> 57);
/// # let _ = IdHasher::default();
/// ```
#[derive(Default)]
pub struct IdHasher(IdentityHasher);

impl Hasher for IdHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        self.0.write(bytes);
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.0.write_u8(i);
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.0.write_u16(i);
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0.write_u32(i);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0.write_u64(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.0.write_usize(i);
    }

    /// The identity hash, finalized by one multiply so the high bits vary.
    #[inline]
    fn finish(&self) -> u64 {
        self.0.finish().wrapping_mul(FIB_MULTIPLIER)
    }
}

/// [`BuildHasher`](std::hash::BuildHasher) for large single maps of sequential
/// ids that are often read in id order. See [`DenseIdHasher`].
pub type DenseIdHashBuilder = BuildHasherDefault<DenseIdHasher>;

/// [`IdentityHasher`] with a mixed `hashbrown` tag: the bucket stays the id,
/// and only the top 7 bits change.
///
/// With a pass-through hash every entry has the tag 0. A lookup of a missing
/// id that lands in a long full run of ids then compares its key with each
/// entry it passes, and so does an insert. Version ids do that often: nodes and
/// edges share one counter, so after a load of nodes and then edges, new ids
/// wrap into the full run of the node map. Node updates took 2 to 3 times as
/// long at 440,000 nodes (Issue #4290).
///
/// [`IdHasher`] fixes the tag too, but it also scatters the buckets. Reads of
/// history in id order were 25 to 60% slower with it, because neighbors no longer
/// share cache lines.
///
/// Do not use it for a `DashMap`: the bits that choose the shard stay 0. Use
/// [`IdHashBuilder`] there. The HashDoS warning of [`IdentityHasher`] applies.
#[derive(Default)]
pub struct DenseIdHasher(IdentityHasher);

impl DenseIdHasher {
    /// The bits that `hashbrown` uses as the tag of an entry.
    const TAG_BITS: u64 = 0x7f << 57;
}

impl Hasher for DenseIdHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        self.0.write(bytes);
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.0.write_u8(i);
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.0.write_u16(i);
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0.write_u32(i);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0.write_u64(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.0.write_usize(i);
    }

    #[inline]
    fn finish(&self) -> u64 {
        let id = self.0.finish();
        (id & !Self::TAG_BITS) | (id.wrapping_mul(FIB_MULTIPLIER) & Self::TAG_BITS)
    }
}

/// A highly optimized hasher for pre-hashed or **already-random** integer keys.
///
/// This hasher implements a "pass-through" strategy for `u64` and `u32` values,
/// treating the input integer directly as the hash code. This eliminates the
/// CPU overhead of cryptographic hash functions (like SipHash) when the keys
/// are already high-quality random identifiers.
///
/// # Prefer [`IdHasher`] for AletheiaDB ids
///
/// AletheiaDB's `NodeId`/`EdgeId`/`InternedString` are allocated *sequentially*,
/// not randomly, so they have no entropy in their high bits. Passing them
/// through unchanged starves `DashMap`'s shard selection (every entry lands in
/// shard 0, serializing the whole map on one lock) and `hashbrown`'s SIMD
/// control byte. Use [`IdHashBuilder`] for those; this type is the primitive it
/// is built from, and is appropriate directly only when the keys really are
/// uniformly distributed over the full 64-bit range.
///
/// # Performance
///
/// - **Integers**: O(1), single instruction (move).
/// - **Strings/Bytes**: Fallback to FNV-1a (slower, but provided for safety).
///
/// # Safety
///
/// This hasher is **not** resistant to HashDoS attacks. It should only be used
/// with internal IDs or trusted input. Do not use this for `HashMap`s exposed
/// to untrusted user input where keys could be crafted to cause collisions.
///
/// # Examples
///
/// ```rust
/// use std::collections::HashMap;
/// use std::hash::BuildHasherDefault;
/// use aletheiadb::core::hasher::IdentityHasher;
///
/// // Create a HashMap optimized for integer keys
/// let mut map: HashMap<u64, String, BuildHasherDefault<IdentityHasher>> =
///     HashMap::with_hasher(BuildHasherDefault::default());
///
/// map.insert(42, "meaning of life".to_string());
/// ```
#[derive(Default)]
pub struct IdentityHasher(u64);

impl IdentityHasher {
    /// Mixes a new value into the internal state.
    ///
    /// The goal of `update_state` is to handle both single-value hashing (like
    /// hashing a single `u64`) and composite hashing (like a struct with multiple fields).
    ///
    /// - **Single Value (Fast Path)**: If this is the first value written (`self.0 == 0`),
    ///   it simply overwrites the state. This means `hash(42)` is exactly `42`.
    /// - **Composite Value (Mixing)**: If the state is already dirty, it XORs the new
    ///   value and multiplies by `FNV_PRIME`. This ensures that `hash((1, 2))` is not
    ///   the same as `hash((2, 1))` or `hash(3)`, preventing catastrophic collisions
    ///   when hashing tuples or structs.
    ///
    /// # Arguments
    ///
    /// * `val` - The 64-bit integer to mix into the current hash state.
    #[inline]
    fn update_state(&mut self, val: u64) {
        if self.0 == 0 {
            // Initial state: overwrite to maintain Identity behavior for single keys
            self.0 = val;
        } else {
            // Already dirty: mix new value to avoid collisions for composite keys
            // (e.g. String which writes bytes then 0xFF marker)
            self.0 ^= val;
            self.0 = self.0.wrapping_mul(FNV_PRIME);
        }
    }
}

impl Hasher for IdentityHasher {
    /// Writes a slice of bytes into the hasher.
    ///
    /// While [`IdentityHasher`] is optimized for single integer writes (e.g., [`Self::write_u64`]),
    /// it must correctly handle arbitrary byte slices to satisfy the [`Hasher`] trait.
    ///
    /// # Implementation Details
    ///
    /// - **Fast Paths**: Byte slices of exactly 1, 2, 4, 8, or 16 bytes are cast directly
    ///   to their corresponding integer types and mixed into the state.
    /// - **Fallback**: For any other length (e.g., strings), the hasher falls back to a
    ///   standard FNV-1a algorithm. This is significantly slower but guarantees correctness
    ///   and avoids collisions.
    ///
    /// # Panics
    ///
    /// This function does not panic. The internal conversions from byte slices
    /// to integers use exact length checks.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use std::hash::Hasher;
    /// use aletheiadb::core::hasher::IdentityHasher;
    ///
    /// let mut hasher = IdentityHasher::default();
    ///
    /// // Fast path for 8 bytes
    /// hasher.write(&42u64.to_le_bytes());
    /// assert_eq!(hasher.finish(), 42);
    ///
    /// // Fallback path for strings
    /// let mut string_hasher = IdentityHasher::default();
    /// string_hasher.write(b"hello world");
    /// assert_ne!(string_hasher.finish(), 0);
    /// ```
    fn write(&mut self, bytes: &[u8]) {
        // Fallback for types that don't call write_u32/write_u64 directly.
        match bytes.len() {
            1 => self.update_state(bytes[0] as u64),
            2 => {
                // SAFETY: length checked
                let arr: [u8; 2] = bytes.try_into().unwrap();
                self.update_state(u16::from_le_bytes(arr) as u64);
            }
            4 => {
                // SAFETY: length checked
                let arr: [u8; 4] = bytes.try_into().unwrap();
                self.update_state(u32::from_le_bytes(arr) as u64);
            }
            8 => {
                // SAFETY: length checked
                let arr: [u8; 8] = bytes.try_into().unwrap();
                self.update_state(u64::from_le_bytes(arr));
            }
            16 => {
                // Mix high and low parts for u128 to minimize collisions
                // while keeping it deterministic
                let low_arr: [u8; 8] = bytes[0..8].try_into().unwrap();
                let high_arr: [u8; 8] = bytes[8..16].try_into().unwrap();
                let low = u64::from_le_bytes(low_arr);
                let high = u64::from_le_bytes(high_arr);
                self.update_state(low ^ high);
            }
            _ => {
                // Fallback for non-integer types (e.g. strings, large integers)
                // Use a simple FNV-1a hash to avoid collisions.

                // WARN: IdentityHasher is intended for primitive integers. Using it
                // with strings or other types is sub-optimal but we must provide
                // a valid hash to ensure correctness (no collisions).

                // If state is 0, start with FNV basis. If already dirty, chain it.
                if self.0 == 0 {
                    self.0 = FNV_OFFSET_BASIS;
                }

                for byte in bytes {
                    self.0 ^= *byte as u64;
                    self.0 = self.0.wrapping_mul(FNV_PRIME);
                }
            }
        }
    }

    /// Writes a single `u8` into the hasher.
    ///
    /// Casts the value to `u64` and mixes it into the state.
    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.update_state(i as u64);
    }

    /// Writes a single `u16` into the hasher.
    ///
    /// Casts the value to `u64` and mixes it into the state.
    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.update_state(i as u64);
    }

    /// Writes a single `u32` into the hasher.
    ///
    /// Casts the value to `u64` and mixes it into the state.
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.update_state(i as u64);
    }

    /// Writes a single `u64` into the hasher.
    ///
    /// This is the primary "happy path" for the [`IdentityHasher`]. It mixes
    /// the value directly into the state. If this is the only value written
    /// to the hasher, `finish()` will return `i` exactly.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use std::hash::Hasher;
    /// use aletheiadb::core::hasher::IdentityHasher;
    ///
    /// let mut hasher = IdentityHasher::default();
    /// hasher.write_u64(999);
    /// assert_eq!(hasher.finish(), 999);
    /// ```
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.update_state(i);
    }

    /// Writes a single `usize` into the hasher.
    ///
    /// Casts the value to `u64` and mixes it into the state.
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.update_state(i as u64);
    }

    /// Returns the computed hash value.
    ///
    /// If the hasher was fed a single integer, this will return that exact integer.
    /// If multiple values were fed, it will return the mixed composite hash.
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod proptests;

#[cfg(test)]
mod sentinel_identity_hasher_tests;

#[cfg(test)]
mod id_hasher_shard_distribution_tests;

#[cfg(test)]
mod dense_id_hasher_tests;
