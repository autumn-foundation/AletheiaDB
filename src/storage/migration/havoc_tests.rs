use super::*;
use crate::storage::redb_cold_storage::{RedbColdStorage, RedbConfig};
use std::time::Duration;
use tempfile::tempdir;

#[test]
fn test_migration_start_stop_race() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.redb");
    let cold = Arc::new(RedbColdStorage::new(&db_path, RedbConfig::new()).unwrap());
    let policy = MigrationPolicy::default();
    let service = Arc::new(MigrationService::new(cold, policy));

    // Start the service
    service.start();

    let s1 = service.clone();
    let s2 = service.clone();

    // Race a stop() against a start() issued slightly later. Before the
    // fix, start() could spawn a new worker after stop() finished its
    // condvar wait but before it took `worker_handle`, so stop() would
    // join the NEW (still running) worker and hang.
    let t1 = thread::spawn(move || s1.stop());
    let t2 = thread::spawn(move || {
        thread::sleep(Duration::from_millis(5));
        s2.start();
    });

    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        t1.join().unwrap();
        t2.join().unwrap();
        tx.send(()).unwrap();
    });

    // If the bug exists, t1 will hang in stop() joining the NEW thread.
    // We'll timeout and panic to demonstrate the deadlock.
    assert!(
        rx.recv_timeout(Duration::from_secs(2)).is_ok(),
        "Deadlock detected in start/stop race!"
    );

    service.stop();
}
