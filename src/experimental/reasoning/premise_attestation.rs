//! Premise attestation: is the evidence behind this conclusion untampered?
//!
//! Two subsystems each answer half of "can I trust where this came from?":
//!
//! - derivation lineage ([`AletheiaDB::upstream_lineage`], Issue #3371) names
//!   every fact version a conclusion was derived from, transitively;
//! - the provenance hash chain ([`AletheiaDB::verify_entity_chain`],
//!   Issue #3351) proves that the stored history of one entity still matches
//!   what was sealed when it was committed.
//!
//! Neither says whether *the evidence for one conclusion* is intact.
//! [`AletheiaDB::attest_premises`] joins them: it walks the conclusion's
//! upstream closure and, for the conclusion and every premise version, asks
//! the chain two questions: is this exact version sealed, and does the
//! entity's sealed history still recompute? It returns one verdict plus the
//! chain head the answer is relative to, so the caller can anchor it
//! externally and later prove the chain still extends it
//! ([`AletheiaDB::verify_chain_against`]).
//!
//! An LLM that cites a conclusion can cite the attestation with it: "this rests
//! on 7 facts, all sealed at or before chain head 1042, none altered since".
//!
//! # Rule
//!
//! 1. The attested facts are the root version (depth 0) followed by its
//!    upstream lineage closure under `query.options` (breadth-first).
//! 2. Each fact's [`SealStatus`]: [`Sealed`](SealStatus::Sealed) when the
//!    chain holds a leaf for that exact version;
//!    [`PredatesChain`](SealStatus::PredatesChain) when it was committed before
//!    the chain's genesis; otherwise [`Pending`](SealStatus::Pending) (the
//!    background sealer has not reached it yet).
//! 3. Each distinct entity is verified once with the chain's entity-scoped
//!    check, which recomputes every sealed version of that entity.
//! 4. The verdict ([`verdict_of`]): [`Tampered`](AttestationVerdict::Tampered)
//!    if any entity's check fails; else
//!    [`Intact`](AttestationVerdict::Intact) if every fact is sealed and
//!    verified and the closure was not truncated; else
//!    [`Incomplete`](AttestationVerdict::Incomplete).
//! 5. The chain head is read last, so every reported sealed `seq` is at most
//!    `chain_head.seq`.
//!
//! # Cost and safety
//!
//! Read-only: no write, no stored state, no new lock. One upstream closure,
//! one `historical` read guard to read commit times (released before any chain
//! call), and one entity-scoped chain check per distinct entity, each
//! O(versions of that entity). Gated behind `semantic-reasoning`. Requires the
//! provenance hash chain to be enabled (`ChainConfig::enabled`).
//!
//! Plan: `docs/plans/2026-12-12-premise-attestation.md`.
//!
//! # Example
//!
//! ```rust
//! # #[cfg(feature = "semantic-reasoning")]
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use aletheiadb::AletheiaDB;
//! use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
//! use aletheiadb::core::property::PropertyMap;
//! use aletheiadb::experimental::reasoning::premise_attestation::PremiseAttestationQuery;
//! use aletheiadb::provenance_chain::ChainConfig;
//! use aletheiadb::storage::index_persistence::PersistenceConfig;
//!
//! let dir = tempfile::tempdir()?;
//! let config = AletheiaDBConfig::builder()
//!     .wal(WalConfigBuilder::new().wal_dir(dir.path().join("wal")).build())
//!     .persistence(PersistenceConfig {
//!         enabled: true,
//!         data_dir: dir.path().join("indexes"),
//!         ..Default::default()
//!     })
//!     .chain(ChainConfig::enabled())
//!     .build();
//! let db = AletheiaDB::with_unified_config(config)?;
//! let report = db.create_node("Report", PropertyMap::new())?;
//! let root = db.node_lineage_ref(report).ok_or("no live version")?;
//! let attestation = db.attest_premises(&PremiseAttestationQuery::new(root))?;
//! println!(
//!     "{:?} over {} premises, relative to chain head {}",
//!     attestation.verdict,
//!     attestation.premises.len(),
//!     attestation.chain_head.seq
//! );
//! # Ok(())
//! # }
//! # #[cfg(not(feature = "semantic-reasoning"))]
//! # fn main() {}
//! ```

use std::collections::HashMap;

use crate::AletheiaDB;
use crate::core::error::{Error, Result, StorageError};
use crate::core::id::EntityId;
use crate::core::lineage::{LineageQueryOptions, LineageRef};
use crate::core::temporal::Timestamp;
use crate::db::lineage::FactStatus;
use crate::provenance_chain::{ChainHead, EntityKind};

/// What to attest: a conclusion's version and how far upstream to look.
#[derive(Debug, Clone, Copy)]
pub struct PremiseAttestationQuery {
    /// The conclusion version whose evidence is attested.
    pub root: LineageRef,
    /// Bounds of the upstream closure (depth, entry limit, optional `AS OF`).
    pub options: LineageQueryOptions,
}

impl PremiseAttestationQuery {
    /// Attest `root` with the default lineage bounds and no `AS OF`.
    #[must_use]
    pub fn new(root: LineageRef) -> Self {
        Self {
            root,
            options: LineageQueryOptions::new(),
        }
    }

    /// Follow at most `max_depth` lineage hops upstream.
    #[must_use]
    pub fn with_max_depth(mut self, max_depth: usize) -> Self {
        self.options = self.options.with_max_depth(max_depth);
        self
    }

    /// Attest at most `limit` premises.
    #[must_use]
    pub fn with_limit(mut self, limit: usize) -> Self {
        self.options = self.options.with_limit(limit);
        self
    }

    /// Follow only lineage recorded at or before transaction time `as_of`.
    #[must_use]
    pub fn with_as_of(mut self, as_of: Timestamp) -> Self {
        self.options = self.options.with_as_of(as_of);
        self
    }
}

/// Whether one fact version is bound into the provenance hash chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SealStatus {
    /// The version's leaf is in the sealed transaction `seq`.
    Sealed {
        /// Sequence number of the sealing transaction.
        seq: u64,
    },
    /// Committed after the chain's genesis but not sealed yet. Retrying after
    /// the background sealer catches up should make it `Sealed`.
    Pending,
    /// Committed before the chain was enabled: the chain cannot vouch for it.
    PredatesChain,
}

impl SealStatus {
    /// Lowercase string form for JSON/display surfaces.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            SealStatus::Sealed { .. } => "sealed",
            SealStatus::Pending => "pending",
            SealStatus::PredatesChain => "predates_chain",
        }
    }
}

/// The outcome of the chain's entity-scoped check for one fact's entity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntegrityCheck {
    /// Every sealed version of the entity recomputes to its sealed leaf.
    Verified {
        /// Sealed transactions that reference the entity.
        transactions_checked: u64,
    },
    /// The entity has no sealed version, so there was nothing to recompute.
    NotInChain,
    /// A sealed version no longer matches what was sealed.
    Broken {
        /// The earliest sequence number found broken, when localized.
        earliest_broken_seq: Option<u64>,
        /// Why the check failed.
        reason: String,
    },
}

/// One attested fact version: the conclusion (depth 0) or a premise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttestedFact {
    /// The fact version.
    pub reference: LineageRef,
    /// Minimum lineage hops from the conclusion; `0` for the conclusion.
    pub depth: usize,
    /// Current-state status of the referenced version.
    pub status: FactStatus,
    /// Whether this exact version is sealed.
    pub seal: SealStatus,
    /// The entity-scoped chain check for this fact's entity.
    pub integrity: IntegrityCheck,
}

impl AttestedFact {
    /// Sealed and its entity verified: the chain vouches for this version.
    #[must_use]
    pub fn is_vouched(&self) -> bool {
        matches!(self.seal, SealStatus::Sealed { .. })
            && matches!(self.integrity, IntegrityCheck::Verified { .. })
    }
}

/// The overall answer of an attestation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttestationVerdict {
    /// Every attested fact is sealed and verified, and the closure is whole.
    Intact,
    /// Nothing was found altered, but the chain cannot vouch for everything:
    /// a fact is pending or predates the chain, or the closure was truncated.
    Incomplete,
    /// At least one fact's entity no longer matches what was sealed.
    Tampered,
}

impl AttestationVerdict {
    /// Lowercase string form for JSON/display surfaces.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            AttestationVerdict::Intact => "intact",
            AttestationVerdict::Incomplete => "incomplete",
            AttestationVerdict::Tampered => "tampered",
        }
    }
}

/// The answer to [`AletheiaDB::attest_premises`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PremiseAttestation {
    /// The conclusion itself, attested at depth 0.
    pub conclusion: AttestedFact,
    /// Every premise version in the upstream closure, breadth-first.
    pub premises: Vec<AttestedFact>,
    /// The overall verdict (see [`verdict_of`]).
    pub verdict: AttestationVerdict,
    /// The upstream closure hit its depth or entry bound: more premises exist
    /// than were attested.
    pub lineage_truncated: bool,
    /// The chain head this attestation is relative to, read after every
    /// check. Export it as an anchor to prove later that the chain still
    /// extends it.
    pub chain_head: ChainHead,
}

impl PremiseAttestation {
    /// The conclusion followed by every premise.
    pub fn facts(&self) -> impl Iterator<Item = &AttestedFact> {
        std::iter::once(&self.conclusion).chain(&self.premises)
    }

    /// Facts whose entity failed the chain check.
    pub fn tampered(&self) -> impl Iterator<Item = &AttestedFact> {
        self.facts()
            .filter(|fact| matches!(fact.integrity, IntegrityCheck::Broken { .. }))
    }

    /// Facts the chain cannot vouch for, without evidence of tampering.
    pub fn unvouched(&self) -> impl Iterator<Item = &AttestedFact> {
        self.facts().filter(|fact| {
            !fact.is_vouched() && !matches!(fact.integrity, IntegrityCheck::Broken { .. })
        })
    }
}

/// The verdict over a set of attested facts: `Tampered` if any check broke,
/// else `Intact` if every fact is vouched for and the closure is whole, else
/// `Incomplete`.
#[must_use]
pub fn verdict_of<'a>(
    facts: impl IntoIterator<Item = &'a AttestedFact>,
    lineage_truncated: bool,
) -> AttestationVerdict {
    let mut all_vouched = !lineage_truncated;
    for fact in facts {
        if matches!(fact.integrity, IntegrityCheck::Broken { .. }) {
            return AttestationVerdict::Tampered;
        }
        all_vouched &= fact.is_vouched();
    }
    if all_vouched {
        AttestationVerdict::Intact
    } else {
        AttestationVerdict::Incomplete
    }
}

/// The seal status of a version, given whether the chain holds its leaf, its
/// commit wallclock, and the chain's genesis wallclock (both microseconds).
#[must_use]
pub fn seal_status(
    sealed_seq: Option<u64>,
    commit_wallclock: i64,
    genesis_wallclock: i64,
) -> SealStatus {
    match sealed_seq {
        Some(seq) => SealStatus::Sealed { seq },
        None if commit_wallclock < genesis_wallclock => SealStatus::PredatesChain,
        None => SealStatus::Pending,
    }
}

/// The chain's key for an entity.
fn chain_key(entity: EntityId) -> (EntityKind, u64) {
    match entity {
        EntityId::Node(id) => (EntityKind::Node, id.as_u64()),
        EntityId::Edge(id) => (EntityKind::Edge, id.as_u64()),
    }
}

impl AletheiaDB {
    /// Attest whether the evidence behind `query.root` is intact: for the
    /// conclusion and every upstream premise version, whether the provenance
    /// hash chain sealed it and whether its entity's sealed history still
    /// recomputes. Nothing is written.
    ///
    /// See the [module docs](self) for the rule.
    ///
    /// # Errors
    ///
    /// - [`Error::FailedPrecondition`] when the provenance hash chain is not
    ///   enabled.
    /// - `StorageError::VersionNotFound` (`NOT_FOUND`) when the root version
    ///   does not exist or belongs to another entity.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn attest_premises(&self, query: &PremiseAttestationQuery) -> Result<PremiseAttestation> {
        let genesis = self.chain_genesis()?;
        let root = query.root;
        let root_status = self.root_status(root);
        let view = self.upstream_lineage(root, query.options);

        let mut refs: Vec<(LineageRef, usize, FactStatus)> = Vec::with_capacity(view.count() + 1);
        refs.push((root, 0, root_status));
        refs.extend(
            view.entries
                .iter()
                .map(|entry| (entry.reference, entry.depth, entry.status)),
        );

        // One historical guard for every commit time, released before any
        // chain call: the chain's entity check takes `historical` itself.
        let commit_times = self.commit_wallclocks(refs.iter().map(|(r, _, _)| *r))?;

        let mut checks: HashMap<(EntityKind, u64), IntegrityCheck> = HashMap::new();
        let mut facts = Vec::with_capacity(refs.len());
        for ((reference, depth, status), commit_wallclock) in refs.into_iter().zip(commit_times) {
            let (kind, id) = chain_key(reference.entity);
            let sealed_seq = self.chain_sealed_seq(kind, id, reference.version.as_u64())?;
            let seal = seal_status(sealed_seq, commit_wallclock, genesis.commit_ts);
            let integrity = match checks.get(&(kind, id)) {
                Some(check) => check.clone(),
                None => {
                    let check = self.integrity_check(kind, id)?;
                    checks.insert((kind, id), check.clone());
                    check
                }
            };
            facts.push(AttestedFact {
                reference,
                depth,
                status,
                seal,
                integrity,
            });
        }

        let verdict = verdict_of(&facts, view.has_more);
        let mut facts = facts.into_iter();
        let conclusion = facts
            .next()
            .ok_or(Error::Storage(StorageError::VersionNotFound(root.version)))?;
        let chain_head = self.export_chain_head()?;
        Ok(PremiseAttestation {
            conclusion,
            premises: facts.collect(),
            verdict,
            lineage_truncated: view.has_more,
            chain_head,
        })
    }

    /// Current-state status of `root`: its entity's live version, a newer
    /// one, or none.
    fn root_status(&self, root: LineageRef) -> FactStatus {
        let head = match root.entity {
            EntityId::Node(id) => self.node_lineage_ref(id),
            EntityId::Edge(id) => self.edge_lineage_ref(id),
        };
        match head {
            Some(head) if head.version == root.version => FactStatus::Current,
            Some(_) => FactStatus::Superseded,
            None => FactStatus::Absent,
        }
    }

    /// Commit wallclock (microseconds) of each referenced version, in order.
    /// A version that does not exist, or belongs to another entity, is
    /// `VersionNotFound`.
    fn commit_wallclocks(&self, refs: impl Iterator<Item = LineageRef>) -> Result<Vec<i64>> {
        let historical = self.historical.read();
        refs.map(|reference| {
            let commit = match reference.entity {
                EntityId::Node(id) => historical
                    .get_node_version_tiered(reference.version)?
                    .filter(|v| v.node_id == id)
                    .map(|v| v.commit_timestamp),
                EntityId::Edge(id) => historical
                    .get_edge_version_tiered(reference.version)?
                    .filter(|v| v.edge_id == id)
                    .map(|v| v.commit_timestamp),
            };
            commit
                .map(|ts| ts.wallclock())
                .ok_or(Error::Storage(StorageError::VersionNotFound(
                    reference.version,
                )))
        })
        .collect()
    }

    /// The chain's entity-scoped check for `(kind, id)`.
    fn integrity_check(&self, kind: EntityKind, id: u64) -> Result<IntegrityCheck> {
        let verification = self.verify_entity_chain(kind, id)?;
        Ok(if !verification.passed {
            IntegrityCheck::Broken {
                earliest_broken_seq: verification.earliest_broken_seq,
                reason: verification
                    .reason
                    .unwrap_or_else(|| "entity chain check failed".to_string()),
            }
        } else if verification.transactions_checked == 0 {
            IntegrityCheck::NotInChain
        } else {
            IntegrityCheck::Verified {
                transactions_checked: verification.transactions_checked,
            }
        })
    }
}

#[cfg(test)]
mod tests;
