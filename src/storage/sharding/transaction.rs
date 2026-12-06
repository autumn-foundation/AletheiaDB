//! Distributed transaction support using Two-Phase Commit (2PC).
//!
//! This module implements distributed transactions for writes that span multiple
//! shards, ensuring ACID properties across shard boundaries.

// Allow deprecation warnings for the legacy TwoPhaseCommitLog
#![allow(deprecated)]

use super::types::ShardId;
use crate::core::hlc::HybridTimestamp;
use crate::core::id::TxId;
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Default number of retries for distributed transaction operations.
const DEFAULT_RETRIES: u32 = 3;

/// Phase of the distributed transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionPhase {
    /// Initial phase - collecting operations.
    Pending,
    /// Phase 1 - preparing participants.
    Preparing,
    /// All participants prepared successfully.
    Prepared,
    /// Phase 2 - committing to participants.
    Committing,
    /// Transaction committed successfully.
    Committed,
    /// Transaction aborted.
    Aborted,
    /// Transaction failed and requires recovery.
    Failed,
}

impl fmt::Display for TransactionPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransactionPhase::Pending => write!(f, "Pending"),
            TransactionPhase::Preparing => write!(f, "Preparing"),
            TransactionPhase::Prepared => write!(f, "Prepared"),
            TransactionPhase::Committing => write!(f, "Committing"),
            TransactionPhase::Committed => write!(f, "Committed"),
            TransactionPhase::Aborted => write!(f, "Aborted"),
            TransactionPhase::Failed => write!(f, "Failed"),
        }
    }
}

/// State of a participant (shard) in a distributed transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParticipantState {
    /// Participant has not yet responded to prepare.
    Unknown,
    /// Participant is ready to commit.
    Prepared,
    /// Participant has committed.
    Committed,
    /// Participant has aborted.
    Aborted,
    /// Participant is unreachable.
    Unreachable,
}

impl fmt::Display for ParticipantState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParticipantState::Unknown => write!(f, "Unknown"),
            ParticipantState::Prepared => write!(f, "Prepared"),
            ParticipantState::Committed => write!(f, "Committed"),
            ParticipantState::Aborted => write!(f, "Aborted"),
            ParticipantState::Unreachable => write!(f, "Unreachable"),
        }
    }
}

/// Error types for distributed transactions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DistributedTxError {
    /// One or more participants failed to prepare.
    PrepareFailed {
        /// Participants that failed.
        failed_participants: Vec<ShardId>,
    },
    /// Commit failed on one or more participants.
    CommitFailed {
        /// Transaction ID.
        tx_id: TxId,
        /// Participants that failed to commit.
        failed_participants: Vec<ShardId>,
    },
    /// Transaction timed out.
    Timeout {
        /// The phase that timed out.
        phase: TransactionPhase,
        /// Duration before timeout.
        duration: Duration,
    },
    /// Participant is unavailable.
    ParticipantUnavailable {
        /// The unavailable shard.
        shard_id: ShardId,
    },
    /// Transaction was aborted.
    Aborted {
        /// Reason for abortion.
        reason: String,
    },
    /// Deadlock detected.
    Deadlock {
        /// Transactions involved in the deadlock.
        involved_transactions: Vec<TxId>,
    },
    /// Invalid state transition.
    InvalidStateTransition {
        /// Current phase.
        from: TransactionPhase,
        /// Attempted transition.
        to: TransactionPhase,
    },
}

impl fmt::Display for DistributedTxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DistributedTxError::PrepareFailed {
                failed_participants,
            } => {
                write!(
                    f,
                    "Prepare failed for participants: {:?}",
                    failed_participants
                )
            }
            DistributedTxError::CommitFailed {
                tx_id,
                failed_participants,
            } => {
                write!(
                    f,
                    "Commit failed for transaction {} on participants: {:?}",
                    tx_id, failed_participants
                )
            }
            DistributedTxError::Timeout { phase, duration } => {
                write!(
                    f,
                    "Transaction timeout in {} phase after {:?}",
                    phase, duration
                )
            }
            DistributedTxError::ParticipantUnavailable { shard_id } => {
                write!(f, "Participant {} is unavailable", shard_id)
            }
            DistributedTxError::Aborted { reason } => {
                write!(f, "Transaction aborted: {}", reason)
            }
            DistributedTxError::Deadlock {
                involved_transactions,
            } => {
                write!(
                    f,
                    "Deadlock detected involving transactions: {:?}",
                    involved_transactions
                )
            }
            DistributedTxError::InvalidStateTransition { from, to } => {
                write!(f, "Invalid state transition from {} to {}", from, to)
            }
        }
    }
}

impl std::error::Error for DistributedTxError {}

/// A distributed transaction spanning multiple shards.
#[derive(Debug)]
pub struct DistributedTransaction {
    /// Unique transaction ID.
    pub tx_id: TxId,
    /// Current phase of the transaction.
    pub phase: TransactionPhase,
    /// Participating shards and their states.
    pub participants: HashMap<ShardId, ParticipantState>,
    /// When the transaction started.
    pub start_time: Instant,
    /// Timeout for the entire transaction.
    pub timeout: Duration,
    /// Number of retry attempts remaining.
    pub retries_remaining: u32,
    /// Whether the commit decision has been logged.
    pub commit_decision_logged: bool,
    /// Commit timestamp assigned to this distributed transaction.
    pub commit_timestamp: Option<HybridTimestamp>,
}

impl DistributedTransaction {
    /// Create a new distributed transaction.
    pub fn new(tx_id: TxId, participants: Vec<ShardId>, timeout: Duration) -> Self {
        let mut participant_map = HashMap::new();
        for shard in participants {
            participant_map.insert(shard, ParticipantState::Unknown);
        }

        Self {
            tx_id,
            phase: TransactionPhase::Pending,
            participants: participant_map,
            start_time: Instant::now(),
            timeout,
            retries_remaining: DEFAULT_RETRIES,
            commit_decision_logged: false,
            commit_timestamp: None,
        }
    }

    /// Check if the transaction has timed out.
    pub fn is_timed_out(&self) -> bool {
        self.start_time.elapsed() > self.timeout
    }

    /// Get the elapsed time since transaction start.
    pub fn elapsed(&self) -> Duration {
        self.start_time.elapsed()
    }

    /// Transition to the preparing phase.
    pub fn begin_prepare(&mut self) -> Result<(), DistributedTxError> {
        if self.phase != TransactionPhase::Pending {
            return Err(DistributedTxError::InvalidStateTransition {
                from: self.phase,
                to: TransactionPhase::Preparing,
            });
        }
        self.phase = TransactionPhase::Preparing;
        Ok(())
    }

    /// Record a successful prepare from a participant.
    pub fn record_prepare_success(&mut self, shard_id: ShardId) {
        if let Some(state) = self.participants.get_mut(&shard_id) {
            *state = ParticipantState::Prepared;
        }
    }

    /// Record a failed prepare from a participant.
    pub fn record_prepare_failure(&mut self, shard_id: ShardId) {
        if let Some(state) = self.participants.get_mut(&shard_id) {
            *state = ParticipantState::Aborted;
        }
    }

    /// Record that a participant is unreachable.
    pub fn record_unreachable(&mut self, shard_id: ShardId) {
        if let Some(state) = self.participants.get_mut(&shard_id) {
            *state = ParticipantState::Unreachable;
        }
    }

    /// Check if all participants have prepared successfully.
    pub fn all_prepared(&self) -> bool {
        self.participants
            .values()
            .all(|s| *s == ParticipantState::Prepared)
    }

    /// Check if any participant has aborted.
    pub fn any_aborted(&self) -> bool {
        self.participants
            .values()
            .any(|s| *s == ParticipantState::Aborted)
    }

    /// Check if any participant is unreachable.
    pub fn any_unreachable(&self) -> bool {
        self.participants
            .values()
            .any(|s| *s == ParticipantState::Unreachable)
    }

    /// Transition to the prepared state (ready for commit).
    pub fn mark_prepared(&mut self) -> Result<(), DistributedTxError> {
        if self.phase != TransactionPhase::Preparing {
            return Err(DistributedTxError::InvalidStateTransition {
                from: self.phase,
                to: TransactionPhase::Prepared,
            });
        }

        if !self.all_prepared() {
            let failed: Vec<ShardId> = self
                .participants
                .iter()
                .filter(|(_, s)| **s != ParticipantState::Prepared)
                .map(|(id, _)| *id)
                .collect();
            return Err(DistributedTxError::PrepareFailed {
                failed_participants: failed,
            });
        }

        self.phase = TransactionPhase::Prepared;
        Ok(())
    }

    /// Transition to the committing phase.
    ///
    /// CRITICAL: The commit decision MUST be logged before calling this method.
    pub fn begin_commit(&mut self) -> Result<(), DistributedTxError> {
        if self.phase != TransactionPhase::Prepared {
            return Err(DistributedTxError::InvalidStateTransition {
                from: self.phase,
                to: TransactionPhase::Committing,
            });
        }
        self.phase = TransactionPhase::Committing;
        Ok(())
    }

    /// Record a successful commit from a participant.
    pub fn record_commit_success(&mut self, shard_id: ShardId) {
        if let Some(state) = self.participants.get_mut(&shard_id) {
            *state = ParticipantState::Committed;
        }
    }

    /// Check if all participants have committed.
    pub fn all_committed(&self) -> bool {
        self.participants
            .values()
            .all(|s| *s == ParticipantState::Committed)
    }

    /// Get participants that haven't committed yet.
    pub fn uncommitted_participants(&self) -> Vec<ShardId> {
        self.participants
            .iter()
            .filter(|(_, s)| **s != ParticipantState::Committed)
            .map(|(id, _)| *id)
            .collect()
    }

    /// Mark the transaction as committed.
    pub fn mark_committed(&mut self) -> Result<(), DistributedTxError> {
        if self.phase != TransactionPhase::Committing {
            return Err(DistributedTxError::InvalidStateTransition {
                from: self.phase,
                to: TransactionPhase::Committed,
            });
        }

        if !self.all_committed() {
            let failed = self.uncommitted_participants();
            return Err(DistributedTxError::CommitFailed {
                tx_id: self.tx_id,
                failed_participants: failed,
            });
        }

        self.phase = TransactionPhase::Committed;
        Ok(())
    }

    /// Abort the transaction.
    pub fn abort(&mut self, reason: &str) {
        self.phase = TransactionPhase::Aborted;
        for state in self.participants.values_mut() {
            if *state != ParticipantState::Committed {
                *state = ParticipantState::Aborted;
            }
        }
        // Log the abort reason
        let _ = reason; // Will be logged by the coordinator
    }

    /// Mark the transaction as failed (requires recovery).
    pub fn mark_failed(&mut self) {
        self.phase = TransactionPhase::Failed;
    }

    /// Check if the transaction can be retried.
    pub fn can_retry(&self) -> bool {
        self.retries_remaining > 0
            && !self.is_timed_out()
            && self.phase != TransactionPhase::Committed
            && self.phase != TransactionPhase::Aborted
    }

    /// Decrement the retry counter.
    pub fn decrement_retries(&mut self) {
        if self.retries_remaining > 0 {
            self.retries_remaining -= 1;
        }
    }

    /// Get the participant shards.
    pub fn participant_shards(&self) -> Vec<ShardId> {
        self.participants.keys().copied().collect()
    }
}

/// Log for recording commit decisions for crash recovery.
///
/// The commit log ensures that after a coordinator crash, we can
/// determine which transactions should be committed vs. aborted.
#[derive(Debug)]
#[deprecated(note = "Use PersistentCommitLog instead")]
pub struct TwoPhaseCommitLog {
    /// Pending commit decisions.
    pending_decisions: HashMap<TxId, CommitDecision>,
    /// ID generator for log sequence numbers.
    lsn_generator: AtomicU64,
}

/// A commit decision recorded in the log.
#[derive(Debug, Clone)]
pub struct CommitDecision {
    /// Transaction ID.
    pub tx_id: TxId,
    /// Log sequence number.
    pub lsn: u64,
    /// Participating shards.
    pub participants: Vec<ShardId>,
    /// Decision: true = commit, false = abort.
    pub decision: bool,
    /// When the decision was made.
    pub timestamp: Instant,
    /// HLC timestamp used for distributed ordering.
    pub commit_timestamp: Option<HybridTimestamp>,
}

impl TwoPhaseCommitLog {
    /// Create a new commit log.
    pub fn new() -> Self {
        Self {
            pending_decisions: HashMap::new(),
            lsn_generator: AtomicU64::new(0),
        }
    }

    /// Log a commit decision.
    ///
    /// This MUST be called before sending commit messages to participants.
    pub fn log_commit(
        &mut self,
        tx_id: TxId,
        participants: Vec<ShardId>,
        commit_timestamp: Option<HybridTimestamp>,
    ) -> u64 {
        let lsn = self.lsn_generator.fetch_add(1, Ordering::SeqCst);
        let decision = CommitDecision {
            tx_id,
            lsn,
            participants,
            decision: true,
            timestamp: Instant::now(),
            commit_timestamp,
        };
        self.pending_decisions.insert(tx_id, decision);
        lsn
    }

    /// Log an abort decision.
    pub fn log_abort(&mut self, tx_id: TxId, participants: Vec<ShardId>) -> u64 {
        let lsn = self.lsn_generator.fetch_add(1, Ordering::SeqCst);
        let decision = CommitDecision {
            tx_id,
            lsn,
            participants,
            decision: false,
            timestamp: Instant::now(),
            commit_timestamp: None,
        };
        self.pending_decisions.insert(tx_id, decision);
        lsn
    }

    /// Clear a decision after all participants have acknowledged.
    pub fn clear_decision(&mut self, tx_id: TxId) -> Option<CommitDecision> {
        self.pending_decisions.remove(&tx_id)
    }

    /// Get a pending decision.
    pub fn get_decision(&self, tx_id: TxId) -> Option<&CommitDecision> {
        self.pending_decisions.get(&tx_id)
    }

    /// Get all pending decisions (for recovery).
    pub fn pending_decisions(&self) -> Vec<&CommitDecision> {
        self.pending_decisions.values().collect()
    }

    /// Get commit decisions that should be replayed during recovery.
    pub fn decisions_to_replay(&self) -> Vec<&CommitDecision> {
        self.pending_decisions
            .values()
            .filter(|d| d.decision)
            .collect()
    }

    /// Get abort decisions that should be processed during recovery.
    pub fn aborts_to_process(&self) -> Vec<&CommitDecision> {
        self.pending_decisions
            .values()
            .filter(|d| !d.decision)
            .collect()
    }

    /// Check if a transaction has a pending decision.
    pub fn has_pending_decision(&self, tx_id: TxId) -> bool {
        self.pending_decisions.contains_key(&tx_id)
    }

    /// Get the current LSN (for checkpointing).
    pub fn current_lsn(&self) -> u64 {
        self.lsn_generator.load(Ordering::SeqCst)
    }
}

impl Default for TwoPhaseCommitLog {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
