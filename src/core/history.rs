//! History and versioning types shared between core and storage.
//!
//! This module provides structured types for returning historical data,
//! version information, and version diffs.

use crate::core::id::VersionId;
use crate::core::interning::InternedString;
use crate::core::property::{PropertyMap, PropertyValue};
use crate::core::provenance::Provenance;
use crate::core::temporal::{BiTemporalInterval, Timestamp};

/// Information about a specific version of an entity (node or edge).
///
/// Represents a snapshot of an entity at a particular point in its history.
///
/// # Temporal Access
///
/// Note that `VersionInfo` does not expose `tx_time` (transaction time) directly as a field.
/// Instead, it is embedded within the `temporal` field (a [`BiTemporalInterval`]).
///
/// To access the timestamp when this version was recorded:
/// ```rust
/// use aletheiadb::core::history::VersionInfo;
/// use aletheiadb::core::temporal::{BiTemporalInterval, time};
/// use aletheiadb::core::{VersionId, PropertyMap};
///
/// // Create a dummy version info
/// let now = time::now();
/// let version = VersionInfo {
///     version_number: 1,
///     version_id: VersionId::new(1).unwrap(),
///     temporal: BiTemporalInterval::current(now),
///     properties: PropertyMap::new(),
///     label: "Person".to_string(),
///     provenance: None,
/// };
///
/// let recorded_at = version.temporal.transaction_time().start();
/// let valid_from = version.temporal.valid_time().start();
///
/// assert_eq!(recorded_at, now);
/// assert_eq!(valid_from, now);
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct VersionInfo {
    /// Sequential version number (1, 2, 3, ...)
    pub version_number: u64,
    /// Internal version ID
    pub version_id: VersionId,
    /// Bi-temporal validity interval
    pub temporal: BiTemporalInterval,
    /// Properties at this version
    pub properties: PropertyMap,
    /// Entity label
    pub label: String,
    /// Write-time attributive provenance (source, confidence, note, correlation_id).
    ///
    /// `None` if this version's write did not supply a bundle -- never a
    /// fabricated default (Issue #3224).
    pub provenance: Option<Provenance>,
}

/// Complete history of an entity (node or edge).
///
/// Represents the full timeline of an entity, containing all versions sorted chronologically
/// by version number (oldest first).
///
/// # Example
///
/// ```rust
/// use aletheiadb::core::history::{EntityHistory, VersionInfo};
/// use aletheiadb::core::temporal::{BiTemporalInterval, time};
/// use aletheiadb::core::{VersionId, PropertyMap};
///
/// // Construct a mock history
/// let now = time::now();
/// let v1 = VersionInfo {
///     version_number: 1,
///     version_id: VersionId::new(1).unwrap(),
///     temporal: BiTemporalInterval::current(now),
///     properties: PropertyMap::new(),
///     label: "Person".to_string(),
///     provenance: None,
/// };
///
/// let history = EntityHistory { versions: vec![v1] };
///
/// println!("Entity has {} versions", history.version_count());
///
/// for version in &history.versions {
///     println!("Version {}: Valid from {}",
///         version.version_number,
///         version.temporal.valid_time().start()
///     );
/// }
/// ```
#[derive(Debug, Clone)]
pub struct EntityHistory {
    /// All versions ordered by version_number (oldest first)
    pub versions: Vec<VersionInfo>,
}

impl EntityHistory {
    /// Returns the total number of versions in this entity's history.
    ///
    /// This is useful for understanding the update frequency or lifespan of a node or edge.
    /// A high version count might indicate a highly volatile fact, while a count of 1
    /// indicates a fact that has never been modified since its creation.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use aletheiadb::core::history::{EntityHistory, VersionInfo};
    /// use aletheiadb::core::temporal::{BiTemporalInterval, time};
    /// use aletheiadb::core::{VersionId, PropertyMap};
    ///
    /// let now = time::now();
    /// let v1 = VersionInfo {
    ///     version_number: 1,
    ///     version_id: VersionId::new(1).unwrap(),
    ///     temporal: BiTemporalInterval::current(now),
    ///     properties: PropertyMap::new(),
    ///     label: "Person".to_string(),
    ///     provenance: None,
    /// };
    /// let history = EntityHistory { versions: vec![v1] };
    /// assert_eq!(history.version_count(), 1);
    /// ```
    #[must_use]
    pub fn version_count(&self) -> usize {
        self.versions.len()
    }

    /// Returns the most recent version of this entity.
    ///
    /// Retrieves the latest state of the entity (the version with the highest `version_number`).
    /// This is typically the active version, unless the entity has been logically deleted.
    /// Returns `None` if the history is completely empty.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use aletheiadb::core::history::{EntityHistory, VersionInfo};
    /// use aletheiadb::core::temporal::{BiTemporalInterval, time};
    /// use aletheiadb::core::{VersionId, PropertyMap};
    ///
    /// let now = time::now();
    /// let v1 = VersionInfo {
    ///     version_number: 1,
    ///     version_id: VersionId::new(1).unwrap(),
    ///     temporal: BiTemporalInterval::current(now),
    ///     properties: PropertyMap::new(),
    ///     label: "Person".to_string(),
    ///     provenance: None,
    /// };
    /// let history = EntityHistory { versions: vec![v1] };
    /// assert_eq!(history.current_version().unwrap().version_number, 1);
    /// ```
    #[must_use]
    pub fn current_version(&self) -> Option<&VersionInfo> {
        self.versions.last()
    }

    /// Returns the initial version of this entity when it was first created.
    ///
    /// Retrieves the first state of the entity. This is useful for provenance tracking
    /// to see how and when an entity originated.
    /// Returns `None` if the history is empty.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use aletheiadb::core::history::{EntityHistory, VersionInfo};
    /// use aletheiadb::core::temporal::{BiTemporalInterval, time};
    /// use aletheiadb::core::{VersionId, PropertyMap};
    ///
    /// let now = time::now();
    /// let v1 = VersionInfo {
    ///     version_number: 1,
    ///     version_id: VersionId::new(1).unwrap(),
    ///     temporal: BiTemporalInterval::current(now),
    ///     properties: PropertyMap::new(),
    ///     label: "Person".to_string(),
    ///     provenance: None,
    /// };
    /// let history = EntityHistory { versions: vec![v1] };
    /// assert_eq!(history.first_version().unwrap().version_number, 1);
    /// ```
    #[must_use]
    pub fn first_version(&self) -> Option<&VersionInfo> {
        self.versions.first()
    }
}

/// Difference between two versions of an entity.
///
/// Computes the semantic difference (delta) between the property maps of two versions.
/// Useful for auditing changes, generating changelogs, or debugging.
///
/// # Change Categories
///
/// - **Added**: Key exists in `to` but not in `from`.
/// - **Removed**: Key exists in `from` but not in `to`.
/// - **Modified**: Key exists in both, but values are semantically different (using `semantically_equal`).
///   - Note: Floating point `NaN`s are considered equal to each other.
///
/// # Example
///
/// ```rust
/// use aletheiadb::core::history::VersionDiff;
/// use aletheiadb::core::{PropertyMapBuilder, VersionId};
///
/// // Define properties for two versions
/// let v1_props = PropertyMapBuilder::new()
///     .insert("name", "Alice")
///     .build();
///
/// let v2_props = PropertyMapBuilder::new()
///     .insert("name", "Alice")
///     .insert("age", 30) // Added property
///     .build();
///
/// // Compute diff
/// let diff = VersionDiff::compute(
///     &v1_props,
///     &v2_props,
///     VersionId::new(1).unwrap(),
///     VersionId::new(2).unwrap()
/// );
///
/// if diff.has_changes() {
///     println!("Changes detected:");
///     println!("  Added: {} properties", diff.added.len());
///     println!("  Removed: {} properties", diff.removed.len());
///     println!("  Modified: {} properties", diff.modified.len());
///     assert_eq!(diff.added.len(), 1);
/// }
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct VersionDiff {
    /// The older version ID (baseline)
    pub from_version: VersionId,
    /// The newer version ID (comparison target)
    pub to_version: VersionId,
    /// Properties that were added in the newer version.
    pub added: PropertyMap,
    /// Properties that were removed in the newer version.
    pub removed: PropertyMap,
    /// Properties that were modified (Key, OldValue, NewValue).
    pub modified: Vec<(InternedString, PropertyValue, PropertyValue)>,
}

impl VersionDiff {
    /// Compute the difference between two property maps.
    ///
    /// # Arguments
    ///
    /// * `from` - Properties of the older version
    /// * `to` - Properties of the newer version
    /// * `from_id` - Version ID of the older version
    /// * `to_id` - Version ID of the newer version
    #[must_use]
    pub fn compute(
        from: &PropertyMap,
        to: &PropertyMap,
        from_id: VersionId,
        to_id: VersionId,
    ) -> Self {
        use crate::core::property::PropertyMapBuilder;

        let mut added_builder = PropertyMapBuilder::new();
        let mut removed_builder = PropertyMapBuilder::new();
        let mut modified = Vec::new();

        // Find added and modified properties
        for (key, to_value) in to.iter() {
            match from.get_by_interned_key(key) {
                None => {
                    // Property was added
                    added_builder = added_builder.insert_by_key(*key, to_value.clone());
                }
                Some(from_value) if !from_value.semantically_equal(to_value) => {
                    // Property was modified
                    modified.push((*key, from_value.clone(), to_value.clone()));
                }
                _ => {
                    // Property unchanged
                }
            }
        }

        // Find removed properties
        for (key, from_value) in from.iter() {
            if !to.contains_interned_key(key) {
                removed_builder = removed_builder.insert_by_key(*key, from_value.clone());
            }
        }

        VersionDiff {
            from_version: from_id,
            to_version: to_id,
            added: added_builder.build(),
            removed: removed_builder.build(),
            modified,
        }
    }

    /// Check if there are any changes between the versions
    #[must_use]
    pub fn has_changes(&self) -> bool {
        !self.added.is_empty() || !self.removed.is_empty() || !self.modified.is_empty()
    }

    /// Calculates the total number of property modifications between the two versions.
    ///
    /// This aggregates the counts of added, removed, and modified properties.
    /// It is useful for quickly assessing the "size" or impact of a version update
    /// without needing to inspect the specific properties that changed.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use aletheiadb::core::history::VersionDiff;
    /// use aletheiadb::core::{PropertyMapBuilder, VersionId};
    ///
    /// let v1_props = PropertyMapBuilder::new().insert("name", "Alice").build();
    /// let v2_props = PropertyMapBuilder::new().insert("name", "Alice").insert("age", 30).build();
    ///
    /// let diff = VersionDiff::compute(&v1_props, &v2_props, VersionId::new(1).unwrap(), VersionId::new(2).unwrap());
    /// assert_eq!(diff.change_count(), 1); // 1 property added
    /// ```
    #[must_use]
    pub fn change_count(&self) -> usize {
        self.added.len() + self.removed.len() + self.modified.len()
    }
}

/// Summary of version changes for display purposes.
#[derive(Debug, Clone, PartialEq)]
pub struct VersionSummary {
    /// Version ID
    pub version_id: VersionId,
    /// Version number (1, 2, 3, ...)
    pub version_number: u64,
    /// When the version became valid
    pub valid_from: Timestamp,
    /// When the version was recorded
    pub transaction_time: Timestamp,
    /// Count of properties added in this version
    pub properties_added: usize,
    /// Count of properties removed in this version
    pub properties_removed: usize,
    /// Count of properties modified in this version
    pub properties_modified: usize,
}

impl VersionSummary {
    /// Check if this version has any property changes
    #[must_use]
    pub fn has_changes(&self) -> bool {
        self.properties_added > 0 || self.properties_removed > 0 || self.properties_modified > 0
    }

    /// Calculates the total number of property modifications recorded in this summary.
    ///
    /// This aggregates the counts of added, removed, and modified properties.
    /// It is useful for quickly assessing the impact of a version update
    /// when you only have summary information (e.g., from an index or metadata scan)
    /// without the full `VersionDiff`.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use aletheiadb::core::history::VersionSummary;
    /// use aletheiadb::core::temporal::Timestamp;
    /// use aletheiadb::core::VersionId;
    ///
    /// let summary = VersionSummary {
    ///     version_id: VersionId::new(1).unwrap(),
    ///     version_number: 1,
    ///     valid_from: Timestamp::new(100, 0).unwrap(),
    ///     transaction_time: Timestamp::new(200, 0).unwrap(),
    ///     properties_added: 2,
    ///     properties_removed: 0,
    ///     properties_modified: 1,
    /// };
    /// assert_eq!(summary.change_count(), 3);
    /// ```
    #[must_use]
    pub fn change_count(&self) -> usize {
        self.properties_added + self.properties_removed + self.properties_modified
    }
}

#[cfg(test)]
mod tests;
