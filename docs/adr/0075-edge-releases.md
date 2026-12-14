# ADR-0075: Rolling Edge Prerelease of Trunk

**Status:** Accepted
**Date:** 2026-12-14
**Deciders:** AletheiaDB Core Team
**Categories:** devops, build
**Related:** [ADR-0074](0074-ci-on-xtask.md)

## Context

A stable release is cut by hand: a `release: vX.Y.Z` PR, then a `vX.Y.Z` tag
(release.yml: GitHub release, four CLI archives, crates.io) and a
`python-vX.Y.Z` tag (python-wheels.yml: PyPI). Between releases there is no
build of trunk to try. Users who want a fix that has merged must build from
source, and the Python SDK cannot be tried at all without a Rust toolchain
and maturin.

Constraints:

- crates.io publishing stays manual. No crates.io token is stored as a
  repository secret, and an edge build must not publish to a registry.
- Two tags on one commit once failed the stable release workflow (the v0.3.0
  run, at `git-cliff --current`). Edge tags must not affect the stable path.
- CI logic lives in `crates/xtask` (ADR-0074).

## Decision

### D1. One rolling `edge` prerelease

`.github/workflows/edge.yml` keeps a single GitHub release tagged `edge`.
Each run that publishes deletes the old release and tag and creates both again
at the new trunk commit. The release is a prerelease and is never marked
"latest", so the stable release stays the default download.

A single rolling release, not one per build, because:

- Assets keep the stable names (`aletheiadb-linux-x86_64.tar.gz`, …), so
  `releases/download/edge/<asset>` is a fixed URL for the newest build.
- Releases and tags do not pile up, and there is nothing to prune.

The cost is that an edge build is not kept. Anyone who needs a fixed build
uses a stable release.

### D2. Daily, and only for a new commit

The workflow runs daily at 06:00 UTC and on demand (`workflow_dispatch`, with
`force` to rebuild the same commit). `cargo xtask release edge plan` compares
trunk HEAD with the commit the remote `edge` tag points at and skips the build
when they match. A build is four CLI targets and six wheel jobs, too much to
run on every merge to trunk. It builds trunk only, even when dispatched from a
branch.

### D3. Stamped prerelease versions

Before building, `cargo xtask release edge stamp` rewrites the version in
`Cargo.toml`, `python/Cargo.toml` and `python/pyproject.toml` in the CI
checkout (never committed):

| Trunk | Cargo (SemVer) | Python (PEP 440) |
|-------|----------------|------------------|
| `0.5.0` | `0.5.1-edge.20261214181723+g331f08e` | `0.5.1.dev20261214181723` |
| `0.6.0-rc.1` | `0.6.0-edge.20261214181723+g331f08e` | `0.6.0.dev20261214181723` |

`python/Cargo.toml` gets `0.5.1-dev<stamp>`, not the Cargo edge version:
maturin reads the crate version as PEP 440 even when `pyproject.toml` sets
one, and rejects `-edge.<stamp>+g<sha>` (the first edge run failed on it).
`-dev<stamp>` is valid in both and normalizes to the wheel version.

The stamp is the commit time in UTC, so the same commit always gets the same
version. A stable base is followed by its next patch, so the edge version
sorts after the release it builds on and before any release that follows it.
The sha goes in SemVer build metadata, where a leading zero is allowed.
`aletheia --version` and the wheel file names say what the build is.

### D4. Reuse the stable build steps

The CLI archives are built by `cargo xtask release asset`, as in release.yml.
`RELEASE_TARGETS` in `crates/xtask/src/release.rs` lists the four targets and
archive names; `cargo test -p xtask` fails when either workflow's matrix
differs, and `release asset` refuses any other pair.

The wheels come from python-wheels.yml, called as a reusable workflow
(`workflow_call` with `ref`, `cargo_version` and `python_version`). Its build
jobs stamp the versions when they are given, and its wheel test job installs
the stamped wheel. Its PyPI job runs only for a `python-v*` tag, so it is
skipped. The caller grants `id-token: write` only because a called workflow
may not ask for more than its caller grants.

`cargo xtask release edge publish` uploads every file the build jobs produced
with `gh`, after all of them succeed. A failed build leaves the previous edge
release in place.

### D5. Stable tooling ignores `edge`

- `edge` matches neither `v*.*.*` (release.yml) nor `python-v*`
  (python-wheels.yml), so it starts no stable workflow.
- The release body comes from CHANGELOG.md, not `git-cliff --current`, and
  cliff.toml's `tag_pattern` is `^v[0-9]`.
- The version-bump workflow's `git describe` now passes
  `--match v[0-9]*` (`release::last_stable_tag`), since `edge` usually sits on
  a newer commit than the last stable tag.

## Consequences

- Trunk is installable daily without a toolchain: CLI archives for Linux,
  Windows and macOS (x86_64 and arm64), and Python wheels for Linux, macOS and
  Windows, plus the sdist.
- Nothing reaches crates.io or PyPI from this path.
- An edge build is replaced by the next one. Bug reports against edge should
  quote `aletheia --version`, which carries the commit.
- Between the delete and the create in `publish`, there is briefly no `edge`
  release. The workflow's concurrency group queues runs instead of cancelling
  them, so a run is never stopped in that window by another run.
- If a repository ruleset ever protects tags, `edge` must be exempt for
  `github-actions`, or the publish step fails.

## Alternatives considered

- **A tag per build (`edge-20261214`)**: keeps every build, but needs pruning
  and gives no fixed download URL.
- **Build on every push to trunk**: wasteful at trunk's merge rate.
- **Publish dev versions to PyPI**: possible with the trusted publisher, but
  it puts unvetted builds on the index users install from. Not now.
- **Edge crate on crates.io**: ruled out, crates.io publishing stays manual.
