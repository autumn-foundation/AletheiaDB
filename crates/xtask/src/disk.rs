//! Free runner disk before a large build.
//!
//! GitHub's Ubuntu runners ship ~30 GB of toolchains this project never
//! uses. The instrumented coverage build and the mutants shards ran out of
//! disk without this (#3605, #3607, Issue #3625).

use anyhow::Result;
use smop::sh;

/// Preinstalled trees every Linux job may delete.
pub const PATHS: &[&str] = &[
    "/usr/share/dotnet",
    "/usr/local/lib/android",
    "/opt/ghc",
    "/usr/local/.ghcup",
    "/usr/local/share/boost",
    "/usr/local/share/powershell",
    "/usr/share/swift",
    "/usr/lib/jvm",
];

/// Further trees the aggressive mode deletes, for the coverage build and the
/// mutants shards.
pub const AGGRESSIVE_PATHS: &[&str] =
    &["/opt/hostedtoolcache/CodeQL", "/usr/local/lib/node_modules"];

/// The paths to delete. `$AGENT_TOOLSDIRECTORY` (the hosted tool cache) is
/// added when set.
#[must_use]
pub fn targets(aggressive: bool, tools_dir: Option<&str>) -> Vec<String> {
    let mut paths: Vec<String> = PATHS.iter().map(|p| (*p).to_owned()).collect();
    if aggressive {
        paths.extend(AGGRESSIVE_PATHS.iter().map(|p| (*p).to_owned()));
    }
    if let Some(dir) = tools_dir.filter(|d| !d.is_empty()) {
        paths.push(dir.to_owned());
    }
    paths
}

/// True on a Linux GitHub-hosted runner, the only place this deletes.
#[must_use]
pub fn on_linux_runner() -> bool {
    std::env::var("GITHUB_ACTIONS").is_ok_and(|v| v == "true")
        && std::env::var("RUNNER_OS").is_ok_and(|v| v == "Linux")
}

/// Delete the preinstalled trees and print the free space before and after.
/// Anywhere but a Linux runner it does nothing unless `force` is set: it
/// deletes system directories with sudo.
///
/// # Errors
///
/// Never for a failed delete (as `rm -rf ... || true`); only when `df` cannot
/// start.
pub fn free(aggressive: bool, force: bool) -> Result<()> {
    if !force && !on_linux_runner() {
        println!(
            "free-disk: not a Linux GitHub runner, nothing deleted (pass --force to override)"
        );
        return Ok(());
    }
    let _ = sh::cmd("df").args(["-h", "/"]).run();
    let tools = std::env::var("AGENT_TOOLSDIRECTORY").ok();
    let paths = targets(aggressive, tools.as_deref());
    if let Err(err) = sh::cmd("sudo")
        .arg("rm")
        .arg("-rf")
        .args(&paths)
        .echo()
        .run()
    {
        println!("free-disk: rm reported {err:#}; continuing");
    }
    if aggressive {
        let _ = sh::cmd("sudo")
            .args(["docker", "image", "prune", "--all", "--force"])
            .quiet()
            .run();
        let _ = sh::cmd("sudo").args(["apt-get", "clean"]).quiet().run();
    }
    sh::cmd("df").args(["-h", "/"]).run()
}

#[cfg(test)]
mod tests;
