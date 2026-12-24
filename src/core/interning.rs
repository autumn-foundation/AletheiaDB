//! String interning for memory efficiency.
//!
//! This module provides a thread-safe string interner that maps strings to small
//! integer IDs. This is particularly useful for labels and property keys that are
//! repeated many times throughout the database.
//!
//! Benefits:
//! - Reduces memory usage (4 bytes instead of 24 for each string reference)
//! - Enables O(1) string equality checks (compare u32 instead of string contents)
//! - Thread-safe without locking (uses DashMap)

use crate::core::hasher::IdHashBuilder;
use dashmap::DashMap;
use std::fmt;
use std::hash::BuildHasherDefault;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// Default maximum number of interned strings (DoS protection).
///
/// Raised from 100_000 to 10_000_000 (Issue: configurable interner cap): a
/// legitimately large dataset (e.g. a code graph with high-cardinality file
/// paths / symbol names as property values) can intern well past 100K unique
/// strings. This is a **COUNT** cap, not a memory cap: at ~100 bytes of
/// map/pointer overhead per entry plus the string's own bytes, 10M *short*
/// entries sit around ~1–1.6 GB (typical case), but the true worst case is
/// `count × (overhead + string bytes)`, with string bytes bounded only by the
/// per-string [`crate::storage::index_persistence::MAX_STRING_LENGTH`] (10 MB) —
/// so it is paired with that per-string cap rather than being a hard memory
/// ceiling. It remains near-impossible to hit for realistic workloads. The cap
/// is configurable at runtime via
/// [`StringInterner::set_max_capacity`] (driven from
/// `persistence.max_interned_strings`) and via the
/// [`MAX_INTERNED_STRINGS_ENV`] environment variable.
pub const DEFAULT_MAX_INTERNED_STRINGS: usize = 10_000_000;

/// How long get_all_strings() waits for a reserved ID to appear before it
/// assumes the interner is broken.
///
/// A wall-clock bound, not an iteration count: the writer holds the slot
/// between `next_id.fetch_add` and the reverse-map insert, and if the OS
/// deschedules it there a fixed number of `yield_now` spins can run out in a
/// fraction of a millisecond on a loaded machine (seen on a macOS CI runner
/// in `tests/havoc_interner.rs`).
const MAX_SPIN_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Common strings that are pre-interned at startup for optimal performance.
///
/// These strings represent frequently used property keys and labels across
/// typical graph database usage patterns. Pre-interning them eliminates the
/// initial allocation overhead on first access.
pub const COMMON_STRINGS: &[&str] = &[
    "name",
    "id",
    "type",
    "label",
    "created_at",
    "updated_at",
    "valid_from",
    "valid_to",
    "tx_from",
    "tx_to",
];

/// A small, copyable handle to an interned string.
///
/// This is just a u32 ID that can be used to look up the original string
/// in the interner. It's Copy, so passing it around is very cheap.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InternedString(u32);

impl InternedString {
    /// Create an InternedString from a raw u32 ID.
    ///
    /// # Safety
    /// This is safe but the caller must ensure the ID is valid in the interner.
    #[inline]
    pub const fn from_raw(id: u32) -> Self {
        InternedString(id)
    }

    /// Get the raw u32 ID.
    #[inline]
    pub const fn as_u32(self) -> u32 {
        self.0
    }
}

impl fmt::Display for InternedString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Try to resolve using the global interner first
        // This makes debugging much easier by showing the actual string
        // We use resolve_with to avoid allocating a new String just for display
        let result = GLOBAL_INTERNER.resolve_with(*self, |s| write!(f, "{s}"));

        // If resolution failed (e.g. ID from a local interner), fallback to showing ID
        match result {
            Some(res) => res,
            None => write!(f, "Interned({})", self.0),
        }
    }
}

impl fmt::Debug for InternedString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Try to resolve using the global interner first
        let result = GLOBAL_INTERNER.resolve_with(*self, |s| write!(f, "InternedString(\"{s}\")"));

        match result {
            Some(res) => res,
            None => write!(f, "InternedString({})", self.0),
        }
    }
}

/// Thread-safe string interner.
///
/// This interner maintains a bidirectional mapping between strings and IDs:
/// - String → ID: For interning new strings
/// - ID → String: For resolving interned strings
///
/// The interner is designed to be used as a singleton (via lazy_static or similar).
pub struct StringInterner {
    /// Maps strings to their IDs.
    string_to_id: DashMap<Arc<str>, InternedString>,
    /// Maps IDs back to strings.
    /// Uses `IdHashBuilder` for O(1) lookups without SipHash overhead, and so
    /// that sequential `InternedString` ids spread across the map's shards.
    id_to_string: DashMap<InternedString, Arc<str>, IdHashBuilder>,
    /// Next ID to assign.
    next_id: AtomicU32,
    /// Maximum number of strings to intern (DoS protection).
    ///
    /// Atomic so it can be reconfigured at database `open()` time via
    /// [`Self::set_max_capacity`] (driven from `persistence.max_interned_strings`)
    /// without rebuilding the process-global interner. Read only on the slow
    /// (new-id) intern path, so the atomic load stays off the already-interned
    /// fast path.
    max_capacity: AtomicUsize,
    /// Process-unique tag of the current id space. It changes on
    /// [`Self::clear`], so a reader that remembers how far it scanned
    /// (see [`Self::for_each_string_from`]) can tell that its position no
    /// longer means anything.
    generation: AtomicU64,
}

/// Source of [`StringInterner::generation`] tags. Shared by every interner,
/// so no two id spaces in the process carry the same tag.
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

fn fresh_generation() -> u64 {
    NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
}

impl StringInterner {
    /// Create a new empty string interner with default capacity limit.
    pub fn new() -> Self {
        Self::with_max_capacity(DEFAULT_MAX_INTERNED_STRINGS)
    }

    /// Create a new string interner with a custom maximum capacity.
    pub fn with_max_capacity(max_capacity: usize) -> Self {
        StringInterner {
            string_to_id: DashMap::new(),
            id_to_string: DashMap::with_hasher(BuildHasherDefault::default()),
            next_id: AtomicU32::new(0),
            max_capacity: AtomicUsize::new(max_capacity),
            generation: AtomicU64::new(fresh_generation()),
        }
    }

    /// Reconfigure the maximum number of strings this interner will hold.
    ///
    /// Called at database `open()` time to drive the process-global
    /// [`GLOBAL_INTERNER`] from `persistence.max_interned_strings`. This only
    /// changes the threshold for interning *new* strings; it never evicts or
    /// renumbers already-interned strings, so raising the cap is always safe and
    /// lowering it merely refuses new interns past the lower bound.
    pub(crate) fn set_max_capacity(&self, max_capacity: usize) {
        self.max_capacity.store(max_capacity, Ordering::Relaxed);
    }

    /// The current maximum number of strings this interner will hold.
    pub fn max_capacity(&self) -> usize {
        self.max_capacity.load(Ordering::Relaxed)
    }

    /// Intern a string, returning its ID.
    ///
    /// If the string was already interned, returns the existing ID.
    /// Otherwise, assigns a new ID and stores the string.
    ///
    /// This method is thread-safe and lock-free.
    ///
    /// # Errors
    /// Returns `Error::Storage(StorageError::CapacityExceeded)` if the maximum
    /// capacity is exceeded (DoS protection). This prevents unbounded memory growth.
    pub fn intern<S: AsRef<str>>(
        &self,
        string: S,
    ) -> std::result::Result<InternedString, crate::core::error::Error> {
        let string = string.as_ref();

        // Fast path: check if already interned (avoids Arc allocation)
        if let Some(id) = self.get_id(string) {
            return Ok(id);
        }

        // Slow path: need to intern the string
        // Use entry API for atomic check-and-insert
        // This prevents race conditions where two threads could assign different IDs
        // to the same string
        let arc_str: Arc<str> = Arc::from(string);

        self.string_to_id
            .entry(arc_str.clone())
            .or_try_insert_with(|| {
                // Atomically reserve an ID first to prevent capacity check race
                let id_value = self.next_id.fetch_add(1, Ordering::Relaxed);

                // Load the (possibly reconfigured) capacity on the slow path only.
                let max_capacity = self.max_capacity.load(Ordering::Relaxed);

                // Check if we exceeded capacity AFTER reserving ID. `id_value` is
                // a `u32` (the id space is `AtomicU32`), so any configured cap at
                // or above `u32::MAX` is unreachable by construction — the id
                // generator saturates first. Callers clamp the configured cap to
                // `u32::MAX` at `open()` so the effective cap is honest. Compare in
                // usize so no truncation occurs at the boundary.
                if id_value as usize >= max_capacity {
                    // Best effort: undo the reservation
                    self.next_id.fetch_sub(1, Ordering::Relaxed);

                    return Err(crate::core::error::Error::Storage(
                        crate::core::error::StorageError::CapacityExceeded {
                            resource: "string interner".to_string(),
                            current: id_value as usize,
                            limit: max_capacity,
                        },
                    ));
                }

                let id = InternedString(id_value);

                // Store the reverse mapping
                self.id_to_string.insert(id, arc_str.clone());

                Ok(id)
            })
            .map(|r| *r)
    }

    /// Intern a string without capacity checks.
    ///
    /// # Safety
    /// This method bypasses capacity limits. It should only be used in trusted
    /// internal contexts where the string is known to be valid and necessary,
    /// such as WAL recovery or deserialization of known-good data.
    ///
    /// Using this method with untrusted input could lead to unbounded memory growth.
    #[inline]
    #[allow(dead_code)] // Available for internal use (WAL recovery, etc.)
    pub(crate) fn intern_unchecked<S: AsRef<str>>(&self, string: S) -> InternedString {
        let string = string.as_ref();

        // Fast path: check if already interned
        if let Some(id) = self.get_id(string) {
            return id;
        }

        // Slow path: intern without capacity check
        let arc_str: Arc<str> = Arc::from(string);

        *self.string_to_id.entry(arc_str.clone()).or_insert_with(|| {
            let id_value = self.next_id.fetch_add(1, Ordering::Relaxed);
            let id = InternedString(id_value);
            self.id_to_string.insert(id, arc_str.clone());
            id
        })
    }

    /// Resolve an interned string ID back to the original string.
    ///
    /// Returns None if the ID is not valid (was never interned).
    ///
    /// # Performance Note
    ///
    /// This method clones the underlying `Arc<str>`, which involves atomic reference
    /// counting operations.
    ///
    /// - **For read-only access**: Use [`resolve_with`](Self::resolve_with) to avoid Arc cloning.
    /// - **When an owned Arc is needed**: Use this method (`resolve`).
    ///
    /// Resolves an interned string to an owned `Arc<str>`.
    ///
    /// # Why?
    /// If you absolutely need an owned copy of the string (e.g., to send across threads),
    /// this function will retrieve it. However, prefer `resolve_with` to avoid cloning
    /// the Arc if you only need temporary read access.
    #[deprecated(
        since = "0.1.0",
        note = "Use resolve_with() for read-only access; use resolve() only when an owned Arc<str> is strictly required"
    )]
    pub fn resolve(&self, id: InternedString) -> Option<Arc<str>> {
        self.id_to_string
            .get(&id)
            .map(|entry| Arc::clone(entry.value()))
    }

    /// Get the string as a &str without cloning the Arc.
    ///
    /// This is useful when you just need to read the string temporarily.
    ///
    /// **Note:** For read-only access, prefer [`resolve_with`](Self::resolve_with) to avoid Arc cloning overhead.
    /// This method still clones the Arc internally.
    pub fn get(&self, id: InternedString) -> Option<impl AsRef<str> + '_> {
        self.id_to_string.get(&id).map(|entry| {
            let arc: Arc<str> = Arc::clone(entry.value());
            arc
        })
    }

    /// Access the interned string via a callback without cloning the Arc.
    ///
    /// This is more efficient than `resolve()` or `get()` when you only need
    /// temporary read access to the string, as it avoids atomic reference
    /// counting operations.
    ///
    /// This is particularly useful for:
    /// - Display and logging operations
    /// - Serialization
    /// - String comparisons
    /// - Any read-only operation that doesn't need to own the string
    ///
    /// # Performance Example
    ///
    /// When serializing property keys, this avoids Arc clones:
    /// ```ignore
    /// // Instead of:
    /// let key_str = interner.resolve(key_id)?;
    /// serializer.serialize_str(key_str.as_ref())?; // Arc clone overhead
    ///
    /// // Use:
    /// interner.resolve_with(key_id, |s| serializer.serialize_str(s))?;
    /// ```
    ///
    /// # Examples
    ///
    /// ```
    /// use aletheiadb::core::interning::StringInterner;
    ///
    /// let interner = StringInterner::new();
    /// let id = interner.intern("hello").unwrap();
    ///
    /// // Efficient: no Arc clone
    /// let len = interner.resolve_with(id, |s| s.len()).unwrap();
    /// assert_eq!(len, 5);
    ///
    /// // Can return any type from the callback
    /// let uppercase = interner.resolve_with(id, |s| s.to_uppercase()).unwrap();
    /// assert_eq!(uppercase, "HELLO");
    /// ```
    pub fn resolve_with<F, R>(&self, id: InternedString, f: F) -> Option<R>
    where
        F: FnOnce(&str) -> R,
    {
        self.id_to_string
            .get(&id)
            .map(|entry| f(entry.value().as_ref()))
    }

    /// Access the interned string via a callback (deprecated - use [`resolve_with`](Self::resolve_with)).
    #[deprecated(since = "0.1.0", note = "Use resolve_with() instead")]
    pub fn with_str<F, R>(&self, id: InternedString, f: F) -> Option<R>
    where
        F: FnOnce(&str) -> R,
    {
        self.resolve_with(id, f)
    }

    /// Resolve an interned string to an owned `String`, or compute a fallback
    /// if the ID is somehow not (or no longer) present.
    ///
    /// A resolve miss should not happen for an ID obtained from a live
    /// `Node`/`Edge`/property key, but callers across the codebase each need
    /// their own fallback text (an empty string, a diagnostic placeholder,
    /// etc.) for the case where it does. This centralizes the resolve step
    /// so each call site only has to supply its fallback.
    pub fn resolve_or_else<F: FnOnce() -> String>(
        &self,
        id: InternedString,
        fallback: F,
    ) -> String {
        self.resolve_with(id, |s| s.to_string())
            .unwrap_or_else(fallback)
    }

    /// Check if a string has been interned.
    pub fn contains<S: AsRef<str>>(&self, string: S) -> bool {
        self.string_to_id.contains_key(string.as_ref())
    }

    /// Get the ID of a string if it has been interned.
    pub fn get_id<S: AsRef<str>>(&self, string: S) -> Option<InternedString> {
        self.string_to_id
            .get(string.as_ref())
            .map(|entry| *entry.value())
    }

    /// The interned text of `string`, shared with the interner, if `string`
    /// has been interned.
    pub(crate) fn shared(&self, string: &str) -> Option<Arc<str>> {
        self.string_to_id
            .get(string)
            .map(|entry| Arc::clone(entry.key()))
    }

    /// Get the number of interned strings.
    pub fn len(&self) -> usize {
        self.string_to_id.len()
    }

    /// Check if the interner is empty.
    pub fn is_empty(&self) -> bool {
        self.string_to_id.is_empty()
    }

    /// Clear all interned strings.
    ///
    /// This invalidates all existing InternedString IDs!
    pub fn clear(&self) {
        self.string_to_id.clear();
        self.id_to_string.clear();
        self.next_id.store(0, Ordering::Relaxed);
        self.generation.store(fresh_generation(), Ordering::Relaxed);
    }

    /// The tag of the current id space. Two reads return the same tag only
    /// if [`Self::clear`] did not run between them, and no other interner
    /// ever returns it.
    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    /// Calls `f` with each string whose id is `start` or more, in id order.
    ///
    /// Like [`Self::get_all_strings`], it waits for an intern that has
    /// reserved an id but not stored its string yet, and skips an id that a
    /// capacity rollback gave back. It returns the scan's watermark: every id
    /// below it was passed to `f`, so a later scan can start there. A rolled
    /// back id can be handed out again, so the watermark stops at the first
    /// one; ids past it may be passed to `f` again by the next scan.
    pub(crate) fn for_each_string_from(&self, start: u32, mut f: impl FnMut(&Arc<str>)) -> u32 {
        let end = self.next_id.load(Ordering::Relaxed);
        let mut watermark = None;
        for id in start..end {
            match self.wait_for_string(id as usize) {
                Some(string) => f(&string),
                None => {
                    watermark.get_or_insert(id);
                }
            }
        }
        watermark.unwrap_or(end.max(start))
    }

    /// The string at `id`, waiting while an intern that reserved `id` has not
    /// stored it yet. `None` when `id` is at or past the next id (rolled back).
    fn wait_for_string(&self, id: usize) -> Option<Arc<str>> {
        let started = std::time::Instant::now();
        loop {
            if let Some(entry) = self.id_to_string.get(&InternedString::from_raw(id as u32)) {
                return Some(Arc::clone(entry.value()));
            }
            // Holes occur because intern() increments next_id BEFORE inserting
            // into the map. If next_id has been rolled back (e.g. capacity
            // exceeded), the id is not coming.
            if id >= self.next_id.load(Ordering::Relaxed) as usize {
                return None;
            }
            std::thread::yield_now();
            // Safety valve: don't spin forever if something is truly broken
            if started.elapsed() > MAX_SPIN_WAIT {
                panic!(
                    "Deadlock detected in get_all_strings: ID {id} never appeared after {MAX_SPIN_WAIT:?}. \
                     This indicates a bug in the interner logic (e.g. rolled back ID not properly handled)."
                );
            }
        }
    }

    /// Get all interned strings in ID order.
    ///
    /// Returns a vector of strings sorted by their InternedString IDs.
    /// This is useful for persistence where we need to save and restore
    /// the interner state.
    ///
    /// This method is thread-safe and consistent. It waits for any concurrent
    /// interning operations to complete to ensure there are no "holes" in the
    /// returned sequence.
    pub fn get_all_strings(&self) -> Vec<String> {
        self.get_all_shared()
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    /// [`get_all_strings`](Self::get_all_strings) without a copy of the text:
    /// each string is shared with the interner.
    pub(crate) fn get_all_shared(&self) -> Vec<Arc<str>> {
        // Use next_id to estimate the required size.
        let max_id = self.next_id.load(Ordering::Relaxed) as usize;

        // Use Option to track which IDs we've actually found.
        // Initialize with None to distinguish "not found" from "empty string".
        let mut strings: Vec<Option<Arc<str>>> = vec![None; max_id];

        // First pass: collect all (id, string) pairs currently in the map
        for entry in self.id_to_string.iter() {
            let id = entry.key().as_u32() as usize;

            if id < strings.len() {
                strings[id] = Some(Arc::clone(entry.value()));
            } else {
                // Handle race condition where an ID was added after we read next_id
                strings.resize(id + 1, None);
                strings[id] = Some(Arc::clone(entry.value()));
            }
        }

        // Second pass: Check for holes and resolve them.
        // Holes occur because intern() increments next_id BEFORE inserting into the map.
        // If we see a hole at index i < strings.len(), it means an insert is in progress.
        // We must wait for it to complete to return a consistent snapshot.
        for (id, val) in strings.iter_mut().enumerate() {
            if val.is_none() {
                *val = self.wait_for_string(id);
            }
        }

        // Return only the strings that were successfully resolved.
        // This implicitly handles rolled-back IDs by filtering out the Nones.
        strings.into_iter().flatten().collect()
    }

    /// Pre-intern common strings at startup to avoid initial allocation overhead.
    ///
    /// This method interns frequently used property keys and labels that are
    /// commonly accessed throughout the database's operational lifetime. By
    /// pre-interning these strings, we eliminate the "allocation + hash + insert"
    /// penalty on first access, providing predictable startup performance.
    ///
    /// The list of common strings is defined in [`COMMON_STRINGS`] and includes:
    /// - Property keys: "name", "id", "type", "label"
    /// - Timestamps: "created_at", "updated_at"
    /// - Temporal: "valid_from", "valid_to", "tx_from", "tx_to"
    ///
    /// This method is idempotent - calling it multiple times will not duplicate
    /// strings or change their IDs.
    ///
    /// # Performance Impact
    ///
    /// The performance impact is minimal and only affects the initial access cost
    /// for each string. Subsequent accesses remain efficient with O(1) lookups.
    ///
    /// # Example
    ///
    /// ```
    /// use aletheiadb::core::interning::StringInterner;
    ///
    /// let interner = StringInterner::new();
    /// interner.warm_common_strings();
    ///
    /// // These strings are now pre-interned (no allocation on first access)
    /// let id = interner.intern("name").unwrap();
    /// ```
    pub fn warm_common_strings(&self) {
        // Intern each common string using intern_unchecked since these are
        // known-good strings from a trusted internal source
        for s in COMMON_STRINGS {
            let _id = self.intern_unchecked(s);
        }
    }
}

impl Default for StringInterner {
    fn default() -> Self {
        Self::new()
    }
}

/// Global string interner instance.
///
/// This can be used throughout the application for interning labels,
/// property keys, and other frequently repeated strings.
///
/// # Example
///
/// ```ignore
/// use aletheiadb::core::interning::GLOBAL_INTERNER;
///
/// let id1 = GLOBAL_INTERNER.intern("Person").unwrap();
/// let id2 = GLOBAL_INTERNER.intern("Person").unwrap();
/// assert_eq!(id1, id2); // Same string gets same ID
///
/// let string = GLOBAL_INTERNER.resolve(id1).unwrap();
/// assert_eq!(string.as_ref(), "Person");
/// ```
use std::sync::LazyLock;

/// Environment variable to configure the maximum number of interned strings.
///
/// Set `ALETHEIADB_MAX_INTERNED_STRINGS` to override the default limit of
/// 10,000,000. This seeds the process-global interner for embedded users who
/// never open a database; when a database is opened, `open()` reconfigures the
/// cap from `persistence.max_interned_strings` (which wins).
/// This is useful for large knowledge graphs with many unique labels or property keys.
///
/// Example: `ALETHEIADB_MAX_INTERNED_STRINGS=1000000`
pub const MAX_INTERNED_STRINGS_ENV: &str = "ALETHEIADB_MAX_INTERNED_STRINGS";

/// Global string interner for sharing common strings across the database.
///
/// This static provides a single, thread-safe string interner that can be used
/// throughout the application to deduplicate common strings like labels and property keys.
///
/// The global interner is automatically warmed at initialization with common strings
/// such as "name", "id", "type", "label", "created_at", "updated_at", "valid_from",
/// "valid_to", "tx_from", and "tx_to" to provide predictable startup performance.
///
/// ## Configuration
///
/// The maximum capacity can be configured via the `ALETHEIADB_MAX_INTERNED_STRINGS`
/// environment variable. If not set, defaults to 10,000,000. Opening a database
/// further reconfigures it from `persistence.max_interned_strings`.
pub static GLOBAL_INTERNER: LazyLock<StringInterner> = LazyLock::new(|| {
    let max_capacity = std::env::var(MAX_INTERNED_STRINGS_ENV)
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(DEFAULT_MAX_INTERNED_STRINGS);

    let interner = StringInterner::with_max_capacity(max_capacity);
    interner.warm_common_strings();
    interner
});

#[cfg(test)]
mod tests;

#[cfg(test)]
mod mutant_kill_tests;
