//! Tamper-evident provenance hash chain (Issue #3351).
//!
//! An opt-in, self-contained sidecar that binds every committed transaction into
//! a domain-separated hash chain (SHA-256, or SHA-384 under the `cnsa2` crypto
//! profile) over the database's recorded history, so
//! that any post-hoc alteration of stored versions — editing a byte of a version,
//! deleting/reordering/inserting a transaction, truncating the tail — is
//! detectable, and (against an exported anchor) rollback and fork are provable.
//!
//! # Layers (this module is the pure core; no database wiring)
//!
//! - [`config`] — [`ChainConfig`] / [`ChainFsyncMode`], opt-in and disabled by
//!   default.
//! - [`canonical`] — the injective, deterministic canonical encoder over a
//!   normalized [`VersionHashInput`], plus the folding primitives
//!   ([`version_leaf`], [`tx_digest`], [`chain_step`], [`genesis_digest`]).
//! - [`record`] — [`ChainTxRecord`] and [`ChainHead`] with binary + serde codecs.
//! - [`store`] — the append-only [`ChainStore`] (header + length-framed records +
//!   head checkpoint), tolerant of a torn trailing record.
//! - [`verify`] — DB-independent verification: [`verify_full`],
//!   [`verify_entity`], and [`verify_against_anchor`] over a [`VersionSource`].
//!
//! The chain unit is a committed transaction. Versions of one transaction share
//! one commit timestamp, which is the grouping and ordering key. Each version is
//! reduced to a leaf hash; the leaves fold into a per-transaction digest; each
//! transaction digest chains onto the previous, seeded by an explicit genesis
//! record (enable LSN + timestamp).

pub mod canonical;
pub mod config;
pub mod engine;
pub mod error;
pub mod record;
pub mod store;
pub mod verify;

pub use canonical::{
    CHAIN_GENESIS_DOMAIN, CHAIN_LEAF_DOMAIN, CHAIN_NODE_DOMAIN, CHAIN_TX_DOMAIN, ChainDigest,
    ChainHashAlgorithm, EntityKind, ProvenanceHashInput, RestatedLink, VersionHashInput,
    chain_step, from_hex, genesis_digest, to_hex, tx_digest, version_leaf,
};
pub use config::{ChainConfig, ChainFsyncMode};
pub use engine::{LastVerified, PendingTx, ProvenanceChain};
pub use error::{ChainError, ChainResult};
pub use record::{ChainHead, ChainTxRecord};
pub use store::ChainStore;
pub use verify::{
    ChainVerification, DerivedStateFault, EntityIndex, StoredIntervalEnds, VersionSource,
    verify_against_anchor, verify_entity, verify_full,
};

#[cfg(test)]
mod integration_tests;
