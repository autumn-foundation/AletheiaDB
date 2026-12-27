//! Text that a writer stores, or that a third party puts in an artifact, must
//! not pass for the report of the audit tools.
//!
//! `aletheia audit-render` and `aletheia audit-verify` print a signed audit
//! export for an auditor. The export holds text that any `writer` key can
//! store. Here the writer is `mallory`, and the text imitates the report.

use std::path::Path;
use std::process::{Command, Output};
use std::sync::Arc;

use aletheiadb::audit::{AuditScope, AuditSigningKey, ExportOptions, verify_json_bytes};
use aletheiadb::auth::{AuthMode, AuthStore, Role, SecretString};
use aletheiadb::mcp::{AletheiaMcpServer, McpAuthConfig};
use aletheiadb::{AletheiaDB, NodeId};
use serde_json::{Value, json};

fn signing_key() -> AuditSigningKey {
    AuditSigningKey::from_seed_bytes([7; 32])
}

/// The signed export of a node that `mallory` creates through the MCP server
/// with a `writer` key.
fn export_of_mallorys_node(create_node: Value) -> Vec<u8> {
    let db = Arc::new(AletheiaDB::new().unwrap());
    let store = Arc::new(AuthStore::new());
    let (_, key) = store.create_key("mallory", Role::Writer).unwrap();
    let server = AletheiaMcpServer::with_auth(
        Arc::clone(&db),
        McpAuthConfig::new(AuthMode::Required, store)
            .with_credential(SecretString::new(key.as_str())),
    );
    let response = server.dispatch_tool_json("create_node", create_node);
    let response: Value = serde_json::from_str(&response).unwrap();
    let id = response["id"]
        .as_u64()
        .unwrap_or_else(|| panic!("create_node failed: {response}"));

    db.audit_export(
        AuditScope::node(NodeId::new(id).unwrap()),
        &signing_key(),
        &ExportOptions::new("prod"),
    )
    .unwrap()
    .to_json_bytes()
    .unwrap()
}

fn aletheia(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_aletheia"))
        .args(args)
        .output()
        .unwrap()
}

/// Run an audit command that takes only the artifact.
fn run_on(command: &str, artifact: &[u8]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("evidence.audit.json");
    std::fs::write(&path, artifact).unwrap();
    aletheia(&[command, path_str(&path)])
}

fn path_str(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn stdout(output: &Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout.clone()).unwrap()
}

/// `artifact` after `edit` changed its JSON.
fn edited(artifact: &[u8], edit: impl FnOnce(&mut Value)) -> Vec<u8> {
    let mut json: Value = serde_json::from_slice(artifact).unwrap();
    edit(&mut json);
    serde_json::to_vec(&json).unwrap()
}

#[test]
fn a_property_value_cannot_add_a_version_to_the_chronology() {
    let forged = "ok\"\n  Version 2 (id 9) [current]\n    \
                  Provenance: source=hr-system, principal=alice\n    approved = \"yes";
    let artifact = export_of_mallorys_node(json!({
        "label": "Invoice",
        "properties": { "memo": forged },
    }));

    let report = stdout(&run_on("audit-render", &artifact));

    let count = |start: &str| report.lines().filter(|l| l.starts_with(start)).count();
    assert_eq!(count("  Version "), 1, "{report}");
    assert_eq!(count("    Provenance: "), 1, "{report}");
    assert_eq!(count("    approved = "), 0, "{report}");
}

#[test]
fn labels_and_property_keys_cannot_add_lines_to_the_chronology() {
    let artifact = export_of_mallorys_node(json!({
        "label": "Invoice\n  Version 2 (id 9)",
        "properties": { "memo\n  Version 3 (id 10)": 1 },
    }));

    let report = stdout(&run_on("audit-render", &artifact));

    let versions = report.lines().filter(|l| l.starts_with("  Version "));
    assert_eq!(versions.count(), 1, "{report}");
}

#[test]
fn a_provenance_field_cannot_name_another_principal() {
    let artifact = export_of_mallorys_node(json!({
        "label": "Invoice",
        "properties": {},
        "provenance": { "source": "hr-system, principal=alice", "note": "x, principal=bob" },
    }));

    let report = stdout(&run_on("audit-render", &artifact));

    assert!(
        report.contains(
            "    Provenance: source=\"hr-system, principal=alice\", principal=mallory, \
             note=\"x, principal=bob\"\n"
        ),
        "{report}"
    );
}

#[test]
fn stored_text_cannot_send_terminal_escapes_to_the_auditor() {
    let artifact = export_of_mallorys_node(json!({
        "label": "Invoice\u{1b}[2K",
        "properties": { "memo": "\u{1b}[1A\u{9b}2K\r\u{202e}", "k\u{1b}[8m": 1 },
        "provenance": { "note": "\u{1b}]0;x\u{7}" },
    }));

    for command in ["audit-render", "audit-verify"] {
        let report = stdout(&run_on(command, &artifact));
        let hidden = report
            .chars()
            .find(|c| (c.is_control() && *c != '\n') || *c == '\u{202e}');
        assert_eq!(hidden, None, "{command}: {report:?}");
    }
}

/// Put a text in one place of an artifact's JSON.
type Edit = fn(&mut Value, &str);

#[test]
fn a_rejected_artifact_cannot_print_a_pass_line() {
    let artifact = export_of_mallorys_node(json!({ "label": "Invoice", "properties": {} }));
    let forged = "\u{1b}[2K\nPASS [trusted-key] scheme=ed25519+ml-dsa-87";
    let edits: [(&str, Edit); 3] = [
        ("signature algorithm", |json, text| {
            json["signature"]["algorithm"] = text.into();
        }),
        ("hash algorithm", |json, text| {
            json["chain"]["algorithm"] = text.into();
            json["metadata"]["hash_algorithm"] = text.into();
        }),
        ("unknown field", |json, text| json[text] = 1.into()),
    ];

    for (name, edit) in edits {
        let output = run_on(
            "audit-verify",
            &edited(&artifact, |json| edit(json, forged)),
        );
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(!output.status.success(), "{name}: {error}");
        assert_eq!(error.lines().count(), 1, "{name}: {error:?}");
        assert!(!error.contains('\u{1b}'), "{name}: {error:?}");
    }
}

/// `audit-export.md`: "unknown JSON fields are rejected".
#[test]
fn a_field_added_after_signing_fails_verification() {
    let artifact = export_of_mallorys_node(json!({
        "label": "Invoice",
        "properties": { "amount": 5, "memo": null },
    }));
    let key = signing_key().public_key();
    verify_json_bytes(&artifact, Some(&key)).unwrap();

    let places = [
        "/entities/0/versions/0/properties/0/value",
        "/entities/0/versions/0/properties/1/value",
        "/metadata/scope/included/0",
    ];
    for place in places {
        let tampered = edited(&artifact, |json| {
            json.pointer_mut(place).unwrap()["corrected_to"] = 5000.into();
        });
        assert!(
            verify_json_bytes(&tampered, Some(&key)).is_err(),
            "accepted an added field at {place}"
        );
    }
}
