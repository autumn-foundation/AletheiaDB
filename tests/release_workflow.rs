use std::fs;
use std::path::Path;

/// The release workflow builds its assets with `cargo xtask release asset`,
/// whose commands live in `crates/xtask/src/release.rs`.
fn release_task_source() -> String {
    fs::read_to_string("crates/xtask/src/release.rs")
        .expect("the xtask release task should be readable")
}

fn release_workflow_source() -> String {
    fs::read_to_string(".github/workflows/release.yml")
        .expect("release workflow should be readable")
        .replace("\r\n", "\n")
}

#[test]
fn release_workflow_archives_real_cli_binary() {
    let workflow = fs::read_to_string(".github/workflows/release.yml")
        .expect("release workflow should be readable");
    assert!(
        workflow.contains("cargo xtask release asset"),
        "release assets should be built by the xtask release task"
    );

    // The build, the Windows .exe and the Unix archive all name this one
    // binary; the xtask unit tests check the archive commands.
    let task = release_task_source();
    assert!(
        task.contains(r#"pub const RELEASE_BIN: &str = "aletheia";"#),
        "the release build should build and archive the real aletheia CLI"
    );
    assert!(
        !workflow.contains("aletheiadb.exe") && !task.contains("aletheiadb.exe"),
        "release workflow must not archive the placeholder default binary"
    );
}

#[test]
fn release_workflow_does_not_mask_publish_failure() {
    let workflow = fs::read_to_string(".github/workflows/release.yml")
        .expect("release workflow should be readable");

    assert!(
        !workflow.contains("continue-on-error: true"),
        "crates.io publish failures must fail the release workflow"
    );
}

#[test]
fn release_workflow_uses_only_trusted_publishing() {
    let workflow = release_workflow_source();
    let (_, publish_job) = workflow
        .split_once("\n  publish-crate:\n")
        .expect("release workflow should define a publish-crate job");
    let (authenticate, upload) = publish_job
        .split_once("      - name: Publish to crates.io\n")
        .expect("the publish job should have an upload step");

    assert!(
        !workflow.contains("secrets.CARGO_REGISTRY_TOKEN"),
        "the release must not use a stored Cargo token"
    );
    let auth_commit = authenticate
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("uses: rust-lang/crates-io-auth-action@")
        })
        .and_then(|reference| reference.split_whitespace().next())
        .expect("authenticate with the official crates.io action");
    assert_eq!(auth_commit.len(), 40, "pin the auth action to its commit");
    assert!(auth_commit.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert!(authenticate.contains("id: crates-io-auth"));
    assert!(!authenticate.contains("CARGO_REGISTRY_TOKEN:"));
    assert!(upload.contains("CARGO_REGISTRY_TOKEN: ${{ steps.crates-io-auth.outputs.token }}"));
    assert!(upload.contains("run: cargo xtask release publish"));
    assert_eq!(
        workflow.matches("CARGO_REGISTRY_TOKEN:").count(),
        1,
        "only the upload step should receive the short-lived credential"
    );
}

#[test]
fn only_the_tagged_crate_job_can_request_oidc() {
    let workflow = release_workflow_source();
    let (other_jobs, publish_job) = workflow
        .split_once("\n  publish-crate:\n")
        .expect("release workflow should define a publish-crate job");

    assert!(!other_jobs.contains("id-token: write"));
    assert!(!other_jobs.contains("crates-io-auth-action"));
    assert_eq!(workflow.matches("id-token: write").count(), 1);
    assert!(publish_job.contains("environment: crates-io"));
    assert!(publish_job.contains("needs: build-release"));
    assert!(
        publish_job
            .contains("if: github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')"),
        "a workflow dispatch must not publish a crate"
    );
    assert!(publish_job.contains("contents: read"));
    assert!(publish_job.contains("id-token: write"));
    assert!(!publish_job.contains("contents: write"));
    assert!(publish_job.contains("persist-credentials: false"));
}

/// The preflight checks that remain must precede the public release.
#[test]
fn release_workflow_preflight_gates_the_public_release() {
    let workflow = fs::read_to_string(".github/workflows/release.yml")
        .expect("release workflow should be readable");

    let preflight = workflow
        .find("  preflight:")
        .expect("release workflow should define a preflight job");
    let create_release = workflow
        .find("  create-release:")
        .expect("release workflow should define a create-release job");
    assert!(
        preflight < create_release,
        "preflight must be declared before create-release so the version and \
         changelog checks gate the public release"
    );
    assert!(
        workflow.contains("needs: preflight"),
        "at least one job should depend on preflight, or it gates nothing"
    );
}

/// A tag whose version disagrees with `Cargo.toml` would publish the wrong
/// version to crates.io, which cannot be undone.
#[test]
fn release_workflow_verifies_tag_matches_crate_version() {
    let workflow = fs::read_to_string(".github/workflows/release.yml")
        .expect("release workflow should be readable");

    assert!(
        workflow.contains("Verify the tag matches the crate version"),
        "the release workflow must refuse a tag that disagrees with Cargo.toml"
    );
    assert!(
        workflow.contains("cargo xtask release publish"),
        "the publish job should publish through the xtask release task"
    );
    assert!(
        release_task_source().contains(r#"["publish", "--locked"]"#),
        "release publishes should use the committed Cargo.lock"
    );
}

/// The version in `Cargo.toml` must have a matching, dated `CHANGELOG.md`
/// section — otherwise a tag cuts a release with no release notes.
#[test]
fn changelog_documents_the_current_crate_version() {
    let manifest = fs::read_to_string("Cargo.toml").expect("Cargo.toml should be readable");
    let version = manifest
        .lines()
        .find_map(|line| line.strip_prefix("version = "))
        .map(|v| v.trim().trim_matches('"').to_string())
        .expect("Cargo.toml should declare a package version");

    let changelog = fs::read_to_string("CHANGELOG.md").expect("CHANGELOG.md should be readable");
    let heading = format!("## [{version}] - ");
    assert!(
        changelog.contains(&heading),
        "CHANGELOG.md is missing a dated '## [{version}] - <date>' section; \
         release notes must land before the release is tagged"
    );

    // The released section must precede older ones, and `[Unreleased]` must not
    // be carrying entries that belong in the release being cut.
    let unreleased = changelog
        .find("## [Unreleased]")
        .expect("CHANGELOG.md should keep an [Unreleased] section");
    let released = changelog
        .find(&heading)
        .expect("release heading was just asserted to exist");
    assert!(
        unreleased < released,
        "[Unreleased] should sit above the most recent released section"
    );
}

#[test]
fn package_does_not_ship_placeholder_default_binary() {
    let main_path = Path::new("src/main.rs");
    if main_path.exists() {
        let main_rs = fs::read_to_string(main_path).expect("src/main.rs should be readable");
        assert!(
            !main_rs.contains("Hello, world!"),
            "default package binary must not be the Cargo hello-world template"
        );
    }
}

/// The release body comes from this version's `CHANGELOG.md` section.
/// `git-cliff --current` failed the v0.3.0 release because `python-v0.3.0`
/// tags the same commit, and it drops every non-conventional commit title.
#[test]
fn release_notes_come_from_the_changelog_section() {
    let workflow = fs::read_to_string(".github/workflows/release.yml")
        .expect("release workflow should be readable");

    assert!(
        !workflow.contains("git-cliff --config") && !workflow.contains("tool: git-cliff"),
        "the release body must not depend on git-cliff resolving the tag"
    );
    assert!(
        workflow.contains("Extract the release notes from CHANGELOG.md"),
        "the release body should be the CHANGELOG.md section the preflight checked"
    );
}
