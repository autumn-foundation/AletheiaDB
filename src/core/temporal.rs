//! Temporal primitives for bi-temporal graph database.
//!
//! This module implements the core temporal types that enable bi-temporality:
//! - Valid time: when facts were true in the real world
//! - Transaction time: when facts were recorded in the database
//!
//! Every graph element (node/edge version) has a BiTemporalInterval that tracks
//! both dimensions of time.
//!
//! # The Bi-Temporal Story
//!
//! Imagine a company updates an employee's salary retroactively.
//! The `Valid Time` captures *when* that raise actually goes into effect
//! in the real world. But what if someone queries the database asking,
//! "What was their salary reported *yesterday*?"
//!
//! By tracking `Transaction Time`, the database knows *when* it learned the fact.
//! This allows AletheiaDB to accurately reconstruct what the database "knew"
//! at any arbitrary point in history, protecting against overwritten realities.
//!
//! # Gotchas & Corner Cases ⚠️
//!
//! Temporal logic is tricky. Here are common pitfalls to avoid:
//!
//! 1. **MAX_VALID_TIMESTAMP**: Timestamps are capped at [`MAX_VALID_TIMESTAMP`] (`i64::MAX - 1000`).
//!    Attempts to create a `TimeRange` exceeding this will fail. This prevents DoS attacks and
//!    ensures reserved space for sentinels.
//!
//! 2. **Range Containment**: `TimeRange::contains_range(other)` is reflexive (a range contains itself)
//!    and handles exact matches. Be careful with "off-by-one" errors at boundaries.
//!    - `[100, 200)` contains `[100, 200)` -> true
//!    - `[100, 200)` contains `[100, 101)` -> true
//!
//! 3. **Visibility Logic**: [`BiTemporalInterval::is_visible_at`] requires *both* dimensions to be satisfied.
//!    A fact might be valid in the real world (valid time) but not yet known to the database
//!    (transaction time) at a specific query point.
//!
//! 4. **Half-Open Intervals**: All ranges are `[start, end)`, meaning `start` is inclusive and
//!    `end` is exclusive. `contains(end)` will always return false.
//!
//! # Common Pitfalls 🕳️
//!
//! ## ❌ OFF-BY-ONE: Range Exclusion
//! The end of a `TimeRange` is **exclusive**.
//!
//! ```rust
//! # use aletheiadb::core::temporal::{TimeRange, time};
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let start = time::from_secs(100);
//! let end = time::from_secs(200);
//! let range = TimeRange::new(start, end)?;
//!
//! // ❌ Pitfall: Expecting the end timestamp to be included
//! assert_eq!(range.contains(end), false);
//!
//! // ✅ Correct: Use end-1 or check < end
//! assert_eq!(range.contains(time::from_secs(199)), true);
//! # Ok(())
//! # }
//! ```
//!
//! ## ❌ MAX_VALID_TIMESTAMP Violation
//! Timestamps cannot exceed `MAX_VALID_TIMESTAMP`.
//!
//! ```rust
//! # use aletheiadb::core::temporal::{TimeRange, MAX_VALID_TIMESTAMP, time};
//! # use aletheiadb::core::hlc::HybridTimestamp;
//! # fn main() {
//! // ❌ Pitfall: Trying to create a timestamp > MAX_VALID_TIMESTAMP
//! let too_big_val = i64::MAX;
//! // This will return an error (except for internal sentinels)
//! assert!(HybridTimestamp::new(too_big_val, 0).is_err());
//!
//! // ✅ Correct: Use TimeRange::from(start) for open ranges
//! let start = time::from_secs(100);
//! let range = TimeRange::from(start); // Automatically uses TIMESTAMP_MAX
//! assert!(range.is_current());
//! # }
//! ```

use std::fmt;

use crate::core::error::{StorageError, TemporalError};
use crate::core::hlc::HybridTimestamp;

/// Timestamp represented as Hybrid Logical Clock (HLC).
///
/// Phase 2: Migrated from i64 to HybridTimestamp for distributed temporal consistency.
///
/// HybridTimestamp combines:
/// - Wallclock component (i64 microseconds since Unix epoch)
/// - Logical counter (u32) for ordering events at same wallclock
///
/// This provides:
/// - Monotonic ordering despite clock skew
/// - Causality preservation across distributed nodes
/// - Human-readable wallclock semantics for temporal queries
pub type Timestamp = HybridTimestamp;

/// Sentinel value representing "infinity" or "current" timestamp.
///
/// Used for open-ended time ranges that extend to the present.
/// For HybridTimestamp, this is (i64::MAX, 0) - maximum wallclock, zero logical counter.
pub const TIMESTAMP_MAX: Timestamp = HybridTimestamp::new_unchecked(i64::MAX, 0);

/// Maximum valid timestamp wallclock value for user data.
///
/// Similar to MAX_VALID_ID, this reserves the upper 1000 i64 values for internal use
/// (sentinel values, metadata). Timestamps exceeding this value are rejected to prevent
/// DoS attacks and ensure system integrity.
///
/// The reserved range provides a safety margin without meaningfully restricting the
/// timestamp space (still covers ~290,000 years before/after epoch).
///
/// Note: This is the maximum wallclock value. The logical counter can be any u32 value.
pub const MAX_VALID_TIMESTAMP: i64 = i64::MAX - 1000;

/// Represents a continuous range of time [start, end).
///
/// The range includes the start timestamp but excludes the end timestamp.
/// An end value of TIMESTAMP_MAX represents an open-ended range (still current).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TimeRange {
    start: Timestamp,
    end: Timestamp,
}

impl TimeRange {
    /// Create a new time range.
    ///
    /// # Errors
    /// Returns `TemporalError::InvalidTimeRange` if start > end.
    #[inline]
    pub fn new(start: Timestamp, end: Timestamp) -> Result<Self, TemporalError> {
        if start > end {
            return Err(TemporalError::InvalidTimeRange { start, end });
        }

        // Warden: Validate that timestamps don't exceed MAX_VALID_TIMESTAMP
        // This prevents invalid timestamps from entering via unchecked constructors
        if start.wallclock() > MAX_VALID_TIMESTAMP && start != TIMESTAMP_MAX {
            return Err(TemporalError::InvalidTimestamp {
                timestamp: start,
                reason: format!(
                    "Start timestamp exceeds MAX_VALID_TIMESTAMP ({})",
                    MAX_VALID_TIMESTAMP
                ),
            });
        }

        if end.wallclock() > MAX_VALID_TIMESTAMP && end != TIMESTAMP_MAX {
            return Err(TemporalError::InvalidTimestamp {
                timestamp: end,
                reason: format!(
                    "End timestamp exceeds MAX_VALID_TIMESTAMP ({})",
                    MAX_VALID_TIMESTAMP
                ),
            });
        }

        Ok(TimeRange { start, end })
    }

    /// Create a time range that starts at the given timestamp and is still current.
    ///
    /// # Panics
    /// Panics if start > MAX_VALID_TIMESTAMP and start != TIMESTAMP_MAX.
    #[inline]
    pub fn from(start: Timestamp) -> Self {
        if start.wallclock() > MAX_VALID_TIMESTAMP && start != TIMESTAMP_MAX {
            panic!(
                "Start timestamp exceeds MAX_VALID_TIMESTAMP ({})",
                MAX_VALID_TIMESTAMP
            );
        }
        TimeRange {
            start,
            end: TIMESTAMP_MAX,
        }
    }

    /// Create a time range that is bounded on both ends.
    #[inline]
    pub fn between(start: Timestamp, end: Timestamp) -> Result<Self, TemporalError> {
        Self::new(start, end)
    }

    /// Create a point-in-time range (instant with zero duration).
    ///
    /// # Panics
    /// Panics if timestamp > MAX_VALID_TIMESTAMP and timestamp != TIMESTAMP_MAX.
    #[inline]
    pub fn at(timestamp: Timestamp) -> Self {
        if timestamp.wallclock() > MAX_VALID_TIMESTAMP && timestamp != TIMESTAMP_MAX {
            panic!(
                "Timestamp exceeds MAX_VALID_TIMESTAMP ({})",
                MAX_VALID_TIMESTAMP
            );
        }
        TimeRange {
            start: timestamp,
            end: timestamp,
        }
    }

    /// Get the start timestamp.
    #[inline]
    pub const fn start(&self) -> Timestamp {
        self.start
    }

    /// Get the end timestamp.
    #[inline]
    pub const fn end(&self) -> Timestamp {
        self.end
    }

    /// Returns true if this range is currently open-ended (end == TIMESTAMP_MAX).
    /// Note: Phase 2 - removed const due to HybridTimestamp comparison.
    #[inline]
    pub fn is_current(&self) -> bool {
        self.end == TIMESTAMP_MAX
    }

    /// Returns true if this range has been closed (end < TIMESTAMP_MAX).
    /// Note: Phase 2 - removed const due to HybridTimestamp comparison.
    #[inline]
    pub fn is_closed(&self) -> bool {
        self.end < TIMESTAMP_MAX
    }

    /// Returns true if the given timestamp is contained within this range [start, end).
    /// Note: Phase 2 - removed const due to HybridTimestamp comparison.
    #[inline]
    pub fn contains(&self, timestamp: Timestamp) -> bool {
        timestamp >= self.start && timestamp < self.end
    }

    /// Returns true if the given timestamp is at or after the start of this range.
    /// Note: Phase 2 - removed const due to HybridTimestamp comparison.
    #[inline]
    pub fn contains_or_after(&self, timestamp: Timestamp) -> bool {
        timestamp >= self.start
    }

    /// Returns true if the range is empty (start == end).
    ///
    /// An empty range contains no timestamps and has zero duration.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }

    /// Returns true if this range overlaps with another range.
    ///
    /// Two ranges overlap if there exists any timestamp that is in both ranges.
    /// Note: Returns false if either range is empty, as an empty set cannot overlap anything.
    /// Note: Phase 2 - removed const due to HybridTimestamp comparison.
    #[inline]
    pub fn overlaps(&self, other: &TimeRange) -> bool {
        if self.is_empty() || other.is_empty() {
            return false;
        }
        self.start < other.end && other.start < self.end
    }

    /// Returns true if this range completely contains another range.
    /// Note: Phase 2 - removed const due to HybridTimestamp comparison.
    #[inline]
    pub fn contains_range(&self, other: &TimeRange) -> bool {
        self.start <= other.start && other.end <= self.end
    }

    /// Close this range at the given timestamp.
    ///
    /// Returns a new TimeRange with the same start but the specified end.
    ///
    /// # Errors
    /// Returns `TemporalError::InvalidTimeRange` if end < start.
    /// Returns `TemporalError::InvalidTimestamp` if end > MAX_VALID_TIMESTAMP.
    #[inline]
    pub fn close_at(self, end: Timestamp) -> Result<Self, TemporalError> {
        if end < self.start {
            return Err(TemporalError::InvalidTimeRange {
                start: self.start,
                end,
            });
        }

        if end.wallclock() > MAX_VALID_TIMESTAMP && end != TIMESTAMP_MAX {
            return Err(TemporalError::InvalidTimestamp {
                timestamp: end,
                reason: format!(
                    "End timestamp exceeds MAX_VALID_TIMESTAMP ({})",
                    MAX_VALID_TIMESTAMP
                ),
            });
        }

        Ok(TimeRange {
            start: self.start,
            end,
        })
    }

    /// Returns the duration of this range in microseconds.
    ///
    /// Returns None if the range is open-ended (current).
    /// Duration is calculated using wallclock components only.
    /// Note: Phase 2 - removed const due to is_current() needing HybridTimestamp comparison.
    #[inline]
    pub fn duration_micros(&self) -> Option<i64> {
        if self.is_current() {
            None
        } else {
            // Saturate at i64::MAX on overflow (e.g. extremely old start time)
            // This prevents panics when start is close to i64::MIN
            self.end
                .wallclock()
                .checked_sub(self.start.wallclock())
                .or(Some(i64::MAX))
        }
    }

    /// Serialize this TimeRange to bytes.
    ///
    /// # Binary Format (Phase 2: HybridTimestamp)
    /// ```text
    /// [start.wallclock:8][start.logical:4][end.wallclock:8][end.logical:4]
    /// ```
    /// Total: 24 bytes (2 HybridTimestamps × 12 bytes each)
    pub fn serialize(&self) -> Vec<u8> {
        let mut buffer = Vec::with_capacity(24);
        self.serialize_into(&mut buffer);
        buffer
    }

    /// Serialize into an existing buffer.
    pub fn serialize_into(&self, buffer: &mut Vec<u8>) {
        self.start.serialize_into(buffer);
        self.end.serialize_into(buffer);
    }

    /// Deserialize a TimeRange from bytes.
    ///
    /// Returns the TimeRange and number of bytes consumed (always 24).
    pub fn deserialize(bytes: &[u8]) -> Result<(Self, usize), StorageError> {
        if bytes.len() < 24 {
            return Err(StorageError::CorruptedData(format!(
                "Buffer too short for TimeRange: {} bytes (need 24)",
                bytes.len()
            )));
        }
        let (start, _) = HybridTimestamp::deserialize(&bytes[0..12])?;
        let (end, _) = HybridTimestamp::deserialize(&bytes[12..24])?;

        if start > end {
            return Err(StorageError::CorruptedData(format!(
                "Deserialized TimeRange invalid: start {} > end {}",
                start, end
            )));
        }

        Ok((TimeRange { start, end }, 24))
    }
}

impl fmt::Display for TimeRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_current() {
            write!(f, "[{}, current)", self.start)
        } else {
            write!(f, "[{}, {})", self.start, self.end)
        }
    }
}

/// Bi-temporal interval tracking both valid time and transaction time.
///
/// This is the core temporal primitive that enables time-traveling queries:
/// - **Valid time**: When the fact was true in the real world
/// - **Transaction time**: When the fact was recorded in the database
///
/// This creates a 2D time space that allows queries like:
/// - "What did we know about X at time T?" (transaction time)
/// - "What was true about X in reality at time T?" (valid time)
/// - "When did we record that X was true at time T?" (both)
///
/// # Example
///
/// ```rust
/// use aletheiadb::core::temporal::{BiTemporalInterval, time};
///
/// // Create a bi-temporal interval
/// // - Valid from T=100 (in reality)
/// // - Recorded at T=200 (in database)
/// let valid_from = time::from_secs(100);
/// let recorded_at = time::from_secs(200);
/// let interval = BiTemporalInterval::with_valid_time(valid_from, recorded_at);
///
/// // Query at different times
/// let t150 = time::from_secs(150);
/// let t250 = time::from_secs(250);
///
/// // 1. Was it valid at T=150? YES.
/// assert!(interval.is_valid_at(t150));
///
/// // 2. Did we KNOW it was valid at T=150? NO (recorded at 200).
/// assert!(!interval.is_visible_at(t150, t150));
///
/// // 3. Do we KNOW it was valid at T=150 if we query at T=250? YES.
/// assert!(interval.is_visible_at(t150, t250));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BiTemporalInterval {
    /// When the fact was true in the real world.
    valid_time: TimeRange,
    /// When the fact was recorded in the database.
    transaction_time: TimeRange,
}

impl BiTemporalInterval {
    /// Create a new bi-temporal interval.
    #[inline]
    pub const fn new(valid_time: TimeRange, transaction_time: TimeRange) -> Self {
        BiTemporalInterval {
            valid_time,
            transaction_time,
        }
    }

    /// Create a bi-temporal interval where both dimensions start at the same time
    /// and are currently open.
    #[inline]
    pub fn current(timestamp: Timestamp) -> Self {
        let range = TimeRange::from(timestamp);
        BiTemporalInterval {
            valid_time: range,
            transaction_time: range,
        }
    }

    /// Create a bi-temporal interval for a fact that is currently valid and was just recorded.
    ///
    /// This is the most common case: recording a fact that is true now.
    #[inline]
    pub fn now(valid_start: Timestamp, tx_timestamp: Timestamp) -> Self {
        BiTemporalInterval {
            valid_time: TimeRange::from(valid_start),
            transaction_time: TimeRange::from(tx_timestamp),
        }
    }

    /// Create a bi-temporal interval with separate valid_from and transaction_time.
    ///
    /// This enables true bi-temporal semantics where:
    /// - `valid_from`: when the fact became true in reality (user-controlled)
    /// - `tx_time`: when the fact was recorded in the database (system-managed)
    ///
    /// Both dimensions are open-ended (current), but start at different times.
    /// This allows backdating facts - recording at time T2 that something was
    /// valid since time T1 (where T1 < T2).
    ///
    /// # Example
    /// ```
    /// use aletheiadb::core::temporal::BiTemporalInterval;
    /// use aletheiadb::core::hlc::HybridTimestamp;
    ///
    /// // Record today that Alice joined the company last month
    /// let last_month = HybridTimestamp::new(1704067200_000_000, 0).unwrap();
    /// let today = HybridTimestamp::new(1706745600_000_000, 0).unwrap();
    ///
    /// let interval = BiTemporalInterval::with_valid_time(last_month, today);
    ///
    /// // Valid time starts last month
    /// assert_eq!(interval.valid_time().start(), last_month);
    /// // Transaction time starts today
    /// assert_eq!(interval.transaction_time().start(), today);
    /// ```
    #[inline]
    pub fn with_valid_time(valid_from: Timestamp, tx_time: Timestamp) -> Self {
        BiTemporalInterval {
            valid_time: TimeRange::from(valid_from),
            transaction_time: TimeRange::from(tx_time),
        }
    }

    /// Get the valid time range.
    #[inline]
    pub const fn valid_time(&self) -> TimeRange {
        self.valid_time
    }

    /// Get the transaction time range.
    #[inline]
    pub const fn transaction_time(&self) -> TimeRange {
        self.transaction_time
    }

    /// Returns true if this interval is currently valid (valid time is open).
    /// Note: Phase 2 - removed const due to HybridTimestamp comparison.
    #[inline]
    pub fn is_currently_valid(&self) -> bool {
        self.valid_time.is_current()
    }

    /// Returns true if this interval is currently in the database (transaction time is open).
    /// Note: Phase 2 - removed const due to HybridTimestamp comparison.
    #[inline]
    pub fn is_currently_recorded(&self) -> bool {
        self.transaction_time.is_current()
    }

    /// Returns true if this interval is current in both dimensions.
    /// Note: Phase 2 - removed const due to HybridTimestamp comparison.
    #[inline]
    pub fn is_current(&self) -> bool {
        self.is_currently_valid() && self.is_currently_recorded()
    }

    /// Check if this interval is visible at the given valid time.
    /// Note: Phase 2 - removed const due to HybridTimestamp comparison.
    #[inline]
    pub fn is_valid_at(&self, timestamp: Timestamp) -> bool {
        self.valid_time.contains(timestamp)
    }

    /// Check if this interval was recorded by the given transaction time.
    /// Note: Phase 2 - removed const due to HybridTimestamp comparison.
    #[inline]
    pub fn is_recorded_at(&self, timestamp: Timestamp) -> bool {
        self.transaction_time.contains(timestamp)
    }

    /// Check if this interval is visible in both dimensions at the given times.
    ///
    /// This answers: "At transaction time T1, did we believe this fact was true at valid time T2?"
    /// Note: Phase 2 - removed const due to HybridTimestamp comparison.
    #[inline]
    pub fn is_visible_at(&self, valid_time: Timestamp, tx_time: Timestamp) -> bool {
        self.valid_time.contains(valid_time) && self.transaction_time.contains(tx_time)
    }

    /// Close the valid time dimension at the given timestamp.
    ///
    /// This marks a fact as no longer valid in the real world.
    #[inline]
    pub fn close_valid_time(self, end: Timestamp) -> Result<Self, TemporalError> {
        Ok(BiTemporalInterval {
            valid_time: self.valid_time.close_at(end)?,
            transaction_time: self.transaction_time,
        })
    }

    /// Close the transaction time dimension at the given timestamp.
    ///
    /// This marks when we stopped believing this version of the fact.
    #[inline]
    pub fn close_transaction_time(self, end: Timestamp) -> Result<Self, TemporalError> {
        Ok(BiTemporalInterval {
            valid_time: self.valid_time,
            transaction_time: self.transaction_time.close_at(end)?,
        })
    }

    /// Close both time dimensions.
    #[inline]
    pub fn close_both(
        self,
        valid_end: Timestamp,
        tx_end: Timestamp,
    ) -> Result<Self, TemporalError> {
        Ok(BiTemporalInterval {
            valid_time: self.valid_time.close_at(valid_end)?,
            transaction_time: self.transaction_time.close_at(tx_end)?,
        })
    }

    /// Serialize this BiTemporalInterval to bytes.
    ///
    /// # Binary Format (Phase 2: HybridTimestamp)
    /// ```text
    /// [valid_time: 24 bytes][transaction_time: 24 bytes]
    /// ```
    /// Total: 48 bytes (2 TimeRanges × 24 bytes each)
    pub fn serialize(&self) -> Vec<u8> {
        let mut buffer = Vec::with_capacity(48);
        self.serialize_into(&mut buffer);
        buffer
    }

    /// Serialize into an existing buffer.
    pub fn serialize_into(&self, buffer: &mut Vec<u8>) {
        self.valid_time.serialize_into(buffer);
        self.transaction_time.serialize_into(buffer);
    }

    /// Deserialize a BiTemporalInterval from bytes.
    ///
    /// Returns the BiTemporalInterval and number of bytes consumed (always 48).
    pub fn deserialize(bytes: &[u8]) -> Result<(Self, usize), StorageError> {
        if bytes.len() < 48 {
            return Err(StorageError::CorruptedData(format!(
                "Buffer too short for BiTemporalInterval: {} bytes (need 48)",
                bytes.len()
            )));
        }
        let (valid_time, _) = TimeRange::deserialize(&bytes[0..24])?;
        let (transaction_time, _) = TimeRange::deserialize(&bytes[24..48])?;
        Ok((
            BiTemporalInterval {
                valid_time,
                transaction_time,
            },
            48,
        ))
    }
}

impl fmt::Display for BiTemporalInterval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "BiTemporal[valid: {}, tx: {}]",
            self.valid_time, self.transaction_time
        )
    }
}

/// Helper functions for working with timestamps.
pub mod time {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Get the current system time as a Timestamp (HybridTimestamp).
    ///
    /// Returns HybridTimestamp with current wallclock and logical counter = 0.
    /// For monotonic HLC generation with causality, use HLC's send() method.
    ///
    /// When the `simulation` feature is active (or in unit-test builds) and a
    /// `SimulatedClock` injection guard is live on the current thread, returns
    /// the simulated time instead.
    ///
    /// # Panics
    /// Panics if the system clock is set before Unix epoch. Use [`try_now`] for
    /// a fallible version that returns `Result` instead.
    pub fn now() -> Timestamp {
        #[cfg(any(test, feature = "simulation"))]
        if let Some(micros) = crate::simulation::clock::thread_local_now() {
            return HybridTimestamp::new_unchecked(micros, 0);
        }
        try_now().expect("System clock is before Unix epoch")
    }

    /// Fallible version of [`now`] that returns `Result` instead of panicking.
    ///
    /// Returns an error if the system clock is set before Unix epoch.
    /// Most callers should use [`now`] instead, since a pre-epoch clock
    /// is an unrecoverable system-level error.
    pub fn try_now() -> Result<Timestamp, crate::core::error::TemporalError> {
        let wallclock = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| crate::core::error::TemporalError::TemporalParadox {
                reason: "System clock is before Unix epoch".to_string(),
            })?
            .as_micros() as i64;

        // Return HybridTimestamp with logical counter = 0
        // Use new_unchecked for performance (system clock is trusted)
        Ok(HybridTimestamp::new_unchecked(wallclock, 0))
    }

    /// Convert a Timestamp to a human-readable ISO 8601 string (UTC).
    ///
    /// Returns "current" for TIMESTAMP_MAX.
    /// Uses the wallclock component for display.
    pub fn to_iso8601(timestamp: Timestamp) -> String {
        if timestamp == TIMESTAMP_MAX {
            return "current".to_string();
        }

        let wallclock = timestamp.wallclock();
        // Build the offset from the epoch without panicking on negative (pre-1970) or
        // extreme wallclocks: `unsigned_abs` handles `i64::MIN`, and checked add/sub guard
        // against SystemTime overflow. A non-representable instant falls back to a raw
        // microsecond form rather than panicking.
        let dur = std::time::Duration::from_micros(wallclock.unsigned_abs());
        let datetime = if wallclock >= 0 {
            UNIX_EPOCH.checked_add(dur)
        } else {
            UNIX_EPOCH.checked_sub(dur)
        };
        match datetime {
            // Simplified conversion - for production use the chrono crate.
            Some(dt) => format!("{:?}", dt),
            None => format!("{wallclock}us"),
        }
    }

    /// Create a timestamp from seconds since Unix epoch.
    /// Logical counter is set to 0.
    #[inline]
    pub const fn from_secs(secs: i64) -> Timestamp {
        HybridTimestamp::new_unchecked(secs * 1_000_000, 0)
    }

    /// Create a timestamp from milliseconds since Unix epoch.
    /// Logical counter is set to 0.
    #[inline]
    pub const fn from_millis(millis: i64) -> Timestamp {
        HybridTimestamp::new_unchecked(millis * 1_000, 0)
    }

    /// Convert a timestamp to seconds since Unix epoch.
    /// Uses the wallclock component.
    #[inline]
    pub const fn to_secs(timestamp: Timestamp) -> i64 {
        timestamp.wallclock() / 1_000_000
    }

    /// Convert a timestamp to milliseconds since Unix epoch.
    /// Uses the wallclock component.
    #[inline]
    pub const fn to_millis(timestamp: Timestamp) -> i64 {
        timestamp.wallclock() / 1_000
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod proptests;

#[cfg(test)]
mod sentry_tests;
