//! Versions as a file stores them: with every changed vector in full.
//!
//! In memory, a small change to a vector is a sparse delta: the elements that
//! differ from the version before it. A file cannot hold one (Issue #3387), so
//! each path that saves history puts the full vector in the copy it writes.

use std::borrow::Cow;
use std::sync::Arc;

use super::error::{IndexPersistenceError, Result};
use super::temporal::{
    materialize_version_data_for_persistence, needs_sparse_vector_materialization,
};
use crate::core::id::VersionId;
use crate::core::property::PropertyMap;
use crate::core::version::{EntityVersion, VersionData};
use crate::storage::historical::{ChainVersion, MAX_RECONSTRUCTION_DEPTH};

/// `version`, with each sparse vector delta replaced by the full vector.
///
/// `find` gives an earlier version of the same entity by its id. The version
/// in memory does not change. A version with no sparse delta is not copied, and
/// `find` is not called for it.
///
/// # Errors
///
/// Returns an error if the versions back to the last anchor are not all there.
/// An entry without its vector would be silent data loss.
pub(crate) fn with_full_vectors<V: ChainVersion + EntityVersion + Clone>(
    version: &V,
    find: impl Fn(VersionId) -> crate::core::error::Result<Option<Arc<V>>>,
) -> Result<Cow<'_, V>> {
    if !needs_sparse_vector_materialization(version.chain_data()) {
        return Ok(Cow::Borrowed(version));
    }
    let base = base_properties(version, find).map_err(|reason| {
        IndexPersistenceError::Serialization(format!(
            "Cannot materialize sparse vector delta for {} of {}: {reason}",
            version.version_id(),
            version.chain_entity()
        ))
    })?;
    let mut full = version.clone();
    *full.data_mut() = materialize_version_data_for_persistence(version.chain_data(), &base)?;
    Ok(Cow::Owned(full))
}

/// The properties of the version before `version`, or why they are unknown.
fn base_properties<V: ChainVersion>(
    version: &V,
    find: impl Fn(VersionId) -> crate::core::error::Result<Option<Arc<V>>>,
) -> std::result::Result<PropertyMap, String> {
    let mut deltas: Vec<Arc<V>> = Vec::new();
    let mut previous = version.chain_prev();
    let mut properties = loop {
        let id = previous.ok_or("no anchor in its version chain")?;
        if deltas.len() >= MAX_RECONSTRUCTION_DEPTH {
            return Err("its version chain exceeds the max reconstruction depth".to_string());
        }
        let found = find(id)
            .map_err(|e| format!("cannot read base version {id}: {e}"))?
            .ok_or_else(|| format!("base version {id} is missing"))?;
        if let VersionData::Anchor { properties, .. } = found.chain_data() {
            break properties.clone();
        }
        previous = found.chain_prev();
        deltas.push(found);
    };
    for found in deltas.iter().rev() {
        if let VersionData::Delta { delta } = found.chain_data() {
            delta.apply_in_place(&mut properties);
        }
    }
    Ok(properties)
}

#[cfg(test)]
mod tests;
