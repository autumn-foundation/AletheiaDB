//! `aletheia daemon start` / `stop` end to end (Issue #2905, coverage #3948).
//!
//! `cli_daemon_surface.rs` only reads pid files. These tests launch the real
//! `aletheia-daemon`, so they need it next to the `aletheia` binary. A
//! workspace build (`cargo test --workspace`, or the CI coverage job, which
//! builds `-p aletheiadb -p aletheia-server`) puts it there; a root-only
//! `cargo test` does not, and the tests that need it skip with a note.
//!
//! The error-path tests copy the `aletheia` binary into an empty directory, so
//! no server binary sits next to it whatever was built.

#![cfg(unix)]

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

/// A bootstrap admin key, so the daemon starts without anonymous mode.
const ADMIN_KEY: &str = "cli-daemon-lifecycle-admin-key-0123456789abcdef";

struct CliRun {
    code: i32,
    stdout: String,
    stderr: String,
}

fn cli() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_aletheia"))
}

/// The real daemon binary, when a workspace build produced it.
fn daemon_binary() -> Option<PathBuf> {
    let path = cli().parent()?.join("aletheia-daemon");
    path.is_file().then_some(path)
}

fn run_with(exe: &Path, args: &[&str], env: &[(&str, &Path)], admin_key: bool) -> CliRun {
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .env_remove("ALETHEIADB_CONFIG")
        .env_remove("ALETHEIADB_DATA_DIR")
        .env_remove("ALETHEIADB_ALLOW_ANONYMOUS_NETWORK")
        .env_remove("ALETHEIADB_BOOTSTRAP_ADMIN_KEY");
    for (key, value) in env {
        cmd.env(key, value);
    }
    if admin_key {
        cmd.env("ALETHEIADB_BOOTSTRAP_ADMIN_KEY", ADMIN_KEY);
    }
    let output = spawn_retrying_busy(&mut cmd);
    CliRun {
        code: output.status.code().expect("aletheia killed by a signal"),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// Run `cmd`, retrying while the kernel reports the executable busy.
///
/// [`lone_cli`] copies the CLI into a temp dir. While the copy's write handle
/// is open, another test thread may fork to spawn its own process; the child
/// holds a duplicate of that handle until it execs, and an exec of the copy in
/// that window fails with `ETXTBSY`. The window closes as soon as the other
/// child execs, so a short retry is enough.
fn spawn_retrying_busy(cmd: &mut Command) -> std::process::Output {
    let mut attempts = 0;
    loop {
        match cmd.output() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 50 => {
                attempts += 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            other => return other.expect("spawn aletheia"),
        }
    }
}

/// A port nothing listens on right now.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind an ephemeral port")
        .local_addr()
        .expect("local addr")
        .port()
}

fn path_str(path: &Path) -> &str {
    path.to_str().expect("utf-8 temp path")
}

/// Stops a daemon a failed assertion left running, so it never outlives the
/// test and keeps the port and data directory.
struct StopOnDrop {
    pid_file: PathBuf,
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if self.pid_file.exists() {
            let _ = Command::new(cli())
                .args(["daemon", "stop", "--pid-file", path_str(&self.pid_file)])
                .output();
        }
    }
}

/// start, a refused second start, status, stop, and status again.
#[test]
fn daemon_start_status_stop_round_trip() {
    let Some(daemon) = daemon_binary() else {
        eprintln!("skipping: aletheia-daemon is not built next to aletheia");
        return;
    };
    let dir = TempDir::new().expect("tempdir");
    let data = dir.path().join("data");
    // Nested paths prove start creates the parent directories.
    let pid_file = dir.path().join("run/daemon.pid");
    let log_file = dir.path().join("logs/daemon.log");
    let port = free_port();
    let port_arg = port.to_string();
    let env = [("ALETHEIADB_DATA_DIR", data.as_path())];
    let _guard = StopOnDrop {
        pid_file: pid_file.clone(),
    };

    let started = run_with(
        &cli(),
        &[
            "daemon",
            "start",
            "--pid-file",
            path_str(&pid_file),
            "--log-file",
            path_str(&log_file),
            "--host",
            "127.0.0.1",
            "--port",
            &port_arg,
        ],
        &env,
        true,
    );
    assert_eq!(started.code, 0, "start failed: {}", started.stderr);
    let base_url = format!("http://127.0.0.1:{port}");
    assert!(started.stdout.contains("daemon started (pid="));
    assert!(started.stdout.contains("surface=unified"));
    assert!(started.stdout.contains(&format!("HTTP {base_url}")));
    assert!(started.stdout.contains(&format!("MCP  {base_url}/mcp")));
    assert!(
        started
            .stdout
            .contains(&format!("ALETHEIADB_DAEMON_URL={base_url}"))
    );

    // The pid file records pid, executable, host, port, and surface.
    let recorded = std::fs::read_to_string(&pid_file).expect("pid file written");
    let lines: Vec<&str> = recorded.lines().collect();
    assert_eq!(lines.len(), 5, "pid file: {recorded:?}");
    let pid: u32 = lines[0].parse().expect("pid line");
    assert_eq!(Path::new(lines[1]), daemon.as_path());
    assert_eq!(lines[2..], ["127.0.0.1", port_arg.as_str(), "unified"]);
    assert!(log_file.is_file(), "start opens the log file");

    // A second start against the same pid file is refused while it runs.
    let again = run_with(
        &cli(),
        &[
            "daemon",
            "start",
            "--pid-file",
            path_str(&pid_file),
            "--port",
            &free_port().to_string(),
        ],
        &env,
        true,
    );
    assert_eq!(again.code, 1);
    assert!(
        again
            .stderr
            .contains(&format!("daemon already running with pid {pid}")),
        "{}",
        again.stderr
    );

    let status = run_with(
        &cli(),
        &[
            "daemon",
            "status",
            "--pid-file",
            path_str(&pid_file),
            "--json",
        ],
        &[],
        false,
    );
    assert_eq!(status.code, 0, "{}", status.stderr);
    let report: serde_json::Value = serde_json::from_str(&status.stdout).expect("status JSON");
    assert_eq!(report["running"], true);
    assert_eq!(report["pid"], pid);
    assert_eq!(report["url"], base_url);
    assert_eq!(report["mcp_endpoint"], format!("{base_url}/mcp"));

    let stopped = run_with(
        &cli(),
        &["daemon", "stop", "--pid-file", path_str(&pid_file)],
        &[],
        false,
    );
    assert_eq!(stopped.code, 0, "stop failed: {}", stopped.stderr);
    assert!(
        stopped
            .stdout
            .contains(&format!("daemon stopped (pid={pid})"))
    );
    assert!(!pid_file.exists(), "stop removes the pid file");

    let after = run_with(
        &cli(),
        &["daemon", "status", "--pid-file", path_str(&pid_file)],
        &[],
        false,
    );
    assert_eq!(after.code, 0);
    assert!(
        after.stdout.contains("daemon is not running"),
        "{}",
        after.stdout
    );

    // A second stop finds nothing to stop.
    let twice = run_with(
        &cli(),
        &["daemon", "stop", "--pid-file", path_str(&pid_file)],
        &[],
        false,
    );
    assert_eq!(twice.code, 1);
    assert!(
        twice.stderr.contains("no pid file found"),
        "{}",
        twice.stderr
    );
}

/// A daemon that exits during startup is reported as a failure, with the log
/// file named, and no pid file is left pointing at it.
#[test]
fn daemon_start_reports_a_daemon_that_exits_during_startup() {
    if daemon_binary().is_none() {
        eprintln!("skipping: aletheia-daemon is not built next to aletheia");
        return;
    }
    let dir = TempDir::new().expect("tempdir");
    let data = dir.path().join("data");
    let pid_file = dir.path().join("daemon.pid");
    let log_file = dir.path().join("daemon.log");

    // No bootstrap key and no anonymous opt-in: the daemon refuses to start.
    let run = run_with(
        &cli(),
        &[
            "daemon",
            "start",
            "--pid-file",
            path_str(&pid_file),
            "--log-file",
            path_str(&log_file),
            "--port",
            &free_port().to_string(),
        ],
        &[("ALETHEIADB_DATA_DIR", data.as_path())],
        false,
    );
    assert_eq!(run.code, 1);
    assert!(
        run.stderr.contains("daemon exited during startup"),
        "{}",
        run.stderr
    );
    assert!(run.stderr.contains(path_str(&log_file)), "{}", run.stderr);
    assert!(!pid_file.exists(), "a failed start writes no pid file");
    let log = std::fs::read_to_string(&log_file).expect("daemon log");
    assert!(log.contains("authentication is required"), "{log}");
}

/// The log file is opened before the daemon is spawned; a path that cannot be
/// opened fails the start with that path named.
#[test]
fn daemon_start_rejects_an_unopenable_log_file() {
    if daemon_binary().is_none() {
        eprintln!("skipping: aletheia-daemon is not built next to aletheia");
        return;
    }
    let dir = TempDir::new().expect("tempdir");
    let pid_file = dir.path().join("daemon.pid");
    // A directory cannot be opened for appending.
    let log_dir = dir.path().join("log-is-a-dir");
    std::fs::create_dir(&log_dir).expect("mkdir");

    let run = run_with(
        &cli(),
        &[
            "daemon",
            "start",
            "--pid-file",
            path_str(&pid_file),
            "--log-file",
            path_str(&log_dir),
        ],
        &[],
        true,
    );
    assert_eq!(run.code, 1);
    assert!(
        run.stderr.contains("failed to open log file"),
        "{}",
        run.stderr
    );
    assert!(!pid_file.exists());
}

/// A copy of the CLI alone in a directory, with no server binary beside it.
fn lone_cli(dir: &Path) -> PathBuf {
    let bin_dir = dir.join("bin");
    std::fs::create_dir(&bin_dir).expect("mkdir bin");
    let exe = bin_dir.join("aletheia");
    std::fs::copy(cli(), &exe).expect("copy aletheia");
    exe
}

/// Without the server binary beside the CLI, start says how to install it, for
/// each surface, and touches nothing.
#[test]
fn daemon_start_names_the_install_command_for_a_missing_server_binary() {
    let dir = TempDir::new().expect("tempdir");
    let exe = lone_cli(dir.path());
    let pid_file = dir.path().join("daemon.pid");

    let unified = run_with(
        &exe,
        &["daemon", "start", "--pid-file", path_str(&pid_file)],
        &[],
        true,
    );
    assert_eq!(unified.code, 1);
    assert!(
        unified
            .stderr
            .contains("could not find 'aletheia-daemon' next to CLI binary"),
        "{}",
        unified.stderr
    );
    assert!(
        unified
            .stderr
            .contains("cargo install --path crates/aletheia-server")
    );

    let legacy = run_with(
        &exe,
        &[
            "daemon",
            "start",
            "--surface",
            "legacy",
            "--pid-file",
            path_str(&pid_file),
        ],
        &[],
        true,
    );
    assert_eq!(legacy.code, 1);
    assert!(
        legacy
            .stderr
            .contains("could not find 'aletheia-server' next to CLI binary"),
        "{}",
        legacy.stderr
    );
    assert!(legacy.stderr.contains("--features http-server"));
    assert!(!pid_file.exists());
}

/// A port that is not a u16 is rejected before anything else happens.
#[test]
fn daemon_start_rejects_an_invalid_port() {
    let dir = TempDir::new().expect("tempdir");
    let pid_file = dir.path().join("daemon.pid");
    let run = run_with(
        &cli(),
        &[
            "daemon",
            "start",
            "--pid-file",
            path_str(&pid_file),
            "--port",
            "99999",
        ],
        &[],
        true,
    );
    assert_eq!(run.code, 1);
    assert!(
        run.stderr.contains("invalid port '99999'"),
        "{}",
        run.stderr
    );
    assert!(!pid_file.exists());
}

/// A pid file whose parent cannot be created fails the start.
#[test]
fn daemon_start_reports_an_uncreatable_pid_directory() {
    let dir = TempDir::new().expect("tempdir");
    let blocker = dir.path().join("not-a-dir");
    std::fs::write(&blocker, b"file").expect("write blocker");
    let pid_file = blocker.join("daemon.pid");

    let run = run_with(
        &cli(),
        &["daemon", "start", "--pid-file", path_str(&pid_file)],
        &[],
        true,
    );
    assert_eq!(run.code, 1);
    assert!(
        run.stderr.contains("failed to create directory"),
        "{}",
        run.stderr
    );
}

/// `stop` refuses a pid file whose process is not the recorded daemon, and
/// leaves the pid file in place.
#[test]
fn daemon_stop_refuses_a_pid_that_is_not_the_daemon() {
    let dir = TempDir::new().expect("tempdir");
    let pid_file = dir.path().join("daemon.pid");
    // This test process is alive, but it is not aletheia-daemon.
    std::fs::write(
        &pid_file,
        format!(
            "{}\n/nonexistent/aletheia-daemon\n127.0.0.1\n18080\nunified\n",
            std::process::id()
        ),
    )
    .expect("write pid file");

    let run = run_with(
        &cli(),
        &["daemon", "stop", "--pid-file", path_str(&pid_file)],
        &[],
        false,
    );
    assert_eq!(run.code, 1);
    assert!(
        run.stderr.contains("refusing to stop pid"),
        "{}",
        run.stderr
    );
    assert!(pid_file.exists(), "a refused stop keeps the pid file");
}

/// Pid files that cannot be parsed are errors, not "not running".
#[test]
fn daemon_status_reports_a_malformed_pid_file() {
    let dir = TempDir::new().expect("tempdir");
    let cases: [(&str, &str); 3] = [
        ("", "missing pid line"),
        ("1234\n", "missing executable line"),
        ("not-a-pid\n/usr/bin/aletheia-daemon\n", "invalid pid"),
    ];
    for (content, expected) in cases {
        let pid_file = dir.path().join("daemon.pid");
        std::fs::write(&pid_file, content).expect("write pid file");
        let run = run_with(
            &cli(),
            &["daemon", "status", "--pid-file", path_str(&pid_file)],
            &[],
            false,
        );
        assert_eq!(run.code, 1, "{content:?}");
        assert!(run.stderr.contains(expected), "{content:?}: {}", run.stderr);
    }

    // A pid file path that is a directory cannot be read.
    let as_dir = dir.path().join("pid-dir");
    std::fs::create_dir(&as_dir).expect("mkdir");
    let run = run_with(
        &cli(),
        &["daemon", "status", "--pid-file", path_str(&as_dir)],
        &[],
        false,
    );
    assert_eq!(run.code, 1);
    assert!(
        run.stderr.contains("failed reading pid file"),
        "{}",
        run.stderr
    );
}

/// Without `aletheia-mcp` beside the CLI, the status JSON's client config
/// names the proxy binary bare, for `PATH` to resolve.
#[test]
fn daemon_status_json_falls_back_to_a_bare_proxy_name() {
    let dir = TempDir::new().expect("tempdir");
    let exe = lone_cli(dir.path());
    let pid_file = dir.path().join("daemon.pid");
    std::fs::write(
        &pid_file,
        "1\n/nonexistent/aletheia-daemon\n127.0.0.1\n18080\nunified\n",
    )
    .expect("write pid file");

    let run = run_with(
        &exe,
        &[
            "daemon",
            "status",
            "--pid-file",
            path_str(&pid_file),
            "--json",
        ],
        &[],
        false,
    );
    assert_eq!(run.code, 0, "{}", run.stderr);
    let report: serde_json::Value = serde_json::from_str(&run.stdout).expect("status JSON");
    assert_eq!(report["running"], false);
    assert_eq!(
        report["mcp_client_config"]["mcpServers"]["aletheiadb"]["command"],
        "aletheia-mcp"
    );
}

/// Unknown and missing daemon subcommands are usage errors.
#[test]
fn daemon_rejects_unknown_and_missing_subcommands() {
    let unknown = run_with(&cli(), &["daemon", "restart"], &[], false);
    assert_eq!(unknown.code, 1);
    assert!(
        unknown
            .stderr
            .contains("unknown daemon subcommand 'restart'"),
        "{}",
        unknown.stderr
    );
    let missing = run_with(&cli(), &["daemon"], &[], false);
    assert_eq!(missing.code, 1);
    assert!(
        missing
            .stderr
            .contains("usage: aletheia daemon <start|stop|status>"),
        "{}",
        missing.stderr
    );
}
