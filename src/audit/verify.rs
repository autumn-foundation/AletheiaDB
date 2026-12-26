//! Offline verification + human rendering of a signed audit export (Issue #3358).
//!
//! Everything here runs with NO database and NO network — only the artifact
//! bytes and (optionally) the signer's trusted public key. This is also the
//! reference implementation a third party can port to independently verify the
//! documented format.

use crate::audit::canonical;
use crate::audit::error::{AuditError, AuditResult};
use crate::audit::model::{
    AUDIT_FORMAT_VERSION, AuditExport, ExportMetadata, ExportedValue, HASH_ALGORITHM,
    LEGACY_ED25519_FORMAT_VERSION, hash_algorithm_digest, signed_description,
};
use crate::audit::signing::AuditPublicKey;
use crate::audit::text::{printable, quoted, token};
use crate::crypto_profile::{CryptoProfile, DigestAlgorithm, SignatureScheme};

/// The outcome of a successful verification: a human-facing summary (AC3).
///
/// Only ever produced when verification PASSED; a failed verification returns
/// an [`AuditError`] instead.
#[derive(Debug, Clone)]
pub struct AuditVerification {
    /// Always `true` (a value of this type means verification passed).
    pub passed: bool,
    /// Whether the signature was checked against a caller-supplied *trusted*
    /// key (`true`) or only the artifact's self-asserted embedded key (`false`).
    pub trusted_key: bool,
    /// Database identity recorded in the artifact.
    pub database_id: String,
    /// Number of entities included.
    pub entity_count: usize,
    /// Total number of versions verified.
    pub version_count: usize,
    /// `(earliest, latest)` bi-temporal span across versions (RFC 3339), if any.
    pub time_span: Option<(String, String)>,
    /// The verified chain root (hex).
    pub chain_root: String,
    /// The chain-head anchor (WAL LSN) recorded at export time.
    pub chain_anchor_lsn: u64,
    /// Property keys that were redacted at export.
    pub redacted_keys: Vec<String>,
    /// One-line-per-entity summary (kind, id, label).
    pub entity_summary: String,
    /// The signer's public key (hex), as embedded in the artifact.
    pub public_key: String,
    /// The signature scheme that verified. `ed25519` only for a format-2
    /// artifact.
    pub signature_scheme: SignatureScheme,
    /// The digest of the hash chain: SHA-256, or SHA-384 for a
    /// `sha384-linked-v1` artifact.
    pub hash_digest: DigestAlgorithm,
}

impl AuditVerification {
    /// A compact single-line human summary (entity, versions, span, anchor).
    #[must_use]
    pub fn summary(&self) -> String {
        let span = self
            .time_span
            .as_ref()
            .map(|(a, b)| format!("{a} .. {b}"))
            .unwrap_or_else(|| "n/a".to_string());
        let trust = if self.trusted_key {
            "trusted-key"
        } else {
            "self-asserted-key"
        };
        format!(
            "PASS [{trust}] scheme={} hash={} db={} entities={} versions={} span={} anchor_lsn={} root={}…",
            self.signature_scheme,
            self.hash_digest,
            token(&self.database_id),
            self.entity_count,
            self.version_count,
            span,
            self.chain_anchor_lsn,
            &self.chain_root[..self.chain_root.len().min(12)],
        )
    }
}

impl AuditExport {
    /// Serialize the artifact to pretty JSON bytes (the single-file artifact).
    ///
    /// # Errors
    /// Returns [`AuditError::Serialization`] on an unexpected serializer error.
    pub fn to_json_bytes(&self) -> AuditResult<Vec<u8>> {
        serde_json::to_vec_pretty(self).map_err(|e| AuditError::Serialization(e.to_string()))
    }

    /// Parse an artifact from JSON bytes.
    ///
    /// # Errors
    /// Returns [`AuditError::Serialization`] if the bytes are not a valid
    /// artifact.
    pub fn from_json_bytes(bytes: &[u8]) -> AuditResult<Self> {
        serde_json::from_slice(bytes)
            .map_err(|e| AuditError::Serialization(printable(&e.to_string())))
    }

    /// Total number of versions across all included entities.
    #[must_use]
    pub fn version_count(&self) -> usize {
        self.entities.iter().map(|e| e.versions.len()).sum()
    }

    /// Number of entities included.
    #[must_use]
    pub fn entity_count(&self) -> usize {
        self.entities.len()
    }

    /// The export metadata.
    #[must_use]
    pub fn metadata(&self) -> &ExportMetadata {
        &self.metadata
    }

    /// The public key embedded in the artifact.
    ///
    /// # Errors
    /// Returns [`AuditError::InvalidPublicKey`] if the embedded key is malformed.
    pub fn embedded_public_key(&self) -> AuditResult<AuditPublicKey> {
        AuditPublicKey::from_hex(&self.signature.public_key)
    }

    /// The signature scheme the artifact declares, checked against its format
    /// version: format 2 is `ed25519`, format 3 is `ml-dsa-87` or
    /// `ed25519+ml-dsa-87`.
    ///
    /// # Errors
    /// [`AuditError::UnsupportedFormat`] for any other format version, or
    /// [`AuditError::ContentTampered`] for a scheme the format does not allow.
    pub fn signature_scheme(&self) -> AuditResult<SignatureScheme> {
        let scheme = SignatureScheme::from_id(&self.signature.algorithm);
        let allowed = match self.format_version {
            AUDIT_FORMAT_VERSION => scheme.filter(|s| s.has_ml_dsa()),
            LEGACY_ED25519_FORMAT_VERSION => scheme.filter(|s| *s == SignatureScheme::Ed25519),
            found => {
                return Err(AuditError::UnsupportedFormat {
                    found,
                    expected: AUDIT_FORMAT_VERSION,
                });
            }
        };
        allowed.ok_or_else(|| {
            AuditError::ContentTampered(format!(
                "unexpected signature algorithm {:?} for format {}",
                self.signature.algorithm, self.format_version
            ))
        })
    }

    /// The digest of the artifact's hash chain, checked against its format
    /// version: format 2 is `sha256-linked-v1`, format 3 is
    /// `sha256-linked-v1` or `sha384-linked-v1`. The chain and the metadata
    /// must name the same algorithm; the metadata is folded into the root.
    ///
    /// # Errors
    /// [`AuditError::ContentTampered`] for an unknown or mismatched algorithm.
    pub fn chain_digest(&self) -> AuditResult<DigestAlgorithm> {
        if self.chain.algorithm != self.metadata.hash_algorithm {
            return Err(AuditError::ContentTampered(format!(
                "metadata names hash algorithm {:?} but the chain is {:?}",
                self.metadata.hash_algorithm, self.chain.algorithm
            )));
        }
        let digest = hash_algorithm_digest(&self.chain.algorithm)
            .filter(|_| {
                self.format_version != LEGACY_ED25519_FORMAT_VERSION
                    || self.chain.algorithm == HASH_ALGORITHM
            })
            .ok_or_else(|| {
                AuditError::ContentTampered(format!(
                    "unexpected chain algorithm {:?} for format {}",
                    self.chain.algorithm, self.format_version
                ))
            })?;
        Ok(digest)
    }

    /// [`verify`](Self::verify), and refuse a signature scheme or a chain
    /// digest `profile` does not permit. Under `cnsa2` only an `ml-dsa-87`
    /// artifact with a `sha384-linked-v1` chain passes.
    ///
    /// # Errors
    /// [`AuditError::SchemeNotPermitted`], [`AuditError::DigestNotPermitted`],
    /// or any error of [`verify`](Self::verify).
    pub fn verify_for_profile(
        &self,
        expected: Option<&AuditPublicKey>,
        profile: CryptoProfile,
    ) -> AuditResult<AuditVerification> {
        let scheme = self.signature_scheme()?;
        if !profile.permits_signature(scheme) {
            return Err(AuditError::SchemeNotPermitted { scheme, profile });
        }
        let digest = self.chain_digest()?;
        if !profile.permits_digest(digest) {
            return Err(AuditError::DigestNotPermitted { digest, profile });
        }
        self.verify(expected)
    }

    /// Verify this artifact offline (AC2/AC3/AC4).
    ///
    /// Every part of the signature must verify against the embedded key. If
    /// `expected` is supplied, every part of that trusted key must be in the
    /// embedded key ([`AuditPublicKey::anchors`]), which defeats public-key
    /// substitution and stripping the ML-DSA-87 signature. If `expected` is `None`, the embedded key is used and the
    /// result is marked `trusted_key = false` (trust is self-asserted).
    ///
    /// # Errors
    /// Returns a specific [`AuditError`] variant for each failure mode:
    /// content tamper, chain-root mismatch, completeness mismatch, key
    /// mismatch, or signature failure.
    pub fn verify(&self, expected: Option<&AuditPublicKey>) -> AuditResult<AuditVerification> {
        let scheme = self.signature_scheme()?;

        // Descriptive/algorithm labels are not all folded into the chain root,
        // so pin them to the known constants here — otherwise a byte flipped in
        // one of these fields would escape tamper detection. (An unknown
        // algorithm is also a legitimate reason to refuse an artifact this
        // build cannot interpret.)
        let digest = self.chain_digest()?;
        if self.metadata.signature_algorithm != self.signature.algorithm {
            return Err(AuditError::ContentTampered(format!(
                "metadata names signature algorithm {:?} but the signature is {:?}",
                self.metadata.signature_algorithm, self.signature.algorithm
            )));
        }
        if self.signature.signed != signed_description(scheme) {
            return Err(AuditError::ContentTampered(
                "unexpected signature description".to_string(),
            ));
        }

        // 1. Recompute the per-version leaves and the chain root from content.
        let (leaves, root) = canonical::compute_chain(digest, &self.metadata, &self.entities);

        // 2. The stored per-version leaves must match exactly (precise per-version
        //    tamper detection, and detects added/removed leaves).
        if self.chain.leaves.len() != leaves.len() {
            return Err(AuditError::CompletenessMismatch(format!(
                "artifact declares {} leaves but content yields {}",
                self.chain.leaves.len(),
                leaves.len()
            )));
        }
        for (i, (stored, computed)) in self.chain.leaves.iter().zip(leaves.iter()).enumerate() {
            let stored =
                canonical::hex_to_digest(stored, digest.output_len()).ok_or_else(|| {
                    AuditError::ContentTampered(format!("leaf {i} is not a valid hash"))
                })?;
            if &stored != computed {
                return Err(AuditError::ContentTampered(format!(
                    "version leaf {i} does not match its content"
                )));
            }
        }

        // 3. The recomputed root must match the stored root.
        let stored_root = canonical::hex_to_digest(&self.chain.root, digest.output_len())
            .ok_or_else(|| AuditError::ContentTampered("chain root is not a valid hash".into()))?;
        if stored_root != root {
            return Err(AuditError::ChainRootMismatch);
        }

        // 4. Completeness: declared counts must match actual content.
        let actual_versions = self.version_count();
        if self.metadata.version_count != actual_versions {
            return Err(AuditError::CompletenessMismatch(format!(
                "metadata declares {} versions but {} are present",
                self.metadata.version_count, actual_versions
            )));
        }
        if self.metadata.entity_count != self.entities.len() {
            return Err(AuditError::CompletenessMismatch(format!(
                "metadata declares {} entities but {} are present",
                self.metadata.entity_count,
                self.entities.len()
            )));
        }

        // 5. Resolve the key to verify against and defeat key substitution.
        //    The embedded key must have exactly the scheme's parts, and every
        //    part of a trusted key must match it, so a trusted key with an
        //    ML-DSA-87 part refuses an artifact whose ML-DSA-87 part was
        //    stripped.
        let embedded = self.embedded_public_key()?;
        if embedded.scheme() != scheme {
            return Err(AuditError::ContentTampered(format!(
                "the embedded public key is {} but the signature is {scheme}",
                embedded.scheme()
            )));
        }
        let trusted_key = match expected {
            Some(trusted) => {
                if !trusted.anchors(&embedded) {
                    return Err(AuditError::KeyMismatch);
                }
                true
            }
            None => false,
        };

        // 6. Verify every part of the signature over the (recomputed) root.
        let sig_bytes = crate::core::hex::decode(&self.signature.signature).ok_or_else(|| {
            AuditError::SignatureInvalid("signature is not valid hex".to_string())
        })?;
        embedded.verify_root(scheme, &root, &sig_bytes)?;

        Ok(AuditVerification {
            passed: true,
            trusted_key,
            database_id: self.metadata.database_id.clone(),
            entity_count: self.entities.len(),
            version_count: actual_versions,
            time_span: self.time_span(),
            chain_root: self.chain.root.clone(),
            chain_anchor_lsn: self.metadata.chain_anchor.source_lsn,
            redacted_keys: self.metadata.redacted_keys.clone(),
            entity_summary: self.entity_summary(),
            public_key: embedded.to_hex(),
            signature_scheme: scheme,
            hash_digest: digest,
        })
    }

    /// Compute the `(earliest, latest)` bi-temporal span across all versions.
    fn time_span(&self) -> Option<(String, String)> {
        let mut earliest: Option<i64> = None;
        let mut latest: Option<i64> = None;
        for entity in &self.entities {
            for v in &entity.versions {
                let mut consider = |micros: i64| {
                    earliest = Some(earliest.map_or(micros, |e| e.min(micros)));
                    latest = Some(latest.map_or(micros, |l| l.max(micros)));
                };
                consider(v.valid_from_micros);
                consider(v.transaction_from_micros);
                if let Some(m) = v.valid_to_micros {
                    consider(m);
                }
                if let Some(m) = v.transaction_to_micros {
                    consider(m);
                }
            }
        }
        match (earliest, latest) {
            (Some(a), Some(b)) => Some((format_micros(a), format_micros(b))),
            _ => None,
        }
    }

    fn entity_summary(&self) -> String {
        self.entities
            .iter()
            .map(|e| {
                let label = e.label.as_deref().map(token).unwrap_or_default();
                format!("{} {} ({label})", token(&e.kind), e.id)
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// Render the artifact as a human-readable chronology (AC7).
    ///
    /// This reads only the artifact's own bytes — call [`verify`](Self::verify)
    /// first if you need assurance the bytes are authentic.
    ///
    /// Text from the artifact cannot imitate the report: a string value is
    /// always quoted and escaped, and any other text is quoted unless it is a
    /// plain name.
    #[must_use]
    pub fn render_chronology(&self) -> String {
        let mut out = String::new();
        out.push_str("=== AletheiaDB Signed Audit Export ===\n");
        out.push_str(&format!(
            "Database:    {}\n",
            token(&self.metadata.database_id)
        ));
        out.push_str(&format!(
            "Exported at: {}\n",
            token(&self.metadata.exported_at)
        ));
        out.push_str(&format!(
            "Scope:       {}\n",
            printable(&self.metadata.scope_description)
        ));
        out.push_str(&format!(
            "Chain root:  {}\nChain anchor (WAL LSN): {}\n",
            token(&self.chain.root),
            self.metadata.chain_anchor.source_lsn
        ));
        if !self.metadata.redacted_keys.is_empty() {
            let keys: Vec<_> = self
                .metadata
                .redacted_keys
                .iter()
                .map(|k| token(k))
                .collect();
            out.push_str(&format!("Redacted keys: {}\n", keys.join(", ")));
        }
        if !self.metadata.scope.not_included.is_empty() {
            out.push_str("Not included:\n");
            for ni in &self.metadata.scope.not_included {
                out.push_str(&format!(
                    "  - {} {} ({})\n",
                    token(&ni.kind),
                    ni.id,
                    token(&ni.reason)
                ));
            }
        }
        out.push('\n');

        for entity in &self.entities {
            let label = entity.label.as_deref().map(token).unwrap_or_default();
            out.push_str(&format!(
                "--- {} {} ({label}) — {} version(s) ---\n",
                token(&entity.kind),
                entity.id,
                entity.versions.len()
            ));
            if let (Some(s), Some(t)) = (entity.source, entity.target) {
                out.push_str(&format!("  endpoints: {s} -> {t}\n"));
            }
            for v in &entity.versions {
                let valid_to = v
                    .valid_to_micros
                    .map_or_else(|| "current".to_string(), format_micros);
                let tx_to = v
                    .transaction_to_micros
                    .map_or_else(|| "current".to_string(), format_micros);
                out.push_str(&format!(
                    "  Version {} (id {}){}\n",
                    v.version_number,
                    v.version_id,
                    if v.is_current { " [current]" } else { "" }
                ));
                out.push_str(&format!(
                    "    valid: [{}, {})  recorded: [{}, {})\n",
                    format_micros(v.valid_from_micros),
                    valid_to,
                    format_micros(v.transaction_from_micros),
                    tx_to,
                ));
                if let Some(p) = &v.provenance {
                    let mut parts = Vec::new();
                    if let Some(s) = &p.source {
                        parts.push(format!("source={}", token(s)));
                    }
                    if let Some(c) = p.confidence {
                        parts.push(format!("confidence={c}"));
                    }
                    if let Some(pr) = &p.principal {
                        parts.push(format!("principal={}", token(pr)));
                    }
                    if let Some(n) = &p.note {
                        parts.push(format!("note={}", token(n)));
                    }
                    if !parts.is_empty() {
                        out.push_str(&format!("    Provenance: {}\n", parts.join(", ")));
                    }
                } else {
                    out.push_str("    Provenance: (none recorded)\n");
                }
                for prop in &v.properties {
                    let key = token(&prop.key);
                    if prop.redacted {
                        out.push_str(&format!("    {key} = [REDACTED]\n"));
                    } else if let Some(val) = &prop.value {
                        out.push_str(&format!("    {key} = {}\n", render_value(val)));
                    }
                }
            }
            out.push('\n');
        }
        out
    }
}

/// Verify raw artifact bytes offline (AC3 entry point).
///
/// # Errors
/// Returns an [`AuditError`] if the bytes cannot be parsed or verification
/// fails.
pub fn verify_json_bytes(
    bytes: &[u8],
    expected: Option<&AuditPublicKey>,
) -> AuditResult<AuditVerification> {
    let export = AuditExport::from_json_bytes(bytes)?;
    export.verify(expected)
}

/// [`verify_json_bytes`], and refuse a signature scheme `profile` does not
/// permit ([`AuditExport::verify_for_profile`]).
///
/// # Errors
/// Returns an [`AuditError`] if the bytes cannot be parsed, the scheme is not
/// permitted, or verification fails.
pub fn verify_json_bytes_for_profile(
    bytes: &[u8],
    expected: Option<&AuditPublicKey>,
    profile: CryptoProfile,
) -> AuditResult<AuditVerification> {
    AuditExport::from_json_bytes(bytes)?.verify_for_profile(expected, profile)
}

/// Compact rendering of a value for the human chronology.
fn render_value(v: &ExportedValue) -> String {
    match v {
        ExportedValue::Null => "null".to_string(),
        ExportedValue::Bool { value } => value.to_string(),
        ExportedValue::Int { value } => value.to_string(),
        ExportedValue::Float { value } => value.to_string(),
        ExportedValue::String { value } => quoted(value),
        ExportedValue::Bytes { hex } => format!("0x{}", token(hex)),
        ExportedValue::Array { values } => {
            let inner: Vec<String> = values.iter().map(render_value).collect();
            format!("[{}]", inner.join(", "))
        }
        ExportedValue::Vector { values } => format!("<vector dim={}>", values.len()),
        ExportedValue::SparseVector { dimension, .. } => {
            format!("<sparse_vector dim={dimension}>")
        }
    }
}

use crate::audit::model::rfc3339_micros as format_micros;
