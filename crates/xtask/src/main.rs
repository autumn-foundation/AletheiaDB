//! `cargo xtask`: every command a CI job runs, runnable locally.
//!
//! Workflows are thin: they set up the runner (checkout, toolchain, caches,
//! artifacts) and call one `cargo xtask` command per step. What a step runs,
//! with which features and thresholds, lives here. See ADR-0074 and
//! `crates/xtask/README.md`.

mod bench;
mod coverage;
mod disk;
mod docker_smoke;
mod fuzz;
mod gha;
mod lanes;
mod lockfiles;
mod mutants;
mod quickstart;
mod release;
mod runner;
mod verus;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

/// Exit code for a gate that ran and failed, as distinct from an
/// infrastructure error (1).
const EXIT_GATE_FAIL: u8 = 2;

/// The workspace root: two levels above this crate's manifest.
#[must_use]
pub fn workspace_root() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest
        .ancestors()
        .nth(2)
        .unwrap_or(manifest)
        .to_path_buf()
}

#[derive(Parser)]
#[command(
    name = "cargo xtask",
    about = "AletheiaDB CI and maintainer tasks",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List the CI lanes and their steps.
    List,
    /// Run a CI lane: the commands one workflow job runs.
    Ci {
        /// The lane (`cargo xtask list` shows them).
        lane: String,
        /// Run only this step id (repeatable).
        #[arg(long)]
        only: Vec<String>,
        /// Skip this step id (repeatable).
        #[arg(long)]
        skip: Vec<String>,
        /// Print the commands instead of running them.
        #[arg(long)]
        dry_run: bool,
    },
    /// Delete preinstalled runner toolchains to free disk (Linux runners only).
    FreeDisk {
        /// Also delete CodeQL, global node modules, Docker images and the apt cache.
        #[arg(long)]
        aggressive: bool,
        /// Delete even outside a GitHub Linux runner.
        #[arg(long)]
        force: bool,
    },
    /// Check that every committed Cargo.lock matches its manifests.
    Lockfiles,
    /// List what an lcov report never ran.
    #[command(subcommand)]
    Coverage(CoverageCmd),
    /// Mutation testing: plan, run a shard, gate.
    #[command(subcommand)]
    Mutants(MutantsCmd),
    /// Release checks and assets.
    #[command(subcommand)]
    Release(ReleaseCmd),
    /// Benchmarks.
    #[command(subcommand)]
    Bench(BenchCmd),
    /// Run one fuzz target under AddressSanitizer.
    Fuzz {
        /// The target.
        target: String,
        /// Seconds to fuzz for.
        #[arg(long, env = "FUZZ_SECONDS", default_value_t = 60)]
        seconds: u64,
    },
    /// Check the Verus proofs in formal/verus (`VERUS` names a local binary).
    Verus,
    /// Smoke and durability test of a built container image.
    DockerSmoke {
        /// The image.
        #[arg(default_value = "aletheiadb:ci")]
        image: String,
    },
    /// The quickstart demo and the first-use doc snippets.
    #[command(subcommand)]
    Quickstart(QuickstartCmd),
    /// Docs helpers.
    #[command(subcommand)]
    Docs(DocsCmd),
}

#[derive(Subcommand)]
enum CoverageCmd {
    /// Functions with zero hits, then a count per file.
    Functions {
        /// The lcov report.
        lcov: PathBuf,
        /// Strip this prefix from paths (default: the workspace root).
        #[arg(long)]
        root: Option<String>,
    },
    /// Zero-hit lines as ranges, most-missed file first.
    Lines {
        /// The lcov report.
        lcov: PathBuf,
        /// Strip this prefix from paths (default: the workspace root).
        #[arg(long)]
        root: Option<String>,
        /// Show at most this many files.
        #[arg(long, default_value_t = 60)]
        top: usize,
    },
}

#[derive(Subcommand)]
enum MutantsCmd {
    /// List the diff's mutants and set the `shards` and `matrix` outputs.
    Plan {
        /// Base branch (default: `$GITHUB_BASE_REF`, else trunk).
        #[arg(long)]
        base: Option<String>,
    },
    /// Run one PR shard over the diff.
    Shard {
        /// Shard index, from 0.
        #[arg(long)]
        index: u64,
        /// Number of shards.
        #[arg(long)]
        of: u64,
        /// Base branch (default: `$GITHUB_BASE_REF`, else trunk).
        #[arg(long)]
        base: Option<String>,
    },
    /// Check the plan and shard jobs both succeeded.
    CheckJobs {
        /// The plan job's result.
        #[arg(long)]
        plan: String,
        /// The planned shard count.
        #[arg(long)]
        shards: String,
        /// The shard jobs' result.
        #[arg(long)]
        runs: String,
    },
    /// Enforce the PR-diff mutation-score threshold. Exit 2 when it fails.
    Gate {
        /// One mutants.out directory.
        #[arg(
            long,
            conflicts_with = "shards_dir",
            required_unless_present = "shards_dir"
        )]
        mutants_out: Option<PathBuf>,
        /// The downloaded shard artifacts; the gate sums them.
        #[arg(long)]
        shards_dir: Option<PathBuf>,
        /// With --shards-dir: exactly this many artifacts must be present.
        #[arg(long, requires = "shards_dir")]
        expected_shards: Option<usize>,
        /// Mutants the plan left out of a sampled run, for the report.
        #[arg(long, default_value_t = 0)]
        skipped: u64,
        /// The gate configuration.
        #[arg(long, default_value = ".github/mutants-gate.toml")]
        config: PathBuf,
        /// Treat an absent --mutants-out directory as an empty diff.
        #[arg(long)]
        allow_missing: bool,
    },
    /// Compute the weekly window and set the `week` and `start` outputs.
    WeeklySetup,
    /// Run one weekly job of the rotating sample.
    WeeklyShard {
        /// The week's first shard (from weekly-setup).
        #[arg(long)]
        start: u64,
        /// This job's index in the window.
        #[arg(long)]
        idx: u64,
    },
    /// Aggregate weekly shard artifacts into an informational score.
    Summarize {
        /// The downloaded shard artifacts.
        #[arg(long)]
        shards_dir: PathBuf,
        /// The gate configuration.
        #[arg(long, default_value = ".github/mutants-gate.toml")]
        config: PathBuf,
        /// The epoch week the setup job pinned.
        #[arg(long)]
        week: Option<u64>,
        /// Shard artifacts expected; fewer marks the result partial.
        #[arg(long)]
        expected_shards: Option<usize>,
    },
}

#[derive(Subcommand)]
enum ReleaseCmd {
    /// The tag matches Cargo.toml and CHANGELOG.md has its section.
    Preflight {
        /// The tag (default: `$RELEASE_TAG`, else `$GITHUB_REF_NAME`).
        #[arg(long)]
        tag: Option<String>,
    },
    /// Set the `changelog` output to the tag's CHANGELOG.md section.
    Notes {
        /// The tag (default: `$RELEASE_TAG`, else `$GITHUB_REF_NAME`).
        #[arg(long)]
        tag: Option<String>,
    },
    /// Build the release CLI for a target and archive it.
    Asset {
        /// The Rust target triple.
        #[arg(long)]
        target: String,
        /// The archive's base name.
        #[arg(long)]
        name: String,
    },
    /// Publish to crates.io with the trusted-publishing token and committed lockfile.
    Publish,
    /// Work out the version bump and set the `bump_type` output.
    BumpType {
        /// major, minor, patch, or auto.
        #[arg(default_value = "auto")]
        requested: String,
    },
    /// Print the crate version and set it as a step output.
    Version {
        /// The output name.
        #[arg(long, default_value = "version")]
        output: String,
    },
    /// Write the compat fixture of a published release: the data directory
    /// that later builds must open.
    CompatFixture {
        /// The published version, such as `0.6.0`.
        version: String,
    },
    /// The rolling `edge` prerelease of trunk (ADR-0075).
    #[command(subcommand)]
    Edge(EdgeCmd),
}

#[derive(Subcommand)]
enum EdgeCmd {
    /// Decide whether trunk has a new commit to build and with which
    /// versions; sets the `publish`, `sha`, `cargo_version` and
    /// `python_version` outputs.
    Plan {
        /// Publish even when the edge tag already points at HEAD. A scheduled
        /// run has no `force` input, so it sets `EDGE_FORCE` to an empty
        /// string: that means false.
        #[arg(long, env = "EDGE_FORCE", value_parser = clap::builder::FalseyValueParser::new())]
        force: bool,
    },
    /// Stamp Cargo.toml, python/Cargo.toml and python/pyproject.toml with
    /// the edge versions. CI only: never commit the result.
    Stamp {
        /// The SemVer version for the Cargo manifests.
        #[arg(long)]
        cargo_version: String,
        /// The PEP 440 version for pyproject.toml.
        #[arg(long)]
        python_version: String,
    },
    /// Replace the `edge` release with one at `--sha` carrying every file
    /// in `--dir`.
    Publish {
        /// The directory of assets to upload.
        #[arg(long)]
        dir: PathBuf,
        /// The commit to tag.
        #[arg(long)]
        sha: String,
        /// The SemVer version the assets were built with.
        #[arg(long)]
        cargo_version: String,
        /// The PEP 440 version the wheels were built with.
        #[arg(long)]
        python_version: String,
    },
}

#[derive(Subcommand)]
enum BenchCmd {
    /// Criterion suites with quick timing; verifies results were written.
    Criterion {
        /// `all` (every bench) or `pr` (the key performance targets).
        #[arg(long, default_value = "pr")]
        suite: String,
    },
    /// The curated Criterion set for the self-hosted rig.
    Curated,
    /// The provenance write-throughput run.
    Provenance {
        /// Enforce the self-gate (scheduled runs); otherwise a smoke.
        #[arg(long)]
        gate: bool,
    },
    /// The MCP round-trip latency harness.
    Mcp {
        /// nightly (gated) or smoke (informational).
        #[arg(long)]
        scale: String,
    },
    /// The LDBC-style harness.
    Ldbc {
        /// Scale: smoke, sf0.1, ...
        #[arg(long, default_value = "sf0.1")]
        scale: String,
        /// Measured iterations.
        #[arg(long, default_value_t = 200)]
        iterations: u32,
        /// Warmup iterations.
        #[arg(long, default_value_t = 20)]
        warmup: u32,
        /// Results file (default: `ldbc_results_<scale>.json`).
        #[arg(long)]
        out: Option<String>,
        /// Vector count override.
        #[arg(long)]
        vector_count: Option<String>,
        /// Vector dimension override.
        #[arg(long)]
        vector_dim: Option<String>,
        /// LDBC datagen directory.
        #[arg(long)]
        datagen_dir: Option<String>,
        /// Fail on a regression against this baseline.
        #[arg(long)]
        gate_baseline: Option<String>,
    },
    /// Append a markdown summary of an LDBC results file to the job summary.
    LdbcSummary {
        /// The results file.
        results: PathBuf,
    },
    /// The Docker-based incumbent comparison.
    Incumbents {
        /// Measured iterations.
        #[arg(long, default_value_t = 200)]
        iterations: u32,
        /// Warmup iterations.
        #[arg(long, default_value_t = 20)]
        warmup: u32,
        /// LDBC datagen directory.
        #[arg(long)]
        datagen_dir: Option<String>,
    },
    /// Run the Criterion report generator with these arguments.
    Tables {
        /// Arguments for scripts/generate_benchmark_tables.py.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// The HTML tables and the PR summary, which goes to the job summary.
    Report,
    /// Assemble the GitHub Pages tree in gh-pages/.
    Pages,
}

#[derive(Subcommand)]
enum QuickstartCmd {
    /// Build and run the guided demo inside the TTFQ budget.
    Demo {
        /// Run-time budget in seconds.
        #[arg(long, env = "TTFQ_BUDGET_SECONDS", default_value_t = quickstart::DEFAULT_BUDGET_SECONDS)]
        budget_seconds: u64,
    },
    /// Build and run the first-use doc snippets in a clean-room project.
    Snippets {
        /// Work directory.
        #[arg(long)]
        work: Option<String>,
        /// Log file.
        #[arg(long)]
        log: Option<String>,
        /// Cargo target directory for the snippet builds, relative to the root.
        #[arg(long)]
        target_dir: Option<String>,
    },
    /// Run the TypeScript SDK's README and examples against a real server.
    Typescript {
        /// Work directory.
        #[arg(long)]
        work: Option<String>,
    },
}

#[derive(Subcommand)]
enum DocsCmd {
    /// Write the rustdoc index redirect.
    Redirect {
        /// Where to write it.
        #[arg(default_value = "target/doc/index.html")]
        path: PathBuf,
    },
}

/// The redirect page rustdoc's site root serves.
pub const DOCS_REDIRECT: &str =
    "<meta http-equiv=\"refresh\" content=\"0; url=aletheiadb/index.html\">\n";

/// What a command reports: success, or a gate verdict of failure.
enum Done {
    Ok,
    GateFailed,
}

fn list() {
    for lane in lanes::all() {
        println!("{:<14} {} [{}]", lane.name, lane.about, lane.job);
        for step in &lane.steps {
            println!("    {:<30} {}", step.id, step.command_line());
        }
    }
    println!("\nOther commands: cargo xtask --help");
}

fn ci(root: &Path, lane: &str, selection: &runner::Selection, dry_run: bool) -> Result<Done> {
    let Some(lane) = lanes::find(lane) else {
        let names: Vec<&str> = lanes::all().iter().map(|l| l.name).collect();
        anyhow::bail!("no lane `{lane}`; the lanes are: {}", names.join(", "));
    };
    let style = gha::Style::detect();
    let report = runner::run(
        root,
        &lane,
        selection,
        dry_run,
        style,
        &mut std::io::stdout(),
    )?;
    if dry_run {
        return Ok(Done::Ok);
    }
    if style == gha::Style::GitHub {
        gha::summary_only(&report.markdown(lane.name));
    } else {
        println!("\n{}", report.markdown(lane.name));
    }
    if report.passed() {
        Ok(Done::Ok)
    } else {
        anyhow::bail!("lane `{}` failed", lane.name)
    }
}

fn root_prefix(root: Option<String>, ws: &Path) -> String {
    root.unwrap_or_else(|| ws.display().to_string())
}

fn mutants(root: &Path, cmd: MutantsCmd) -> Result<Done> {
    use mutants::gate::{self, Config, Input};
    match cmd {
        MutantsCmd::Plan { base } => mutants::plan(root, base.as_deref()).map(|_| Done::Ok),
        MutantsCmd::Shard { index, of, base } => {
            mutants::pr_shard(root, base.as_deref(), index, of).map(|()| Done::Ok)
        }
        MutantsCmd::CheckJobs { plan, shards, runs } => {
            mutants::check_jobs(&plan, &shards, &runs).map(|()| Done::Ok)
        }
        MutantsCmd::Gate {
            mutants_out,
            shards_dir,
            expected_shards,
            skipped,
            config,
            allow_missing,
        } => {
            let config = Config::load(&root.join(config))?;
            let input = match (mutants_out, shards_dir) {
                (_, Some(dir)) => Input::Shards {
                    dir,
                    expected: expected_shards,
                },
                (Some(dir), None) => Input::Single { dir, allow_missing },
                (None, None) => anyhow::bail!("gate needs --mutants-out or --shards-dir"),
            };
            let verdict = gate::gate(&input, config)?.with_skipped(skipped);
            gha::summary(&verdict.markdown);
            Ok(if verdict.pass {
                Done::Ok
            } else {
                Done::GateFailed
            })
        }
        MutantsCmd::WeeklySetup => mutants::weekly_setup().map(|_| Done::Ok),
        MutantsCmd::WeeklyShard { start, idx } => {
            mutants::weekly_shard(root, start, idx).map(|()| Done::Ok)
        }
        MutantsCmd::Summarize {
            shards_dir,
            config,
            week,
            expected_shards,
        } => {
            let config = Config::load(&root.join(config))?;
            let summary = gate::summarize(&shards_dir, config, week, expected_shards)?;
            gate::write_summary_files(&shards_dir, &summary)?;
            gha::summary(&summary.markdown);
            Ok(Done::Ok)
        }
    }
}

fn release(root: &Path, cmd: ReleaseCmd) -> Result<()> {
    match cmd {
        ReleaseCmd::Preflight { tag } => {
            release::preflight(root, &release::resolve_tag(tag.as_deref())?)
        }
        ReleaseCmd::Notes { tag } => release::notes(root, &release::resolve_tag(tag.as_deref())?),
        ReleaseCmd::Asset { target, name } => release::build_asset(root, &target, &name),
        ReleaseCmd::Publish => release::publish(root),
        ReleaseCmd::BumpType { requested } => release::bump_type(root, &requested).map(|_| ()),
        ReleaseCmd::Version { output } => release::version(root, &output).map(|_| ()),
        ReleaseCmd::CompatFixture { version } => release::compat::write_fixture(root, &version),
        ReleaseCmd::Edge(cmd) => edge(root, cmd),
    }
}

fn edge(root: &Path, cmd: EdgeCmd) -> Result<()> {
    use release::edge::{self, EdgeVersion};
    match cmd {
        EdgeCmd::Plan { force } => edge::plan(root, force),
        EdgeCmd::Stamp {
            cargo_version,
            python_version,
        } => edge::stamp(
            root,
            &EdgeVersion {
                cargo: cargo_version,
                python: python_version,
            },
        ),
        EdgeCmd::Publish {
            dir,
            sha,
            cargo_version,
            python_version,
        } => edge::publish(
            root,
            &root.join(dir),
            &sha,
            &EdgeVersion {
                cargo: cargo_version,
                python: python_version,
            },
        ),
    }
}

fn bench(root: &Path, cmd: BenchCmd) -> Result<()> {
    match cmd {
        BenchCmd::Criterion { suite } => bench::criterion(root, &suite),
        BenchCmd::Curated => bench::curated(root),
        BenchCmd::Provenance { gate } => bench::provenance(root, gate),
        BenchCmd::Mcp { scale } => bench::mcp(root, &scale),
        BenchCmd::Ldbc {
            scale,
            iterations,
            warmup,
            out,
            vector_count,
            vector_dim,
            datagen_dir,
            gate_baseline,
        } => {
            let out = out.unwrap_or_else(|| format!("ldbc_results_{scale}.json"));
            bench::ldbc(
                root,
                &bench::Ldbc {
                    scale,
                    iterations,
                    warmup,
                    out,
                    vector_count,
                    vector_dim,
                    datagen_dir,
                    gate_baseline,
                },
            )
        }
        BenchCmd::LdbcSummary { results } => {
            bench::summarize_ldbc(&root.join(results));
            Ok(())
        }
        BenchCmd::Incumbents {
            iterations,
            warmup,
            datagen_dir,
        } => bench::incumbents(root, iterations, warmup, datagen_dir.as_deref()),
        BenchCmd::Tables { args } => bench::tables(root, &args),
        BenchCmd::Report => bench::report(root),
        BenchCmd::Pages => bench::pages(root),
    }
}

fn dispatch(cli: Cli) -> Result<Done> {
    let root = workspace_root();
    let root = root.as_path();
    match cli.command {
        Command::List => {
            list();
            Ok(Done::Ok)
        }
        Command::Ci {
            lane,
            only,
            skip,
            dry_run,
        } => ci(root, &lane, &runner::Selection { only, skip }, dry_run),
        Command::FreeDisk { aggressive, force } => disk::free(aggressive, force).map(|()| Done::Ok),
        Command::Lockfiles => lockfiles::check(root, lanes::AUDITED_LOCKFILES).map(|()| Done::Ok),
        Command::Coverage(cmd) => {
            let text = match cmd {
                CoverageCmd::Functions { lcov, root: prefix } => {
                    let report = smop::fs::read_string(root.join(lcov))?;
                    coverage::functions_report(&report, &root_prefix(prefix, root))
                }
                CoverageCmd::Lines {
                    lcov,
                    root: prefix,
                    top,
                } => {
                    let report = smop::fs::read_string(root.join(lcov))?;
                    coverage::lines_report(&report, &root_prefix(prefix, root), top)
                }
            };
            print!("{text}");
            Ok(Done::Ok)
        }
        Command::Mutants(cmd) => mutants(root, cmd),
        Command::Release(cmd) => release(root, cmd).map(|()| Done::Ok),
        Command::Bench(cmd) => bench(root, cmd).map(|()| Done::Ok),
        Command::Verus => verus::check(root).map(|()| Done::Ok),
        Command::Fuzz { target, seconds } => fuzz::run(root, &target, seconds).map(|()| Done::Ok),
        Command::DockerSmoke { image } => docker_smoke::run(&image).map(|()| Done::Ok),
        Command::Quickstart(QuickstartCmd::Demo { budget_seconds }) => {
            quickstart::demo(root, budget_seconds).map(|()| Done::Ok)
        }
        Command::Quickstart(QuickstartCmd::Snippets {
            work,
            log,
            target_dir,
        }) => quickstart::snippets(root, work.as_deref(), log.as_deref(), target_dir.as_deref())
            .map(|()| Done::Ok),
        Command::Quickstart(QuickstartCmd::Typescript { work }) => {
            quickstart::typescript(root, work.as_deref()).map(|()| Done::Ok)
        }
        Command::Docs(DocsCmd::Redirect { path }) => {
            let path = root.join(path);
            smop::fs::write_string(&path, DOCS_REDIRECT)
                .with_context(|| format!("cannot write {}", path.display()))?;
            Ok(Done::Ok)
        }
    }
}

fn main() -> ExitCode {
    match dispatch(Cli::parse()) {
        Ok(Done::Ok) => ExitCode::SUCCESS,
        Ok(Done::GateFailed) => ExitCode::from(EXIT_GATE_FAIL),
        Err(err) => {
            gha::error(&format!("{err:#}"));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests;
