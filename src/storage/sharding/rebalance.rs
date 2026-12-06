//! Shard rebalancing implementation.
//!
//! # The Abstract
//! Handles online data migration between shards when they become unbalanced
//! or when new shards are added to the cluster. This module orchestrates
//! the lifecycle of a migration, from planning through dual-write dual-commit
//! phases to the final cutover.
//!
//! # The Hero's Journey
//! When a shard grows too large (exceeding its `imbalance_threshold`), the
//! `RebalanceManager` drafts a `MigrationPlan`. This plan transitions through
//! states like `DualWrite` and `Copying`, meticulously tracking its progress
//! via `MigrationProgress` so that operators can monitor cluster health in
//! real-time.

use super::config::RebalanceConfig;
use super::types::{ShardId, ShardState};
use crate::core::id::NodeId;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::time::{Duration, Instant};

/// State of a migration operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationState {
    /// Migration is planned but not started.
    Planned,
    /// Dual-write phase: new writes go to both shards.
    DualWrite,
    /// Background data copy in progress.
    Copying,
    /// Verifying data integrity before cutover.
    Verifying,
    /// Updating routing tables.
    Cutover,
    /// Cleaning up source shard.
    Cleanup,
    /// Migration completed successfully.
    Completed,
    /// Migration failed.
    Failed,
    /// Migration was cancelled.
    Cancelled,
}

impl fmt::Display for MigrationState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MigrationState::Planned => write!(f, "Planned"),
            MigrationState::DualWrite => write!(f, "DualWrite"),
            MigrationState::Copying => write!(f, "Copying"),
            MigrationState::Verifying => write!(f, "Verifying"),
            MigrationState::Cutover => write!(f, "Cutover"),
            MigrationState::Cleanup => write!(f, "Cleanup"),
            MigrationState::Completed => write!(f, "Completed"),
            MigrationState::Failed => write!(f, "Failed"),
            MigrationState::Cancelled => write!(f, "Cancelled"),
        }
    }
}

/// Progress of a migration operation.
///
/// # The Spark
/// Migrating gigabytes of graph data takes time. We need a way to track
/// exactly how far along the operation is, so operators aren't left guessing
/// if the cluster is stalled.
///
/// # The Details
/// This struct continuously updates its estimates based on the current transfer
/// rate. It tracks both nodes and edges separately, as edge migrations often
/// involve complex cross-shard updates.
///
/// # Examples
/// ```
/// use aletheiadb::storage::sharding::rebalance::MigrationProgress;
///
/// let mut progress = MigrationProgress::new(1000, 5000);
/// progress.update(100, 500, 1024 * 1024); // 100 nodes, 500 edges, 1MB
///
/// assert_eq!(progress.percentage(), 10.0);
/// assert!(!progress.is_complete());
/// ```
#[derive(Debug, Clone)]
pub struct MigrationProgress {
    /// Total nodes to migrate.
    pub total_nodes: u64,
    /// Nodes migrated so far.
    pub migrated_nodes: u64,
    /// Total edges to migrate (including cross-shard edge updates).
    pub total_edges: u64,
    /// Edges migrated so far.
    pub migrated_edges: u64,
    /// Bytes transferred.
    pub bytes_transferred: u64,
    /// Errors encountered (non-fatal).
    pub errors: u64,
    /// Start time of the migration.
    pub start_time: Instant,
    /// Estimated completion time.
    pub estimated_completion: Option<Instant>,
}

impl MigrationProgress {
    /// Create a new progress tracker.
    pub fn new(total_nodes: u64, total_edges: u64) -> Self {
        Self {
            total_nodes,
            migrated_nodes: 0,
            total_edges,
            migrated_edges: 0,
            bytes_transferred: 0,
            errors: 0,
            start_time: Instant::now(),
            estimated_completion: None,
        }
    }

    /// Calculate the percentage of completion.
    pub fn percentage(&self) -> f64 {
        let total = self.total_nodes + self.total_edges;
        if total == 0 {
            return 100.0;
        }
        let completed = self.migrated_nodes + self.migrated_edges;
        (completed as f64 / total as f64) * 100.0
    }

    /// Calculate the elapsed time.
    pub fn elapsed(&self) -> Duration {
        self.start_time.elapsed()
    }

    /// Update progress and estimate completion time.
    pub fn update(&mut self, nodes: u64, edges: u64, bytes: u64) {
        self.migrated_nodes += nodes;
        self.migrated_edges += edges;
        self.bytes_transferred += bytes;

        // Estimate completion based on current rate
        let elapsed = self.start_time.elapsed().as_secs_f64();
        let progress = self.percentage() / 100.0;
        if progress > 0.0 && elapsed > 0.0 {
            let remaining_ratio = (1.0 - progress) / progress;
            let remaining_secs = (elapsed * remaining_ratio) as u64;
            self.estimated_completion = Some(Instant::now() + Duration::from_secs(remaining_secs));
        }
    }

    /// Record an error.
    pub fn record_error(&mut self) {
        self.errors += 1;
    }

    /// Check if migration is complete.
    pub fn is_complete(&self) -> bool {
        self.migrated_nodes >= self.total_nodes && self.migrated_edges >= self.total_edges
    }
}

/// A plan for migrating data between shards.
///
/// # The Spark
/// A migration is not a single atomic action; it's a state machine. The
/// `MigrationPlan` captures the intent (who, what, where) and orchestrates
/// the safe transition of data between a source and a target.
///
/// # The Details
/// Every plan executes a careful choreography: Dual Write -> Background Copy ->
/// Verify -> Cutover. This ensures zero downtime and strong consistency during
/// the cluster rebalancing phase.
///
/// # Examples
/// ```
/// use aletheiadb::storage::sharding::types::ShardId;
/// use aletheiadb::storage::sharding::rebalance::{MigrationPlan, MigrationReason, MigrationState};
///
/// let plan = MigrationPlan::new(
///     1,
///     ShardId::new(0).unwrap(),
///     ShardId::new(1).unwrap(),
///     vec!["User".to_string()],
///     1000,
///     5000,
///     MigrationReason::Imbalance,
/// );
///
/// assert_eq!(plan.state, MigrationState::Planned);
/// ```
#[derive(Debug, Clone)]
pub struct MigrationPlan {
    /// Unique identifier for this migration.
    pub id: u64,
    /// Source shard.
    pub source_shard: ShardId,
    /// Target shard.
    pub target_shard: ShardId,
    /// Node labels to migrate.
    pub labels_to_migrate: Vec<String>,
    /// Specific node IDs to migrate (if not migrating by label).
    pub nodes_to_migrate: Option<Vec<NodeId>>,
    /// Current state of the migration.
    pub state: MigrationState,
    /// Progress tracking.
    pub progress: MigrationProgress,
    /// When this plan was created.
    pub created_at: Instant,
    /// Priority (higher = more urgent).
    pub priority: u32,
    /// Reason for this migration.
    pub reason: MigrationReason,
}

/// Reason for initiating a migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationReason {
    /// Rebalancing due to size imbalance.
    Imbalance,
    /// New shard was added.
    NewShard,
    /// Shard is being removed.
    ShardRemoval,
    /// Manual migration requested by admin.
    Manual,
    /// Optimization based on query patterns.
    QueryOptimization,
}

impl fmt::Display for MigrationReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MigrationReason::Imbalance => write!(f, "Imbalance"),
            MigrationReason::NewShard => write!(f, "NewShard"),
            MigrationReason::ShardRemoval => write!(f, "ShardRemoval"),
            MigrationReason::Manual => write!(f, "Manual"),
            MigrationReason::QueryOptimization => write!(f, "QueryOptimization"),
        }
    }
}

impl MigrationPlan {
    /// Create a new migration plan.
    pub fn new(
        id: u64,
        source: ShardId,
        target: ShardId,
        labels: Vec<String>,
        estimated_nodes: u64,
        estimated_edges: u64,
        reason: MigrationReason,
    ) -> Self {
        Self {
            id,
            source_shard: source,
            target_shard: target,
            labels_to_migrate: labels,
            nodes_to_migrate: None,
            state: MigrationState::Planned,
            progress: MigrationProgress::new(estimated_nodes, estimated_edges),
            created_at: Instant::now(),
            priority: 1,
            reason,
        }
    }

    /// Create a migration plan for specific nodes.
    pub fn for_nodes(
        id: u64,
        source: ShardId,
        target: ShardId,
        nodes: Vec<NodeId>,
        estimated_edges: u64,
        reason: MigrationReason,
    ) -> Self {
        let num_nodes = nodes.len() as u64;
        Self {
            id,
            source_shard: source,
            target_shard: target,
            labels_to_migrate: Vec::new(),
            nodes_to_migrate: Some(nodes),
            state: MigrationState::Planned,
            progress: MigrationProgress::new(num_nodes, estimated_edges),
            created_at: Instant::now(),
            priority: 1,
            reason,
        }
    }

    /// Set the priority.
    pub fn with_priority(mut self, priority: u32) -> Self {
        self.priority = priority;
        self
    }

    /// Transition to the next state.
    pub fn advance_state(&mut self) -> Result<(), RebalanceError> {
        self.state = match self.state {
            MigrationState::Planned => MigrationState::DualWrite,
            MigrationState::DualWrite => MigrationState::Copying,
            MigrationState::Copying => MigrationState::Verifying,
            MigrationState::Verifying => MigrationState::Cutover,
            MigrationState::Cutover => MigrationState::Cleanup,
            MigrationState::Cleanup => MigrationState::Completed,
            MigrationState::Completed | MigrationState::Failed | MigrationState::Cancelled => {
                return Err(RebalanceError::InvalidStateTransition {
                    from: self.state,
                    migration_id: self.id,
                });
            }
        };
        Ok(())
    }

    /// Mark the migration as failed.
    pub fn mark_failed(&mut self, reason: &str) {
        self.state = MigrationState::Failed;
        // In a real implementation, would log the reason
        let _ = reason;
    }

    /// Cancel the migration.
    pub fn cancel(&mut self) {
        self.state = MigrationState::Cancelled;
    }

    /// Check if the migration is in a terminal state.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.state,
            MigrationState::Completed | MigrationState::Failed | MigrationState::Cancelled
        )
    }

    /// Check if the migration is active.
    pub fn is_active(&self) -> bool {
        !self.is_terminal() && self.state != MigrationState::Planned
    }
}

/// Error types for rebalancing operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RebalanceError {
    /// Invalid state transition.
    InvalidStateTransition {
        /// Current state.
        from: MigrationState,
        /// Migration ID.
        migration_id: u64,
    },
    /// Migration not found.
    MigrationNotFound(u64),
    /// Too many concurrent migrations.
    TooManyConcurrentMigrations {
        /// Current count.
        current: usize,
        /// Maximum allowed.
        max: usize,
    },
    /// Shard is unavailable.
    ShardUnavailable(ShardId),
    /// Migration timeout.
    Timeout {
        /// Migration ID.
        migration_id: u64,
        /// Phase that timed out.
        phase: MigrationState,
    },
    /// Data verification failed.
    VerificationFailed {
        /// Migration ID.
        migration_id: u64,
        /// Reason for failure.
        reason: String,
    },
    /// Cooldown period not elapsed.
    CooldownNotElapsed {
        /// Time remaining.
        remaining: Duration,
    },
}

impl fmt::Display for RebalanceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RebalanceError::InvalidStateTransition { from, migration_id } => {
                write!(
                    f,
                    "Invalid state transition from {} for migration {}",
                    from, migration_id
                )
            }
            RebalanceError::MigrationNotFound(id) => {
                write!(f, "Migration {} not found", id)
            }
            RebalanceError::TooManyConcurrentMigrations { current, max } => {
                write!(
                    f,
                    "Too many concurrent migrations: {} (max: {})",
                    current, max
                )
            }
            RebalanceError::ShardUnavailable(shard_id) => {
                write!(f, "Shard {} is unavailable", shard_id)
            }
            RebalanceError::Timeout {
                migration_id,
                phase,
            } => {
                write!(f, "Migration {} timed out in {} phase", migration_id, phase)
            }
            RebalanceError::VerificationFailed {
                migration_id,
                reason,
            } => {
                write!(
                    f,
                    "Verification failed for migration {}: {}",
                    migration_id, reason
                )
            }
            RebalanceError::CooldownNotElapsed { remaining } => {
                write!(f, "Cooldown not elapsed, {} remaining", remaining.as_secs())
            }
        }
    }
}

impl std::error::Error for RebalanceError {}

/// Manager for coordinating shard rebalancing operations.
///
/// # The Spark
/// A cluster with unbalanced shards leads to hot spots and tail latency degradation.
/// The `RebalanceManager` acts as the traffic controller, detecting these hot spots
/// and scheduling migrations to return the cluster to equilibrium.
///
/// # The Details
/// It maintains queues of planned, active, and completed migrations, enforcing
/// concurrency limits (`max_concurrent_migrations`) to prevent rebalancing storms
/// from degrading regular query performance.
///
/// # Examples
/// ```
/// use aletheiadb::storage::sharding::config::RebalanceConfig;
/// use aletheiadb::storage::sharding::rebalance::RebalanceManager;
///
/// let config = RebalanceConfig::new().with_imbalance_threshold(0.15); // 15% deviation
/// let mut manager = RebalanceManager::new(config);
///
/// assert_eq!(manager.active_count(), 0);
/// ```
pub struct RebalanceManager {
    /// Configuration for rebalancing.
    config: RebalanceConfig,
    /// Queue of planned migrations.
    migration_queue: VecDeque<MigrationPlan>,
    /// Currently active migrations.
    active_migrations: HashMap<u64, MigrationPlan>,
    /// Completed migrations (for history).
    completed_migrations: VecDeque<MigrationPlan>,
    /// Migration ID generator.
    next_migration_id: u64,
    /// Last rebalance time (for cooldown).
    last_rebalance: Option<Instant>,
    /// Maximum completed migrations to keep in history.
    max_history: usize,
}

impl RebalanceManager {
    /// Create a new rebalance manager.
    pub fn new(config: RebalanceConfig) -> Self {
        Self {
            config,
            migration_queue: VecDeque::new(),
            active_migrations: HashMap::new(),
            completed_migrations: VecDeque::new(),
            next_migration_id: 0,
            last_rebalance: None,
            max_history: 100,
        }
    }

    /// Plan a rebalancing operation based on shard states.
    ///
    /// Returns a list of migration plans to execute.
    pub fn plan_rebalance(
        &mut self,
        shard_states: &[ShardState],
    ) -> Result<Vec<MigrationPlan>, RebalanceError> {
        // Check cooldown
        if let Some(last) = self.last_rebalance {
            let elapsed = last.elapsed();
            if elapsed < self.config.cooldown {
                return Err(RebalanceError::CooldownNotElapsed {
                    remaining: self.config.cooldown - elapsed,
                });
            }
        }

        // Calculate imbalance
        let total_nodes: u64 = shard_states.iter().map(|s| s.node_count).sum();
        if total_nodes == 0 {
            return Ok(Vec::new());
        }

        let avg_nodes = total_nodes / shard_states.len() as u64;

        // Find overloaded and underloaded shards
        let mut overloaded: Vec<&ShardState> = shard_states
            .iter()
            .filter(|s| {
                s.node_count as f64 > avg_nodes as f64 * (1.0 + self.config.imbalance_threshold)
            })
            .collect();

        let mut underloaded: Vec<&ShardState> = shard_states
            .iter()
            .filter(|s| {
                (s.node_count as f64) < avg_nodes as f64 * (1.0 - self.config.imbalance_threshold)
            })
            .collect();

        // Sort by severity
        overloaded.sort_by_key(|s| std::cmp::Reverse(s.node_count));
        underloaded.sort_by_key(|s| s.node_count);

        let mut plans = Vec::new();

        // Create migration plans
        for (over, under) in overloaded.iter().zip(underloaded.iter()) {
            let excess = over.node_count.saturating_sub(avg_nodes);
            let deficit = avg_nodes.saturating_sub(under.node_count);
            let to_migrate = excess.min(deficit).min(self.config.batch_size as u64);

            if to_migrate > 0 {
                let plan = MigrationPlan::new(
                    self.next_migration_id,
                    over.shard_id,
                    under.shard_id,
                    Vec::new(), // Labels will be determined by the coordinator
                    to_migrate,
                    to_migrate * 2, // Estimate 2 edges per node on average
                    MigrationReason::Imbalance,
                );
                self.next_migration_id += 1;
                plans.push(plan);
            }
        }

        self.last_rebalance = Some(Instant::now());
        Ok(plans)
    }

    /// Add a migration plan to the queue.
    pub fn queue_migration(&mut self, plan: MigrationPlan) {
        self.migration_queue.push_back(plan);
        // Sort by priority (higher priority first)
        let mut vec: Vec<_> = self.migration_queue.drain(..).collect();
        vec.sort_by_key(|p| std::cmp::Reverse(p.priority));
        self.migration_queue = vec.into_iter().collect();
    }

    /// Start the next migration from the queue.
    pub fn start_next_migration(&mut self) -> Result<Option<u64>, RebalanceError> {
        // Check if we can start more migrations
        if self.active_migrations.len() >= self.config.max_concurrent_migrations {
            return Err(RebalanceError::TooManyConcurrentMigrations {
                current: self.active_migrations.len(),
                max: self.config.max_concurrent_migrations,
            });
        }

        if let Some(mut plan) = self.migration_queue.pop_front() {
            let id = plan.id;
            plan.advance_state()?; // Move to DualWrite
            self.active_migrations.insert(id, plan);
            Ok(Some(id))
        } else {
            Ok(None)
        }
    }

    /// Advance a migration to the next phase.
    pub fn advance_migration(&mut self, migration_id: u64) -> Result<(), RebalanceError> {
        let plan = self
            .active_migrations
            .get_mut(&migration_id)
            .ok_or(RebalanceError::MigrationNotFound(migration_id))?;

        plan.advance_state()?;

        // If completed, move to history
        if plan.is_terminal()
            && let Some(completed) = self.active_migrations.remove(&migration_id)
        {
            self.add_to_history(completed);
        }

        Ok(())
    }

    /// Update migration progress.
    pub fn update_progress(
        &mut self,
        migration_id: u64,
        nodes: u64,
        edges: u64,
        bytes: u64,
    ) -> Result<(), RebalanceError> {
        let plan = self
            .active_migrations
            .get_mut(&migration_id)
            .ok_or(RebalanceError::MigrationNotFound(migration_id))?;

        plan.progress.update(nodes, edges, bytes);
        Ok(())
    }

    /// Mark a migration as failed.
    pub fn fail_migration(
        &mut self,
        migration_id: u64,
        reason: &str,
    ) -> Result<(), RebalanceError> {
        let plan = self
            .active_migrations
            .get_mut(&migration_id)
            .ok_or(RebalanceError::MigrationNotFound(migration_id))?;

        plan.mark_failed(reason);

        if let Some(failed) = self.active_migrations.remove(&migration_id) {
            self.add_to_history(failed);
        }

        Ok(())
    }

    /// Cancel a migration.
    pub fn cancel_migration(&mut self, migration_id: u64) -> Result<(), RebalanceError> {
        // Check active migrations first
        if let Some(plan) = self.active_migrations.get_mut(&migration_id) {
            plan.cancel();
            if let Some(cancelled) = self.active_migrations.remove(&migration_id) {
                self.add_to_history(cancelled);
            }
            return Ok(());
        }

        // Check queue
        let original_len = self.migration_queue.len();
        self.migration_queue.retain(|p| p.id != migration_id);
        if self.migration_queue.len() < original_len {
            return Ok(());
        }

        Err(RebalanceError::MigrationNotFound(migration_id))
    }

    /// Get the current status of a migration.
    pub fn get_migration(&self, migration_id: u64) -> Option<&MigrationPlan> {
        self.active_migrations
            .get(&migration_id)
            .or_else(|| self.migration_queue.iter().find(|p| p.id == migration_id))
            .or_else(|| {
                self.completed_migrations
                    .iter()
                    .find(|p| p.id == migration_id)
            })
    }

    /// Get all active migrations.
    pub fn active_migrations(&self) -> Vec<&MigrationPlan> {
        self.active_migrations.values().collect()
    }

    /// Get queued migrations.
    pub fn queued_migrations(&self) -> Vec<&MigrationPlan> {
        self.migration_queue.iter().collect()
    }

    /// Get completed migrations history.
    pub fn completed_migrations(&self) -> Vec<&MigrationPlan> {
        self.completed_migrations.iter().collect()
    }

    /// Check if any migrations are in progress.
    pub fn has_active_migrations(&self) -> bool {
        !self.active_migrations.is_empty()
    }

    /// Get the number of active migrations.
    pub fn active_count(&self) -> usize {
        self.active_migrations.len()
    }

    /// Get the number of queued migrations.
    pub fn queued_count(&self) -> usize {
        self.migration_queue.len()
    }

    /// Add a migration to the history, maintaining max size.
    fn add_to_history(&mut self, plan: MigrationPlan) {
        self.completed_migrations.push_front(plan);
        while self.completed_migrations.len() > self.max_history {
            self.completed_migrations.pop_back();
        }
    }

    /// Reset the cooldown timer (for testing).
    pub fn reset_cooldown(&mut self) {
        self.last_rebalance = None;
    }
}

impl std::fmt::Debug for RebalanceManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RebalanceManager")
            .field("active_migrations", &self.active_migrations.len())
            .field("queued_migrations", &self.migration_queue.len())
            .field("completed_migrations", &self.completed_migrations.len())
            .finish()
    }
}

#[cfg(test)]
mod tests;
