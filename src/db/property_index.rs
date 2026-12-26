//! Property indexes of a database: create, list and drop.
//!
//! An index covers one `(label, property)` pair of nodes. An equality index
//! ([`crate::index::property_index`]) answers `=`. An ordered index
//! ([`crate::index::ordered_property_index`]) also answers ranges and
//! `ORDER BY ... LIMIT`. Both read the current state only, so an `AS OF` query
//! does not use them.
//!
//! The definitions are saved in `{persistence.data_dir}/property_indexes.dat`
//! ([`sidecar`]), and the indexes are built again at open.

pub(crate) mod sidecar;

use crate::core::error::Result;
use crate::db::AletheiaDB;
use crate::index::property_index::{PropertyIndexInfo, PropertyIndexKind};

/// Fluent builder for enabling a property index, mirroring
/// [`vector_index`](AletheiaDB::vector_index).
///
/// Obtained from [`AletheiaDB::property_index`]. The index covers a single
/// `(label, property)` pair; call [`enable`](Self::enable) to create and backfill
/// it.
///
/// # Example
///
/// ```rust,no_run
/// # use aletheiadb::AletheiaDB;
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let db = AletheiaDB::new()?;
/// db.property_index("Person", "email").enable()?;
/// db.property_index("Person", "age").ordered().enable()?;
/// # Ok(())
/// # }
/// ```
#[must_use = "PropertyIndexBuilder does nothing unless .enable() is called"]
pub struct PropertyIndexBuilder<'a> {
    db: &'a AletheiaDB,
    label: String,
    property: String,
    kind: PropertyIndexKind,
}

impl<'a> PropertyIndexBuilder<'a> {
    /// Create a new builder for the given `(label, property)` pair.
    pub fn new(db: &'a AletheiaDB, label: String, property: String) -> Self {
        PropertyIndexBuilder {
            db,
            label,
            property,
            kind: PropertyIndexKind::Equality,
        }
    }

    /// Make an index that also answers ranges (`<`, `<=`, `>`, `>=`,
    /// `STARTS WITH`) and `ORDER BY ... LIMIT`.
    ///
    /// It keeps one more entry for each node of the label, also for a node
    /// without the property.
    pub fn ordered(mut self) -> Self {
        self.kind = PropertyIndexKind::Ordered;
        self
    }

    /// Enable the index and backfill it from current state. Writes wait while
    /// the index is built.
    ///
    /// The definition is saved, so the index is there again after a reopen. An
    /// ephemeral database has no place to save it.
    ///
    /// If the pair has such an index already, this does nothing, so an
    /// application can enable its indexes at each start. An ordered index also
    /// answers equality: `ordered()` upgrades an equality index, and an ordered
    /// index stays when an equality index is asked for.
    ///
    /// # Errors
    ///
    /// Returns an error if the definition cannot be saved. The index is then
    /// not enabled.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn enable(self) -> Result<()> {
        // Two DDL calls at the same time must not save each other's state.
        let _ddl = self.db.property_index_ddl.lock();
        let current = &self.db.current;
        let before = current.ensure_property_index(&self.label, &self.property, self.kind)?;
        let saved = self.db.save_property_index_definitions();
        if saved.is_err() {
            current.restore_property_index(&self.label, &self.property, before);
        }
        saved
    }
}

impl AletheiaDB {
    /// Create a builder to enable a current-state index on
    /// `(label, property)`.
    ///
    /// The default is an equality index;
    /// [`ordered`](PropertyIndexBuilder::ordered) makes it answer ranges and
    /// `ORDER BY ... LIMIT` too.
    ///
    /// An equality index holds `String`, `Int`, `Bool`, and every `Float`
    /// except NaN; a lookup for any other value transparently falls back to the
    /// equality scan. See [`crate::index::property_index`] for details.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use aletheiadb::AletheiaDB;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let db = AletheiaDB::new()?;
    /// db.property_index("Person", "email").enable()?;
    /// assert!(db.has_property_index("Person", "email"));
    /// # Ok(())
    /// # }
    /// ```
    pub fn property_index(&self, label: &str, property: &str) -> PropertyIndexBuilder<'_> {
        PropertyIndexBuilder::new(self, label.to_string(), property.to_string())
    }

    /// Whether an index of any kind is enabled for `(label, property)`. Every
    /// kind answers equality.
    pub fn has_property_index(&self, label: &str, property: &str) -> bool {
        self.current.has_property_index(label, property)
    }

    /// List all enabled property indexes.
    pub fn list_property_indexes(&self) -> Vec<PropertyIndexInfo> {
        self.current.list_property_indexes()
    }

    /// Drop the index on `(label, property)` and its saved definition.
    ///
    /// # Errors
    ///
    /// Returns [`Error::FailedPrecondition`](crate::core::error::Error::FailedPrecondition)
    /// if no index is enabled for this `(label, property)` pair, and an error
    /// if the definitions cannot be saved. In the second case the index is
    /// dropped now, but a reopen builds it again.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn drop_property_index(&self, label: &str, property: &str) -> Result<()> {
        let _ddl = self.property_index_ddl.lock();
        self.current.drop_property_index(label, property)?;
        self.save_property_index_definitions()
    }
}
