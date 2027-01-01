//! The CI lanes: each one is the ordered list of commands one CI job runs.
//!
//! A workflow job calls `cargo xtask ci <lane>`, and a developer runs the
//! same command to reproduce it. The feature sets and thresholds live here
//! and nowhere else.

/// Features of the main `cargo test` run.
pub const TEST_FEATURES: &str = "config-toml,mcp-server,sharding-rpc,simulation,cypher";

/// Features of the coverage build. `sql` and `cypher` are in the set so their
/// modules are compiled and measured (Issue #3625).
pub const COVERAGE_FEATURES: &str = "config-toml,mcp-server,sharding-rpc,sql,cypher";

/// Features of the clippy run, named per package because it covers the
/// whole workspace.
pub const CLIPPY_FEATURES: &str =
    "aletheiadb/config-toml,aletheiadb/mcp-server,aletheiadb/sharding-rpc,aletheiadb/simulation";

/// Minimum coverage, in percent, for lines, functions and regions alike.
pub const COVERAGE_THRESHOLD: u32 = 88;

/// The lcov report the coverage lanes write and read.
pub const LCOV_PATH: &str = "lcov.info";

/// Feature sets that must each compile alone. Every `semantic-*` feature is
/// here (AGENTS.md), and so is every serde-enabling feature (Issue #3390).
/// Each entry is `(label, cargo check arguments)`.
pub const FEATURE_CHECKS: &[(&str, &[&str])] = &[
    ("no-default-features", &["--no-default-features", "--tests"]),
    ("semantic-search", &["--features", "semantic-search"]),
    ("semantic-reasoning", &["--features", "semantic-reasoning"]),
    ("semantic-temporal", &["--features", "semantic-temporal"]),
    (
        "semantic-diagnostics",
        &["--features", "semantic-diagnostics"],
    ),
    (
        "semantic-characterization",
        &["--features", "semantic-characterization"],
    ),
    (
        "semantic-retrieval-fusion",
        &[
            "--no-default-features",
            "--features",
            "semantic-retrieval-fusion",
        ],
    ),
    (
        "semantic-retrieval-fusion-mcp",
        &[
            "--no-default-features",
            "--features",
            "semantic-retrieval-fusion,mcp-server",
        ],
    ),
    ("nova", &["--features", "nova"]),
    (
        "nova-semantic-search",
        &["--features", "nova,semantic-search"],
    ),
    (
        "serde",
        &["--no-default-features", "--tests", "--features", "serde"],
    ),
    (
        "config-toml",
        &[
            "--no-default-features",
            "--tests",
            "--features",
            "config-toml",
        ],
    ),
    (
        "mcp-server",
        &[
            "--no-default-features",
            "--tests",
            "--features",
            "mcp-server",
        ],
    ),
    (
        "sharding-rpc",
        &[
            "--no-default-features",
            "--tests",
            "--features",
            "sharding-rpc",
        ],
    ),
    (
        "import",
        &["--no-default-features", "--tests", "--features", "import"],
    ),
    (
        "http-server",
        &[
            "--no-default-features",
            "--tests",
            "--features",
            "http-server",
        ],
    ),
    (
        "encryption",
        &[
            "--no-default-features",
            "--tests",
            "--features",
            "encryption",
        ],
    ),
    (
        "encryption-vault",
        &[
            "--no-default-features",
            "--tests",
            "--features",
            "encryption-vault",
        ],
    ),
    (
        "encryption-aws-kms",
        &[
            "--no-default-features",
            "--tests",
            "--features",
            "encryption-aws-kms",
        ],
    ),
    (
        "parquet",
        &["--no-default-features", "--tests", "--features", "parquet"],
    ),
];

/// Every committed `Cargo.lock`, scanned by the `audit` lane. `python/` and
/// `fuzz/` build outside the workspace, so they resolve their own versions,
/// and the Python lockfile is the one the PyPI wheels are built from.
/// `tests.rs` fails when a committed lockfile is missing from this list.
pub const AUDITED_LOCKFILES: &[&str] = &["Cargo.lock", "python/Cargo.lock", "fuzz/Cargo.lock"];

/// Flags for every Miri step. Isolation stays on: Miri then uses a virtual
/// clock, so the timeout tests do not depend on the speed of the runner.
pub const MIRI_FLAGS: &str = "-Zmiri-strict-provenance";

/// The modules the `miri` lane interprets, as `(step id, test filter, source
/// file)`. A source file with `unsafe` code belongs here, or in
/// `MIRI_CANNOT_RUN` in `lanes/tests.rs` with the reason; a test checks it.
pub const MIRI_MODULES: &[(&str, &str, &str)] = &[
    (
        "ring-buffer",
        "storage::wal::ring_buffer::",
        "src/storage/wal/ring_buffer.rs",
    ),
    (
        "vector-bytes",
        "core::vector::serialization::",
        "src/core/vector/serialization.rs",
    ),
];

/// The program a step runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Program {
    /// `cargo`: `$CARGO` when set, so the toolchain that runs xtask runs the
    /// step. A first argument `+toolchain` uses the rustup proxy on `PATH`.
    Cargo,
    /// This xtask binary again, for a step written in Rust.
    Xtask,
}

/// One command of a lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    /// Short id for `--only` and `--skip`.
    pub id: &'static str,
    /// What the step checks, for the log and the summary.
    pub title: String,
    /// The program.
    pub program: Program,
    /// Its arguments.
    pub args: Vec<String>,
    /// Extra environment.
    pub env: Vec<(&'static str, String)>,
    /// A failure is reported as a warning and does not fail the lane.
    pub allow_failure: bool,
    /// Copy the step's stdout and stderr to this file, as `| tee` does.
    pub log: Option<&'static str>,
}

impl Step {
    fn cargo(id: &'static str, title: impl Into<String>, args: &[&str]) -> Self {
        Self {
            id,
            title: title.into(),
            program: Program::Cargo,
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            env: Vec::new(),
            allow_failure: false,
            log: None,
        }
    }

    fn xtask(id: &'static str, title: impl Into<String>, args: &[&str]) -> Self {
        Self {
            program: Program::Xtask,
            ..Self::cargo(id, title, args)
        }
    }

    fn env(mut self, key: &'static str, value: impl Into<String>) -> Self {
        self.env.push((key, value.into()));
        self
    }

    const fn allow_failure(mut self) -> Self {
        self.allow_failure = true;
        self
    }

    const fn log(mut self, path: &'static str) -> Self {
        self.log = Some(path);
        self
    }

    /// The command line, for logs and `--dry-run`.
    #[must_use]
    pub fn command_line(&self) -> String {
        let mut parts: Vec<String> = self
            .env
            .iter()
            .map(|(k, v)| format!("{k}={}", quote(v)))
            .collect();
        parts.push(
            match self.program {
                Program::Cargo => "cargo",
                Program::Xtask => "cargo xtask",
            }
            .to_owned(),
        );
        parts.extend(self.args.iter().map(|a| quote(a)));
        parts.join(" ")
    }
}

/// Quote `arg` for display when a shell would split it.
fn quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=+,@%".contains(c))
    {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

/// A named list of steps.
#[derive(Debug, Clone)]
pub struct Lane {
    /// The name `cargo xtask ci <name>` takes.
    pub name: &'static str,
    /// The workflow job that runs it.
    pub job: &'static str,
    /// What it is for.
    pub about: &'static str,
    /// Run every step even after one fails, so one run reports every break.
    pub keep_going: bool,
    /// The steps, in order.
    pub steps: Vec<Step>,
}

/// Every lane.
#[must_use]
pub fn all() -> Vec<Lane> {
    vec![
        test(),
        cypher_compat(),
        lint(),
        features(),
        wasm(),
        audit(),
        coverage(),
        coverage_gate(),
        docs(),
        docs_quality(),
        eval(),
        nightly(),
        miri(),
        profile(),
    ]
}

/// The lane called `name`.
#[must_use]
pub fn find(name: &str) -> Option<Lane> {
    all().into_iter().find(|lane| lane.name == name)
}

fn test() -> Lane {
    Lane {
        name: "test",
        job: "ci.yml test",
        about: "Library, integration, server-crate, doc and xtask tests",
        keep_going: false,
        steps: vec![
            Step::cargo(
                "lib",
                "Run tests",
                &["test", "--verbose", "--features", TEST_FEATURES],
            ),
            // `default-members = ["."]`, so the run above never reaches the
            // server crate, where the daemon (Issue #2905) and the
            // autumn-web parity suite live.
            Step::cargo(
                "server",
                "Run server crate tests",
                &["test", "--verbose", "-p", "aletheia-server"],
            ),
            Step::cargo("doc", "Run doc tests", &["test", "--doc", "--verbose"]),
            // The CI runner's own tests, including the checks that every
            // workflow call parses and every matrix matches its constant.
            Step::cargo("xtask", "Run xtask tests", &["test", "-p", "xtask"]),
        ],
    }
}

fn cypher_compat() -> Lane {
    Lane {
        name: "cypher-compat",
        job: "ci.yml cypher-compat",
        about: "The openCypher compatibility suite",
        keep_going: false,
        steps: vec![Step::cargo(
            "compat",
            "Run openCypher compatibility suite",
            &["test", "--features", "cypher", "--lib", "cypher::compat"],
        )],
    }
}

fn lint() -> Lane {
    Lane {
        name: "lint",
        job: "ci.yml lint",
        about: "rustfmt and clippy with every warning an error",
        keep_going: true,
        steps: vec![
            Step::cargo(
                "fmt",
                "Check formatting",
                &["fmt", "--all", "--", "--check"],
            ),
            Step::cargo(
                "clippy",
                "Run clippy",
                &[
                    "clippy",
                    "--workspace",
                    "--all-targets",
                    "--features",
                    CLIPPY_FEATURES,
                    "--",
                    "-D",
                    "warnings",
                ],
            ),
        ],
    }
}

fn features() -> Lane {
    Lane {
        name: "features",
        job: "ci.yml feature-matrix",
        about: "Each feature flag compiles on its own",
        keep_going: true,
        steps: FEATURE_CHECKS
            .iter()
            .map(|(label, args)| {
                let mut argv = vec!["check"];
                argv.extend_from_slice(args);
                Step::cargo(label, format!("cargo check: {label}"), &argv)
            })
            .collect(),
    }
}

fn wasm() -> Lane {
    Lane {
        name: "wasm",
        job: "ci.yml wasm-check",
        about: "The crate compiles for wasm32 with no default features",
        keep_going: false,
        // The getrandom wasm backend rustflag comes from .cargo/config.toml.
        steps: vec![Step::cargo(
            "check",
            "Compile-check wasm32 target",
            &[
                "check",
                "--target",
                "wasm32-unknown-unknown",
                "--no-default-features",
            ],
        )],
    }
}

fn audit() -> Lane {
    Lane {
        name: "audit",
        job: "ci.yml security",
        about: "Every committed Cargo.lock is current and has no RustSec advisory",
        keep_going: true,
        // First, each lockfile is the one cargo builds from: a scan of a
        // stale one covers versions that nothing uses.
        //
        // `.cargo/audit.toml` (no ignores) applies to every file. A
        // vulnerability fails the step; unmaintained, unsound and yanked
        // crates are reported as warnings, as `rustsec/audit-check` did.
        steps: std::iter::once(Step::xtask(
            "lockfiles",
            "Lockfiles match their manifests",
            &["lockfiles"],
        ))
        .chain(AUDITED_LOCKFILES.iter().map(|&lockfile| {
            Step::cargo(
                lockfile,
                format!("cargo audit: {lockfile}"),
                &["audit", "--file", lockfile],
            )
        }))
        .collect(),
    }
}

/// The `cargo llvm-cov` arguments shared by the report and the gate.
fn llvm_cov_args() -> Vec<&'static str> {
    vec![
        "llvm-cov",
        "-p",
        "aletheiadb",
        "-p",
        "aletheia-server",
        "--features",
        COVERAGE_FEATURES,
    ]
}

fn coverage() -> Lane {
    let mut args = llvm_cov_args();
    args.extend(["--lcov", "--output-path", LCOV_PATH]);
    Lane {
        name: "coverage",
        job: "ci.yml coverage (before the Codecov upload)",
        about: "Instrumented test run writing lcov.info",
        keep_going: false,
        steps: vec![Step::cargo("report", "Generate coverage report", &args)],
    }
}

fn coverage_gate() -> Lane {
    let threshold = COVERAGE_THRESHOLD.to_string();
    let mut gate: Vec<&str> = llvm_cov_args();
    gate.extend([
        "--fail-under-lines",
        &threshold,
        "--fail-under-functions",
        &threshold,
        "--fail-under-regions",
        &threshold,
    ]);
    Lane {
        name: "coverage-gate",
        job: "ci.yml coverage (after the Codecov upload)",
        about: "List what lcov.info never ran, then enforce the thresholds",
        keep_going: false,
        steps: vec![
            // The job log names the uncovered functions and lines for
            // readers who cannot download artifacts (Issue #3948).
            Step::xtask(
                "functions",
                "List uncovered functions",
                &["coverage", "functions", LCOV_PATH],
            ),
            Step::xtask(
                "lines",
                "List uncovered lines",
                &["coverage", "lines", LCOV_PATH, "--top", "80"],
            ),
            Step::cargo("thresholds", "Check coverage thresholds", &gate),
        ],
    }
}

fn docs() -> Lane {
    Lane {
        name: "docs",
        job: "docs.yml build-docs",
        about: "Build the rustdoc site with an index redirect",
        keep_going: false,
        steps: vec![
            Step::cargo(
                "build",
                "Build documentation",
                &["doc", "--no-deps", "--all-features"],
            )
            .env("RUSTDOCFLAGS", "--cfg docsrs")
            .log("doc_output.txt"),
            Step::xtask(
                "redirect",
                "Add index redirect",
                &["docs", "redirect", "target/doc/index.html"],
            ),
        ],
    }
}

fn docs_quality() -> Lane {
    Lane {
        name: "docs-quality",
        job: "docs.yml check-docs",
        about: "Report missing documentation (informational)",
        keep_going: true,
        steps: vec![
            Step::cargo(
                "missing",
                "Check for missing documentation",
                &["doc", "--no-deps", "--all-features"],
            )
            .allow_failure(),
            Step::cargo(
                "strict",
                "Verify all public items are documented",
                &["doc", "--no-deps", "--all-features"],
            )
            .env("RUSTDOCFLAGS", "-D missing_docs")
            .allow_failure(),
        ],
    }
}

fn eval() -> Lane {
    Lane {
        name: "eval",
        job: "eval-harness.yml eval-harness",
        about: "Retrieval-eval tests and the dataset regression gates",
        keep_going: false,
        steps: vec![
            Step::cargo(
                "tests",
                "Run aletheia-eval tests",
                &["test", "-p", "aletheia-eval"],
            ),
            Step::cargo(
                "temporal-qa",
                "Regression gate: temporal_qa",
                &[
                    "run",
                    "-p",
                    "aletheia-eval",
                    "--",
                    "run",
                    "crates/aletheia-eval/datasets/temporal_qa/eval.toml",
                ],
            ),
            Step::cargo(
                "multihop-qa",
                "Regression gate: multihop_qa",
                &[
                    "run",
                    "-p",
                    "aletheia-eval",
                    "--",
                    "run",
                    "crates/aletheia-eval/datasets/multihop_qa/eval.toml",
                ],
            ),
        ],
    }
}

fn nightly() -> Lane {
    Lane {
        name: "nightly",
        job: "nightly.yml test-nightly",
        about: "Tests and a check on nightly rustc",
        keep_going: true,
        steps: vec![
            Step::cargo(
                "test",
                "Run tests on nightly",
                &["+nightly", "test", "--verbose", "--all-features"],
            ),
            Step::cargo(
                "check",
                "Check for unstable features",
                &["+nightly", "check", "--all-features"],
            ),
        ],
    }
}

fn miri() -> Lane {
    let mut steps = vec![Step::cargo(
        "setup",
        "Setup miri",
        &["+nightly", "miri", "setup"],
    )];
    steps.extend(MIRI_MODULES.iter().map(|(id, filter, file)| {
        Step::cargo(
            id,
            format!("Run miri on {file}"),
            &["+nightly", "miri", "test", "--lib", "--", filter],
        )
        .env("MIRIFLAGS", MIRI_FLAGS)
    }));
    Lane {
        name: "miri",
        job: "nightly.yml miri",
        about: "Miri over every module with unsafe code that it can run",
        keep_going: true,
        steps,
    }
}

fn profile() -> Lane {
    Lane {
        name: "profile",
        job: "nightly.yml performance-profile",
        about: "Build the main benchmark for profiling",
        keep_going: false,
        steps: vec![Step::cargo(
            "build",
            "Build benchmarks for profiling",
            &["bench", "--bench", "aletheiadb", "--no-run"],
        )],
    }
}

#[cfg(test)]
mod tests;
