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
    /// The node stores that the walk reads.
    pub(super) fn node_chain_stores(
        &self,
    ) -> ChainStores<'_, NodeVersion, impl Fn(VersionId) -> Result<Option<Arc<NodeVersion>>> + '_>
    {
        ChainStores {
            hot: &self.node_versions,
            primary: &self.node_property_cache,
            anchors: &self.node_anchor_cache,
            cold: |id| {
                #[cfg(not(target_arch = "wasm32"))]
                if let Some(tiered) = self.tiered_storage.as_ref() {
                    return tiered.get_node_version_cold(id);
                }
                let _ = id;
                Ok(None)
            },
        }
    }

    /// The edge stores that the walk reads.
    pub(super) fn edge_chain_stores(
        &self,
    ) -> ChainStores<'_, EdgeVersion, impl Fn(VersionId) -> Result<Option<Arc<EdgeVersion>>> + '_>
    {
        ChainStores {
            hot: &self.edge_versions,
            primary: &self.edge_property_cache,
            anchors: &self.edge_anchor_cache,
            cold: |id| {
                #[cfg(not(target_arch = "wasm32"))]
                if let Some(tiered) = self.tiered_storage.as_ref() {
                    return tiered.get_edge_version_cold(id);
                }
                let _ = id;
                Ok(None)
            },
        }
    }

    /// Reconstructs the properties of `version_id` on a cache miss.
    ///
    /// The caller looked in the caches for the target. The walk looks in the
    /// caches for a predecessor that is a delta, and for each ancestor that
    /// is not in the hot tier. When the predecessor is a structural
    /// carry-forward (ADR-0061), it also looks past it, up to and including
    /// the first non-structural delta: a history scan skips carry-forwards,
    /// so that write is the version it read before. It looks in the primary cache first. For a
    /// version not in the hot tier, it then looks in the anchor cache. It
    /// stops at the first hit (Issue #3960). The depth check comes before
    /// the lookup.
    ///
    /// # Errors
    ///
    /// * `TemporalError::MaxDepthExceeded` - the chain is deeper than
    ///   `max_reconstruction_depth`.
    /// * `StorageError::VersionNotFound` - the target does not exist.
    /// * `TemporalError::MissingAnchor` - an ancestor is gone, and the walk
    ///   finds no cached version before it gets to the gap.
    /// * `TemporalError::CorruptedVersionChain` - a delta has no predecessor.
    pub(super) fn reconstruct_iterative<V, F>(
        &self,
        version_id: VersionId,
        stores: &ChainStores<'_, V, F>,
    ) -> Result<PropertyMap>
    where
        V: ChainVersion,
        F: Fn(VersionId) -> Result<Option<Arc<V>>>,
    {
        // The deltas from the target back to the start value. The forward
        // pass does not read them again. The walk borrows hot versions and
        // does not clone them (Issue #3883).
        let mut deltas: Vec<VersionRef<'_, V>> =
            Vec::with_capacity(self.config.anchor_interval as usize);
        let mut current_id = version_id;
        let mut chain_length = 0;
        // True while every version the walk passed after the target is a
        // structural carry-forward (ADR-0061). A history scan skips those, so
        // the version it read just before is the first write past them.
        let mut only_structural_passed = true;

        let mut properties = loop {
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
            // hit is likely (a delta predecessor, or a carry-forward and the
            // write behind it, after a scan read it) or
            // where a step is costly (a cold read). For a hot anchor, the next
            // step reads its record at the same cost. `peek` does not mark the
            // entry as hot, so a long scan does not push out hot entries.
            let hot = stores.hot.get(&current_id);
            let look_up = match hot {
                Some(v) => {
                    chain_length > 0 && only_structural_passed && !v.chain_data().is_anchor()
                }
                None => chain_length > 0,
            };
            if look_up {
                let cached = stores.primary.peek(&current_id).or_else(|| {
                    // An anchor in the anchor cache needs no cold read.
                    hot.is_none()
                        .then(|| stores.anchors.peek(&current_id))
                        .flatten()
                });
                if let Some(base) = cached {
                    self.partial_cache_hits.fetch_add(1, Ordering::Relaxed);
                    break base.as_ref().clone();
                }
            }

            let fetched = match hot {
                Some(v) => Ok(Some(VersionRef::Hot(v))),
                None => (stores.cold)(current_id).map(|v| v.map(VersionRef::Cold)),
            };
            let version = match (fetched, deltas.first()) {
                (Ok(Some(v)), _) => v,
                // The target is there, so a missing ancestor is a broken
                // chain, not an unknown version.
                (
                    Ok(None) | Err(Error::Storage(StorageError::VersionNotFound(_))),
                    Some(target),
                ) => {
                    return Err(TemporalError::MissingAnchor {
                        entity_id: target.chain_entity(),
                    }
                    .into());
                }
                (Ok(None), None) => {
                    return Err(StorageError::VersionNotFound(current_id).into());
                }
                (Err(e), _) => return Err(e),
            };

            if let VersionData::Anchor { properties, .. } = version.chain_data() {
                break properties.clone();
            }
            if chain_length > 0 {
                only_structural_passed &= current_id.is_structural();
            }
            current_id =
                version
                    .chain_prev()
                    .ok_or_else(|| TemporalError::CorruptedVersionChain {
                        entity_id: version.chain_entity(),
                        reason: "Delta version has no previous version".to_string(),
                    })?;
            deltas.push(version);
            chain_length += 1;
        };

        // Apply the deltas oldest first. Edit one map in place. Only the
        // first edit copies the start map.
        for version in deltas.iter().rev() {
            if let VersionData::Delta { delta } = version.chain_data() {
                delta.apply_in_place(&mut properties);
            }
        }

        Ok(properties)
    }
}

#[cfg(test)]
mod tests;
