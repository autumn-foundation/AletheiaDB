//! The link tables of the cold tier (ADR-0089).
//!
//! A link is a version without its content: ids, label, times and chain. An open
//! needs the link of every version on disk, but no content. With the content in
//! the same record, an open would read, decrypt and decompress the whole file.
//!
//! A link has the record format of a version, with empty data, so it has no
//! format of its own. It is encrypted like a version, but not compressed: it is
//! too small to gain from it.
//!
//! Each write to a version table writes the link in the same transaction. A file
//! from an older AletheiaDB has no links; [`RedbColdStorage::for_each_link`] adds
//! them first.

use super::*;
use crate::core::version::PropertyDelta;
use crate::storage::sorted_files::record::Kind;
use std::ops::Bound;

/// The links of [`NODE_VERSIONS_TABLE`].
pub(super) const NODE_LINKS_TABLE: redb::TableDefinition<'static, u64, &'static [u8]> =
    redb::TableDefinition::new("node_version_links");
/// The links of [`EDGE_VERSIONS_TABLE`].
pub(super) const EDGE_LINKS_TABLE: redb::TableDefinition<'static, u64, &'static [u8]> =
    redb::TableDefinition::new("edge_version_links");

/// Number of missing links that one transaction adds.
const FILL_BATCH_SIZE: usize = 4096;

/// A version type that the cold tier stores.
pub(crate) trait ColdRecord: EntityVersion + Sync + Sized {
    /// The table with the whole versions.
    const VERSIONS: redb::TableDefinition<'static, u64, &'static [u8]>;
    /// The table with the links of the same versions.
    const LINKS: redb::TableDefinition<'static, u64, &'static [u8]>;

    fn encode(&self) -> Vec<u8>;
    fn decode(bytes: &[u8]) -> Result<Self>;
    /// The record kind of the whole versions in sorted files.
    const KIND: Kind;
    /// The record kind of their links in sorted files.
    const LINK_KIND: Kind;

    /// The version without its content.
    fn to_link(&self) -> Self;
}

fn no_data() -> VersionData {
    VersionData::Delta {
        delta: PropertyDelta::new(),
    }
}

impl ColdRecord for NodeVersion {
    const VERSIONS: redb::TableDefinition<'static, u64, &'static [u8]> = NODE_VERSIONS_TABLE;
    const LINKS: redb::TableDefinition<'static, u64, &'static [u8]> = NODE_LINKS_TABLE;
    const KIND: Kind = Kind::ColdNode;
    const LINK_KIND: Kind = Kind::ColdNodeLink;

    fn encode(&self) -> Vec<u8> {
        encode_node_version(self)
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        decode_node_version(bytes)
    }

    fn to_link(&self) -> Self {
        Self {
            data: no_data(),
            provenance: None,
            ..*self
        }
    }
}

impl ColdRecord for EdgeVersion {
    const VERSIONS: redb::TableDefinition<'static, u64, &'static [u8]> = EDGE_VERSIONS_TABLE;
    const LINKS: redb::TableDefinition<'static, u64, &'static [u8]> = EDGE_LINKS_TABLE;
    const KIND: Kind = Kind::ColdEdge;
    const LINK_KIND: Kind = Kind::ColdEdgeLink;

    fn encode(&self) -> Vec<u8> {
        encode_edge_version(self)
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        decode_edge_version(bytes)
    }

    fn to_link(&self) -> Self {
        Self {
            data: no_data(),
            provenance: None,
            ..*self
        }
    }
}

impl RedbColdStorage {
    /// Visit the link of every node version, then of every edge version. A link
    /// is a version with no properties and no provenance.
    ///
    /// # Errors
    ///
    /// Returns an error if a table cannot be read, or a link cannot be decoded
    /// or is stored under the id of another version.
    /// The callbacks have then seen the links before it.
    pub(crate) fn for_each_link(
        &self,
        on_node: impl FnMut(NodeVersion),
        on_edge: impl FnMut(EdgeVersion),
    ) -> Result<()> {
        self.add_missing_links::<NodeVersion>()?;
        self.add_missing_links::<EdgeVersion>()?;
        self.visit_links(on_node)?;
        self.visit_links(on_edge)
    }

    /// `true` if the stored link of `version` is the one that its record gives.
    ///
    /// An open fills the temporal indexes from the links and does not read the
    /// records, so a link that differs changes what a read finds.
    ///
    /// # Errors
    ///
    /// Returns an error if the link cannot be read or decoded.
    pub(crate) fn node_link_matches(&self, version: &NodeVersion) -> Result<bool> {
        self.link_matches(version)
    }

    /// Edge form of [`node_link_matches`](Self::node_link_matches).
    ///
    /// # Errors
    ///
    /// Returns an error if the link cannot be read or decoded.
    pub(crate) fn edge_link_matches(&self, version: &EdgeVersion) -> Result<bool> {
        self.link_matches(version)
    }

    fn link_matches<V: ColdRecord>(&self, version: &V) -> Result<bool> {
        let read_txn = self
            .db
            .begin_read()
            .map_err(map_transaction_error("Failed to begin read transaction"))?;
        let links = read_txn
            .open_table(V::LINKS)
            .map_err(map_table_error("Failed to open version links"))?;
        let stored = links
            .get(version.version_id().as_u64())
            .map_err(map_storage_error("Failed to read version links"))?;
        let Some(stored) = stored else {
            return Ok(false);
        };
        let link = V::decode(&self.decrypt_if_needed(stored.value())?)?;
        // The encoding has every field of a link.
        Ok(link.encode() == version.to_link().encode())
    }

    fn visit_links<V: ColdRecord>(&self, mut visit: impl FnMut(V)) -> Result<()> {
        let read_txn = self
            .db
            .begin_read()
            .map_err(map_transaction_error("Failed to begin read transaction"))?;
        let links = read_txn
            .open_table(V::LINKS)
            .map_err(map_table_error("Failed to open version links"))?;
        let failed = || map_storage_error("Failed to read version links");
        for entry in links.iter().map_err(failed())? {
            let (id, stored) = entry.map_err(failed())?;
            let link = V::decode(&self.decrypt_if_needed(stored.value())?)?;
            // Else it could stand in for the link of another version, which
            // `link_matches` reads by its key.
            if link.version_id().as_u64() != id.value() {
                return Err(StorageError::corruption(format!(
                    "The version link {} is stored under the id {}",
                    link.version_id().as_u64(),
                    id.value()
                ))
                .into());
            }
            visit(link);
        }
        Ok(())
    }

    /// Add the links of versions that an older AletheiaDB stored. It costs two
    /// length reads when none is missing.
    fn add_missing_links<V: ColdRecord>(&self) -> Result<()> {
        let mut after = Bound::Unbounded;
        loop {
            let write_txn = self
                .db
                .begin_write()
                .map_err(map_transaction_error("Failed to begin write transaction"))?;
            let mut read = 0;
            {
                let versions = write_txn
                    .open_table(V::VERSIONS)
                    .map_err(map_table_error("Failed to open versions table"))?;
                let mut links = write_txn
                    .open_table(V::LINKS)
                    .map_err(map_table_error("Failed to open version links"))?;
                let failed = || map_storage_error("Failed to add version links");
                if links.len().map_err(failed())? == versions.len().map_err(failed())? {
                    return Ok(());
                }
                let batch = versions
                    .range((after, Bound::Unbounded))
                    .map_err(failed())?;
                for entry in batch.take(FILL_BATCH_SIZE) {
                    let (id, stored) = entry.map_err(failed())?;
                    let compressed = self.decrypt_if_needed(stored.value())?;
                    let version = V::decode(&self.decompress(&compressed)?)?;
                    let link = self.encrypt_if_needed(version.to_link().encode())?;
                    links
                        .insert(id.value(), link.as_slice())
                        .map_err(failed())?;
                    after = Bound::Excluded(id.value());
                    read += 1;
                }
            }
            write_txn
                .commit()
                .map_err(map_commit_error("Failed to commit version links"))?;
            if read < FILL_BATCH_SIZE {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests;
