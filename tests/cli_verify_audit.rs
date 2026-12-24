//! End-to-end tests for the `aletheia verify` and `aletheia audit-*` CLI
//! subcommands (`src/bin/aletheia.rs`).
//!
//! `verify` checks the provenance hash chain of a database opened through
//! `ALETHEIADB_CONFIG` (Issue #3351). `audit-keygen` / `audit-export` /
//! `audit-verify` / `audit-render` produce and check a signed, portable
//! history of one entity (Issue #3358). Each test runs the real binary in its
//! own process against its own `TempDir`.

#![cfg(all(feature = "config-toml", feature = "audit-export", feature = "serde"))]

use std::path::{Path, PathBuf};
use std::process::Command;

use aletheiadb::config::durable_config_for_data_dir;
use aletheiadb::provenance_chain::ChainConfig;
use tempfile::TempDir;

struct CliRun {
    code: i32,
    stdout: String,
    stderr: String,
}

/// Run the binary with exactly the given `ALETHEIADB_*` variables set.
fn run(args: &[&str], env: &[(&str, &Path)]) -> CliRun {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aletheia"));
    cmd.args(args);
    cmd.env_remove("ALETHEIADB_CONFIG");
    cmd.env_remove("ALETHEIADB_DATA_DIR");
    for (key, value) in env {
        cmd.env(key, value);
    }
    let output = cmd.output().expect("failed to spawn aletheia binary");
    CliRun {
        code: output.status.code().expect("process terminated by signal"),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn ok(run: CliRun) -> CliRun {
    assert_eq!(
        run.code, 0,
        "expected exit 0; stdout={:?} stderr={:?}",
        run.stdout, run.stderr
    );
    run
}

fn json(out: &str) -> serde_json::Value {
    serde_json::from_str(out.trim()).unwrap_or_else(|e| panic!("stdout not JSON ({e}): {out:?}"))
}

/// A durable database under a temp dir with the provenance chain enabled,
/// opened by the CLI through a TOML config.
struct ChainDb {
    dir: TempDir,
    config: PathBuf,
}

impl ChainDb {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let mut config = durable_config_for_data_dir(dir.path().join("data"));
        config.chain = ChainConfig::enabled();
        let path = dir.path().join("aletheia.toml");
        config.to_toml_file(&path).unwrap();
        Self { dir, config: path }
    }

    fn run(&self, args: &[&str]) -> CliRun {
        run(args, &[("ALETHEIADB_CONFIG", &self.config)])
    }

    fn create_node(&self, name: &str) -> u64 {
        let props = format!(r#"{{"name":"{name}"}}"#);
        let out = ok(self.run(&["node", "create", "Person", "--properties", &props]));
        json(&out.stdout)["node_id"].as_u64().expect("node_id")
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
}

// ============================================================================
// aletheia verify
// ============================================================================

#[test]
fn verify_passes_over_the_full_chain_and_one_entity() {
    let db = ChainDb::new();
    let id = db.create_node("Alice");
    db.create_node("Bob");

    let full = ok(db.run(&["verify"]));
    assert!(
        full.stdout.contains("PASS (scope: full)"),
        "{}",
        full.stdout
    );

    let full = json(&ok(db.run(&["verify", "--json"])).stdout);
    assert_eq!(full["scope"], "full");
    assert_eq!(full["passed"], true);
    assert!(full["transactions_checked"].as_u64().unwrap() >= 2);

    let spec = format!("node:{id}");
    let entity = json(&ok(db.run(&["verify", "--entity", &spec, "--json"])).stdout);
    assert_eq!(entity["scope"], "entity");
    assert_eq!(entity["passed"], true);
}

/// An exported head anchors later checks: the chain after more writes still
/// extends it (append-only), which `--against` proves.
#[test]
fn verify_exports_a_head_and_checks_later_growth_against_it() {
    let db = ChainDb::new();
    db.create_node("Alice");
    let head = db.path("head.json");
    let head_str = head.to_str().unwrap();

    let export = json(&ok(db.run(&["verify", "--export-head", head_str, "--json"])).stdout);
    assert_eq!(export["ok"], true);
    let anchored_seq = export["seq"].as_u64().unwrap();
    let human = ok(db.run(&["verify", "--export-head", head_str]));
    assert!(
        human.stdout.contains("Exported chain head anchor"),
        "{}",
        human.stdout
    );

    db.create_node("Bob");
    let against = json(&ok(db.run(&["verify", "--against", head_str, "--json"])).stdout);
    assert_eq!(against["scope"], "anchor");
    assert_eq!(against["passed"], true);
    assert!(against["head_seq"].as_u64().unwrap() > anchored_seq);
}

#[test]
fn verify_against_a_missing_or_malformed_anchor_fails() {
    let db = ChainDb::new();
    db.create_node("Alice");

    let missing = db.run(&[
        "verify",
        "--against",
        db.path("none.json").to_str().unwrap(),
    ]);
    assert_ne!(missing.code, 0);
    assert!(
        missing.stderr.contains("failed to read chain head"),
        "{}",
        missing.stderr
    );

    let bad = db.path("bad.json");
    std::fs::write(&bad, b"{\"not\":\"a head\"}").unwrap();
    let malformed = db.run(&["verify", "--against", bad.to_str().unwrap()]);
    assert_ne!(malformed.code, 0);
    assert!(
        malformed
            .stderr
            .contains("is not a valid exported chain head"),
        "{}",
        malformed.stderr
    );
}

#[test]
fn verify_export_head_to_an_unwritable_path_fails() {
    let db = ChainDb::new();
    db.create_node("Alice");
    let target = db.path("missing-dir").join("head.json");
    let out = db.run(&["verify", "--export-head", target.to_str().unwrap()]);
    assert_ne!(out.code, 0);
    assert!(
        out.stderr.contains("failed to write chain head"),
        "{}",
        out.stderr
    );
}

/// Opening by data dir alone leaves the chain off; `verify` says how to turn
/// it on instead of reporting a vacuous pass.
#[test]
fn verify_without_a_chain_fails_with_the_config_hint() {
    let dir = TempDir::new().unwrap();
    let out = run(&["verify"], &[("ALETHEIADB_DATA_DIR", dir.path())]);
    assert_ne!(out.code, 0);
    assert!(out.stderr.contains("[chain]"), "{}", out.stderr);
    assert!(out.stderr.contains("ALETHEIADB_CONFIG"), "{}", out.stderr);
}

// ============================================================================
// aletheia audit-*
// ============================================================================

/// keygen, export, verify and render one node's signed history.
struct AuditFixture {
    dir: TempDir,
    key: PathBuf,
    artifact: PathBuf,
    public_key: String,
    node_id: u64,
}

impl AuditFixture {
    fn new(extra_export_args: &[&str]) -> Self {
        let dir = TempDir::new().unwrap();
        let key = dir.path().join("audit.key");
        let artifact = dir.path().join("audit.json");
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let env = [("ALETHEIADB_DATA_DIR", data.as_path())];

        let keygen = json(&ok(run(&["audit-keygen", key.to_str().unwrap()], &env)).stdout);
        assert_eq!(keygen["ok"], true);
        let public_key = keygen["public_key"].as_str().unwrap().to_string();

        let created = ok(run(
            &[
                "node",
                "create",
                "Person",
                "--properties",
                r#"{"name":"Alice","ssn":"123"}"#,
            ],
            &env,
        ));
        let node_id = json(&created.stdout)["node_id"].as_u64().unwrap();
        let id = node_id.to_string();

        let mut args = vec![
            "audit-export",
            "node",
            id.as_str(),
            "--key",
            key.to_str().unwrap(),
            "--out",
            artifact.to_str().unwrap(),
        ];
        args.extend_from_slice(extra_export_args);
        let export = json(&ok(run(&args, &env)).stdout);
        assert_eq!(export["ok"], true);
        assert_eq!(export["entity_count"], 1);
        assert_eq!(export["public_key"].as_str(), Some(public_key.as_str()));

        Self {
            dir,
            key,
            artifact,
            public_key,
            node_id,
        }
    }

    fn artifact(&self) -> &str {
        self.artifact.to_str().unwrap()
    }
}

#[test]
fn audit_export_verifies_offline_with_and_without_a_trusted_key() {
    let fx = AuditFixture::new(&[]);

    let untrusted = ok(run(&["audit-verify", fx.artifact()], &[]));
    assert!(
        untrusted.stdout.contains("entity summary"),
        "{}",
        untrusted.stdout
    );
    assert!(
        untrusted.stdout.contains("self-asserted"),
        "{}",
        untrusted.stdout
    );

    let trusted = ok(run(
        &[
            "audit-verify",
            fx.artifact(),
            "--public-key",
            &fx.public_key,
        ],
        &[],
    ));
    assert!(
        !trusted.stdout.contains("self-asserted"),
        "{}",
        trusted.stdout
    );

    let rendered = ok(run(&["audit-render", fx.artifact()], &[]));
    assert!(rendered.stdout.contains("Alice"), "{}", rendered.stdout);
}

#[test]
fn audit_verify_rejects_another_signer_and_a_tampered_artifact() {
    let fx = AuditFixture::new(&[]);

    let other_key = fx.dir.path().join("other.key");
    let other = json(&ok(run(&["audit-keygen", other_key.to_str().unwrap()], &[])).stdout);
    let wrong = run(
        &[
            "audit-verify",
            fx.artifact(),
            "--public-key",
            other["public_key"].as_str().unwrap(),
        ],
        &[],
    );
    assert_ne!(wrong.code, 0);
    assert!(
        wrong.stderr.contains("VERIFICATION FAILED"),
        "{}",
        wrong.stderr
    );

    let text = std::fs::read_to_string(&fx.artifact).unwrap();
    assert!(text.contains("Alice"));
    std::fs::write(&fx.artifact, text.replace("Alice", "Mallory")).unwrap();
    let tampered = run(&["audit-verify", fx.artifact()], &[]);
    assert_ne!(tampered.code, 0);
    assert!(
        tampered.stderr.contains("VERIFICATION FAILED"),
        "{}",
        tampered.stderr
    );
}

#[test]
fn audit_export_redacts_requested_keys_and_still_verifies() {
    let fx = AuditFixture::new(&["--redact", "ssn, ", "--db-id", "prod-1"]);
    let text = std::fs::read_to_string(&fx.artifact).unwrap();
    assert!(!text.contains("\"123\""), "redacted value leaked: {text}");
    assert!(text.contains("prod-1"));

    let verified = ok(run(
        &[
            "audit-verify",
            fx.artifact(),
            "--public-key",
            &fx.public_key,
        ],
        &[],
    ));
    assert!(
        verified.stdout.contains("redacted keys: ssn"),
        "{}",
        verified.stdout
    );
}

#[test]
fn audit_keygen_refuses_to_overwrite_a_key() {
    let fx = AuditFixture::new(&[]);
    let before = std::fs::read(&fx.key).unwrap();
    let again = run(&["audit-keygen", fx.key.to_str().unwrap()], &[]);
    assert_ne!(again.code, 0);
    assert!(
        again.stderr.contains("refusing to overwrite"),
        "{}",
        again.stderr
    );
    assert_eq!(
        std::fs::read(&fx.key).unwrap(),
        before,
        "the key is untouched"
    );
}

#[test]
fn audit_commands_report_usage_and_bad_input() {
    let fx = AuditFixture::new(&[]);
    let id = fx.node_id.to_string();
    let key = fx.key.to_str().unwrap();
    let out = fx.dir.path().join("x.json");
    let out = out.to_str().unwrap();

    let cases: Vec<(Vec<&str>, &str)> = vec![
        (vec!["audit-keygen"], "usage: aletheia audit-keygen"),
        (vec!["audit-export"], "usage: aletheia audit-export"),
        (vec!["audit-export", "node", &id, "--key", key], "usage"),
        (
            vec!["audit-export", "vertex", &id, "--key", key, "--out", out],
            "unknown entity kind 'vertex'",
        ),
        (
            vec![
                "audit-export",
                "node",
                &id,
                "--key",
                "/no/such.key",
                "--out",
                out,
            ],
            "failed to load signing key",
        ),
        (vec!["audit-verify"], "usage: aletheia audit-verify"),
        (
            vec!["audit-verify", "/no/such.json"],
            "failed to read artifact",
        ),
        (
            vec!["audit-verify", fx.artifact(), "--public-key", "zz"],
            "invalid --public-key",
        ),
        (vec!["audit-render"], "usage: aletheia audit-render"),
        (
            vec!["audit-render", "/no/such.json"],
            "failed to read artifact",
        ),
        (vec!["audit-render", key], "failed to parse artifact"),
    ];
    for (args, needle) in cases {
        let r = run(&args, &[]);
        assert_ne!(r.code, 0, "{args:?} must fail");
        assert!(r.stderr.contains(needle), "{args:?}: {}", r.stderr);
    }
}

#[test]
fn audit_export_of_an_edge_covers_its_history() {
    let dir = TempDir::new().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let env = [("ALETHEIADB_DATA_DIR", data.as_path())];
    let key = dir.path().join("k");
    ok(run(&["audit-keygen", key.to_str().unwrap()], &env));

    let a = json(&ok(run(&["node", "create", "P"], &env)).stdout)["node_id"]
        .as_u64()
        .unwrap()
        .to_string();
    let b = json(&ok(run(&["node", "create", "P"], &env)).stdout)["node_id"]
        .as_u64()
        .unwrap()
        .to_string();
    let edge = json(&ok(run(&["edge", "create", &a, &b, "KNOWS"], &env)).stdout);
    let edge_id = edge["edge_id"].as_u64().expect("edge_id").to_string();

    let artifact = dir.path().join("edge.json");
    let export = json(
        &ok(run(
            &[
                "audit-export",
                "edge",
                &edge_id,
                "--key",
                key.to_str().unwrap(),
                "--out",
                artifact.to_str().unwrap(),
            ],
            &env,
        ))
        .stdout,
    );
    assert_eq!(export["entity_count"], 1);
    ok(run(&["audit-verify", artifact.to_str().unwrap()], &[]));
}

/// With no database configured, `audit-export` names the missing variable
/// instead of "entity has no exportable history" for an id the user created
/// in a database it never opened (Wayfinder error-path audit, 2026-12-21).
#[test]
fn audit_export_without_a_database_names_the_missing_variable() {
    let dir = TempDir::new().unwrap();
    let key = dir.path().join("audit.key");
    ok(run(&["audit-keygen", key.to_str().unwrap()], &[]));
    let artifact = dir.path().join("a.json");
    let out = run(
        &[
            "audit-export",
            "node",
            "0",
            "--key",
            key.to_str().unwrap(),
            "--out",
            artifact.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(out.code, 1, "stderr={}", out.stderr);
    assert!(out.stderr.contains("ALETHEIADB_DATA_DIR"), "{}", out.stderr);
    assert!(
        !out.stderr.contains("no exportable history"),
        "{}",
        out.stderr
    );
    assert!(!artifact.exists());
}
