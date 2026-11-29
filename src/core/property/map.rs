//! Defines the `PropertyMap` collection used to associate keys with `PropertyValue`s.

use super::*;
use crate::core::error::{Result, StorageError};
use crate::core::hasher::IdentityHasher;
use crate::core::property::value::PropertyValue;
use std::collections::HashMap;
use std::fmt;
use std::hash::BuildHasherDefault;
use std::sync::Arc;

///
/// The underlying HashMap is wrapped in an Arc, making clones very cheap
/// (just incrementing a reference count). This enables efficient sharing
/// of unchanged properties across versions.
#[derive(Clone)]
pub struct PropertyMap {
    pub(crate) inner: Arc<HashMap<PropertyKey, PropertyValue, BuildHasherDefault<IdentityHasher>>>,
    /// Cached serialized size in bytes.
    ///
    /// # Invariants
    ///
    /// This field must strictly equal the result of `serialized_size()` if calculated
    /// from scratch. It is calculated at creation time and maintained incrementally
    /// by `PropertyMapBuilder` and `PropertyMapEdit` to allow O(1) access for WAL
    /// reservation.
    ///
    /// # Copy-on-Write Safety
    ///
    /// `PropertyMap` implements copy-on-write semantics. The public API cannot
    /// change a map. `PropertyMapBuilder` creates a *new* instance with a new
    /// `cached_size`.
    ///
    /// While `inner` is wrapped in an `Arc` for cheap cloning, `cached_size` is
    /// copied by value. This is safe because the underlying `HashMap` is never
    /// mutated in place through shared references. The crate-private
    /// [`edit`](PropertyMap::edit) copies a shared `inner` first. Then it
    /// updates `cached_size` with each edit.
    pub(crate) cached_size: usize,
}

impl PropertyMap {
    /// Create a new empty property map.
    pub fn new() -> Self {
        PropertyMap {
            inner: Arc::new(HashMap::with_hasher(BuildHasherDefault::default())),
            cached_size: 4, // 4 bytes for the count field (0)
        }
    }

    /// Create a property map with the specified capacity.
    pub fn with_capacity(capacity: usize) -> Self {
        PropertyMap {
            inner: Arc::new(HashMap::with_capacity_and_hasher(
                capacity,
                BuildHasherDefault::default(),
            )),
            cached_size: 4, // 4 bytes for the count field (0)
        }
    }

    /// Get a property value by key.
    ///
    /// The key is looked up in the interner for efficient comparison.
    /// Returns None if the key hasn't been interned (and thus cannot be in the map).
    #[inline]
    pub fn get(&self, key: &str) -> Option<&PropertyValue> {
        let interned_key = GLOBAL_INTERNER.get_id(key)?;
        self.get_by_interned_key(&interned_key)
    }

    /// Get a property value by an already-interned key.
    ///
    /// This is more efficient than `get()` when you already have an InternedString.
    /// For internal use and performance-critical paths.
    #[inline]
    pub fn get_by_interned_key(&self, key: &PropertyKey) -> Option<&PropertyValue> {
        self.inner.get(key)
    }

    /// Check if a property exists.
    ///
    /// The key is looked up in the interner for efficient comparison.
    /// Returns false if the key hasn't been interned (and thus cannot be in the map).
    #[inline]
    pub fn contains_key(&self, key: &str) -> bool {
        let Some(interned_key) = GLOBAL_INTERNER.get_id(key) else {
            return false;
        };
        self.contains_interned_key(&interned_key)
    }

    /// Check if a property exists by an already-interned key.
    ///
    /// This is more efficient than `contains_key()` when you already have an InternedString.
    /// For internal use and performance-critical paths.
    #[inline]
    pub fn contains_interned_key(&self, key: &PropertyKey) -> bool {
        self.inner.contains_key(key)
    }

    /// Get the number of properties.
    #[inline]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Check if the property map is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Iterate over all key-value pairs.
    pub fn iter(&self) -> impl Iterator<Item = (&PropertyKey, &PropertyValue)> {
        self.inner.iter()
    }

    /// Get all property keys.
    pub fn keys(&self) -> impl Iterator<Item = &PropertyKey> {
        self.inner.keys()
    }

    /// Get all property values.
    pub fn values(&self) -> impl Iterator<Item = &PropertyValue> {
        self.inner.values()
    }

    /// Create a builder for modifying this property map.
    ///
    /// This enables copy-on-write: if the Arc has multiple references,
    /// the HashMap will be cloned before modification.
    pub fn builder(self) -> PropertyMapBuilder {
        PropertyMapBuilder::from_map(self)
    }

    /// Check if this property map contains any vector properties (dense or sparse).
    ///
    /// This is used to optimize the transaction commit path by only triggering
    /// temporal vector index updates when vector data is actually present.
    ///
    /// Note: This only checks top-level properties. Nested vectors inside
    /// Array values are not currently detected (vectors-in-arrays are not
    /// a supported use case in the current implementation).
    #[inline]
    pub fn contains_vector(&self) -> bool {
        self.inner
            .values()
            .any(|v| matches!(v, PropertyValue::Vector(_) | PropertyValue::SparseVector(_)))
    }

    // ========================================================================
    // Serialization Methods
    // ========================================================================

    /// Serialize this PropertyMap to bytes.
    ///
    /// # Binary Format
    /// ```text
    /// [count:4][key1_len:4][key1_bytes:key1_len][value1_bytes:...]...
    /// ```
    ///
    /// - Count: u32 little-endian, number of key-value pairs
    /// - For each key-value pair:
    ///   - Key length: u32 little-endian
    ///   - Key bytes: UTF-8 encoded string
    ///   - Value: Serialized PropertyValue (includes type tag)
    ///
    /// Keys are serialized in ascending interned-ID order so that
    /// serialize → deserialize → serialize is byte-for-byte idempotent
    /// (required for WAL round-trip fidelity and fuzz testing).
    ///
    /// # Errors
    ///
    /// Returns an error if any PropertyKey cannot be resolved from the interner.
    /// This should never happen in practice as all keys are created via interning.
    pub fn serialize(&self) -> Result<Vec<u8>> {
        let mut buffer = Vec::with_capacity(self.cached_size);
        self.serialize_into(&mut buffer)?;
        Ok(buffer)
    }

    /// Serialize this PropertyMap into an existing buffer.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::InconsistentState` if any PropertyKey cannot be
    /// resolved from the interner, indicating data corruption.
    pub fn serialize_into(&self, buffer: &mut Vec<u8>) -> Result<()> {
        // Reserve space for the entire map to avoid reallocations
        buffer.reserve(self.cached_size);

        buffer.extend_from_slice(&(self.inner.len() as u32).to_le_bytes());

        // Sort by interned key ID to produce a deterministic byte order.
        // HashMap iteration order is not stable across insertions, so without
        // sorting, serialize → deserialize → serialize can produce different
        // bytes (keys in a different sequence), breaking WAL round-trip fidelity.
        let mut entries: Vec<(&PropertyKey, &PropertyValue)> = self.inner.iter().collect();
        entries.sort_unstable_by_key(|(k, _)| **k);

        for (key, value) in entries {
            let value: &PropertyValue = value;
            // Serialize key: resolve InternedString to actual string
            // Use with_str to avoid Arc cloning overhead
            GLOBAL_INTERNER
                .resolve_with(*key, |key_str| {
                    let key_bytes = key_str.as_bytes();
                    buffer.extend_from_slice(&(key_bytes.len() as u32).to_le_bytes());
                    buffer.extend_from_slice(key_bytes);
                })
                .ok_or_else(|| {
                    crate::core::error::Error::Storage(StorageError::InconsistentState {
                        reason: format!(
                            "PropertyKey {} not found in interner - data corruption detected",
                            key.as_u32()
                        ),
                    })
                })?;

            // Serialize value
            value.serialize_into(buffer)?;
        }
        Ok(())
    }

    /// Deserialize a PropertyMap from bytes.
    ///
    /// Returns the deserialized map and the number of bytes consumed.
    pub fn deserialize(bytes: &[u8]) -> Result<(Self, usize)> {
        if bytes.len() < 4 {
            return Err(StorageError::CorruptedData(
                "Buffer too short for PropertyMap count".to_string(),
            )
            .into());
        }

        let count = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize;

        // Prevent DoS via memory exhaustion from malicious input
        if count > MAX_PROPERTY_MAP_CAPACITY {
            return Err(StorageError::CorruptedData(format!(
                "PropertyMap count {} exceeds maximum allowed {}",
                count, MAX_PROPERTY_MAP_CAPACITY
            ))
            .into());
        }

        let mut offset = 4;

        // Prevent DoS via pre-allocation amplification:
        // Ensure we have at least 5 bytes per entry (minimum size)
        // Key length (4) + Key data (0) + Value tag (1) = 5 bytes
        // Use checked arithmetic to prevent overflow in count * 5
        let min_required_bytes = count.saturating_mul(5);
        if bytes.len().saturating_sub(offset) < min_required_bytes {
            return Err(StorageError::CorruptedData(format!(
                "Insufficient buffer size for PropertyMap entries: need {} bytes, have {}",
                min_required_bytes,
                bytes.len().saturating_sub(offset)
            ))
            .into());
        }

        let mut map = HashMap::with_capacity_and_hasher(count, BuildHasherDefault::default());
        // Track the actual logical size of the map to validate against consumed bytes
        let mut calculated_size: usize = 4;

        for _ in 0..count {
            // Read key length
            if bytes.len() < offset + 4 {
                return Err(StorageError::CorruptedData(
                    "Buffer too short for property key length".to_string(),
                )
                .into());
            }
            // SAFETY: Length check above guarantees 4 bytes available
            let key_len =
                u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
            offset += 4;

            // Read key
            if bytes.len() < offset + key_len {
                return Err(StorageError::CorruptedData(
                    "Buffer too short for property key data".to_string(),
                )
                .into());
            }
            let key_str = std::str::from_utf8(&bytes[offset..offset + key_len]).map_err(|e| {
                StorageError::CorruptedData(format!("Invalid UTF-8 in property key: {}", e))
            })?;
            // Intern the key for efficient storage and comparison
            let key = GLOBAL_INTERNER.intern(key_str)?;
            offset += key_len;

            // Read value
            let (value, consumed) = PropertyValue::deserialize(&bytes[offset..])?;

            // Validate size consistency
            let key_size = 4 + key_len;
            calculated_size = calculated_size
                .saturating_add(key_size)
                .saturating_add(consumed);

            offset += consumed;

            if map.insert(key, value).is_some() {
                // If we encounter a duplicate key, the map's logical size shrinks (replacement),
                // but the input stream 'offset' keeps growing. This mismatch indicates
                // a non-canonical or corrupted stream (standard serialization implies unique keys).
                //
                // We enforce strict validation: offset (consumed bytes) must match
                // the logical size of the constructed map.
                return Err(StorageError::CorruptedData(format!(
                    "Duplicate property key found during deserialization: '{}'. \
                     This indicates corrupted data or invalid serialization format.",
                    key_str
                ))
                .into());
            }
        }

        // Final validation: The bytes consumed must match the logical size of the map.
        // If they differ, it implies hidden data, duplicates (caught above), or
        // inconsistent size calculations.
        if offset != calculated_size {
            return Err(StorageError::CorruptedData(format!(
                "PropertyMap deserialization size mismatch: consumed {} bytes but logical size is {}. \
                 Data corruption suspected.",
                offset, calculated_size
            ))
            .into());
        }

        Ok((
            PropertyMap {
                inner: Arc::new(map),
                cached_size: calculated_size,
            },
            offset,
        ))
    }

    /// Start an in-place edit (Issue #3883).
    ///
    /// If the inner map is shared, this copies it one time. Other handles do
    /// not see the edits. `new_keys` gives the number of keys to add. It is
    /// called only for a copy, to reserve space in the copy.
    pub(crate) fn edit(&mut self, new_keys: impl FnOnce(&Self) -> usize) -> PropertyMapEdit<'_> {
        if Arc::get_mut(&mut self.inner).is_none() {
            let needed = self.inner.len().saturating_add(new_keys(self));
            let map = if needed <= self.inner.capacity() {
                // A table clone copies slot for slot. It does not rehash.
                (*self.inner).clone()
            } else {
                // The clone is too small. Make one table of the full size.
                let mut map =
                    HashMap::with_capacity_and_hasher(needed, BuildHasherDefault::default());
                map.extend(self.inner.iter().map(|(k, v)| (*k, v.clone())));
                map
            };
            self.inner = Arc::new(map);
        }
        PropertyMapEdit {
            // The map is unique now, so `make_mut` does not copy it.
            map: Arc::make_mut(&mut self.inner),
            size: &mut self.cached_size,
        }
    }

    /// Estimate the heap memory usage of this property map in bytes.
    ///
    /// This provides a rough estimate of heap allocations, useful for memory
    /// accounting in tiered storage migration decisions. The estimate includes:
    ///
    /// - HashMap internal storage overhead
    /// - PropertyKey storage (interned, so minimal)
    /// - PropertyValue heap allocations (strings, vectors, etc.)
    ///
    /// Note: Due to Arc sharing, actual memory usage may be lower if this
    /// PropertyMap shares its underlying data with other instances.
    pub fn estimated_heap_size(&self) -> usize {
        // HashMap overhead: capacity * (key_size + value_size + ~8 bytes overhead per entry)
        let mut size = self.inner.capacity()
            * (std::mem::size_of::<PropertyKey>() + std::mem::size_of::<PropertyValue>() + 8);

        // Add heap sizes of individual values
        for value in self.inner.values() {
            let value: &PropertyValue = value;
            size += value.estimated_heap_size();
        }

        size
    }

    /// Calculate the number of bytes required for serialization.
    ///
    /// This returns a cached value calculated during map construction, providing
    /// O(1) access. This is critical for WAL performance where we need to
    /// pre-allocate buffers.
    #[inline(always)]
    pub fn serialized_size(&self) -> usize {
        self.cached_size
    }
}

impl PartialEq for PropertyMap {
    fn eq(&self, other: &Self) -> bool {
        // Fast path: if both maps share the same underlying Arc, they are identical.
        // This is a O(1) check that avoids iterating over the map.
        //
        // NOTE: This treats shared pointers as equal even if they contain NaNs
        // (which normally compare unequal). This is generally desired for database
        // identity semantics but technically differs from strict IEEE 754 value equality.
        if Arc::ptr_eq(&self.inner, &other.inner) {
            return true;
        }

        // Fast path: if serialized sizes differ, maps must be different.
        if self.cached_size != other.cached_size {
            return false;
        }

        // Slow path: compare contents
        self.inner == other.inner
    }
}

impl fmt::Debug for PropertyMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut map = f.debug_map();
        // Collect entries and pre-resolve keys to sort them for deterministic output
        // We map to (resolved_str, raw_id, value)
        let mut entries: Vec<_> = self
            .inner
            .iter()
            .map(|(key, value)| {
                let resolved = GLOBAL_INTERNER.resolve_with(*key, |s| s.to_string());
                (resolved, *key, value)
            })
            .collect();

        // Sort by resolved string if available, otherwise by ID
        // Resolved keys always come before unresolved ones for consistency
        entries.sort_by(|(s1, k1, _), (s2, k2, _)| match (s1, s2) {
            (Some(a), Some(b)) => a.cmp(b),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => k1.cmp(k2),
        });

        for (resolved, key, value) in entries {
            if let Some(key_str) = resolved {
                map.entry(&key_str, value);
            } else {
                map.entry(&key, value);
            }
        }
        map.finish()
    }
}

impl Default for PropertyMap {
    fn default() -> Self {
        Self::new()
    }
}

/// Value size used when `serialized_size()` fails (recursion limit).
///
/// The size can be wrong in this case. This is safe because `serialize()`
/// checks the limits again. The large 10 MB value prevents abuse.
const RECURSION_PENALTY_SIZE: usize = 10 * 1024 * 1024;

/// Serialized size of an entry key: length prefix (4) plus the string bytes.
#[inline]
fn entry_key_size(key: PropertyKey) -> usize {
    4 + GLOBAL_INTERNER
        .resolve_with(key, |s| s.len())
        .unwrap_or(256)
}

/// Serialized size of an entry value.
#[inline]
fn entry_value_size(value: &PropertyValue) -> usize {
    value.serialized_size().unwrap_or(RECURSION_PENALTY_SIZE)
}

impl FromIterator<(PropertyKey, PropertyValue)> for PropertyMap {
    fn from_iter<I: IntoIterator<Item = (PropertyKey, PropertyValue)>>(iter: I) -> Self {
        let iter = iter.into_iter();
        let (lower, _) = iter.size_hint();
        let mut map = HashMap::with_capacity_and_hasher(lower, BuildHasherDefault::default());
        let mut size: usize = 4; // Count field

        for (key, value) in iter {
            let key_size = entry_key_size(key);
            let val_size = entry_value_size(&value);

            size = size.saturating_add(key_size).saturating_add(val_size);

            if let Some(old_val) = map.insert(key, value) {
                // If replaced, subtract the size of the old entry (key + value)
                // Key size is the same since it's the same key ID
                size = size
                    .saturating_sub(key_size)
                    .saturating_sub(entry_value_size(&old_val));
            }
        }

        PropertyMap {
            inner: Arc::new(map),
            cached_size: size,
        }
    }
}

/// An in-place edit of one [`PropertyMap`] (Issue #3883).
///
/// Each edit updates the map's `cached_size` with the same rule as
/// `FromIterator`. Get one from [`PropertyMap::edit`].
pub(crate) struct PropertyMapEdit<'a> {
    map: &'a mut HashMap<PropertyKey, PropertyValue, BuildHasherDefault<IdentityHasher>>,
    size: &'a mut usize,
}

impl PropertyMapEdit<'_> {
    /// Get a value by key.
    #[inline]
    pub(crate) fn get(&self, key: &PropertyKey) -> Option<&PropertyValue> {
        self.map.get(key)
    }

    /// Insert an entry. Replace the value if the key is present.
    #[inline]
    pub(crate) fn insert(&mut self, key: PropertyKey, value: PropertyValue) {
        let val_size = entry_value_size(&value);
        *self.size = match self.map.insert(key, value) {
            Some(old) => self
                .size
                .saturating_sub(entry_value_size(&old))
                .saturating_add(val_size),
            None => self
                .size
                .saturating_add(entry_key_size(key))
                .saturating_add(val_size),
        };
    }

    /// Remove an entry. Do nothing if the key is not present.
    #[inline]
    pub(crate) fn remove(&mut self, key: &PropertyKey) {
        if let Some(old) = self.map.remove(key) {
            *self.size = self
                .size
                .saturating_sub(entry_key_size(*key))
                .saturating_sub(entry_value_size(&old));
        }
    }
}

/// Builder for creating or modifying property maps with copy-on-write semantics.
pub struct PropertyMapBuilder {
    pub(crate) map: HashMap<PropertyKey, PropertyValue, BuildHasherDefault<IdentityHasher>>,
    current_size: usize,
}

impl PropertyMapBuilder {
    /// Create a new builder with an empty map.
    pub fn new() -> Self {
        PropertyMapBuilder {
            map: HashMap::with_hasher(BuildHasherDefault::default()),
            current_size: 4, // Count field
        }
    }

    /// Create a builder from an existing PropertyMap.
    ///
    /// This will clone the underlying HashMap if the Arc has multiple references,
    /// implementing copy-on-write semantics.
    pub fn from_map(prop_map: PropertyMap) -> Self {
        let current_size = prop_map.cached_size;
        let map = Arc::try_unwrap(prop_map.inner).unwrap_or_else(|arc| (*arc).clone());
        PropertyMapBuilder { map, current_size }
    }

    /// Insert a property.
    ///
    /// The key is automatically interned. If interning fails (capacity exceeded),
    /// returns self unchanged.
    ///
    /// Panics if recursion depth limit is exceeded.
    pub fn insert<V: Into<PropertyValue>>(self, key: &str, value: V) -> Self {
        self.try_insert(key, value)
            .expect("Property insertion failed (recursion depth limit exceeded)")
    }

    /// Insert a property (fallible).
    pub fn try_insert<V: Into<PropertyValue>>(mut self, key: &str, value: V) -> Result<Self> {
        // Warden: Propagate interning errors (e.g. CapacityExceeded) to prevent silent data loss.
        // Previously, failure to intern would silently drop the property, which is a security risk.
        let interned_key = GLOBAL_INTERNER.intern(key)?;
        let val = value.into();
        let val_size = val.serialized_size()?;

        if let Some(old_val) = self.map.insert(interned_key, val) {
            // Replaced existing entry
            // Key size is unchanged (same key ID means same string)
            self.current_size = self
                .current_size
                .saturating_sub((&old_val as &PropertyValue).serialized_size()?)
                .saturating_add(val_size);
        } else {
            // New entry
            let key_size = 4 + key.len(); // Length prefix (4) + string bytes
            self.current_size = self
                .current_size
                .saturating_add(key_size)
                .saturating_add(val_size);
        }
        Ok(self)
    }

    /// Insert a property with an already-interned key.
    ///
    /// Panics if recursion depth limit is exceeded.
    pub fn insert_by_key(self, key: PropertyKey, value: PropertyValue) -> Self {
        self.try_insert_by_key(key, value)
            .expect("Property insertion failed (recursion depth limit exceeded)")
    }

    /// Insert a property with an already-interned key (fallible).
    pub fn try_insert_by_key(mut self, key: PropertyKey, value: PropertyValue) -> Result<Self> {
        let val_size = value.serialized_size()?;

        if let Some(old_val) = self.map.insert(key, value) {
            // Replaced existing entry - key size constant
            self.current_size = self
                .current_size
                .saturating_sub((&old_val as &PropertyValue).serialized_size()?)
                .saturating_add(val_size);
        } else {
            // New entry - need key size!
            // We must look up the string length since we only have the ID.
            // This is a tradeoff: we pay lookup cost for new keys, but
            // avoid it for updates and for subsequent serialization size checks.
            let key_len = GLOBAL_INTERNER
                .resolve_with(key, |s| s.len())
                .unwrap_or_else(|| {
                    // This should be unreachable if the PropertyKey is valid (which it should be).
                    // In debug builds, we panic to catch this state corruption.
                    // In release, we fallback to a safe estimate (256 bytes) to avoid crashing.
                    debug_assert!(false, "PropertyKey {} missing from interner", key.as_u32());
                    256
                });
            let key_size = 4 + key_len;
            self.current_size = self
                .current_size
                .saturating_add(key_size)
                .saturating_add(val_size);
        }
        Ok(self)
    }

    /// Insert a vector property (convenience method for embeddings).
    ///
    /// This is a convenience wrapper around `insert()` for vector properties,
    /// commonly used for storing embeddings in nodes and edges.
    ///
    /// # Example
    ///
    /// ```rust
    /// use aletheiadb::core::property::PropertyMapBuilder;
    ///
    /// let embedding = vec![0.1f32, 0.2, 0.3, 0.4];
    /// let props = PropertyMapBuilder::new()
    ///     .insert("name", "Document")
    ///     .insert_vector("embedding", &embedding)
    ///     .build();
    ///
    /// assert_eq!(
    ///     props.get("embedding").and_then(|v| v.as_vector()),
    ///     Some(&embedding[..])
    /// );
    /// ```
    pub fn insert_vector(self, key: &str, vector: &[f32]) -> Self {
        self.insert(key, PropertyValue::vector(vector))
    }

    /// Insert a vector property (fallible).
    pub fn try_insert_vector(self, key: &str, vector: &[f32]) -> Result<Self> {
        self.try_insert(key, PropertyValue::try_vector(vector)?)
    }

    /// Remove a property.
    ///
    /// The key is automatically interned before removal.
    /// If interning fails (capacity exceeded), returns self unchanged.
    ///
    /// Panics if serialization size calculation fails.
    pub fn remove(self, key: &str) -> Self {
        self.try_remove(key).expect("Property removal failed")
    }

    /// Remove a property (fallible).
    pub fn try_remove(self, key: &str) -> Result<Self> {
        let Some(interned_key) = GLOBAL_INTERNER.get_id(key) else {
            return Ok(self);
        };
        self.try_remove_by_key(&interned_key)
    }

    /// Remove a property by an already-interned key.
    ///
    /// Panics if serialization size calculation fails.
    pub fn remove_by_key(self, key: &PropertyKey) -> Self {
        self.try_remove_by_key(key)
            .expect("Property removal failed")
    }

    /// Remove a property by an already-interned key (fallible).
    pub fn try_remove_by_key(mut self, key: &PropertyKey) -> Result<Self> {
        let old_val = self.map.remove(key);
        if let Some(old_val) = old_val {
            let key_len = GLOBAL_INTERNER
                .resolve_with(*key, |s| s.len())
                .unwrap_or(256);
            let key_size = 4 + key_len;
            self.current_size = self
                .current_size
                .saturating_sub(key_size)
                .saturating_sub((&old_val as &PropertyValue).serialized_size()?);
        }
        Ok(self)
    }

    /// Build the final PropertyMap.
    pub fn build(self) -> PropertyMap {
        PropertyMap {
            inner: Arc::new(self.map),
            cached_size: self.current_size,
        }
    }
}

impl Default for PropertyMapBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Macro for creating property maps with a convenient syntax.
///
/// # Examples
///
/// ```ignore
/// let props = properties! {
///     "name" => "Alice",
///     "age" => 30,
///     "active" => true,
/// };
/// ```
#[macro_export]
macro_rules! properties {
    ($($key:expr => $value:expr),* $(,)?) => {
        {
            let mut builder = $crate::core::property::PropertyMapBuilder::new();
            $(
                builder = builder.insert($key, $value);
            )*
            builder.build()
        }
    };
}

#[cfg(test)]
mod tests {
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
}
