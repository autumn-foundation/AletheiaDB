//! Release checks and assets: the tag agrees with `Cargo.toml`, the release
//! notes exist, the binaries are archived, and crates.io gets the crate.

use std::path::Path;

use anyhow::{Context, Result, bail};
use smop::sh;

use crate::gha;

pub mod compat;
pub mod edge;

/// The `[package]` version of the manifest text.
///
/// # Errors
///
/// Returns an error for malformed TOML or a manifest with no package version.
pub fn package_version(manifest: &str) -> Result<String> {
    let table: toml::Table = manifest.parse().context("Cargo.toml is not valid TOML")?;
    table
        .get("package")
        .and_then(|p| p.get("version"))
        .and_then(toml::Value::as_str)
        .map(str::to_owned)
        .context("Could not read the package version from Cargo.toml.")
}

/// The version a tag names: `v0.4.0` -> `0.4.0`.
#[must_use]
pub fn tag_version(tag: &str) -> &str {
    let tag = tag.strip_prefix("refs/tags/").unwrap_or(tag);
    tag.strip_prefix('v').unwrap_or(tag)
}

/// Check that `tag` names the crate version in `manifest`. A mismatch would
/// publish the wrong version, which cannot be undone.
///
/// # Errors
///
/// Returns an error describing the mismatch.
pub fn check_tag(tag: &str, manifest: &str) -> Result<()> {
    let want = tag_version(tag);
    let have = package_version(manifest)?;
    println!("tag={want} crate={have}");
    if want != have {
        bail!(
            "Tag {tag} implies version {want} but Cargo.toml declares {have}. \
             Bump Cargo.toml (and CHANGELOG.md) to match the tag, or retag."
        );
    }
    Ok(())
}

/// The body of `version`'s `## [version]` section in `changelog`, or `None`
/// when there is no such section.
#[must_use]
pub fn changelog_section(changelog: &str, version: &str) -> Option<String> {
    let heading = format!("## [{version}]");
    let mut lines = changelog.lines();
    lines.by_ref().find(|l| l.starts_with(&heading))?;
    let body: Vec<&str> = lines.take_while(|l| !l.starts_with("## [")).collect();
    Some(body.join("\n") + "\n")
}

/// The release notes for `tag`: its non-empty `CHANGELOG.md` section.
///
/// # Errors
///
/// Returns an error when the section is missing or empty: release notes
/// must be written before tagging.
pub fn release_notes(tag: &str, changelog: &str) -> Result<String> {
    let version = tag_version(tag);
    let Some(notes) = changelog_section(changelog, version) else {
        bail!(
            "CHANGELOG.md has no '## [{version}]' section. Release notes must be written before tagging."
        );
    };
    if notes.trim().is_empty() {
        bail!("The CHANGELOG.md section for {version} is empty.");
    }
    Ok(notes)
}

/// The tag of this run: the explicit one, `$RELEASE_TAG`, or `$GITHUB_REF_NAME`.
///
/// # Errors
///
/// Returns an error when none is set.
pub fn resolve_tag(explicit: Option<&str>) -> Result<String> {
    explicit
        .map(str::to_owned)
        .or_else(|| std::env::var("RELEASE_TAG").ok())
        .or_else(|| std::env::var("GITHUB_REF_NAME").ok())
        .filter(|t| !t.is_empty())
        .context("no release tag: pass --tag or set RELEASE_TAG")
}

/// Preflight: the tag matches the crate version and the notes exist.
///
/// # Errors
///
/// Returns an error for either failed check.
pub fn preflight(root: &Path, tag: &str) -> Result<()> {
    let manifest = smop::fs::read_string(root.join("Cargo.toml"))?;
    check_tag(tag, &manifest)?;
    let changelog = smop::fs::read_string(root.join("CHANGELOG.md"))?;
    release_notes(tag, &changelog)?;
    println!("CHANGELOG.md has a section for {}", tag_version(tag));
    Ok(())
}

/// Extract the notes for `tag` and set them as the `changelog` step output.
///
/// # Errors
///
/// As [`release_notes`], or when the output cannot be written.
pub fn notes(root: &Path, tag: &str) -> Result<()> {
    let changelog = smop::fs::read_string(root.join("CHANGELOG.md"))?;
    let notes = release_notes(tag, &changelog)?;
    gha::set_output("changelog", &notes)
}

/// The `(target, archive name)` of every CLI archive a release ships. The
/// `build-release` matrix of release.yml and the `binaries` matrix of
/// edge.yml list exactly these.
pub const RELEASE_TARGETS: [(&str, &str); 4] = [
    ("x86_64-unknown-linux-gnu", "aletheiadb-linux-x86_64"),
    ("x86_64-pc-windows-msvc", "aletheiadb-windows-x86_64"),
    ("x86_64-apple-darwin", "aletheiadb-macos-x86_64"),
    ("aarch64-apple-darwin", "aletheiadb-macos-arm64"),
];

/// Check `(target, name)` is one of [`RELEASE_TARGETS`], so a workflow
/// cannot ship an archive under a name the other release channel lacks.
///
/// # Errors
///
/// Returns an error naming the known targets.
pub fn check_release_target(target: &str, name: &str) -> Result<()> {
    if RELEASE_TARGETS.contains(&(target, name)) {
        return Ok(());
    }
    bail!(
        "{target} as {name} is not a release target; RELEASE_TARGETS in \
         crates/xtask/src/release.rs lists {RELEASE_TARGETS:?}"
    )
}

/// The binary a release ships: the `aletheia` CLI, never the package's
/// placeholder default binary.
pub const RELEASE_BIN: &str = "aletheia";

/// The archive file name and the command that makes it, for `target`'s
/// [`RELEASE_BIN`].
#[must_use]
pub fn archive_plan(target: &str, name: &str) -> (String, Vec<String>) {
    let release_dir = format!("target/{target}/release");
    if target.contains("windows") {
        let archive = format!("{name}.zip");
        let cmd = vec![
            "7z".to_owned(),
            "a".to_owned(),
            archive.clone(),
            format!("./{release_dir}/{RELEASE_BIN}.exe"),
        ];
        (archive, cmd)
    } else {
        let archive = format!("{name}.tar.gz");
        let cmd = vec![
            "tar".to_owned(),
            "czf".to_owned(),
            archive.clone(),
            "-C".to_owned(),
            release_dir,
            RELEASE_BIN.to_owned(),
        ];
        (archive, cmd)
    }
}

/// The newest glibc `(major, minor)` that the Linux archive may need. It is the
/// one of the runner that builds it, Ubuntu 24.04. A binary does not start on a
/// system with an older glibc than it needs.
pub const MAX_GLIBC: (u32, u32) = (2, 39);

/// Check that a binary needs no newer glibc than [`MAX_GLIBC`]. `symbols` is the
/// output of `objdump -T`.
///
/// # Errors
///
/// Returns an error when the output names no glibc version, or a newer one.
pub fn check_glibc(symbols: &str) -> Result<()> {
    let needed = symbols
        .split("GLIBC_")
        .skip(1)
        .filter_map(|rest| {
            let end = rest.find(|c: char| !c.is_ascii_digit() && c != '.');
            let mut parts = rest[..end.unwrap_or(rest.len())].split('.');
            Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
        })
        .max()
        .context("objdump shows no glibc version for the binary")?;
    let (major, minor): (u32, u32) = needed;
    if needed > MAX_GLIBC {
        bail!(
            "the binary needs glibc {major}.{minor}, and {}.{} is the newest allowed: build it on \
             an older system",
            MAX_GLIBC.0,
            MAX_GLIBC.1
        );
    }
    println!("the binary needs glibc {major}.{minor}");
    Ok(())
}

/// Build [`RELEASE_BIN`] for `target` and archive it as
/// `name`. Sets the `archive` step output to the archive's file name.
///
/// # Errors
///
/// Returns an error when the pair is not in [`RELEASE_TARGETS`], or the
/// build or the archiver fails, or a Linux binary needs a newer glibc than
/// [`MAX_GLIBC`].
pub fn build_asset(root: &Path, target: &str, name: &str) -> Result<()> {
    check_release_target(target, name)?;
    sh::cargo()
        .args([
            "build",
            "--release",
            "--bin",
            RELEASE_BIN,
            "--target",
            target,
        ])
        .dir(root)
        .echo()
        .run()?;
    if target.ends_with("linux-gnu") {
        let binary = format!("target/{target}/release/{RELEASE_BIN}");
        let symbols = sh::cmd("objdump")
            .args(["-T", &binary])
            .dir(root)
            .output()?;
        check_glibc(&symbols)?;
    }
    let (archive, cmd) = archive_plan(target, name);
    sh::cmd(&cmd[0]).args(&cmd[1..]).dir(root).echo().run()?;
    gha::set_output("archive", &archive)
}

fn check_token(token: Option<&str>) -> Result<()> {
    if token.is_none_or(|t| t.trim().is_empty()) {
        bail!(
            "Trusted Publishing did not supply a CARGO_REGISTRY_TOKEN. Check the crates.io authentication step."
        );
    }
    Ok(())
}

/// Publish the crate with the committed lockfile and the token that the
/// release workflow obtains from crates.io. Require the environment token
/// so Cargo cannot fall back to a saved credential.
///
/// # Errors
/// Returns an error when the token is missing or `cargo publish` fails.
pub fn publish(root: &Path) -> Result<()> {
    check_token(std::env::var("CARGO_REGISTRY_TOKEN").ok().as_deref())?;
    sh::cargo()
        .args(["publish", "--locked"])
        .dir(root)
        .echo()
        .run()
}

/// The tags `git describe` may name as the last release: `v0.5.0`, never
/// `edge` or `python-v0.5.0`.
pub const STABLE_TAG_GLOB: &str = "v[0-9]*";

/// The bump a release needs. `auto` reads the commits since the last tag:
/// a breaking change is `major`, a `feat` is `minor`, anything else `patch`.
/// With no tag yet, `auto` is `minor`.
#[must_use]
pub fn decide_bump(
    requested: &str,
    last_tag: Option<&str>,
    breaking: bool,
    feature: bool,
) -> String {
    if requested != "auto" {
        return requested.to_owned();
    }
    match last_tag {
        None => "minor",
        Some(_) if breaking => "major",
        Some(_) if feature => "minor",
        Some(_) => "patch",
    }
    .to_owned()
}

fn git_log_matches(root: &Path, range: &str, patterns: &[&str]) -> Result<bool> {
    let mut cmd = sh::cmd("git").args(["log", range]).dir(root);
    for p in patterns {
        cmd = cmd.arg(format!("--grep={p}"));
    }
    Ok(!cmd.output()?.trim().is_empty())
}

/// The newest stable `v*` tag reachable from HEAD, if any. The rolling
/// `edge` tag and `python-v*` tags are never the last release.
///
/// # Errors
///
/// Returns an error when git cannot be run.
pub fn last_stable_tag(root: &Path) -> Result<Option<String>> {
    let out = sh::cmd("git")
        .args([
            "describe",
            "--tags",
            "--abbrev=0",
            "--match",
            STABLE_TAG_GLOB,
        ])
        .dir(root)
        .capture()?;
    Ok(out
        .success()
        .then(|| out.stdout().trim().to_owned())
        .filter(|t| !t.is_empty()))
}

/// Work out the bump for `requested` and set the `bump_type` output.
///
/// # Errors
///
/// Returns an error when git fails or the output cannot be written.
pub fn bump_type(root: &Path, requested: &str) -> Result<String> {
    let last_tag = last_stable_tag(root)?;
    let (breaking, feature) = match (&last_tag, requested) {
        (Some(tag), "auto") => {
            let range = format!("{tag}..HEAD");
            (
                git_log_matches(root, &range, &["BREAKING CHANGE", "!:"])?,
                git_log_matches(root, &range, &["^feat"])?,
            )
        }
        _ => (false, false),
    };
    let bump = decide_bump(requested, last_tag.as_deref(), breaking, feature);
    println!("Determined bump type: {bump}");
    gha::set_output("bump_type", &bump)?;
    Ok(bump)
}

/// Print the crate version and set it as the `version` output.
///
/// # Errors
///
/// Returns an error when `Cargo.toml` cannot be read.
pub fn version(root: &Path, key: &str) -> Result<String> {
    let v = package_version(&smop::fs::read_string(root.join("Cargo.toml"))?)?;
    gha::set_output(key, &v)?;
    Ok(v)
}

#[cfg(test)]
mod tests;
