//! Injective, deterministic, domain-separated canonical encoder for a
//! version, plus the folding primitives that build a transaction digest and
//! chain step (Issue #3351).
//!
//! # Digest
//!
//! A chain hashes with SHA-256 or SHA-384 (ADR-0073 Phase 3). The chain picks
//! one when it is created and keeps it: the store records it in its header,
//! and a [`ChainDigest`] carries its own length, so every step of a chain uses
//! the digest of its genesis.
//!
//! # Why a normalized [`VersionHashInput`]
//!
//! Both the seal path and the verify path hash the **same** normalized form so a
//! digest is reproducible from reconstructed history alone. [`From`] conversions
//! turn a live [`NodeVersion`]/[`EdgeVersion`] into a [`VersionHashInput`], and a
//! [`VersionSource`](super::verify::VersionSource) reconstructs one at verify
//! time; the encoder never sees the storage structs directly.
//!
//! # Injectivity
//!
//! The encoder is designed so that two *distinct logical values* can never
//! produce identical bytes:
//! - every value carries a 1-byte **type tag**,
//! - every variable-length field is **length-prefixed** with a big-endian `u64`,
//! - `Option`s emit a `0`/`1` presence byte,
//! - properties are **sorted by key** before encoding so map iteration order does
//!   not change the digest,
//! - `Bytes` (tag 5) and `String` (tag 4) differ by tag, so the same underlying
//!   bytes as a byte string vs. a UTF-8 string hash **differently** (the boundary
//!   the audit encoder's `Bytes` fallback previously violated — see the sibling
//!   fix in `src/audit/canonical.rs`).

use crate::core::hex;
use crate::core::id::STRUCTURAL_VERSION_TAG;
use crate::core::property::PropertyValue;
use crate::core::version::{EdgeVersion, NodeVersion, VersionData};
use crate::crypto_profile::DigestAlgorithm;

/// Domain tag for a per-version leaf hash.
pub const CHAIN_LEAF_DOMAIN: &[u8] = b"aletheiadb.chain.v1.leaf\0";
/// Domain tag for a per-transaction digest.
pub const CHAIN_TX_DOMAIN: &[u8] = b"aletheiadb.chain.v1.tx\0";
/// Domain tag for a chain step (fold of previous digest + tx digest).
pub const CHAIN_NODE_DOMAIN: &[u8] = b"aletheiadb.chain.v1.node\0";
/// Domain tag for the genesis digest.
pub const CHAIN_GENESIS_DOMAIN: &[u8] = b"aletheiadb.chain.v1.genesis\0";

/// Whether a version belongs to a node or an edge. The tag byte is part of the
/// canonical encoding so a node and an edge that happen to share an id and
/// content still hash differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
pub enum EntityKind {
    /// A graph node.
    Node,
    /// A graph edge.
    Edge,
}

impl EntityKind {
    /// The 1-byte discriminator used in the canonical encoding and on disk.
    #[must_use]
    pub const fn tag(self) -> u8 {
        match self {
            EntityKind::Node => 0,
            EntityKind::Edge => 1,
        }
    }

    /// Reconstruct an [`EntityKind`] from its on-disk tag byte.
    #[must_use]
    pub const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(EntityKind::Node),
            1 => Some(EntityKind::Edge),
            _ => None,
        }
    }
}

/// Normalized, hashable form of a version's write-time provenance bundle.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ProvenanceHashInput {
    /// Source system/identifier that produced the write.
    pub source: Option<String>,
    /// Writer confidence in `[0.0, 1.0]`.
    pub confidence: Option<f64>,
    /// Free-text note.
    pub note: Option<String>,
    /// Correlation id grouping writes of one logical operation.
    pub correlation_id: Option<String>,
    /// Authenticated principal that made the write.
    pub principal: Option<String>,
}

impl From<&crate::core::provenance::Provenance> for ProvenanceHashInput {
    fn from(p: &crate::core::provenance::Provenance) -> Self {
        ProvenanceHashInput {
            source: p.source().map(str::to_owned),
            confidence: p.confidence(),
            note: p.note().map(str::to_owned),
            correlation_id: p.correlation_id().map(str::to_owned),
            principal: p.principal().map(str::to_owned),
        }
    }
}

/// A version's link to a structural version (ADR-0061), in terms that replay
/// does not change.
///
/// An update can link to a version that the engine wrote: the carry-forward it
/// made itself, or the head that an earlier backfill re-asserted. The WAL does
/// not log the id of such a version, so replay can give it another one (Issue
/// #4292). The leaf binds the last *write* behind the link instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestatedLink {
    /// Id of the last write before this version.
    pub prev_write_id: u64,
    /// `true` for a link to a carry-forward version, `false` for one to a
    /// re-asserted head. Bound, so that the removal of a carry-forward version
    /// changes the leaf.
    pub carried: bool,
}

/// Normalized, hashable form of a single version.
///
/// This is the ONLY structure the canonical encoder reads, so seal-time and
/// verify-time necessarily hash identical bytes. Timestamps are microseconds
/// since the Unix epoch; a `None` end means an open (still-current) interval.
#[derive(Debug, Clone, PartialEq)]
pub struct VersionHashInput {
    /// Whether this is a node or edge version.
    pub entity_kind: EntityKind,
    /// The owning entity's numeric id.
    pub entity_id: u64,
    /// This version's id.
    pub version_id: u64,
    /// The previous version's id in the chain, if any.
    pub prev_version_id: Option<u64>,
    /// Set when `prev_version_id` is a structural version. The leaf then binds
    /// this and not `prev_version_id`.
    pub restated_prev: Option<RestatedLink>,
    /// The entity's label at this version (node label / edge type), resolved to
    /// a string. Bound into the leaf so a relabel is tamper-evident (Issue
    /// #3351: leaf previously omitted the label).
    pub label: String,
    /// For an edge, the source node id; `None` for a node. Bound so an edge
    /// endpoint rewire is tamper-evident (Issue #3351).
    pub source: Option<u64>,
    /// For an edge, the target node id; `None` for a node. Bound so an edge
    /// endpoint rewire is tamper-evident (Issue #3351).
    pub target: Option<u64>,
    /// Valid-time start (micros); `None` only for a degenerate open start.
    pub valid_from: Option<i64>,
    /// Valid-time end (micros); `None` == open.
    ///
    /// Bound into the leaf. A version's valid end is set when the version is
    /// written and no later write changes it (`chain::supersede` leaves the
    /// prior valid interval open, #3504), so an at-rest edit that ends a live
    /// fact or undoes a retraction, future-dated or not, changes the leaf.
    pub valid_to: Option<i64>,
    /// Transaction-time start (micros).
    pub transaction_from: Option<i64>,
    /// Transaction-time end (micros); `None` == open. Always normalized out of
    /// the leaf (a supersession closes it), retained here only for structural
    /// consistency checks.
    pub transaction_to: Option<i64>,
    /// Whether this version is current in both temporal dimensions. Normalized
    /// out of the leaf (flips on supersession).
    pub is_current: bool,
    /// Whether this version is a delete tombstone (its valid-time interval is
    /// empty — `start == end`). Immutable after creation and bound into the leaf
    /// so an un-delete (re-opening the tombstone interval) is tamper-evident
    /// (Issue #3351 finding 2).
    pub is_tombstone: bool,
    /// Write-time provenance, if any.
    pub provenance: Option<ProvenanceHashInput>,
    /// Materialized properties `(key, value)`. Encoding sorts by key, so the
    /// caller may supply them in any order.
    pub properties: Vec<(String, PropertyValue)>,
}

/// Extract `(key, value)` property pairs from a version's [`VersionData`].
///
/// For an anchor this is the full property snapshot. For a delta only the
/// changed (non-removed) properties are available from the version in isolation;
/// callers that need full-state leaves (the seal path) should reconstruct the
/// state first and build the [`VersionHashInput`] from that. This helper keeps
/// the [`From`] conversions total and lossless for anchors.
fn properties_from_data(data: &VersionData) -> Vec<(String, PropertyValue)> {
    use crate::core::interning::GLOBAL_INTERNER;
    let mut out: Vec<(String, PropertyValue)> = Vec::new();
    match data {
        VersionData::Anchor { properties, .. } => {
            for (key, value) in properties.iter() {
                if let Some(name) = GLOBAL_INTERNER.resolve_with(*key, |s| s.to_string()) {
                    out.push((name, value.clone()));
                }
            }
        }
        VersionData::Delta { delta } => {
            for (key, value) in &delta.changed {
                if let Some(name) = GLOBAL_INTERNER.resolve_with(*key, |s| s.to_string()) {
                    out.push((name, value.clone()));
                }
            }
        }
    }
    out
}

/// Resolve an [`InternedString`](crate::core::interning::InternedString) label to
/// an owned string, defaulting to empty when the intern table cannot resolve it
/// (a resolvable label always round-trips; the empty default keeps the leaf total).
fn resolve_label(label: crate::core::interning::InternedString) -> String {
    use crate::core::interning::GLOBAL_INTERNER;
    GLOBAL_INTERNER
        .resolve_with(label, |s| s.to_string())
        .unwrap_or_default()
}

/// Whether a bi-temporal interval's valid-time dimension is empty
/// (`start == end`), which is exactly how a delete tombstone is encoded (see
/// `apply::create_temporal_interval` / `HistoricalStorage::add_node_version`).
fn is_tombstone_interval(interval: &crate::core::temporal::BiTemporalInterval) -> bool {
    let vt = interval.valid_time();
    vt.start() == vt.end()
}

impl From<&NodeVersion> for VersionHashInput {
    fn from(v: &NodeVersion) -> Self {
        let (vf, vt, tf, tt) = temporal_micros(&v.temporal);
        VersionHashInput {
            entity_kind: EntityKind::Node,
            entity_id: v.node_id.as_u64(),
            version_id: v.id.as_u64(),
            prev_version_id: v.prev_version.map(|p| p.as_u64()),
            restated_prev: None,
            label: resolve_label(v.label),
            source: None,
            target: None,
            valid_from: vf,
            valid_to: vt,
            transaction_from: tf,
            transaction_to: tt,
            is_current: v.temporal.is_current(),
            is_tombstone: is_tombstone_interval(&v.temporal),
            provenance: v.provenance.as_deref().map(ProvenanceHashInput::from),
            properties: properties_from_data(&v.data),
        }
    }
}

impl From<&EdgeVersion> for VersionHashInput {
    fn from(v: &EdgeVersion) -> Self {
        let (vf, vt, tf, tt) = temporal_micros(&v.temporal);
        VersionHashInput {
            entity_kind: EntityKind::Edge,
            entity_id: v.edge_id.as_u64(),
            version_id: v.id.as_u64(),
            prev_version_id: v.prev_version.map(|p| p.as_u64()),
            restated_prev: None,
            label: resolve_label(v.label),
            source: Some(v.source.as_u64()),
            target: Some(v.target.as_u64()),
            valid_from: vf,
            valid_to: vt,
            transaction_from: tf,
            transaction_to: tt,
            is_current: v.temporal.is_current(),
            is_tombstone: is_tombstone_interval(&v.temporal),
            provenance: v.provenance.as_deref().map(ProvenanceHashInput::from),
            properties: properties_from_data(&v.data),
        }
    }
}

/// Decompose a bi-temporal interval into `(valid_from, valid_to, tx_from,
/// tx_to)` micros, mapping the open-interval sentinel (`TIMESTAMP_MAX`) to
/// `None`.
pub(crate) fn temporal_micros(
    interval: &crate::core::temporal::BiTemporalInterval,
) -> (Option<i64>, Option<i64>, Option<i64>, Option<i64>) {
    use crate::core::temporal::TIMESTAMP_MAX;
    let end_micros = |ts: crate::core::temporal::Timestamp| -> Option<i64> {
        if ts == TIMESTAMP_MAX {
            None
        } else {
            Some(ts.wallclock())
        }
    };
    let vt = interval.valid_time();
    let tt = interval.transaction_time();
    (
        Some(vt.start().wallclock()),
        end_micros(vt.end()),
        Some(tt.start().wallclock()),
        end_micros(tt.end()),
    )
}

/// A tiny append-only canonical byte writer (mirrors `audit::canonical::Canon`).
#[derive(Default)]
struct Canon {
    buf: Vec<u8>,
}

impl Canon {
    fn tag(&mut self, t: u8) {
        self.buf.push(t);
    }
    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    fn i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    fn f32bits(&mut self, v: f32) {
        self.buf.extend_from_slice(&v.to_bits().to_be_bytes());
    }
    fn f64bits(&mut self, v: f64) {
        self.buf.extend_from_slice(&v.to_bits().to_be_bytes());
    }
    fn bool(&mut self, v: bool) {
        self.buf.push(u8::from(v));
    }
    fn bytes(&mut self, b: &[u8]) {
        self.u64(b.len() as u64);
        self.buf.extend_from_slice(b);
    }
    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
    fn opt_u64(&mut self, v: Option<u64>) {
        match v {
            None => self.buf.push(0),
            Some(x) => {
                self.buf.push(1);
                self.u64(x);
            }
        }
    }
    fn opt_i64(&mut self, v: Option<i64>) {
        match v {
            None => self.buf.push(0),
            Some(x) => {
                self.buf.push(1);
                self.i64(x);
            }
        }
    }
    fn opt_str(&mut self, v: Option<&str>) {
        match v {
            None => self.buf.push(0),
            Some(s) => {
                self.buf.push(1);
                self.str(s);
            }
        }
    }
    fn opt_f64(&mut self, v: Option<f64>) {
        match v {
            None => self.buf.push(0),
            Some(x) => {
                self.buf.push(1);
                self.f64bits(x);
            }
        }
    }

    /// Encode a property value with a per-variant type tag. Every variable-length
    /// payload is length-prefixed, so the encoding is injective across variants.
    fn value(&mut self, v: &PropertyValue) {
        match v {
            PropertyValue::Null => self.tag(0),
            PropertyValue::Bool(b) => {
                self.tag(1);
                self.bool(*b);
            }
            PropertyValue::Int(i) => {
                self.tag(2);
                self.i64(*i);
            }
            PropertyValue::Float(f) => {
                self.tag(3);
                self.f64bits(*f);
            }
            PropertyValue::String(s) => {
                self.tag(4);
                self.str(s);
            }
            PropertyValue::Bytes(b) => {
                // Distinct tag from String: identical underlying bytes as a byte
                // string vs. a UTF-8 string hash differently.
                self.tag(5);
                self.bytes(b);
            }
            PropertyValue::Array(items) => {
                self.tag(6);
                self.u64(items.len() as u64);
                for item in items.iter() {
                    self.value(item);
                }
            }
            PropertyValue::Vector(vec) => {
                self.tag(7);
                self.u64(vec.len() as u64);
                for f in vec.iter() {
                    self.f32bits(*f);
                }
            }
            PropertyValue::SparseVector(sparse) => {
                self.tag(8);
                self.u64(sparse.dimension() as u64);
                let indices = sparse.indices();
                self.u64(indices.len() as u64);
                for i in indices {
                    self.u32(*i);
                }
                let values = sparse.values();
                self.u64(values.len() as u64);
                for f in values {
                    self.f32bits(*f);
                }
            }
        }
    }

    fn provenance(&mut self, p: &Option<ProvenanceHashInput>) {
        match p {
            None => self.buf.push(0),
            Some(pr) => {
                self.buf.push(1);
                self.opt_str(pr.source.as_deref());
                self.opt_f64(pr.confidence);
                self.opt_str(pr.note.as_deref());
                self.opt_str(pr.correlation_id.as_deref());
                self.opt_str(pr.principal.as_deref());
            }
        }
    }
}

/// Offset of the previous version's id in [`version_canonical`], after the
/// entity kind, two ids and the presence byte.
const PREV_ID_OFFSET: usize = 1 + 8 + 8 + 1;

/// Deterministic canonical bytes for a version (independent of property order).
///
/// `restated` replaces `prev_version_id`, under its own presence byte.
fn version_canonical(input: &VersionHashInput, restated: Option<RestatedLink>) -> Vec<u8> {
    let mut c = Canon::default();
    c.tag(input.entity_kind.tag());
    c.u64(input.entity_id);
    c.u64(input.version_id);
    match restated {
        None => c.opt_u64(input.prev_version_id),
        Some(link) => {
            c.tag(if link.carried { 2 } else { 3 });
            c.u64(link.prev_write_id);
        }
    }
    // Label (length-prefixed str) — binds node label / edge type so a relabel
    // changes the leaf (Issue #3351 finding 1).
    c.str(&input.label);
    // Edge endpoints (presence-gated u64) — bind source/target so an endpoint
    // rewire changes the leaf; a node emits two `0` presence bytes (Issue #3351
    // finding 1).
    c.opt_u64(input.source);
    c.opt_u64(input.target);
    c.opt_i64(input.valid_from);
    c.opt_i64(input.valid_to);
    c.opt_i64(input.transaction_from);
    c.opt_i64(input.transaction_to);
    c.bool(input.is_current);
    // Tombstone discriminator — binds the delete flag so re-opening a tombstone
    // interval (un-delete) changes the leaf (Issue #3351 finding 2).
    c.bool(input.is_tombstone);
    c.provenance(&input.provenance);

    // Sort properties by key so map iteration order is not signed content.
    let mut props: Vec<&(String, PropertyValue)> = input.properties.iter().collect();
    props.sort_by(|a, b| a.0.cmp(&b.0));
    c.u64(props.len() as u64);
    for (key, value) in props {
        c.str(key);
        c.value(value);
    }
    c.buf
}

/// The longest digest a chain uses: SHA-384.
const MAX_CHAIN_DIGEST_LEN: usize = 48;

/// One digest of a provenance chain: SHA-256 (32 bytes) or SHA-384 (48 bytes).
///
/// `Copy`, like the `[u8; 32]` it replaced. Digests of one chain all have the
/// same length, so ordering them compares their bytes.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChainDigest {
    len: u8,
    bytes: [u8; MAX_CHAIN_DIGEST_LEN],
}

impl ChainDigest {
    /// A digest from its bytes: 32 bytes for SHA-256, 48 for SHA-384.
    /// `None` for any other length.
    #[must_use]
    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != 32 && bytes.len() != MAX_CHAIN_DIGEST_LEN {
            return None;
        }
        let mut out = [0u8; MAX_CHAIN_DIGEST_LEN];
        out[..bytes.len()].copy_from_slice(bytes);
        Some(Self {
            len: bytes.len() as u8,
            bytes: out,
        })
    }

    /// The all-zero digest of `digest`'s length (a placeholder before a fold).
    #[must_use]
    pub fn zero(digest: ChainHashAlgorithm) -> Self {
        Self {
            len: digest.output_len() as u8,
            bytes: [0u8; MAX_CHAIN_DIGEST_LEN],
        }
    }

    /// The digest bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }

    /// The algorithm that made this digest, from its length.
    #[must_use]
    pub fn algorithm(&self) -> ChainHashAlgorithm {
        if usize::from(self.len) == MAX_CHAIN_DIGEST_LEN {
            ChainHashAlgorithm::Sha384
        } else {
            ChainHashAlgorithm::Sha256
        }
    }

    /// Hash `parts` with `digest`.
    fn hash(digest: ChainHashAlgorithm, parts: &[&[u8]]) -> Self {
        let out = digest.digest_algorithm().digest(parts);
        let mut bytes = [0u8; MAX_CHAIN_DIGEST_LEN];
        bytes[..out.len()].copy_from_slice(&out);
        Self {
            len: out.len() as u8,
            bytes,
        }
    }
}

impl AsRef<[u8]> for ChainDigest {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl std::fmt::Debug for ChainDigest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ChainDigest({})", to_hex(self))
    }
}

/// The hash a provenance chain uses. Chosen when the chain is created, from
/// the database's crypto profile, and kept for the chain's life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ChainHashAlgorithm {
    /// SHA-256. Every chain before ADR-0073 Phase 3, and new chains under the
    /// `default` profile.
    #[default]
    Sha256,
    /// SHA-384. New chains under the `cnsa2` profile.
    Sha384,
}

impl ChainHashAlgorithm {
    /// The chain hash for a profile's preferred digest. SHA-512, which no
    /// profile prefers today, maps to SHA-384, the other CNSA 2.0 digest.
    #[must_use]
    pub const fn for_digest(digest: DigestAlgorithm) -> Self {
        match digest {
            DigestAlgorithm::Sha256 => Self::Sha256,
            DigestAlgorithm::Sha384 | DigestAlgorithm::Sha512 => Self::Sha384,
        }
    }

    /// The digest algorithm.
    #[must_use]
    pub const fn digest_algorithm(self) -> DigestAlgorithm {
        match self {
            Self::Sha256 => DigestAlgorithm::Sha256,
            Self::Sha384 => DigestAlgorithm::Sha384,
        }
    }

    /// The digest length in bytes.
    #[must_use]
    pub const fn output_len(self) -> usize {
        self.digest_algorithm().output_len()
    }
}

impl std::fmt::Display for ChainHashAlgorithm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.digest_algorithm().id())
    }
}

/// `H(domain || payload)`.
fn hash_domain(digest: ChainHashAlgorithm, domain: &[u8], payload: &[u8]) -> ChainDigest {
    ChainDigest::hash(digest, &[domain, payload])
}

/// The per-version leaf hash: `H(LEAF_DOMAIN || canon(version))`.
#[must_use]
pub fn version_leaf(digest: ChainHashAlgorithm, input: &VersionHashInput) -> ChainDigest {
    let canonical = version_canonical(input, input.restated_prev);
    hash_domain(digest, CHAIN_LEAF_DOMAIN, &canonical)
}

/// How many ids after a write [`leaf_matches`] tries for a structural version
/// that the write made.
const STRUCTURAL_ID_SEARCH: u64 = 1024;

/// Whether `sealed` is the leaf of `input`, in the current form or in the form
/// of 0.6.0 and older.
///
/// The old form binds the id of a structural version. Replay may have changed
/// that id since, so this also tries the ids that the live write can have
/// used: those that follow the write that made the version. A match proves the
/// rest of the version as an exact leaf does, because the id is the only
/// unknown. `coverage` checks the structural version itself.
///
/// The range depends on [`RestatedLink::carried`], so a link to a re-asserted
/// head does not pass for a link to a carry-forward version.
pub(super) fn leaf_matches(
    digest: ChainHashAlgorithm,
    input: &VersionHashInput,
    sealed: &ChainDigest,
) -> bool {
    if version_leaf(digest, input) == *sealed {
        return true;
    }
    let (Some(link), Some(stored)) = (input.restated_prev, input.prev_version_id) else {
        return false;
    };
    let ids = if link.carried {
        // Made at the commit, after the write took its id.
        let first = input.version_id.saturating_add(1);
        first..first.saturating_add(STRUCTURAL_ID_SEARCH)
    } else {
        // Made by the previous write, before this one took its id.
        let first = link.prev_write_id.saturating_add(1);
        first
            ..first
                .saturating_add(STRUCTURAL_ID_SEARCH)
                .min(input.version_id)
    };
    let mut canonical = version_canonical(input, None);
    std::iter::once(stored)
        .chain(ids.map(|id| id | STRUCTURAL_VERSION_TAG))
        .any(|id| {
            canonical[PREV_ID_OFFSET..PREV_ID_OFFSET + 8].copy_from_slice(&id.to_be_bytes());
            hash_domain(digest, CHAIN_LEAF_DOMAIN, &canonical) == *sealed
        })
}

/// The per-transaction digest, order- and count-dependent over its leaves:
/// `H(TX_DOMAIN || commit_ts_micros || commit_ts_logical || len || leaf_0
/// || .. || leaf_n)`.
///
/// # Determinism across live-seal and post-crash rebuild (Issue #3351 finding 4)
///
/// The digest binds the **full HLC commit timestamp** (`commit_ts_micros` *and*
/// the logical counter), NOT the transaction id. The transaction id survives as
/// record metadata only. This is deliberate:
/// - the live seal path knows the real `tx_id`, but a post-crash rebuild folds
///   from replayed history where the original `tx_id` is not recoverable — so
///   binding `tx_id` made a rebuilt chain diverge from a pre-crash anchor;
/// - the commit timestamp plus the (sorted) leaves uniquely identify a
///   committed transaction, and the logical counter keeps two commits that
///   share a wallclock microsecond distinct in *both* the live and rebuild
///   paths.
#[must_use]
pub fn tx_digest(
    digest: ChainHashAlgorithm,
    commit_ts_micros: i64,
    commit_ts_logical: u32,
    leaves: &[ChainDigest],
) -> ChainDigest {
    let ts = commit_ts_micros.to_be_bytes();
    let logical = commit_ts_logical.to_be_bytes();
    let count = (leaves.len() as u64).to_be_bytes();
    let mut parts: Vec<&[u8]> = Vec::with_capacity(4 + leaves.len());
    parts.extend_from_slice(&[CHAIN_TX_DOMAIN, &ts, &logical, &count]);
    parts.extend(leaves.iter().map(ChainDigest::as_bytes));
    ChainDigest::hash(digest, &parts)
}

/// One chain step: `H(NODE_DOMAIN || prev || tx_digest)`, with the hash of
/// `prev`.
#[must_use]
pub fn chain_step(prev: &ChainDigest, tx_digest: &ChainDigest) -> ChainDigest {
    ChainDigest::hash(
        prev.algorithm(),
        &[CHAIN_NODE_DOMAIN, prev.as_bytes(), tx_digest.as_bytes()],
    )
}

/// The genesis digest seeding a chain: `H(GENESIS_DOMAIN || enable_lsn ||
/// enable_ts)`. Its length fixes the chain's hash.
#[must_use]
pub fn genesis_digest(digest: ChainHashAlgorithm, enable_lsn: u64, enable_ts: i64) -> ChainDigest {
    ChainDigest::hash(
        digest,
        &[
            CHAIN_GENESIS_DOMAIN,
            &enable_lsn.to_be_bytes(),
            &enable_ts.to_be_bytes(),
        ],
    )
}

/// Lowercase-hex encode a digest.
#[must_use]
pub fn to_hex(bytes: impl AsRef<[u8]>) -> String {
    hex::encode(bytes.as_ref())
}

/// Decode a lowercase-hex SHA-256 (64 characters) or SHA-384 (96 characters)
/// digest.
#[must_use]
pub fn from_hex(s: &str) -> Option<ChainDigest> {
    ChainDigest::from_slice(&hex::decode(s)?)
}

#[cfg(test)]
mod tests;
