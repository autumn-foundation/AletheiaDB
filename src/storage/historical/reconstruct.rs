//! Property reconstruction from a delta chain (Issues #211, #3883, #3960).
//!
//! The walk goes back from the target to a start value, then applies the
//! deltas forward. The start value is a cached ancestor or, if the walk
//! finds none, the anchor record.

use super::*;
use crate::core::error::Error;

/// The fields of a node or edge version that the walk reads.
pub(super) trait ChainVersion {
    fn chain_data(&self) -> &VersionData;
    fn chain_prev(&self) -> Option<VersionId>;
    /// The entity ID for error messages.
    fn chain_entity(&self) -> String;
}

impl ChainVersion for NodeVersion {
    fn chain_data(&self) -> &VersionData {
        &self.data
    }
    fn chain_prev(&self) -> Option<VersionId> {
        self.prev_version
    }
    fn chain_entity(&self) -> String {
        self.node_id.to_string()
    }
}

impl ChainVersion for EdgeVersion {
    fn chain_data(&self) -> &VersionData {
        &self.data
    }
    fn chain_prev(&self) -> Option<VersionId> {
        self.prev_version
    }
    fn chain_entity(&self) -> String {
        self.edge_id.to_string()
    }
}

/// The stores of one entity kind that the walk reads.
pub(super) struct ChainStores<'a, V, F> {
    pub(super) hot: &'a FastHashMap<VersionId, V>,
    pub(super) primary: &'a Cache<VersionId, Arc<PropertyMap>>,
    pub(super) anchors: &'a Cache<VersionId, Arc<PropertyMap>>,
    /// Reads a version that is not in `hot` from the tiered layer.
    pub(super) cold: F,
}

impl HistoricalStorage {
    pub(super) fn node_chain_stores(
        &self,
    ) -> ChainStores<'_, NodeVersion, impl Fn(VersionId) -> Result<Option<Arc<NodeVersion>>> + '_>
    {
        ChainStores {
            hot: &self.node_versions,
            primary: &self.node_property_cache,
            anchors: &self.node_anchor_cache,
            cold: |id| self.get_node_version_tiered(id),
        }
    }

    pub(super) fn edge_chain_stores(
        &self,
    ) -> ChainStores<'_, EdgeVersion, impl Fn(VersionId) -> Result<Option<Arc<EdgeVersion>>> + '_>
    {
        ChainStores {
            hot: &self.edge_versions,
            primary: &self.edge_property_cache,
            anchors: &self.edge_anchor_cache,
            cold: |id| self.get_edge_version_tiered(id),
        }
    }

    /// Reconstructs the properties of `version_id` on a cache miss.
    ///
    /// The caller looked in the caches for the target. The walk looks in the
    /// caches for the predecessor and for each ancestor that is not in the
    /// hot tier: the primary cache, then (not hot only) the anchor cache. It
    /// stops at the first hit (Issue #3960). The depth check comes before
    /// the lookup.
    ///
    /// # Errors
    ///
    /// * `TemporalError::MaxDepthExceeded` - the chain is deeper than
    ///   `max_reconstruction_depth`.
    /// * `StorageError::VersionNotFound` - the target does not exist.
    /// * `TemporalError::MissingAnchor` - an ancestor is gone and no
    ///   cached ancestor comes before it.
    /// * `TemporalError::CorruptedVersionChain` - the chain is not valid.
    pub(super) fn reconstruct_iterative<V, F>(
        &self,
        version_id: VersionId,
        stores: &ChainStores<'_, V, F>,
    ) -> Result<PropertyMap>
    where
        V: ChainVersion,
        F: Fn(VersionId) -> Result<Option<Arc<V>>>,
    {
        // Keep each version, so the forward pass does not read it again.
        // Hot versions are borrowed, not cloned (Issue #3883).
        let mut versions: Vec<VersionRef<'_, V>> =
            Vec::with_capacity(self.config.anchor_interval as usize);
        let mut current_id = version_id;
        let mut chain_length = 0;
        let mut cached_base: Option<Arc<PropertyMap>> = None;

        loop {
            // DoS limit for long or cyclic chains.
            if chain_length >= self.max_reconstruction_depth {
                let entity_id = stores.hot.get(&version_id).map_or_else(
                    || format!("version {version_id}"),
                    ChainVersion::chain_entity,
                );
                return Err(TemporalError::MaxDepthExceeded {
                    max_depth: MAX_RECONSTRUCTION_DEPTH,
                    entity_id,
                }
                .into());
            }

            // A lookup costs about as much as one hot step. Do it only where a
            // hit is likely (the predecessor, after a scan read it) or where
            // a step is costly (a cold read). The caller looked for the target.
            let hot = stores.hot.get(&current_id);
            if chain_length == 1 || (chain_length > 1 && hot.is_none()) {
                if let Some(base) = stores.primary.get(&current_id) {
                    cached_base = Some(base);
                    break;
                }
                // An anchor in the anchor cache needs no cold read.
                if hot.is_none()
                    && let Some(base) = stores.anchors.get(&current_id)
                {
                    cached_base = Some(base);
                    break;
                }
            }

            let fetched = match hot {
                Some(v) => Ok(Some(VersionRef::Hot(v))),
                None => (stores.cold)(current_id).map(|v| v.map(VersionRef::Cold)),
            };
            let version = match fetched {
                Ok(Some(v)) => v,
                // The target is there, so a missing ancestor is a broken
                // chain, not an unknown version.
                Ok(None) | Err(Error::Storage(StorageError::VersionNotFound(_)))
                    if !versions.is_empty() =>
                {
                    let entity_id = versions
                        .first()
                        .map_or_else(|| format!("version {version_id}"), |v| v.chain_entity());
                    return Err(TemporalError::MissingAnchor { entity_id }.into());
                }
                Ok(None) => return Err(StorageError::VersionNotFound(current_id).into()),
                Err(e) => return Err(e),
            };

            let is_anchor = version.chain_data().is_anchor();
            let prev_id = version.chain_prev();
            if is_anchor {
                versions.push(version);
                break;
            }
            current_id = prev_id.ok_or_else(|| TemporalError::CorruptedVersionChain {
                entity_id: version.chain_entity(),
                reason: "Delta version has no previous version".to_string(),
            })?;
            versions.push(version);
            chain_length += 1;
        }

        // With a cached base, `versions` holds only deltas. Else its last
        // element is the anchor.
        let (mut properties, deltas) = if let Some(base) = cached_base {
            self.partial_cache_hits.fetch_add(1, Ordering::Relaxed);
            (base.as_ref().clone(), versions.as_slice())
        } else {
            match versions.split_last() {
                Some((anchor, deltas)) => match anchor.chain_data() {
                    VersionData::Anchor { properties, .. } => (properties.clone(), deltas),
                    VersionData::Delta { .. } => {
                        return Err(TemporalError::CorruptedVersionChain {
                            entity_id: anchor.chain_entity(),
                            reason: "Expected anchor at base of version chain".to_string(),
                        }
                        .into());
                    }
                },
                None => {
                    return Err(TemporalError::CorruptedVersionChain {
                        entity_id: format!("version {version_id}"),
                        reason: "Empty version chain during reconstruction".to_string(),
                    }
                    .into());
                }
            }
        };

        // Apply the deltas oldest first. Edit one map in place. Only the
        // first edit copies the start map.
        for version in deltas.iter().rev() {
            match version.chain_data() {
                VersionData::Delta { delta } => delta.apply_in_place(&mut properties),
                VersionData::Anchor { .. } => {
                    return Err(TemporalError::CorruptedVersionChain {
                        entity_id: version.chain_entity(),
                        reason: "Found anchor in middle of delta chain".to_string(),
                    }
                    .into());
                }
            }
        }

        Ok(properties)
    }
}

#[cfg(test)]
mod tests;
