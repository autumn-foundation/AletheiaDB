//! [`RedbColdStorage`] as a [`ColdStore`].

use super::*;
use crate::encryption::cipher::Cipher;
use crate::storage::cold_store::{ColdStore, sealed};

impl sealed::Sealed for RedbColdStorage {}

impl ColdStore for RedbColdStorage {
    fn get_node_version(&self, id: VersionId) -> Result<Option<NodeVersion>> {
        self.get_node_version(id)
    }

    fn get_edge_version(&self, id: VersionId) -> Result<Option<EdgeVersion>> {
        self.get_edge_version(id)
    }

    fn contains_node_version(&self, id: VersionId) -> Result<bool> {
        self.contains_node_version(id)
    }

    fn contains_edge_version(&self, id: VersionId) -> Result<bool> {
        self.contains_edge_version(id)
    }

    fn store_batch(&self, nodes: &[NodeVersion], edges: &[EdgeVersion]) -> Result<()> {
        self.store_batch(nodes, edges)
    }

    fn store_batch_with_lsn(
        &self,
        nodes: &[NodeVersion],
        edges: &[EdgeVersion],
        lsn: LSN,
    ) -> Result<()> {
        self.store_batch_with_lsn(nodes, edges, lsn)
    }

    fn get_flushed_lsn(&self) -> Result<Option<LSN>> {
        self.get_flushed_lsn()
    }

    fn get_temporal_extent_bounds(&self) -> Result<Option<ColdTemporalExtentBounds>> {
        self.get_temporal_extent_bounds()
    }

    fn highest_version_sequence(&self) -> Result<Option<u64>> {
        self.highest_version_sequence()
    }

    fn visit_node_versions(&self, visit: &mut dyn FnMut(NodeVersion) -> Result<()>) -> Result<()> {
        self.scan_versions_into(NODE_VERSIONS_TABLE, decode_node_version, visit)
    }

    fn visit_edge_versions(&self, visit: &mut dyn FnMut(EdgeVersion) -> Result<()>) -> Result<()> {
        self.scan_versions_into(EDGE_VERSIONS_TABLE, decode_edge_version, visit)
    }

    fn node_link_matches(&self, version: &NodeVersion) -> Result<bool> {
        self.link_matches(version)
    }

    fn edge_link_matches(&self, version: &EdgeVersion) -> Result<bool> {
        self.link_matches(version)
    }

    fn visit_links(
        &self,
        on_node: &mut dyn FnMut(NodeVersion),
        on_edge: &mut dyn FnMut(EdgeVersion),
    ) -> Result<()> {
        #[cfg(test)]
        if self.fail_change_cursor_scan.load(Ordering::SeqCst) {
            return Err(StorageError::io_error("Simulated cold-change seed scan failure").into());
        }
        self.for_each_link(on_node, on_edge)
    }

    fn stats(&self) -> ColdStorageStats {
        self.stats()
    }

    fn is_encrypted(&self) -> bool {
        self.is_encrypted()
    }

    fn key_version(&self) -> Option<u32> {
        self.current_cold_key_version()
    }

    fn encrypt(&self, cipher: Arc<dyn Cipher>, key_version: u32) -> Result<()> {
        self.wrap_plaintext_cold_values(&cipher, key_version)?;
        let keyring = ColdKeyring::single_versioned(cipher, key_version);
        match self.install_cold_keyring(keyring) {
            // A second run: the keyring of the first one is there.
            Err(_) if self.current_cold_key_version() == Some(key_version) => Ok(()),
            installed => installed,
        }
    }

    fn change_key(&self, cipher: Arc<dyn Cipher>, key_version: u32) -> Result<()> {
        self.install_cold_generation(key_version, cipher)?;
        self.reencrypt_cold_values(key_version)?;
        self.retire_cold_generations(key_version)
    }

    fn decrypt(&self) -> Result<()> {
        self.unwrap_encrypted_cold_values()?;
        self.uninstall_cold_keyring();
        Ok(())
    }

    #[cfg(test)]
    fn as_redb(&self) -> &RedbColdStorage {
        self
    }
}
