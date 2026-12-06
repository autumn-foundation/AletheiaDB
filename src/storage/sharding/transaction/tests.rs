use super::*;

fn make_tx_id(id: u64) -> TxId {
    TxId::new(id)
}

#[test]
fn test_transaction_phase_display() {
    assert_eq!(format!("{}", TransactionPhase::Pending), "Pending");
    assert_eq!(format!("{}", TransactionPhase::Preparing), "Preparing");
    assert_eq!(format!("{}", TransactionPhase::Prepared), "Prepared");
    assert_eq!(format!("{}", TransactionPhase::Committing), "Committing");
    assert_eq!(format!("{}", TransactionPhase::Committed), "Committed");
    assert_eq!(format!("{}", TransactionPhase::Aborted), "Aborted");
    assert_eq!(format!("{}", TransactionPhase::Failed), "Failed");
}

#[test]
fn test_participant_state_display() {
    assert_eq!(format!("{}", ParticipantState::Unknown), "Unknown");
    assert_eq!(format!("{}", ParticipantState::Prepared), "Prepared");
    assert_eq!(format!("{}", ParticipantState::Committed), "Committed");
    assert_eq!(format!("{}", ParticipantState::Aborted), "Aborted");
    assert_eq!(format!("{}", ParticipantState::Unreachable), "Unreachable");
}

#[test]
fn test_distributed_tx_creation() {
    let tx_id = make_tx_id(1);
    let shards = vec![ShardId::new(0).unwrap(), ShardId::new(1).unwrap()];
    let tx = DistributedTransaction::new(tx_id, shards, Duration::from_secs(30));

    assert_eq!(tx.tx_id, tx_id);
    assert_eq!(tx.phase, TransactionPhase::Pending);
    assert_eq!(tx.participants.len(), 2);
    assert!(!tx.all_prepared());
}

#[test]
fn test_distributed_tx_prepare_flow() {
    let tx_id = make_tx_id(1);
    let shard0 = ShardId::new(0).unwrap();
    let shard1 = ShardId::new(1).unwrap();
    let mut tx = DistributedTransaction::new(tx_id, vec![shard0, shard1], Duration::from_secs(30));

    // Begin prepare
    assert!(tx.begin_prepare().is_ok());
    assert_eq!(tx.phase, TransactionPhase::Preparing);

    // Record prepare responses
    assert!(!tx.all_prepared());
    tx.record_prepare_success(shard0);
    assert!(!tx.all_prepared());
    tx.record_prepare_success(shard1);
    assert!(tx.all_prepared());

    // Mark prepared
    assert!(tx.mark_prepared().is_ok());
    assert_eq!(tx.phase, TransactionPhase::Prepared);
}

#[test]
fn test_distributed_tx_commit_flow() {
    let tx_id = make_tx_id(1);
    let shard0 = ShardId::new(0).unwrap();
    let shard1 = ShardId::new(1).unwrap();
    let mut tx = DistributedTransaction::new(tx_id, vec![shard0, shard1], Duration::from_secs(30));

    // Prepare
    tx.begin_prepare().unwrap();
    tx.record_prepare_success(shard0);
    tx.record_prepare_success(shard1);
    tx.mark_prepared().unwrap();

    // Begin commit
    assert!(tx.begin_commit().is_ok());
    assert_eq!(tx.phase, TransactionPhase::Committing);

    // Record commit responses
    assert!(!tx.all_committed());
    tx.record_commit_success(shard0);
    assert!(!tx.all_committed());
    tx.record_commit_success(shard1);
    assert!(tx.all_committed());

    // Mark committed
    assert!(tx.mark_committed().is_ok());
    assert_eq!(tx.phase, TransactionPhase::Committed);
}

#[test]
fn test_distributed_tx_prepare_failure() {
    let tx_id = make_tx_id(1);
    let shard0 = ShardId::new(0).unwrap();
    let shard1 = ShardId::new(1).unwrap();
    let mut tx = DistributedTransaction::new(tx_id, vec![shard0, shard1], Duration::from_secs(30));

    tx.begin_prepare().unwrap();
    tx.record_prepare_success(shard0);
    tx.record_prepare_failure(shard1);

    assert!(tx.any_aborted());
    assert!(!tx.all_prepared());

    let result = tx.mark_prepared();
    assert!(result.is_err());
    if let Err(DistributedTxError::PrepareFailed {
        failed_participants,
    }) = result
    {
        assert!(failed_participants.contains(&shard1));
    } else {
        panic!("Expected PrepareFailed error");
    }
}

#[test]
fn test_distributed_tx_unreachable() {
    let tx_id = make_tx_id(1);
    let shard0 = ShardId::new(0).unwrap();
    let shard1 = ShardId::new(1).unwrap();
    let mut tx = DistributedTransaction::new(tx_id, vec![shard0, shard1], Duration::from_secs(30));

    tx.begin_prepare().unwrap();
    tx.record_prepare_success(shard0);
    tx.record_unreachable(shard1);

    assert!(tx.any_unreachable());
    assert!(!tx.all_prepared());
}

#[test]
fn test_distributed_tx_abort() {
    let tx_id = make_tx_id(1);
    let shard0 = ShardId::new(0).unwrap();
    let shard1 = ShardId::new(1).unwrap();
    let mut tx = DistributedTransaction::new(tx_id, vec![shard0, shard1], Duration::from_secs(30));

    tx.begin_prepare().unwrap();
    tx.record_prepare_success(shard0);
    tx.abort("test abort");

    assert_eq!(tx.phase, TransactionPhase::Aborted);
}

#[test]
fn test_distributed_tx_invalid_transitions() {
    let tx_id = make_tx_id(1);
    let mut tx = DistributedTransaction::new(
        tx_id,
        vec![ShardId::new(0).unwrap()],
        Duration::from_secs(30),
    );

    // Can't begin commit from Pending
    assert!(tx.begin_commit().is_err());

    // Can't mark prepared from Pending
    assert!(tx.mark_prepared().is_err());

    // Can't mark committed from Pending
    assert!(tx.mark_committed().is_err());

    // After begin_prepare, can't begin_prepare again
    tx.begin_prepare().unwrap();
    assert!(tx.begin_prepare().is_err());
}

#[test]
fn test_distributed_tx_retry() {
    let tx_id = make_tx_id(1);
    let mut tx = DistributedTransaction::new(
        tx_id,
        vec![ShardId::new(0).unwrap()],
        Duration::from_secs(30),
    );

    assert_eq!(tx.retries_remaining, 3);
    assert!(tx.can_retry());

    tx.decrement_retries();
    assert_eq!(tx.retries_remaining, 2);
    assert!(tx.can_retry());

    tx.decrement_retries();
    tx.decrement_retries();
    assert_eq!(tx.retries_remaining, 0);
    assert!(!tx.can_retry());
}

#[test]
fn test_distributed_tx_timeout() {
    let tx_id = make_tx_id(1);
    let tx = DistributedTransaction::new(
        tx_id,
        vec![ShardId::new(0).unwrap()],
        Duration::from_millis(1),
    );

    // Sleep briefly to trigger timeout
    std::thread::sleep(Duration::from_millis(10));
    assert!(tx.is_timed_out());
    assert!(!tx.can_retry());
}

#[test]
fn test_two_phase_commit_log() {
    let mut log = TwoPhaseCommitLog::new();
    let tx_id = make_tx_id(1);
    let shards = vec![ShardId::new(0).unwrap(), ShardId::new(1).unwrap()];

    // Log a commit decision
    let lsn = log.log_commit(tx_id, shards.clone(), None);
    assert_eq!(lsn, 0);
    assert!(log.has_pending_decision(tx_id));

    // Get the decision
    let decision = log.get_decision(tx_id).unwrap();
    assert_eq!(decision.tx_id, tx_id);
    assert!(decision.decision);
    assert_eq!(decision.participants.len(), 2);

    // Clear the decision
    let cleared = log.clear_decision(tx_id);
    assert!(cleared.is_some());
    assert!(!log.has_pending_decision(tx_id));
}

#[test]
fn test_two_phase_commit_log_abort() {
    let mut log = TwoPhaseCommitLog::new();
    let tx_id = make_tx_id(1);
    let shards = vec![ShardId::new(0).unwrap()];

    let lsn = log.log_abort(tx_id, shards);
    assert_eq!(lsn, 0);

    let decision = log.get_decision(tx_id).unwrap();
    assert!(!decision.decision);

    let aborts = log.aborts_to_process();
    assert_eq!(aborts.len(), 1);

    let commits = log.decisions_to_replay();
    assert!(commits.is_empty());
}

#[test]
fn test_two_phase_commit_log_recovery() {
    let mut log = TwoPhaseCommitLog::new();

    // Log multiple decisions
    let tx1 = make_tx_id(1);
    let tx2 = make_tx_id(2);
    let tx3 = make_tx_id(3);
    let shards = vec![ShardId::new(0).unwrap()];

    log.log_commit(tx1, shards.clone(), None);
    log.log_abort(tx2, shards.clone());
    log.log_commit(tx3, shards.clone(), None);

    // Check pending decisions
    let pending = log.pending_decisions();
    assert_eq!(pending.len(), 3);

    // Check commits to replay
    let commits = log.decisions_to_replay();
    assert_eq!(commits.len(), 2);

    // Check aborts to process
    let aborts = log.aborts_to_process();
    assert_eq!(aborts.len(), 1);
}

#[test]
fn test_two_phase_commit_log_lsn_ordering() {
    let mut log = TwoPhaseCommitLog::new();
    let shards = vec![ShardId::new(0).unwrap()];

    let lsn1 = log.log_commit(make_tx_id(1), shards.clone(), None);
    let lsn2 = log.log_commit(make_tx_id(2), shards.clone(), None);
    let lsn3 = log.log_commit(make_tx_id(3), shards.clone(), None);

    assert!(lsn1 < lsn2);
    assert!(lsn2 < lsn3);
    assert_eq!(log.current_lsn(), 3);
}

#[test]
fn test_distributed_tx_uncommitted_participants() {
    let tx_id = make_tx_id(1);
    let shard0 = ShardId::new(0).unwrap();
    let shard1 = ShardId::new(1).unwrap();
    let shard2 = ShardId::new(2).unwrap();
    let mut tx =
        DistributedTransaction::new(tx_id, vec![shard0, shard1, shard2], Duration::from_secs(30));

    // Prepare all
    tx.begin_prepare().unwrap();
    tx.record_prepare_success(shard0);
    tx.record_prepare_success(shard1);
    tx.record_prepare_success(shard2);
    tx.mark_prepared().unwrap();

    // Begin commit and commit some
    tx.begin_commit().unwrap();
    tx.record_commit_success(shard0);

    // Check uncommitted
    let uncommitted = tx.uncommitted_participants();
    assert_eq!(uncommitted.len(), 2);
    assert!(uncommitted.contains(&shard1));
    assert!(uncommitted.contains(&shard2));
}

#[test]
fn test_distributed_tx_error_display() {
    let err = DistributedTxError::PrepareFailed {
        failed_participants: vec![ShardId::new(0).unwrap()],
    };
    assert!(format!("{}", err).contains("Prepare failed"));

    let err = DistributedTxError::Timeout {
        phase: TransactionPhase::Preparing,
        duration: Duration::from_secs(30),
    };
    assert!(format!("{}", err).contains("timeout"));
    assert!(format!("{}", err).contains("Preparing"));

    let err = DistributedTxError::Deadlock {
        involved_transactions: vec![make_tx_id(1), make_tx_id(2)],
    };
    assert!(format!("{}", err).contains("Deadlock"));
}
