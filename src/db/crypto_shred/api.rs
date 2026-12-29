//! [`AletheiaDB`] crypto-shred API surface (Issue #3359, slice PR-1a).
//!
//! Thin wrappers that build the subject-wrapping cipher from the database's
//! encryption config and delegate to [`super::CryptoShredState`]. No live
//! data-path integration here — that is PR-1b.

use std::sync::Arc;

use crate::core::constraint::ValueKey;
use crate::core::graph::{Edge, Node};
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::PropertyMap;
use crate::db::AletheiaDB;
use crate::encryption::{Cipher, KeyDerivation, create_cipher};

use super::designation::any_should_seal;
use super::error::CryptoShredError;
use super::{
    DesignationTarget, ErasureAttestation, SealingContext, ShredStatusMap, SubjectCipher,
    SubjectId, SubjectKey,
};

/// HKDF component label for the subject-wrapping DEK. Yields HKDF info string
/// `aletheiadb-subject-wrap-dek-v1` (see `KeyDerivation::derive_dek`).
const SUBJECT_WRAP_COMPONENT: &str = "subject-wrap";

impl AletheiaDB {
    /// Build the subject-wrapping cipher by re-sourcing the MEK and deriving a
    /// dedicated `subject-wrap` DEK. Requires encryption to be configured.
    ///
    /// This re-sources the MEK via the public `KeyProvider` seam and derives an
    /// independent component DEK; it never touches the `EncryptionManager`'s own
    /// private component ciphers.
    fn subject_wrap_cipher(&self) -> Result<Box<dyn Cipher>, CryptoShredError> {
        let cfg = self
            .encryption_config
            .as_ref()
            .ok_or(CryptoShredError::EncryptionNotConfigured)?
            .read()
            .clone();
        let provider = cfg
            .key_provider
            .build_provider()
            .map_err(|e| CryptoShredError::Crypto(e.to_string()))?;
        let mek = provider
            .get_mek()
            .map_err(|e| CryptoShredError::Crypto(e.to_string()))?;
        let wrap_dek = KeyDerivation::new(mek, cfg.key_derivation)
            .derive_dek(SUBJECT_WRAP_COMPONENT)
            .map_err(|e| CryptoShredError::Crypto(e.to_string()))?;
        Ok(create_cipher(cfg.algorithm, &wrap_dek))
    }

    /// Designate an erasure subject over one or more targets (whole entities
    /// and/or specific property keys).
    ///
    /// A new subject gets a fresh random DEK, wrapped under the MEK-derived
    /// subject-wrapping key and recorded `Active`; adding targets to an existing
    /// active subject merges them. The keyring is persisted durably when index
    /// persistence is enabled (in-memory only otherwise).
    ///
    /// # Errors
    /// - [`CryptoShredError::EncryptionNotConfigured`] if encryption is not set up.
    /// - [`CryptoShredError::InvalidArgument`] if the subject id is invalid or
    ///   `targets` is empty.
    /// - [`CryptoShredError::SubjectErased`] if the subject was already erased.
    pub fn designate_subject(
        &self,
        subject_id: impl Into<String>,
        targets: Vec<DesignationTarget>,
    ) -> Result<(), CryptoShredError> {
        let subject_id = SubjectId::new(subject_id)?;
        if targets.is_empty() {
            return Err(CryptoShredError::InvalidArgument(
                "designation requires at least one target".to_string(),
            ));
        }
        let wrap_cipher = self.subject_wrap_cipher()?;
        self.crypto_shred
            .designate(&subject_id, targets, wrap_cipher.as_ref())
    }

    /// Erase a subject: destroy its key material (unrecoverable) and return a
    /// signed [`ErasureAttestation`]. Re-erase is an idempotent no-op returning
    /// the recorded attestation.
    ///
    /// The erasure-tombstone write transaction is deferred to PR-1b; this slice
    /// proves key destruction at the cryptographic-core level.
    ///
    /// # Errors
    /// [`CryptoShredError::NotDesignated`] (`FAILED_PRECONDITION`) if the subject
    /// was never designated (AC6).
    ///
    /// The attestation is signed with the database profile's preferred scheme
    /// (ADR-0073): `ed25519+ml-dsa-87` under `default`, `ml-dsa-87` under
    /// `cnsa2`.
    pub fn erase_subject(
        &self,
        subject_id: impl Into<String>,
    ) -> Result<ErasureAttestation, CryptoShredError> {
        let subject_id = SubjectId::new(subject_id)?;
        let attestation = self.crypto_shred.erase(
            &subject_id,
            self.crypto_profile.preferred_signature_scheme(),
        )?;
        // Runs after `erase` has released the keyring lock, and holds no
        // write-path lock: the reservation index is a DashMap below
        // `current_timestamp` in the lock order.
        self.release_erased_reservations(subject_id.as_str());
        Ok(attestation)
    }

    /// Drop the unique-constraint reservations of an erased subject's sealed
    /// values.
    ///
    /// The constraint check reserves the **plaintext** of a designated value
    /// (it runs before the seal), so without this the reservation index would
    /// keep `(label, property, plaintext) -> node` after the key is destroyed,
    /// and any writer could confirm a guessed erased value, and learn which
    /// node held it, from the `UniqueViolation` its write gets back.
    ///
    /// A reservation goes when its owner and property are ones the designation
    /// seals, unless current storage still holds that very value in clear (a
    /// value written before the designation, which the erasure does not cover
    /// and which must stay unique). That also drops stale reservations of
    /// earlier sealed values and of nodes deleted before the erase. On restart
    /// the index is rebuilt from the stored (sealed) values, so it holds no
    /// erased plaintext there either.
    fn release_erased_reservations(&self, subject_id: &str) {
        let Some(targets) = self.crypto_shred.designation_of(subject_id) else {
            return;
        };
        if !targets.iter().any(DesignationTarget::is_node) {
            return;
        }
        let registry = &self.constraint_registry;
        let candidates = registry.reservations_where(|key, owner| {
            GLOBAL_INTERNER
                .resolve_with(key.property, |property| {
                    any_should_seal(&targets, true, owner.as_u64(), property)
                })
                .unwrap_or(false)
        });
        for (key, owner) in candidates {
            let stored_in_clear = self.current.get_node(owner).is_ok_and(|node| {
                node.properties
                    .get_by_interned_key(&key.property)
                    .and_then(ValueKey::from_property_value)
                    .is_some_and(|stored| stored == key.value)
            });
            if !stored_in_clear {
                registry.release_if_owned(&key, owner);
            }
        }
    }

    /// Unwrap and return a subject's DEK (for the PR-1b seal/unseal path).
    ///
    /// # Errors
    /// - [`CryptoShredError::EncryptionNotConfigured`] if encryption is not set up.
    /// - [`CryptoShredError::NotDesignated`] if the subject is unknown.
    /// - [`CryptoShredError::SubjectErased`] if the subject was erased (key gone).
    pub fn subject_key(
        &self,
        subject_id: impl Into<String>,
    ) -> Result<SubjectKey, CryptoShredError> {
        let subject_id = SubjectId::new(subject_id)?;
        let wrap_cipher = self.subject_wrap_cipher()?;
        self.crypto_shred
            .subject_key(&subject_id, wrap_cipher.as_ref())
    }

    /// The attestation signer's public key, for verifying returned attestations.
    #[must_use]
    pub fn erasure_attestation_public_key(&self) -> crate::audit::AuditPublicKey {
        self.crypto_shred.attestation_public_key()
    }

    // ---- PR-1b live data-path integration -------------------------------------

    /// Build a prepared [`SealingContext`] for a write transaction, or `None`
    /// when the database has no designation — the cheap common case. An erased
    /// designation counts: its properties take no new value. Fail-closed: when
    /// active designations exist but the subject-wrapping cipher cannot be built
    /// (e.g. encryption misconfigured), returns `Err` so the write aborts rather
    /// than silently persisting plaintext.
    pub(crate) fn sealing_context(&self) -> Result<Option<SealingContext>, CryptoShredError> {
        if !self.crypto_shred.has_any_designations() {
            return Ok(None);
        }
        let cipher = match self.subject_cipher() {
            Ok(cipher) => Some(cipher),
            Err(e) if self.crypto_shred.has_active_designations() => return Err(e),
            Err(_) => None,
        };
        Ok(Some(SealingContext::new(
            Arc::clone(&self.crypto_shred),
            cipher,
        )))
    }

    /// The memoized cipher that seals and unseals values.
    fn subject_cipher(&self) -> Result<SubjectCipher, CryptoShredError> {
        let algorithm = self
            .encryption_config
            .as_ref()
            .ok_or(CryptoShredError::EncryptionNotConfigured)?
            .read()
            .algorithm;
        Ok(SubjectCipher {
            wrap: self
                .crypto_shred
                .cached_wrap_cipher(|| self.subject_wrap_cipher())?,
            algorithm,
        })
    }

    /// Materialize sealed property values on read (PR-1b read hook).
    ///
    /// Unseal active-subject envelopes to plaintext in place; leave erased ones
    /// as opaque ciphertext and report them via the returned [`ShredStatusMap`].
    /// Cheap no-op (returns the map untouched) when the database has never had
    /// any designation. Building the subject-wrapping cipher (needed only to
    /// unwrap active DEKs on a cache miss) is memoized; a failure to build it
    /// leaves values opaque rather than fabricating plaintext.
    pub(crate) fn materialize_shred(
        &self,
        entity_id: u64,
        props: PropertyMap,
    ) -> (PropertyMap, ShredStatusMap) {
        if !self.crypto_shred.has_any_designations() {
            return (props, ShredStatusMap::new());
        }
        match self.subject_cipher() {
            Ok(cipher) => self.crypto_shred.unseal_map(entity_id, props, &cipher),
            Err(_) => (props, ShredStatusMap::new()),
        }
    }

    /// Unseal a node's designated properties for a read boundary (PR-1b).
    #[must_use]
    pub(crate) fn unseal_node_view(&self, mut node: Node) -> Node {
        if !self.crypto_shred.has_any_designations() {
            return node;
        }
        let (props, _status) = self.materialize_shred(node.id.as_u64(), node.properties);
        node.properties = props;
        node
    }

    /// Unseal an edge's designated properties for a read boundary (PR-1b).
    #[must_use]
    pub(crate) fn unseal_edge_view(&self, mut edge: Edge) -> Edge {
        if !self.crypto_shred.has_any_designations() {
            return edge;
        }
        let (props, _status) = self.materialize_shred(edge.id.as_u64(), edge.properties);
        edge.properties = props;
        edge
    }

    /// Whether `value`, as a read boundary returned it, is still sealed: its
    /// subject was erased (or its key cannot be unwrapped), so it can no longer
    /// be compared with another value.
    #[cfg(feature = "semantic-temporal")]
    #[must_use]
    pub(crate) fn is_sealed(value: &crate::core::property::PropertyValue) -> bool {
        value.as_bytes().is_some_and(super::envelope::is_envelope)
    }

    /// The crypto-shred status of a node's current-state properties (PR-1b).
    ///
    /// Returns a typed [`ShredStatusMap`] keyed by property key: an entry is
    /// present only for a property whose subject key has been **destroyed**
    /// ([`super::ShredStatus::Erased`]); an absent key is
    /// [`super::ShredStatus::Plaintext`] (never sealed, or sealed under a still
    /// active subject and thus readable). The map is empty for a node with no
    /// erased designated property, and empty (allocation-free) when the database
    /// has never used crypto-shred. This is the **public Rust** surface for the
    /// erased marker — the complement to [`AletheiaDB::get_node`], which returns
    /// the (possibly opaque) values but discards the status side-channel.
    ///
    /// # Errors
    /// Propagates the underlying node read error (e.g. the node does not exist).
    pub fn node_shred_status(
        &self,
        node_id: crate::core::NodeId,
    ) -> crate::core::error::Result<ShredStatusMap> {
        // Read the RAW stored node (sealed bytes intact) directly from the
        // current tier, bypassing the `get_node` unseal hook, so the status
        // reflects the stored envelopes rather than already-unsealed plaintext.
        let node = self.current.get_node(node_id)?;
        let (_props, status) = self.materialize_shred(node.id.as_u64(), node.properties);
        Ok(status)
    }

    /// The crypto-shred status of an edge's current-state properties (PR-1b).
    ///
    /// See [`AletheiaDB::node_shred_status`] — the edge analog.
    ///
    /// # Errors
    /// Propagates the underlying edge read error (e.g. the edge does not exist).
    pub fn edge_shred_status(
        &self,
        edge_id: crate::core::EdgeId,
    ) -> crate::core::error::Result<ShredStatusMap> {
        let edge = self.current.get_edge(edge_id)?;
        let (_props, status) = self.materialize_shred(edge.id.as_u64(), edge.properties);
        Ok(status)
    }
}
