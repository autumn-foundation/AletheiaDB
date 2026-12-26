//! The saved definitions of the property indexes.
//!
//! `{persistence.data_dir}/property_indexes.dat` (bitcode + CRC, atomic write)
//! lists the enabled indexes: label, property and kind. It holds no property
//! values. Each enable and drop writes the whole list. At open, after
//! recovery, the database builds each listed index from the current nodes.
//!
//! - A missing file means no index.
//! - An index changes no result, so a bad file does not stop the open. It is
//!   moved aside (`*.corrupt-<micros>`) with a warning.
//! - Ephemeral databases (persistence disabled) have no file.

use std::path::{Path, PathBuf};

use bitcode::{Decode, Encode};

use crate::core::error::{Error, Result, StorageError};
use crate::db::AletheiaDB;
use crate::db::temporal_vector_sidecar::log_warning;
use crate::index::property_index::PropertyIndexKind;
use crate::storage::index_persistence::PersistenceConfig;
use crate::storage::index_persistence::common::{load_encoded_with_crc, save_encoded_with_crc};

/// File name in the persistence directory.
const SIDECAR_FILE: &str = "property_indexes.dat";

/// Current format version of the file.
const SIDECAR_VERSION: u16 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
struct Sidecar {
    version: u16,
    indexes: Vec<Definition>,
}

/// One index. Strings, because interned ids change across restarts.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
struct Definition {
    label: String,
    property: String,
    ordered: bool,
}

fn sidecar_path(persistence: &PersistenceConfig) -> Option<PathBuf> {
    persistence
        .enabled
        .then(|| persistence.data_dir.join(SIDECAR_FILE))
}

fn load(path: &Path) -> Result<Vec<Definition>> {
    if !path.try_exists()? {
        return Ok(Vec::new());
    }
    let sidecar: Sidecar =
        load_encoded_with_crc(path).map_err(|e| StorageError::CorruptedData(e.to_string()))?;
    if sidecar.version != SIDECAR_VERSION {
        return Err(StorageError::CorruptedData(format!(
            "version {} is not supported (supported: {SIDECAR_VERSION})",
            sidecar.version
        ))
        .into());
    }
    Ok(sidecar.indexes)
}

/// Move a bad file aside, so that the next save does not overwrite it.
fn quarantine(path: &Path, reason: &Error) {
    let micros = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_micros());
    let aside = path.with_extension(format!("dat.corrupt-{micros}"));
    let moved = match std::fs::rename(path, &aside) {
        Ok(()) => format!("moved to {}", aside.display()),
        Err(e) => format!("not moved: {e}"),
    };
    log_warning(&format!(
        "the property index list {} is not usable ({reason}); {moved}. Create the indexes again.",
        path.display()
    ));
}

impl AletheiaDB {
    /// Save the enabled indexes. Does nothing for an ephemeral database.
    pub(super) fn save_property_index_definitions(&self) -> Result<()> {
        let Some(path) = sidecar_path(&self.persistence_config) else {
            return Ok(());
        };
        let mut indexes: Vec<Definition> = self
            .list_property_indexes()
            .into_iter()
            .map(|info| Definition {
                label: info.label,
                property: info.property,
                ordered: info.kind == PropertyIndexKind::Ordered,
            })
            .collect();
        indexes.sort_by(|a, b| (&a.label, &a.property).cmp(&(&b.label, &b.property)));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let sidecar = Sidecar {
            version: SIDECAR_VERSION,
            indexes,
        };
        save_encoded_with_crc(&sidecar, &path)
            .map_err(|e| Error::Other(format!("failed to save the property indexes: {e}")))
    }

    /// Build the saved indexes. Call this at open, after WAL replay and index
    /// load.
    pub(crate) fn restore_property_indexes(&self) {
        let Some(path) = sidecar_path(&self.persistence_config) else {
            return;
        };
        let definitions = load(&path).unwrap_or_else(|e| {
            quarantine(&path, &e);
            Vec::new()
        });
        for index in definitions {
            let kind = if index.ordered {
                PropertyIndexKind::Ordered
            } else {
                PropertyIndexKind::Equality
            };
            if let Err(e) = self
                .current
                .ensure_property_index(&index.label, &index.property, kind)
            {
                log_warning(&format!(
                    "could not build the property index on ({}, {}): {e}",
                    index.label, index.property
                ));
            }
        }
    }
}
