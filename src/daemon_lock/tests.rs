use super::*;

#[test]
fn a_fresh_directory_can_be_claimed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let lock = DaemonLock::acquire(dir.path()).expect("claim");
    assert!(lock.path().exists());
    assert_eq!(
        fs::read_to_string(lock.path()).expect("read"),
        std::process::id().to_string()
    );
}

#[test]
fn the_claim_is_released_on_drop() {
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let _lock = DaemonLock::acquire(dir.path()).expect("claim");
    }
    assert!(
        !dir.path().join(LOCK_FILE_NAME).exists(),
        "a clean exit releases the directory"
    );
}

#[test]
fn a_stale_lock_is_reclaimed() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::write(dir.path().join(LOCK_FILE_NAME), dead_pid().to_string()).expect("stale lock");
    let lock = DaemonLock::acquire(dir.path()).expect("a dead owner must not block startup");
    assert_eq!(
        fs::read_to_string(lock.path()).expect("read"),
        std::process::id().to_string(),
        "the reclaimed lock records the new owner"
    );
}

#[test]
fn a_garbage_lock_is_reclaimed() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::write(dir.path().join(LOCK_FILE_NAME), "not-a-pid\n").expect("garbage lock");
    assert!(
        DaemonLock::acquire(dir.path()).is_ok(),
        "an unparseable lock must not brick the directory"
    );
}

#[test]
fn a_live_owner_blocks_the_claim() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut owner = spawn_live_process();
    fs::write(dir.path().join(LOCK_FILE_NAME), owner.id().to_string()).expect("live lock");

    let refused = DaemonLock::acquire(dir.path());
    let _ = owner.kill();
    let _ = owner.wait();

    let message = refused.expect_err("a live owner must block the claim");
    assert!(
        message.contains("owned by a running AletheiaDB daemon"),
        "the refusal names the conflict: {message}"
    );
    assert!(
        message.contains("aletheia daemon stop"),
        "the refusal says how to proceed: {message}"
    );
}

#[test]
fn dropping_a_reclaimed_lock_does_not_delete_the_new_owners_claim() {
    let dir = tempfile::tempdir().expect("tempdir");
    let lock = DaemonLock::acquire(dir.path()).expect("claim");
    // Simulate: this lock was reclaimed and a different process now owns
    // the directory. Dropping ours must not remove theirs.
    fs::write(lock.path(), "424242").expect("overwrite with another owner");
    drop(lock);
    assert!(
        dir.path().join(LOCK_FILE_NAME).exists(),
        "a stale handle must never release the current owner's claim"
    );
}

#[test]
fn live_owner_reports_none_for_an_unlocked_directory() {
    let dir = tempfile::tempdir().expect("tempdir");
    assert_eq!(live_owner(dir.path()), None);
}

#[test]
fn a_second_claim_from_the_same_process_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let first = DaemonLock::acquire(dir.path()).expect("first claim");
    let second = DaemonLock::acquire(dir.path());
    assert!(
        second.is_err(),
        "acquiring twice would leave two handles racing to release one claim"
    );
    drop(first);
    assert!(
        !dir.path().join(LOCK_FILE_NAME).exists(),
        "the surviving claim is still released normally"
    );
}

#[test]
fn tasklist_output_is_parsed_by_pid_column_not_substring() {
    // A real `tasklist /FO CSV /NH` row. The memory column contains "512",
    // which a substring match would report as pid 512 being alive.
    let row = "\"aletheia-daemon.exe\",\"4321\",\"Console\",\"1\",\"512 K\"\n";
    assert!(tasklist_reports_pid(row, 4321), "the pid column matches");
    assert!(
        !tasklist_reports_pid(row, 512),
        "a memory figure is not a pid"
    );
    assert!(
        !tasklist_reports_pid(row, 1),
        "a session number is not a pid"
    );
}

#[test]
fn tasklist_no_tasks_output_reads_as_not_alive() {
    let output = "INFO: No tasks are running which match the specified criteria.\n";
    assert!(!tasklist_reports_pid(output, 4321));
    assert!(!tasklist_reports_pid("", 4321), "empty output is not alive");
}

#[test]
fn a_reaped_pid_is_not_alive_and_a_live_one_is() {
    let mut child = spawn_live_process();
    let pid = child.id();
    assert!(pid_is_alive(pid), "a running child is alive");
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        !pid_is_alive(pid),
        "a reaped child is not alive (its pid is free again)"
    );
}

/// A pid that is definitely not running: spawn, then reap it.
fn dead_pid() -> u32 {
    let mut child = spawn_live_process();
    let pid = child.id();
    let _ = child.kill();
    let _ = child.wait();
    pid
}

/// A process that stays alive long enough to act as a lock owner.
///
/// Windows uses `ping`, not `timeout`: `timeout` refuses to run when stdin
/// is not a console ("ERROR: Input redirection is not supported") and exits
/// immediately, so under a test harness it yields an already-dead pid — which
/// makes every liveness assertion here fail while pointing the blame at the
/// lock. `ping -n` sleeps between echoes and needs no console.
fn spawn_live_process() -> std::process::Child {
    let (program, args): (&str, Vec<&str>) = if cfg!(windows) {
        // 31 echoes, ~1s apart => ~30s of life.
        ("ping", vec!["-n", "31", "127.0.0.1"])
    } else {
        ("sleep", vec!["30"])
    };
    let mut child = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn `{program}` as a live lock owner: {e}"));

    // Confirm the helper is actually running before any test depends on it.
    // Checked with `try_wait` rather than `pid_is_alive` so this stays
    // independent of the function under test: if a future platform quirk
    // kills the helper on startup, the failure says so instead of being
    // misread as a broken lock.
    std::thread::sleep(std::time::Duration::from_millis(100));
    match child.try_wait() {
        Ok(None) => child,
        Ok(Some(status)) => panic!(
            "the `{program}` test helper exited immediately with {status}; it cannot \
                 stand in for a live lock owner on this platform"
        ),
        Err(e) => panic!("cannot determine whether the `{program}` helper is running: {e}"),
    }
}
