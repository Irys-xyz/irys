use cargo_metadata::{MetadataCommand, Package};
use clap::{Parser, Subcommand};
use std::collections::HashSet;
use std::fs;
use std::io::Write as _;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};
use xshell::{Shell, cmd};

use xtask::build_dups;
use xtask::defects;
use xtask::failures::{
    self, FailuresFile, RunResults, generate_nextest_config, get_failures_file_path,
    get_stats_file_path,
};
use xtask::flaky::{FlakyOptions, run_flaky};
use xtask::incremental;
use xtask::prune;
use xtask::util::{
    CmdExt as _, NEXTEST_VERSION, RING_ENV_VARS, build_wrapper, lock_target_dir, record_run,
    run_collecting, run_recorded, target_dir, with_deny_warnings, with_workspace,
};

const LLVM_COV_VERSION: &str = "0.6.16";
const DEFAULT_PRUNE_GRACE_MINUTES: u64 = 30;
const DEFAULT_PRUNE_UNUSED_DAYS: u64 = 1;

// Field docs are the CLI help. A doc comment on this struct becomes the parent command's about.
#[derive(clap::Args, Debug, Clone)]
struct PruneWindow {
    /// Keep an old copy whose mtime or atime is within this many minutes. With 0, only a copy
    /// touched since this command started is kept.
    #[clap(long, env = "XTASK_PRUNE_GRACE_MINUTES", default_value_t = DEFAULT_PRUNE_GRACE_MINUTES)]
    prune_grace_minutes: u64,
    /// Keep a compilation unit that no recent xtask build recorded, and that the latest plain
    /// `cargo build` / `cargo run` does not use, for this many days after cargo last wrote it.
    /// Also keep an incremental cache for this many days after rustc last wrote it. The cache of
    /// a unit in use is kept at any age.
    #[clap(long, env = "XTASK_PRUNE_UNUSED_DAYS", default_value_t = DEFAULT_PRUNE_UNUSED_DAYS)]
    prune_unused_days: u64,
}

// Not on `cargo xtask prune`: that command ignores `XTASK_NO_PRUNE`.
#[derive(clap::Args, Debug, Clone)]
struct PruneArgs {
    /// Keep old copies. By default a successful run deletes superseded test executables,
    /// compilation units no live usage record still needs, and old incremental caches.
    /// `RUST_LOG=xtask=debug` logs each decision.
    #[clap(
        long,
        env = "XTASK_NO_PRUNE",
        value_parser = clap::builder::BoolishValueParser::new(),
        default_value_t = false
    )]
    no_prune: bool,
    #[clap(flatten)]
    window: PruneWindow,
}

#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
struct Args {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum DefectsAction {
    /// Validate the catalogue files. Reads only the catalogue directory, not git.
    Check {
        /// Catalogue directory (default: the one in this checkout).
        #[clap(long)]
        dir: Option<PathBuf>,
    },
    /// Print instance counts per class, most frequent first.
    ///
    /// `--last-releases N` reads the release tags from git and takes the N highest versions of
    /// each stream (testnet and mainnet apart). A release with no logged instance still counts.
    Trend {
        /// Catalogue directory (default: the one in this checkout).
        #[clap(long)]
        dir: Option<PathBuf>,
        /// Count instances found on or after this date (YYYY-MM-DD).
        #[clap(long, conflicts_with = "last_releases")]
        since: Option<chrono::NaiveDate>,
        /// Count instances whose fix shipped in the last N releases of each stream (N >= 1).
        #[clap(long, value_parser = clap::value_parser!(u64).range(1..))]
        last_releases: Option<u64>,
    },
    /// Match class patterns against the lines a diff adds. Hits are leads to verify, not findings.
    ///
    /// With `--head`, scans `<base>...<head>`. Without it, scans the working tree against `<base>`,
    /// and every line of each untracked file (ignored files excluded). Always exits 0 on hits.
    Scan {
        /// Catalogue directory (default: the one in this checkout).
        #[clap(long)]
        dir: Option<PathBuf>,
        /// Base ref (default: the merge-base of `HEAD` and `origin/master`, or `master` if there is
        /// no `origin/master`).
        #[clap(long)]
        base: Option<String>,
        /// Head ref (default: the working tree).
        #[clap(long)]
        head: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Runs tests via nextest, with failure tracking (& optional failure-only reruns)
    Test {
        /// Produce coverage files
        #[clap(
            short,
            long,
            default_value_t = false,
            conflicts_with = "rerun_failures"
        )]
        coverage: bool,
        /// Only run tests that failed in the previous run
        #[clap(long, default_value_t = false, conflicts_with = "clean")]
        rerun_failures: bool,
        /// Clear the failures file and run all tests clean
        #[clap(long, default_value_t = false)]
        clean: bool,
        /// Don't update the failures file after the run
        #[clap(long, default_value_t = false)]
        no_update_failures: bool,
        /// Enable CPU and memory resource monitoring
        #[clap(long, default_value_t = false)]
        monitor: bool,
        /// Enable heap profiling via heaptrack for individual tests (Linux only)
        #[clap(long, default_value_t = false)]
        heap_profile: bool,
        #[clap(flatten)]
        prune: PruneArgs,
        /// Args after `--` go to nextest.
        ///
        /// Package filter: `cargo xtask test -- -p irys-actors`.
        /// Do not pass `-p` before `--`.
        #[clap(last = true, verbatim_doc_comment)]
        args: Vec<String>,
    },
    Check {
        #[clap(flatten)]
        prune: PruneArgs,
        #[clap(last = true)]
        args: Vec<String>,
    },
    FullCheck {
        #[clap(flatten)]
        prune: PruneArgs,
        #[clap(last = true)]
        args: Vec<String>,
    },
    FullBacon {
        #[clap(last = true)]
        args: Vec<String>,
    },
    Fmt {
        #[clap(short, long, default_value_t = false)]
        check_only: bool,
        #[clap(last = true)]
        args: Vec<String>,
    },
    Clippy {
        #[clap(flatten)]
        prune: PruneArgs,
        #[clap(last = true)]
        args: Vec<String>,
    },
    /// Delete superseded test executables and unused compilation units recorded by earlier xtask
    /// runs, and old incremental caches.
    ///
    /// No compile. `XTASK_NO_PRUNE` does not apply. Incremental caches are deleted also when no
    /// usage record is live.
    Prune {
        #[clap(flatten)]
        window: PruneWindow,
    },
    Doc {
        #[clap(last = true)]
        args: Vec<String>,
    },
    Typos,
    UnusedDeps,
    /// Enforce the crate bans in `deny.toml`.
    Deny,
    /// Check the `cargo hakari` workspace-hack crate: its contents are current, and every member
    /// lists it under [dev-dependencies] only. `--fix` regenerates the contents.
    WorkspaceHack {
        #[clap(short, long, default_value_t = false)]
        fix: bool,
    },
    /// Find units that `cargo check|build -p <member> --tests` builds again because it resolved
    /// other features than the workspace build, and check that release binaries get no new
    /// test-only features. Reads cargo's build plan; compiles nothing.
    BuildDups {
        /// Only check the release binaries (fast).
        #[clap(long, default_value_t = false)]
        release_guard: bool,
    },
    EmissionSimulation,
    LocalChecks {
        #[clap(short, long, default_value_t = false)]
        with_tests: bool,
        #[clap(short, long, default_value_t = false)]
        fix: bool,
    },
    CleanWorkspace,
    /// Defect catalogue tools (`docs/99-reference/defect-catalogue/`).
    Defects {
        #[clap(subcommand)]
        action: DefectsAction,
    },
    /// Run multiversion integration tests from the multiversion-tests crate.
    ///
    /// Examples:
    ///   cargo xtask multiversion-test                          # all tests
    ///   cargo xtask multiversion-test --test upgrade           # only tests/upgrade.rs
    ///   cargo xtask multiversion-test --filter rolling         # tests matching "rolling"
    ///   cargo xtask multiversion-test --test upgrade --filter rolling   # "rolling" in upgrade.rs
    MultiversionTest {
        /// Path to pre-built binary for the new (HEAD) version
        #[clap(long)]
        binary_new: Option<String>,
        /// Path to pre-built binary for the old (base) version
        #[clap(long)]
        binary_old: Option<String>,
        /// Git ref (branch/tag/hash) for the old version, or "CURRENT" to build
        /// from the working tree (default: CURRENT)
        #[clap(long)]
        old_ref: Option<String>,
        /// Git ref (branch/tag/hash) for the new version, or "CURRENT" to build
        /// from the working tree (default: CURRENT)
        #[clap(long)]
        new_ref: Option<String>,
        /// Which test file to run (e.g. "upgrade", "e2e"). Maps to `cargo test --test <name>`.
        /// Can be specified multiple times.
        #[clap(long = "test", short = 't')]
        test_targets: Vec<String>,
        /// Substring filter for test names (e.g. "rolling_upgrade").
        /// Passed to the test runner after `--`.
        #[clap(long, short)]
        filter: Option<String>,
        /// Cargo profile to build binaries with (e.g. "dev", "release", "debug-release").
        /// When omitted, tries "debug-release" then falls back to "release".
        #[clap(long)]
        profile: Option<String>,
        /// Path to a TOML base-config template used to generate configs for
        /// nodes running the OLD binary. Falls back to the bundled
        /// `fixtures/base-config.toml` when omitted. Useful when the old ref
        /// has a different `NodeConfig` schema than HEAD.
        #[clap(long)]
        base_config_old: Option<String>,
        /// Path to a TOML base-config template used to generate configs for
        /// nodes running the NEW binary. Falls back to the bundled
        /// `fixtures/base-config.toml` when omitted.
        #[clap(long)]
        base_config_new: Option<String>,
        /// Path to a TOML run-config file with cross-version comparison
        /// knobs (field-rename aliases, skip lists, fields to keep at
        /// default during signing). Used to make the harness apply to
        /// arbitrary OLD↔NEW spans without hardcoding any particular
        /// version pair's quirks. See
        /// `crates/tooling/multiversion-tests/src/run_config.rs`.
        #[clap(long)]
        run_config: Option<String>,
        /// Remove the target/multiversion directory before running
        #[clap(long, default_value_t = false)]
        clean: bool,
        /// Remove only the target/multiversion/test-data directory before running
        #[clap(long, default_value_t = false)]
        clean_data: bool,
        /// Passthrough args forwarded verbatim after the built-in flags.
        /// The first `--` ends xtask flags; a second `--` separates cargo
        /// args from test-runner args (which land in `runner_passthrough`).
        /// e.g. cargo xtask multiversion-test -- -- --test-threads=2
        #[clap(last = true)]
        args: Vec<String>,
    },
    /// Nextest-based flaky-test detection.
    ///
    /// Runs the full suite N times, then stresses the tests that failed, then
    /// runs each of those in isolation to distinguish genuine flakes from
    /// contention-sensitive tests. See `xtask::flaky` for the phase details.
    Flaky {
        /// Phase 1: number of full-suite iterations
        #[clap(short, long, default_value_t = 5)]
        iterations: usize,
        /// Phase 2: number of stress iterations over the suspect set
        #[clap(long, default_value_t = 5)]
        stress_iterations: usize,
        /// Phase 3: per-test isolated iterations
        #[clap(short = 'y', long, default_value_t = 10)]
        isolation_iterations: usize,
        /// `--test-threads` for phases 1 & 2 (default: nextest auto)
        #[clap(short, long)]
        threads: Option<usize>,
        /// Clean & prebuild the workspace before running
        #[clap(short, long, default_value_t = false)]
        clean: bool,
        /// Skip the stress phase (phase 2)
        #[clap(long, default_value_t = false)]
        no_stress: bool,
        /// Skip the isolation phase (phase 3)
        #[clap(long, default_value_t = false)]
        no_isolation: bool,
        /// Number of genuinely-flaky tests to tolerate before exiting non-zero
        #[clap(short = 'f', long, default_value_t = 0)]
        tolerable_failures: usize,
        /// `RUST_LOG` value to set during the isolation phase (for richer logs)
        #[clap(long)]
        isolation_log: Option<String>,
        /// Emit the machine-readable report to stdout (sentinel-wrapped) for CI/tooling
        #[clap(long, default_value_t = false)]
        json: bool,
        /// Target known flaky tests directly (comma-separated), skipping
        /// full-suite discovery. Phase 1 is scoped to just these.
        #[clap(long, value_delimiter = ',')]
        tests: Vec<String>,
        /// Read the target test list from a prior report.json or failures.json
        #[clap(long)]
        tests_from: Option<std::path::PathBuf>,
        /// Verify mode: run only the isolation phase on these tests
        /// (comma-separated) — the post-fix "is it fixed?" check
        #[clap(long, value_delimiter = ',')]
        verify: Vec<String>,
        /// Accepted for backwards-compat; reports are always saved
        #[clap(short, long, default_value_t = false, hide = true)]
        save: bool,
        /// Passthrough args forwarded to the phase-1 nextest invocation
        #[clap(last = true)]
        args: Vec<String>,
    },
}

fn run_command(command: Commands, sh: &Shell) -> eyre::Result<()> {
    match command {
        Commands::Test {
            args,
            coverage,
            rerun_failures,
            clean,
            no_update_failures,
            monitor,
            heap_profile,
            prune:
                PruneArgs {
                    no_prune,
                    window:
                        PruneWindow {
                            prune_grace_minutes,
                            prune_unused_days,
                        },
                },
        } => {
            let track = supports_prune(&args);
            if coverage && heap_profile {
                return Err(eyre::eyre!(
                    "--coverage and --heap-profile cannot be used together"
                ));
            }
            println!("cargo test");
            let _ = cmd!(
                sh,
                "cargo install --locked --version {NEXTEST_VERSION} cargo-nextest"
            )
            .remove_and_run();

            if coverage {
                println!("Installing llvm-tools and cargo-llvm-cov...");
                cmd!(sh, "rustup component add llvm-tools").run()?;

                // Check if the correct version is already installed
                let installed_version = std::process::Command::new("cargo")
                    .args(["llvm-cov", "--version"])
                    .output()
                    .ok()
                    .and_then(|o| String::from_utf8(o.stdout).ok())
                    .and_then(|s| {
                        // output is "cargo-llvm-cov 0.6.16"
                        s.split_whitespace().nth(1).map(str::to_owned)
                    });
                let needs_force = installed_version.as_deref() != Some(LLVM_COV_VERSION);
                if needs_force {
                    cmd!(
                        sh,
                        "cargo install --locked --force --version {LLVM_COV_VERSION} cargo-llvm-cov"
                    )
                    .remove_and_run()?;
                } else {
                    println!(
                        "cargo-llvm-cov {LLVM_COV_VERSION} already installed, skipping install"
                    );
                }
                cmd!(sh, "cargo llvm-cov clean --workspace").remove_and_run()?;
            }

            // this is needed otherwise some tests will fail (that assert panic messages)
            sh.set_var("RUST_BACKTRACE", "1");
            // Keep panic backtraces enabled while avoiding DWARF capture on eyre::Report errors
            sh.set_var("RUST_LIB_BACKTRACE", "0");

            // Handle --clean: clear failures and stats
            if clean {
                println!("Clearing failures and stats...");
                FailuresFile::clear()?;
                let stats_path = get_stats_file_path();
                if stats_path.exists() {
                    fs::remove_file(&stats_path)?;
                }
                // Also remove per-entry stats files in the stats.d/ directory
                let mut stats_dir_name = stats_path.file_name().unwrap_or_default().to_os_string();
                stats_dir_name.push(".d");
                let stats_dir = stats_path.with_file_name(stats_dir_name);
                if stats_dir.exists() {
                    fs::remove_dir_all(&stats_dir)?;
                }
            }

            if !no_update_failures {
                failures::ensure_dir()?;
            }

            // Determine which tests to run
            let failed_tests_filter: Option<Vec<String>> = if rerun_failures && !clean {
                let failures = FailuresFile::load();

                if failures.is_empty() {
                    println!(
                        "Warning: No recorded failures found in {}. Running all tests.",
                        get_failures_file_path().display()
                    );
                    None
                } else {
                    println!(
                        "\x1b[1;33mwarning: Rerunning failed tests\x1b[0m: {:?}",
                        failures.failed_tests
                    );
                    Some(failures.failed_tests)
                }
            } else {
                None
            };

            // Set env vars for the nextest-wrapper
            let stats_path = get_stats_file_path();
            sh.set_var(
                "NEXTEST_MONITOR_OUTPUT",
                stats_path.to_string_lossy().as_ref(),
            );
            if monitor {
                sh.set_var("NEXTEST_MONITOR_CPU", "1");
                sh.set_var("NEXTEST_MONITOR_MEMORY", "1");
                println!("Monitoring CPU and memory usage...");
            } else {
                sh.set_var("NEXTEST_MONITOR_CPU", "0");
                sh.set_var("NEXTEST_MONITOR_MEMORY", "0");
            }

            // Heap profiling setup
            if heap_profile {
                if cmd!(sh, "which heaptrack")
                    .quiet()
                    .remove_and_run()
                    .is_err()
                {
                    return Err(eyre::eyre!(
                        "heaptrack not found. Install it with:\n  \
                         Ubuntu/Debian: sudo apt-get install heaptrack\n  \
                         Fedora: sudo dnf install heaptrack\n  \
                         Arch: sudo pacman -S heaptrack"
                    ));
                }
                sh.set_var("NEXTEST_MONITOR_HEAP_PROFILE", "1");

                let heap_dir = get_stats_file_path()
                    .parent()
                    .unwrap()
                    .join("heap-profiles");
                fs::create_dir_all(&heap_dir)?;

                println!("Heap profiling enabled via heaptrack");
                println!("  Profiles will be written to: {}", heap_dir.display());
                println!(
                    "  Tip: use --test-threads 1 and target specific tests with -E 'test(name)'"
                );
            }

            // Build the wrapper binary and generate config
            let wrapper_features: Option<&str> = if heap_profile {
                Some("heap-profile")
            } else {
                None
            };

            let config_file = {
                let wrapper_path = build_wrapper(sh, wrapper_features)?;
                let wrapper_path_str = wrapper_path.to_string_lossy().to_string();

                generate_nextest_config(
                    &wrapper_path_str,
                    failed_tests_filter.as_deref(),
                    coverage,
                )?
            };

            let user_has_package = args
                .iter()
                .any(|a| a == "-p" || a == "--package" || a.starts_with("--package="));

            let mut nextest_args = if coverage {
                vec![
                    "llvm-cov".to_string(),
                    "nextest".to_string(),
                    "--no-report".to_string(),
                ]
            } else {
                vec!["nextest".to_string(), "run".to_string()]
            };

            if !user_has_package {
                nextest_args.push("--workspace".to_string());
            }
            // Only inject the default target selector (`--tests`: every target with
            // `test = true`, so not benches or `test = false` targets) when the caller
            // did not specify a target selector before any nested `--` (the
            // test-binary separator), so
            // `cargo xtask test -- --lib` / `-- --test foo` / `-- --all-targets`
            // work without clap duplicate-argument errors.
            let user_has_target_selector =
                args.iter().take_while(|a| a.as_str() != "--").any(|a| {
                    matches!(
                        a.as_str(),
                        "--lib"
                            | "--bins"
                            | "--bin"
                            | "--tests"
                            | "--test"
                            | "--benches"
                            | "--bench"
                            | "--examples"
                            | "--example"
                            | "--all-targets"
                    ) || a.starts_with("--bin=")
                        || a.starts_with("--test=")
                        || a.starts_with("--bench=")
                        || a.starts_with("--example=")
                });
            if !user_has_target_selector {
                nextest_args.push("--tests".to_string());
            }

            // Validate passthrough args don't conflict with xtask-injected flags.
            let user_has_config_file = args
                .iter()
                .any(|a| a == "--config-file" || a.starts_with("--config-file="));

            let user_has_profile = args
                .iter()
                .any(|a| a == "--profile" || a.starts_with("--profile="));

            let config_path = config_file.path().to_string_lossy().to_string();
            if user_has_config_file {
                return Err(eyre::eyre!(
                    "Do not pass --config-file via xtask passthrough args; xtask manages nextest config generation."
                ));
            }
            nextest_args.push("--config-file".to_string());
            nextest_args.push(config_path);

            // Use the rerun profile if filtering to failed tests
            if failed_tests_filter.is_some() {
                if user_has_profile {
                    return Err(eyre::eyre!(
                        "Do not pass --profile via xtask passthrough args when using --rerun-failures; xtask selects the profile."
                    ));
                }
                nextest_args.push("--profile".to_string());
                nextest_args.push("xtask-rerun-failures".to_string());
            } else if coverage {
                if user_has_profile {
                    return Err(eyre::eyre!(
                        "Do not pass --profile via xtask passthrough args when using --coverage; xtask selects the profile."
                    ));
                }
                nextest_args.push("--profile".to_string());
                nextest_args.push("coverage".to_string());
            } else if heap_profile {
                if user_has_profile {
                    return Err(eyre::eyre!(
                        "Do not pass --profile via xtask passthrough args when using --heap-profile; xtask selects the profile."
                    ));
                }
                nextest_args.push("--profile".to_string());
                nextest_args.push("heap-profile".to_string());
                nextest_args.push("--cargo-profile".to_string());
                nextest_args.push("heap-profile".to_string());
            }

            // Coverage builds into llvm-cov's own target dir and cleans it on every run.
            let user_has_message_format =
                args.iter().any(|a| a.starts_with("--cargo-message-format"));
            let collect = !coverage && !user_has_message_format;
            let prune = !no_prune && collect && track;
            if !prune {
                tracing::debug!(
                    no_prune,
                    coverage,
                    user_has_message_format,
                    "stale executable prune skipped"
                );
            }
            if collect {
                // Cargo's JSON names every executable this run built; diagnostics stay human.
                nextest_args.push("--cargo-message-format".to_string());
                nextest_args.push("json-render-diagnostics".to_string());
            }

            // Add user-provided args (by reference — args is needed later for coverage scope)
            nextest_args.extend(args.iter().cloned());

            // Held until the prune: a concurrent run's prune must not remove what this run uses.
            let run_lock = track.then(lock_target_dir).flatten();

            // Run nextest
            let run_started = SystemTime::now();
            let test_result = if collect {
                let (collected, result) = run_collecting(cmd!(sh, "cargo {nextest_args...}"))?;
                if track && collected.build_succeeded {
                    // Keyed by what selects the build, not by the generated config file's path.
                    // Also with the prune off: the record keeps another run's prune off these units.
                    record_run(
                        &format!("test {} {}", heap_profile, args.join(" ")),
                        &collected.artifacts,
                    );
                }
                if prune && collected.build_succeeded {
                    let (keep_after, unused_before) =
                        prune_deadlines(run_started, prune_grace_minutes, prune_unused_days);
                    // `cargo xtask` is `cargo run -p xtask`, a build nothing else records; without
                    // this record its dependencies read as duplicates and every xtask call
                    // rebuilds them.
                    if let Err(e) = run_recorded(
                        cmd!(
                            sh,
                            "cargo build --message-format json-render-diagnostics -p xtask"
                        ),
                        "xtask",
                    ) {
                        eprintln!("Warning: xtask build not recorded: {e}");
                    }
                    prune_after_run(
                        &collected.test_executables,
                        keep_after,
                        unused_before,
                        run_lock,
                    );
                } else if prune {
                    // A failed build reached only part of the graph: its record would be partial,
                    // and a prune against it would delete units the next build needs.
                    tracing::debug!("build did not succeed; usage record and prune skipped");
                }
                result
            } else {
                cmd!(sh, "cargo {nextest_args...}")
                    .remove_and_run()
                    .map_err(eyre::Report::from)
            };

            // Keep config file alive until after the command runs
            drop(config_file);

            // Process results and update failures file
            if !no_update_failures {
                let run_results = RunResults::load();
                let (passed, new_failed) = run_results.into_sets();

                let mut failures = if rerun_failures && !clean {
                    // When rerunning, start with existing failures
                    FailuresFile::load()
                } else {
                    // When running all tests, start clean
                    FailuresFile::default()
                };

                // Remove tests that now pass
                failures.failed_tests.retain(|t| !passed.contains(t));

                // Add new failures
                for failed in &new_failed {
                    if !failures.failed_tests.contains(failed) {
                        failures.failed_tests.push(failed.clone());
                    }
                }

                // Sort for consistent output
                failures.failed_tests.sort();

                // Save the updated failures
                failures.save()?;

                if failures.is_empty() {
                    if !passed.is_empty() {
                        println!("All tests passed! Failures file cleared.");
                    }
                } else {
                    println!(
                        "Recorded {} failed test(s) to {}",
                        failures.failed_tests.len(),
                        get_failures_file_path().display()
                    );
                }
            }

            // Generate coverage reports before propagating test failures,
            // so reports are available even when some tests fail.
            if coverage {
                println!("Generating coverage reports...");
                fs::create_dir_all("target/llvm-cov")?;

                // Forward package scope flags to `cargo llvm-cov report`.
                // The report subcommand only accepts --package/-p, not
                // --workspace or --exclude. When unsupported scope flags
                // are present, warn that report coverage may be broader.
                let mut scope_args: Vec<String> = Vec::new();
                let mut has_unsupported_scope = false;
                let mut iter = args.iter();
                while let Some(arg) = iter.next() {
                    if arg.starts_with("--package=") || arg.starts_with("-p=") {
                        scope_args.push(arg.clone()); // clone: collecting user args for reuse
                    } else if arg == "-p" || arg == "--package" {
                        scope_args.push(arg.clone()); // clone: collecting user args for reuse
                        if let Some(val) = iter.next() {
                            scope_args.push(val.clone()); // clone: collecting user args for reuse
                        }
                    } else if arg == "--exclude"
                        || arg.starts_with("--exclude=")
                        || arg == "--workspace"
                    {
                        has_unsupported_scope = true;
                        if arg == "--exclude" {
                            iter.next(); // skip the value
                        }
                    }
                }
                if has_unsupported_scope {
                    eprintln!(
                        "Warning: cargo llvm-cov report does not support --workspace/--exclude; \
                         report may include crates excluded from the test run"
                    );
                }

                let scope_args_lcov = scope_args.clone(); // clone: needed for lcov cmd! invocation
                let scope_args_json = scope_args.clone(); // clone: needed for json cmd! invocation
                let scope_args_mismatch = scope_args.clone(); // clone: needed for mismatch analysis
                let html_result = cmd!(
                    sh,
                    "cargo llvm-cov report --html --output-dir target/llvm-cov {scope_args...}"
                )
                .remove_and_run();

                if let Err(e) = &html_result {
                    eprintln!("Warning: HTML coverage report generation failed: {e}");
                }

                let lcov_result = cmd!(
                    sh,
                    "cargo llvm-cov report --lcov --output-path target/llvm-cov/lcov.info {scope_args_lcov...}"
                )
                .remove_and_run();

                let json_result = cmd!(
                    sh,
                    "cargo llvm-cov report --json --output-path target/llvm-cov/coverage.json {scope_args_json...}"
                )
                .remove_and_run();

                if html_result.is_ok() {
                    println!("  HTML report: target/llvm-cov/html/index.html");
                    if std::env::var("CI").is_err() {
                        #[cfg(target_os = "macos")]
                        let _ = cmd!(sh, "open target/llvm-cov/html/index.html").remove_and_run();

                        #[cfg(target_os = "linux")]
                        let _ =
                            cmd!(sh, "xdg-open target/llvm-cov/html/index.html").remove_and_run();
                    }
                }
                if lcov_result.is_ok() {
                    println!("  LCOV report: target/llvm-cov/lcov.info");
                }
                if json_result.is_ok() {
                    println!("  JSON report: target/llvm-cov/coverage.json");
                }

                if let Err(e) = lcov_result {
                    eprintln!("LCOV report generation failed: {e}");
                }
                if let Err(e) = json_result {
                    eprintln!("JSON report generation failed: {e}");
                }

                // Log which functions have mismatched coverage data
                if let Err(e) = log_coverage_mismatches(sh, &scope_args_mismatch) {
                    eprintln!("Warning: coverage mismatch analysis failed: {e}");
                }
            }

            test_result?;
        }
        Commands::Check { args, prune } => {
            let track = supports_prune(&args);
            let invocation = format!("check {}", args.join(" "));
            let args = with_workspace(args);
            println!("cargo check {}", args.join(" "));
            let (args, collect) = with_cargo_json(args);
            run_cargo_then_prune(
                cmd!(sh, "cargo check {args...}"),
                &invocation,
                &prune,
                collect,
                track,
            )?;
        }
        Commands::FullCheck { args, prune } => {
            let track = supports_prune(&args);
            let invocation = format!("full-check {}", args.join(" "));
            let args = with_workspace(args);
            println!(
                "cargo check --all-features --all-targets {}",
                args.join(" ")
            );
            let (args, collect) = with_cargo_json(args);
            run_cargo_then_prune(
                cmd!(sh, "cargo check --all-features --all-targets {args...}"),
                &invocation,
                &prune,
                collect,
                track,
            )?;
        }
        Commands::FullBacon { args } => {
            let _ = cmd!(sh, "cargo install --locked --version 3.16.0 bacon").remove_and_run();
            println!("bacon check-all ");
            cmd!(sh, "bacon check-all {args...}").remove_and_run()?;
        }
        Commands::Clippy { args, prune } => {
            let track = supports_prune(&args);
            println!("cargo clippy");
            let args = with_deny_warnings(args);
            let invocation = format!("clippy {}", args.join(" "));
            let (args, collect) = with_cargo_json(args);
            run_cargo_then_prune(
                cmd!(
                    sh,
                    "cargo clippy --workspace --tests --all-targets --locked {args...}"
                ),
                &invocation,
                &prune,
                collect,
                track,
            )?;
        }
        Commands::Prune { window } => run_manual_prune(&window)?,
        Commands::Fmt {
            check_only: only_check,
            args,
        } => {
            if only_check {
                cmd!(sh, "cargo fmt --all --check {args...}").remove_and_run()?;
            } else {
                println!("cargo fmt & clippy fix");
                cmd!(sh, "cargo fmt --all").remove_and_run()?;
                // clippy --fix applies both rustc and clippy suggestions, so a
                // separate `cargo fix` pass is unnecessary and would force a full
                // recompile (clippy uses a different compiler driver).
                // Deny warnings via clippy-driver args, not RUSTFLAGS — rustflags
                // fingerprint every git dep (Reth).
                let args = with_deny_warnings(args);
                cmd!(
                    sh,
                    "cargo clippy --fix --allow-dirty --allow-staged --workspace --tests --all-targets {args...}"
                )
                .remove_and_run()?;
            }
        }
        Commands::Doc { args } => {
            println!("cargo doc");
            // Outside CI, also open the generated docs in the browser. `--open`
            // lets cargo pick the right index page rather than hardcoding a
            // crate name.
            if std::env::var("CI").is_err() {
                cmd!(sh, "cargo doc --workspace --no-deps --open {args...}").remove_and_run()?;
            } else {
                cmd!(sh, "cargo doc --workspace --no-deps {args...}").remove_and_run()?;
            }
        }
        Commands::Typos => {
            println!("typos check");
            cmd!(sh, "cargo install --locked --version 1.35.4 typos-cli").remove_and_run()?;
            cmd!(sh, "typos").remove_and_run()?;
        }
        Commands::UnusedDeps => {
            println!("unused deps");
            cmd!(sh, "cargo install --locked --version 0.8.0 cargo-machete").remove_and_run()?;
            // The workspace-hack crate's dependencies only unify features; no code uses them.
            let metadata = MetadataCommand::new().no_deps().exec()?;
            let member_dirs: Vec<String> = metadata
                .workspace_packages()
                .into_iter()
                .filter(|package| package.name.as_str() != WORKSPACE_HACK)
                .filter_map(|package| package.manifest_path.parent().map(ToString::to_string))
                .collect();
            cmd!(sh, "cargo-machete {member_dirs...}").run()?;
        }
        Commands::Deny => {
            println!("deny bans");
            cmd!(sh, "cargo install --locked --version 0.20.2 cargo-deny").remove_and_run()?;
            cmd!(sh, "cargo deny check bans").remove_and_run()?;
        }
        Commands::WorkspaceHack { fix } => {
            println!("workspace-hack");
            cmd!(sh, "cargo install --locked --version 0.9.39 cargo-hakari").remove_and_run()?;
            if fix {
                cmd!(sh, "cargo hakari generate").remove_and_run()?;
            } else {
                cmd!(sh, "cargo hakari generate --diff").remove_and_run()?;
            }
            cmd!(sh, "cargo hakari verify").remove_and_run()?;
            let metadata = MetadataCommand::new().no_deps().exec()?;
            check_workspace_hack_lines(&metadata)?;
            check_test_only_members(&metadata)?;
        }
        Commands::BuildDups { release_guard } => {
            let metadata = MetadataCommand::new().no_deps().exec()?;
            let root = metadata.workspace_root.as_std_path();
            build_dups::check_release(root)?;
            if !release_guard {
                let members = metadata
                    .workspace_packages()
                    .into_iter()
                    .map(|package| {
                        let manifest = package
                            .manifest_path
                            .strip_prefix(&metadata.workspace_root)
                            .unwrap_or(&package.manifest_path);
                        (package.name.to_string(), manifest.to_string())
                    })
                    .collect();
                let manifest: toml::Table = fs::read_to_string(root.join("Cargo.toml"))?.parse()?;
                let dependency_keys = manifest
                    .get("workspace")
                    .and_then(|workspace| workspace.get("dependencies"))
                    .and_then(toml::Value::as_table)
                    .map(|table| table.keys().cloned().collect())
                    .unwrap_or_default();
                let workspace = build_dups::Workspace {
                    members,
                    member_ids: metadata
                        .workspace_members
                        .iter()
                        .map(|id| id.repr.clone())
                        .collect(),
                    dependency_keys,
                };
                build_dups::check_members(root, &workspace)?;
            }
        }
        Commands::EmissionSimulation => {
            println!("block reward emission simulation");
            cmd!(
                sh,
                "cargo run --bin irys-reward-curve-simulation --features=emission-sim"
            )
            .remove_and_run()?;
        }
        Commands::LocalChecks { with_tests, fix } => {
            // First: it reads only the catalogue files, so a bad catalogue fails before any build.
            run_command(
                Commands::Defects {
                    action: DefectsAction::Check { dir: None },
                },
                sh,
            )?;
            run_command(
                Commands::Fmt {
                    check_only: !fix,
                    args: vec![],
                },
                sh,
            )?;
            if !fix {
                // When --fix is used, `cargo clippy --fix` (in the Fmt handler)
                // already compiles the workspace with `-- -D warnings`.
                // Parsed, not built by hand, so the `XTASK_*` prune env vars apply.
                run_command(
                    Args::try_parse_from(["xtask", "check", "--", "--tests"])?.command,
                    sh,
                )?;
                run_command(Args::try_parse_from(["xtask", "clippy"])?.command, sh)?;
            }
            run_command(Commands::WorkspaceHack { fix }, sh)?;
            run_command(Commands::UnusedDeps, sh)?;
            run_command(Commands::Deny, sh)?;
            run_command(Commands::Typos, sh)?;
            if with_tests {
                // Parsed, not built by hand, so the `XTASK_*` env vars apply exactly as they do to
                // `cargo xtask test`.
                run_command(Args::try_parse_from(["xtask", "test"])?.command, sh)?
            }
        }
        Commands::Defects { action } => run_defects(action)?,
        Commands::CleanWorkspace => {
            // get workspace metadata
            let metadata = MetadataCommand::new().exec()?;
            // `cargo clean -p` deletes artifacts another xtask run may be using.
            let target = metadata.target_directory.as_std_path();
            let Some(_clean_lock) = prune::try_lock_run_exclusive(target)? else {
                eyre::bail!(
                    "another xtask run is using {}; cleaning would delete its files",
                    target.display()
                );
            };

            // filter for just workspace member packages
            let workspace_packages: Vec<&Package> = metadata
                .packages
                .iter()
                .filter(|pkg| metadata.workspace_members.contains(&pkg.id))
                .collect();

            // clean
            // note: can't parallelize due to locks on the build dir
            for package in workspace_packages {
                let name = package.name.to_string();
                println!("Cleaning {}", name);
                cmd!(sh, "cargo clean --package {name}").remove_and_run()?;
            }
        }
        Commands::MultiversionTest {
            binary_new,
            binary_old,
            old_ref,
            new_ref,
            test_targets,
            filter,
            profile,
            base_config_old,
            base_config_new,
            run_config,
            clean,
            clean_data,
            args,
        } => {
            println!("multiversion integration tests");
            let workspace_root = xtask::util::workspace_root();
            let multiversion_dir = workspace_root.join("target/multiversion");
            // Deleting under the target dir may remove another xtask run's files: clean only
            // while no other run holds the run lock.
            let clean_lock = if clean || clean_data {
                let dir = target_dir()?;
                let Some(lock) = prune::try_lock_run_exclusive(&dir)? else {
                    eyre::bail!(
                        "another xtask run is using {}; cleaning would delete its files",
                        dir.display()
                    );
                };
                Some(lock)
            } else {
                None
            };
            if clean {
                if multiversion_dir.exists() {
                    println!("Cleaning {}...", multiversion_dir.display());
                    fs::remove_dir_all(&multiversion_dir)?;
                    println!("Done.");
                } else {
                    println!("Nothing to clean (target/multiversion does not exist).");
                }
            } else if clean_data {
                let test_data_dir = multiversion_dir.join("test-data");
                if test_data_dir.exists() {
                    println!("Cleaning {}...", test_data_dir.display());
                    fs::remove_dir_all(&test_data_dir)?;
                    println!("Done.");
                } else {
                    println!("Nothing to clean (target/multiversion/test-data does not exist).");
                }
            }
            drop(clean_lock);
            let binary_new = binary_new
                .map(|p| {
                    std::fs::canonicalize(&p)
                        .map_err(|e| eyre::eyre!("binary_new: failed to canonicalize `{p}`: {e}"))
                })
                .transpose()?;
            let binary_old = binary_old
                .map(|p| {
                    std::fs::canonicalize(&p)
                        .map_err(|e| eyre::eyre!("binary_old: failed to canonicalize `{p}`: {e}"))
                })
                .transpose()?;
            // Generate a human-readable, collision-resistant run ID.
            let now = chrono::Local::now();
            let run_id = format!(
                "{}.{:03}-pid{}",
                now.format("%Y-%m-%d_%H-%M-%S"),
                now.timestamp_subsec_millis(),
                std::process::id()
            );
            let _dir = sh.push_dir(workspace_root.join("crates/tooling/multiversion-tests"));
            if let Some(ref path) = binary_new {
                sh.set_var("IRYS_BINARY_NEW", path);
            }
            if let Some(ref path) = binary_old {
                sh.set_var("IRYS_BINARY_OLD", path);
            }
            if let Some(ref git_ref) = old_ref {
                sh.set_var("IRYS_OLD_REF", git_ref);
            }
            if let Some(ref git_ref) = new_ref {
                sh.set_var("IRYS_NEW_REF", git_ref);
            }
            if let Some(ref p) = profile {
                sh.set_var("IRYS_BUILD_PROFILE", p);
            }
            let base_config_old = base_config_old
                .map(|p| {
                    std::fs::canonicalize(&p).map_err(|e| {
                        eyre::eyre!("base_config_old: failed to canonicalize `{p}`: {e}")
                    })
                })
                .transpose()?;
            let base_config_new = base_config_new
                .map(|p| {
                    std::fs::canonicalize(&p).map_err(|e| {
                        eyre::eyre!("base_config_new: failed to canonicalize `{p}`: {e}")
                    })
                })
                .transpose()?;
            if let Some(ref path) = base_config_old {
                sh.set_var("IRYS_BASE_CONFIG_OLD", path);
            }
            if let Some(ref path) = base_config_new {
                sh.set_var("IRYS_BASE_CONFIG_NEW", path);
            }
            let run_config = run_config
                .map(|p| {
                    std::fs::canonicalize(&p)
                        .map_err(|e| eyre::eyre!("run_config: failed to canonicalize `{p}`: {e}"))
                })
                .transpose()?;
            if let Some(ref path) = run_config {
                sh.set_var("IRYS_TEST_RUN_CONFIG", path);
            }
            sh.set_var("IRYS_RUN_ID", &run_id);

            // Pre-flight: when running *all* test targets, an explicit old version
            // must be specified to avoid testing CURRENT against itself.
            if test_targets.is_empty()
                && binary_old.is_none()
                && old_ref.as_deref().is_none_or(|r| r == "CURRENT")
            {
                return Err(eyre::eyre!(
                    "multiversion-test: running all tests requires an old version.\n\
                     Provide --binary-old <path> or --old-ref <git-ref> (not CURRENT)."
                ));
            }

            // Build cargo test invocation.
            // cargo test [--test <target>...] [--tests] <passthrough_cargo>
            //   -- --ignored --test-threads=1 --nocapture [<filter>] <passthrough_runner>
            let mut test_args = vec!["test".to_string()];
            if test_targets.is_empty() {
                // No specific test files — run all test targets.
                test_args.push("--tests".to_string());
            } else {
                for target in &test_targets {
                    test_args.push("--test".to_string());
                    test_args.push(target.clone());
                }
            }

            // Split passthrough args on `--` into cargo args and test runner args.
            let (cargo_passthrough, runner_passthrough) = match args.iter().position(|a| a == "--")
            {
                Some(pos) => (args[..pos].to_vec(), args[pos + 1..].to_vec()),
                None => (args, vec![]),
            };
            test_args.extend(cargo_passthrough);
            test_args.extend([
                "--".to_string(),
                "--ignored".to_string(),
                "--test-threads=1".to_string(),
                "--nocapture".to_string(),
            ]);
            if let Some(ref f) = filter {
                test_args.push(f.clone());
            }
            test_args.extend(runner_passthrough);
            // The test build and its test data share the target dir: keep a concurrent prune or
            // clean off them until the run's results are read.
            let run_lock = lock_target_dir();
            let result = cmd!(sh, "cargo {test_args...}").remove_and_run();
            let test_data_dir = multiversion_dir.join("test-data").join(&run_id);

            // Aggregate per-test .status marker files into a summary.
            write_status_summary(&test_data_dir);

            if result.is_err() {
                if test_data_dir.exists() {
                    eprintln!("test artifacts preserved at: {}", test_data_dir.display());
                }
                if let Ok(entries) = std::fs::read_dir(&multiversion_dir) {
                    for entry in entries.flatten() {
                        if entry.file_name().to_string_lossy().starts_with("worktree-") {
                            eprintln!("worktree preserved at: {}", entry.path().display());
                        }
                    }
                }
            }
            drop(run_lock);
            result?;
        }
        Commands::Flaky {
            iterations,
            stress_iterations,
            isolation_iterations,
            threads,
            clean,
            no_stress,
            no_isolation,
            tolerable_failures,
            isolation_log,
            json,
            tests,
            tests_from,
            verify,
            save: _,
            args,
        } => {
            run_flaky(
                sh,
                FlakyOptions {
                    iterations,
                    stress_iterations,
                    isolation_iterations,
                    threads,
                    clean,
                    no_stress,
                    no_isolation,
                    tolerable_failures,
                    isolation_log,
                    json,
                    tests,
                    tests_from,
                    verify,
                    args,
                },
            )?;
        }
    };
    Ok(())
}

const WORKSPACE_HACK: &str = "workspace-hack";

/// Every member except the hack crate depends on it as a dev-dependency, and only as one. A
/// missing, optional or target-specific line lets that member's tests build with their own feature
/// set, which duplicates dependency builds. A normal or build dependency puts test-only features
/// into release binaries. The default members are all members but the hack crate, so a command
/// without `-p` or `--workspace` does not put them into a binary either.
fn check_workspace_hack_lines(metadata: &cargo_metadata::Metadata) -> eyre::Result<()> {
    let mut wrong = Vec::new();
    for package in metadata.workspace_packages() {
        if package.name.as_str() == WORKSPACE_HACK {
            continue;
        }
        let lines: Vec<_> = package
            .dependencies
            .iter()
            .filter(|dep| dep.name == WORKSPACE_HACK)
            .collect();
        let unifies = matches!(
            lines.as_slice(),
            [dep] if dep.kind == cargo_metadata::DependencyKind::Development
                && dep.target.is_none()
                && !dep.optional
        );
        if !unifies {
            wrong.push(package.name.to_string());
        }
    }
    eyre::ensure!(
        wrong.is_empty(),
        "put `workspace-hack.workspace = true` under [dev-dependencies] (not optional, not \
         target-specific), and nowhere else, in: {}",
        wrong.join(", ")
    );
    let not_default: Vec<String> = metadata
        .workspace_packages()
        .into_iter()
        .filter(|package| {
            let is_default = metadata.workspace_default_members.contains(&package.id);
            is_default == (package.name.as_str() == WORKSPACE_HACK)
        })
        .map(|package| package.name.to_string())
        .collect();
    eyre::ensure!(
        not_default.is_empty(),
        "`default-members` in Cargo.toml must list every member but workspace-hack; fix: {}",
        not_default.join(", ")
    );
    Ok(())
}

/// Default members whose library is empty outside `cfg(test)`. A normal or build dependency would
/// put its features (`test-utils`) into every build that selects the workspace without `-p`, e.g.
/// `cargo run --bin irys`.
const TEST_ONLY_MEMBERS: [&str; 1] = ["irys-chain-tests"];

fn check_test_only_members(metadata: &cargo_metadata::Metadata) -> eyre::Result<()> {
    let mut wrong = Vec::new();
    let members = metadata.workspace_packages();
    for name in TEST_ONLY_MEMBERS {
        let package = members
            .iter()
            .find(|package| package.name.as_str() == name)
            .ok_or_else(|| eyre::eyre!("test-only package is not a workspace member: {name}"))?;
        for dep in &package.dependencies {
            if dep.kind != cargo_metadata::DependencyKind::Development {
                wrong.push(format!("{} -> {}", package.name, dep.name));
            }
        }
    }
    eyre::ensure!(
        wrong.is_empty(),
        "move these to [dev-dependencies] (the library is test-only): {}",
        wrong.join(", ")
    );
    Ok(())
}

/// `keep_after` is the older of the run start and the grace window. `unused_before` is that
/// instant or the unused-unit age, whichever is earlier.
fn prune_deadlines(
    run_started: SystemTime,
    grace_minutes: u64,
    unused_days: u64,
) -> (SystemTime, SystemTime) {
    let ago = |secs: u64| {
        SystemTime::now()
            .checked_sub(Duration::from_secs(secs))
            .unwrap_or(SystemTime::UNIX_EPOCH)
    };
    let keep_after = run_started.min(ago(grace_minutes.saturating_mul(60)));
    let unused_before = keep_after.min(ago(unused_days.saturating_mul(86_400)));
    (keep_after, unused_before)
}

fn report_prune(
    executables: &prune::PruneReport,
    units: &prune::UnitPruneReport,
    caches: &incremental::IncrementalPruneReport,
    keep_hint: bool,
) {
    let hint = if keep_hint {
        " (XTASK_NO_PRUNE=1 keeps them)"
    } else {
        ""
    };
    if executables.removed_executables > 0 {
        println!(
            "Pruned {} stale test executable(s), {} MiB{hint}",
            executables.removed_executables,
            executables.removed_bytes / (1024 * 1024)
        );
    }
    if units.removed_units + units.removed_build_dirs + units.removed_fingerprints > 0 {
        println!(
            "Pruned {} unused compilation unit(s), {} build-script dir(s) and {} orphan \
             fingerprint dir(s), {} MiB{hint}",
            units.removed_units,
            units.removed_build_dirs,
            units.removed_fingerprints,
            units.removed_bytes / (1024 * 1024)
        );
    }
    if caches.pruned_caches > 0 {
        println!(
            "Pruned {} unused incremental cache(s), {} MiB{hint}",
            caches.pruned_caches,
            caches.removed_bytes / (1024 * 1024)
        );
    }
    for failure in executables
        .failures
        .iter()
        .chain(&units.failures)
        .chain(&caches.failures)
    {
        eprintln!("Warning: {failure}");
    }
}

/// The exclusive lock, or `None` when another xtask run holds the shared lock.
fn lock_for_prune(target_dir: &std::path::Path) -> eyre::Result<Option<fs::File>> {
    prune::try_lock_run_exclusive(target_dir)
        .map_err(|e| eyre::eyre!("target dir lock failed: {e}"))
}

fn skipped_prune(target_dir: &std::path::Path) {
    println!(
        "Prune skipped: another xtask run is using {}",
        target_dir.display()
    );
}

/// Delete failures warn; pruning requires the exclusive xtask run lock.
fn prune_after_run(
    built: &[PathBuf],
    keep_after: SystemTime,
    unused_before: SystemTime,
    run_lock: Option<fs::File>,
) {
    tracing::debug!(built = built.len(), "test executables reported by cargo");
    let metadata = match MetadataCommand::new().no_deps().exec() {
        Ok(metadata) => metadata,
        Err(e) => {
            eprintln!("Warning: stale artifact prune skipped: {e}");
            return;
        }
    };
    let workspace_root = metadata.workspace_root.as_std_path();
    let target_dir = metadata.target_directory.as_std_path();
    // This run's own shared lock would block the exclusive one.
    drop(run_lock);
    let _prune_lock = match lock_for_prune(target_dir) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            skipped_prune(target_dir);
            return;
        }
        Err(e) => {
            eprintln!("Warning: prune skipped, {e}");
            return;
        }
    };
    let executables = prune::prune_stale_executables(workspace_root, target_dir, built, keep_after);
    let units = prune::prune_unused_units(target_dir, unused_before).unwrap_or_else(|e| {
        prune::UnitPruneReport {
            failures: vec![format!("{}: {e}", target_dir.display())],
            ..prune::UnitPruneReport::default()
        }
    });
    let caches = incremental::prune_incremental(target_dir, unused_before);
    report_prune(&executables, &units, &caches, true);
}

/// Whether the metadata target directory applies to the forwarded cargo arguments.
fn supports_prune(args: &[String]) -> bool {
    let supported = !args
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--target-dir" || arg.starts_with("--target-dir="));
    if !supported {
        eprintln!(
            "Warning: --target-dir is not supported by the prune; use CARGO_TARGET_DIR. Run lock, usage record and prune skipped."
        );
    }
    supported
}

/// Collect cargo artifacts unless the user chose a message format.
fn with_cargo_json(mut args: Vec<String>) -> (Vec<String>, bool) {
    let collect = !args
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--message-format" || arg.starts_with("--message-format="));
    if collect {
        args.splice(
            0..0,
            ["--message-format".into(), "json-render-diagnostics".into()],
        );
    }
    (args, collect)
}

/// Record a successful cargo build, then prune. The shared lock covers the build. The prune takes
/// the exclusive lock after that, same as [`prune_after_run`].
fn run_cargo_then_prune(
    cmd: xshell::Cmd<'_>,
    invocation: &str,
    prune_args: &PruneArgs,
    collect: bool,
    track: bool,
) -> eyre::Result<()> {
    let run_started = SystemTime::now();
    let run_lock = track.then(lock_target_dir).flatten();
    if !collect {
        return cmd.remove_and_run().map_err(eyre::Report::from);
    }
    let (collected, result) = run_collecting(cmd)?;
    if track && collected.build_succeeded {
        // Also with the prune off: the record keeps another run's prune off these units.
        record_run(invocation, &collected.artifacts);
    }
    if track && collected.build_succeeded && !prune_args.no_prune {
        let (keep_after, unused_before) = prune_deadlines(
            run_started,
            prune_args.window.prune_grace_minutes,
            prune_args.window.prune_unused_days,
        );
        prune_after_run(
            &collected.test_executables,
            keep_after,
            unused_before,
            run_lock,
        );
    }
    result
}

/// `cargo xtask prune`: the same deletion as a build command, with no compile. Units are pruned from
/// usage records; incremental caches by age, except those of the units in use. `XTASK_NO_PRUNE` does not apply. A held run lock skips the deletion and the command still exits 0.
fn run_manual_prune(window: &PruneWindow) -> eyre::Result<()> {
    let metadata = MetadataCommand::new().no_deps().exec()?;
    manual_prune(
        metadata.workspace_root.as_std_path(),
        metadata.target_directory.as_std_path(),
        window,
    );
    Ok(())
}

/// The two passes do not depend on each other: a failure in one does not stop the other, and
/// each prints its report. A directory or file that a pass could not read or delete is a
/// warning, not an error of the command: the rest of the work is done. When the target dir
/// cannot be locked, that is a warning too, and nothing is pruned.
fn manual_prune(
    workspace_root: &std::path::Path,
    target_dir: &std::path::Path,
    window: &PruneWindow,
) {
    let _prune_lock = match lock_for_prune(target_dir) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            skipped_prune(target_dir);
            return;
        }
        Err(e) => {
            eprintln!("Warning: prune skipped, {e}");
            return;
        }
    };
    let (keep_after, unused_before) = prune_deadlines(
        SystemTime::now(),
        window.prune_grace_minutes,
        window.prune_unused_days,
    );
    let recorded = prune::prune_recorded(workspace_root, target_dir, keep_after, unused_before);
    // Incremental caches are never needed for a correct build, so they go with or without records.
    let caches = incremental::prune_incremental(target_dir, unused_before);
    if matches!(recorded, Ok(None)) {
        println!("No live usage records; no compilation units pruned.");
    }
    let units = recorded.as_ref().ok().and_then(Option::as_ref);
    report_prune(
        units.map_or(&prune::PruneReport::default(), |report| &report.executables),
        units.map_or(&prune::UnitPruneReport::default(), |report| &report.units),
        &caches,
        false,
    );
    if let Err(e) = recorded {
        eprintln!("Warning: unit prune failed: {e}");
    }
}

fn run_defects(action: DefectsAction) -> eyre::Result<()> {
    match action {
        DefectsAction::Check { dir } => {
            let dir = dir.unwrap_or_else(defects::default_dir);
            let problems = defects::catalogue::check(&dir);
            for problem in &problems {
                println!("{problem}");
            }
            if !problems.is_empty() {
                eyre::bail!("defect catalogue: {} problem(s)", problems.len());
            }
        }
        DefectsAction::Trend {
            dir,
            since,
            last_releases,
        } => {
            let catalogue = load_valid_catalogue(dir)?;
            let window = match (since, last_releases) {
                (Some(date), _) => Some(defects::trend::Window::Since(date)),
                (None, Some(count)) => {
                    let sh = Shell::new()?;
                    let tags: Vec<String> = cmd!(sh, "git tag --list")
                        .read()?
                        .lines()
                        .map(str::to_owned)
                        .collect();
                    let releases = defects::trend::last_releases(&tags, usize::try_from(count)?);
                    let names: Vec<&str> = releases.iter().map(String::as_str).collect();
                    println!("window: {}", names.join(", "));
                    Some(defects::trend::Window::Releases(releases))
                }
                (None, None) => None,
            };
            let rows = defects::trend::trend(&catalogue, window.as_ref());
            print!("{}", defects::trend::render_trend(&rows, window.is_some()));
        }
        DefectsAction::Scan { dir, base, head } => {
            let catalogue = load_valid_catalogue(dir)?;
            let classes = defects::scan::compile(&catalogue)?;
            let sh = Shell::new()?;
            // Git paths are relative to the repo root, but `ls-files` lists them relative to
            // the current directory, and only below it: run every git command from the root.
            let root = PathBuf::from(cmd!(sh, "git rev-parse --show-toplevel").read()?);
            sh.change_dir(&root);
            let base = match base {
                Some(base) => base,
                None => {
                    // A worktree's local `master` is often stale; prefer the remote branch.
                    let master = if cmd!(sh, "git rev-parse --verify --quiet origin/master")
                        .quiet()
                        .ignore_stdout()
                        .run()
                        .is_ok()
                    {
                        "origin/master"
                    } else {
                        "master"
                    };
                    let base = cmd!(sh, "git merge-base {master} HEAD")
                        .read()
                        .map_err(|err| {
                            eyre::eyre!(
                                "cannot find the merge-base of HEAD and {master}; pass --base: {err}"
                            )
                        })?;
                    println!("base: {base} (merge-base of HEAD and {master})");
                    base
                }
            };
            // Fixed prefixes: a user's `diff.mnemonicPrefix` or `diff.noprefix` must not change
            // the `+++ b/<path>` lines that the parser reads.
            let diff_args = [
                "-U0",
                "--inter-hunk-context=0",
                "--find-renames",
                "--no-color",
                "--no-ext-diff",
                "--src-prefix=a/",
                "--dst-prefix=b/",
            ];
            let range = match &head {
                Some(head) => format!("{base}...{head}"),
                None => base,
            };
            // `core.quotepath=false`: a non-ASCII path stays as it is, not an escaped string.
            let diff = cmd!(
                sh,
                "git -c core.quotepath=false diff {diff_args...} {range}"
            )
            .read()?;
            let mut added = defects::scan::parse_added_lines(&diff);
            if head.is_none() {
                // `git diff` does not show untracked files: scan each one in full.
                let untracked = cmd!(
                    sh,
                    "git -c core.quotepath=false ls-files -z --others --exclude-standard"
                )
                .read()?;
                for path in untracked.split('\0').filter(|p| !p.is_empty()) {
                    match std::fs::read_to_string(root.join(path)) {
                        Ok(text) => added.extend(defects::scan::file_as_added_lines(path, &text)),
                        // A file that is not UTF-8 text (binary) has no lines to scan.
                        Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {}
                        Err(err) => println!("not scanned: {path}: {err}"),
                    }
                }
            }
            let tracked = cmd!(sh, "git -c core.quotepath=false ls-files -z").read()?;
            let tracked: Vec<&str> = tracked.split('\0').filter(|p| !p.is_empty()).collect();
            for (class, glob) in defects::scan::unmatched_paths(&classes, &tracked) {
                println!("class {class}: paths glob {glob} matches no tracked file");
            }
            let hits = defects::scan::scan(&classes, &added);
            for hit in &hits {
                println!(
                    "{}  {}:{}  {}",
                    hit.class,
                    hit.path,
                    hit.line,
                    hit.text.trim()
                );
            }
            println!("{} lead(s); verify each before you report it.", hits.len());
            let unscanned: Vec<&str> = catalogue
                .classes
                .iter()
                .filter(|class| class.meta.patterns.is_empty())
                .map(|class| class.slug.as_str())
                .collect();
            if !unscanned.is_empty() {
                println!(
                    "classes with no scan pattern (read the diff for these): {}",
                    unscanned.join(", ")
                );
            }
        }
    }
    Ok(())
}

/// Loads the catalogue and refuses to continue if it has problems, so that `trend` and `scan`
/// never work from a partial catalogue.
fn load_valid_catalogue(dir: Option<PathBuf>) -> eyre::Result<defects::catalogue::Catalogue> {
    let dir = dir.unwrap_or_else(defects::default_dir);
    let (catalogue, mut problems) = defects::catalogue::load(&dir);
    problems.extend(defects::catalogue::validate(&catalogue));
    for problem in &problems {
        eprintln!("{problem}");
    }
    if !problems.is_empty() {
        eyre::bail!(
            "defect catalogue: {} problem(s); run `cargo xtask defects check`",
            problems.len()
        );
    }
    Ok(catalogue)
}

fn main() -> eyre::Result<()> {
    color_eyre::install()?;
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();
    let sh = Shell::new()?;
    let args = Args::parse();
    run_command(args.command, &sh)
}

/// Scans per-test `.status` marker files and writes an aggregate `status.txt`.
///
/// Each test's `Cluster::start()` writes `.status = "RUNNING"` into its run
/// subdirectory; `Cluster::shutdown()` overwrites it with `"PASSED"`.  If the
/// test panicked, shutdown never ran and the marker stays `RUNNING` → FAILED.
fn write_status_summary(run_dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(run_dir) else {
        return;
    };

    let mut tests: Vec<(String, String, Option<String>, Option<String>)> = entries
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let raw = match std::fs::read_to_string(e.path().join(".status")) {
                Ok(contents) => contents,
                Err(err) => {
                    eprintln!("warning: failed to read .status for {name}: {err}");
                    "FAILED".to_string()
                }
            };
            let mut lines = raw.lines();
            let status_line = lines.next().unwrap_or("").trim();
            let status = match status_line {
                "PASSED" => "PASSED",
                "RUNNING" => "FAILED",
                other => other,
            };
            let mut old_ref = None;
            let mut new_ref = None;
            for line in lines {
                if let Some(val) = line.strip_prefix("old_ref: ") {
                    old_ref = Some(val.to_owned());
                } else if let Some(val) = line.strip_prefix("new_ref: ") {
                    new_ref = Some(val.to_owned());
                }
            }
            (name, status.to_owned(), old_ref, new_ref)
        })
        .collect();

    if tests.is_empty() {
        return;
    }

    tests.sort();

    let mut summary = String::new();
    for (name, status, old_ref, new_ref) in &tests {
        let mut line = format!("{name}: {status}");
        if let Some(r) = old_ref {
            line.push_str(&format!(" (old: {r}"));
            if let Some(r) = new_ref {
                line.push_str(&format!(", new: {r})"));
            } else {
                line.push(')');
            }
        } else if let Some(r) = new_ref {
            line.push_str(&format!(" (new: {r})"));
        }
        line.push('\n');
        summary.push_str(&line);
    }

    let path = run_dir.join("status.txt");
    if let Err(e) = std::fs::write(&path, &summary) {
        eprintln!("warning: failed to write status summary: {e}");
    } else {
        eprintln!("test status summary: {}", path.display());
    }
}

/// Parse `"warning: N functions have mismatched data"` from llvm-cov stderr.
/// Returns 0 if the line is absent.
fn parse_mismatch_count_from_stderr(stderr: &str) -> usize {
    stderr
        .lines()
        .find_map(|l| {
            let n = l
                .strip_prefix("warning: ")
                .and_then(|r| r.strip_suffix(" functions have mismatched data"))?;
            n.parse().ok()
        })
        .unwrap_or(0)
}

/// Parse `cargo llvm-cov report --json` output and return mangled symbol names
/// whose `count` field is zero, filtered to names that belong to workspace
/// crates (i.e. contain one of `crate_names` as a substring).
fn collect_zero_coverage_from_json(
    json_str: &str,
    crate_names: &[String],
) -> eyre::Result<HashSet<String>> {
    let json: serde_json::Value = serde_json::from_str(json_str)?;
    let set = json
        .pointer("/data/0/functions")
        .and_then(|v| v.as_array())
        .map(|funcs| {
            funcs
                .iter()
                .filter_map(|f| {
                    let name = f.get("name")?.as_str()?;
                    let count = f.get("count")?.as_u64()?;
                    if count == 0 && crate_names.iter().any(|c| name.contains(c.as_str())) {
                        Some(name.to_owned())
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(set)
}

/// Return the path to the most-recently-modified `.profdata` file inside
/// `dir`, or `None` if the directory is missing or contains no `.profdata`.
fn find_latest_profdata(dir: PathBuf) -> Option<PathBuf> {
    let entries = fs::read_dir(&dir).ok()?;
    entries
        .filter_map(std::result::Result::ok)
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "profdata"))
        .max_by_key(|e| {
            e.metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
        })
        .map(|e| e.path())
}

/// Parse `llvm-profdata show --all-functions` output and return the set of
/// mangled symbol names whose `Function count` is greater than zero, filtered
/// to names belonging to workspace crates.
///
/// llvm-profdata show --all-functions output format (tested LLVM 18/19):
/// ```text
///   <function_name>:        (2-space indent)
///     Hash: 0x...           (4-space indent)
///     Counters: N
///     Function count: M     ← M > 0 means the function was called
/// ```
/// Format is not guaranteed stable; if parsing fails we return an empty set.
fn collect_executed_from_profdata(
    profdata_output: &str,
    crate_names: &[String],
) -> HashSet<String> {
    let mut current_func: Option<String> = None;
    let mut executed: HashSet<String> = HashSet::new();
    for line in profdata_output.lines() {
        if line.starts_with("  ") && !line.starts_with("    ") && line.ends_with(':') {
            let name = line.trim().trim_end_matches(':');
            current_func = if crate_names.iter().any(|c| name.contains(c.as_str())) {
                Some(name.to_owned())
            } else {
                None
            };
        } else if let Some(ref func) = current_func
            && let Some(count_str) = line.trim().strip_prefix("Function count: ")
        {
            if count_str.parse::<u64>().is_ok_and(|c| c > 0) {
                executed.insert(func.clone());
            }
            current_func = None;
        }
    }
    executed
}

/// Detect and log functions with mismatched coverage data.
///
/// When llvm-cov encounters a function whose profdata hash doesn't match the
/// binary's coverage mapping hash, it silently drops that function's counters.
/// This identifies those functions by cross-referencing: functions that were
/// executed (non-zero `Function count` in profdata) but show zero coverage in
/// the JSON export are the hash mismatches. Results are filtered to workspace
/// crates to avoid noise from std/deps.
fn log_coverage_mismatches(sh: &Shell, scope_args: &[String]) -> eyre::Result<()> {
    // Run `cargo llvm-cov report --json` via std::process::Command so we can
    // capture stderr, where llvm-cov emits "warning: N functions have
    // mismatched data". xshell's Cmd::read() only captures stdout.
    let mut cmd = std::process::Command::new("cargo");
    cmd.args(["llvm-cov", "report", "--json"]);
    cmd.args(scope_args);
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    for k in RING_ENV_VARS {
        cmd.env_remove(k);
    }
    let output = cmd.output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(eyre::eyre!("cargo llvm-cov report --json failed: {stderr}"));
    }
    let json_str = String::from_utf8(output.stdout)?;
    let stderr_str = String::from_utf8_lossy(&output.stderr);

    if !stderr_str.is_empty() {
        eprintln!(
            "  [debug] cargo llvm-cov report --json stderr ({} bytes):",
            stderr_str.len()
        );
        for line in stderr_str.lines().take(10) {
            eprintln!("  [debug]   {line}");
        }
    } else {
        eprintln!("  [debug] cargo llvm-cov report --json produced no stderr");
    }

    let mismatch_count = parse_mismatch_count_from_stderr(&stderr_str);

    if mismatch_count == 0 {
        println!("  No coverage data mismatches detected.");
        return Ok(());
    }

    println!("  llvm-cov reports {mismatch_count} functions with mismatched coverage data.");
    println!("  Identifying affected workspace functions...");

    // Collect workspace crate names (hyphens → underscores) for filtering
    let metadata = MetadataCommand::new().exec()?;
    let crate_names: Vec<String> = metadata
        .workspace_packages()
        .iter()
        .map(|p| p.name.replace('-', "_"))
        .collect();

    // From the JSON export: workspace functions with zero execution count.
    // Hash-mismatched functions appear in the export (from the binary's coverage
    // mapping) but their profdata counters aren't applied, leaving count == 0.
    let zero_coverage = collect_zero_coverage_from_json(&json_str, &crate_names)?;

    // From profdata: workspace functions that were actually executed.
    let llvm_cov_target_dir = metadata
        .target_directory
        .as_std_path()
        .join("llvm-cov-target");
    let Some(profdata_path) = find_latest_profdata(llvm_cov_target_dir) else {
        println!("    (skipping function identification: no profdata file found)");
        return Ok(());
    };

    // Locate llvm-profdata via rustc sysroot
    let sysroot = cmd!(sh, "rustc --print sysroot").read()?;
    let rustc_info = cmd!(sh, "rustc -vV").read()?;
    let host_triple = rustc_info
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .ok_or_else(|| eyre::eyre!("could not determine host triple from rustc -vV"))?;
    let llvm_profdata = format!("{sysroot}/lib/rustlib/{host_triple}/bin/llvm-profdata");

    let profdata_str = profdata_path.display().to_string();
    let profdata_output = cmd!(sh, "{llvm_profdata} show --all-functions {profdata_str}").read()?;

    let executed = collect_executed_from_profdata(&profdata_output, &crate_names);

    // Intersection: executed in profdata ∩ zero coverage in export = hash mismatch.
    // Both sources use mangled symbol names from the coverage mapping.
    let mut mismatched: Vec<&String> = executed.intersection(&zero_coverage).collect();
    mismatched.sort();

    if mismatched.is_empty() {
        println!("    No workspace functions affected (mismatches are in dependencies).");
    } else {
        println!(
            "  Affected workspace functions ({} of {mismatch_count}):",
            mismatched.len()
        );
        let log_path = PathBuf::from("target/llvm-cov/mismatched-functions.txt");
        let mut file = fs::File::create(&log_path)?;
        for (i, func) in mismatched.iter().enumerate() {
            writeln!(file, "{func}")?;
            if i < 30 {
                println!("    {func}");
            }
        }
        if mismatched.len() > 30 {
            println!(
                "    ... and {} more (see {})",
                mismatched.len() - 30,
                log_path.display()
            );
        }
        println!("  Full list: {}", log_path.display());
        println!("  Tip: pipe through `rustfilt` to demangle function names");
    }

    Ok(())
}

#[cfg(test)]
mod coverage_mismatch_tests {
    use super::*;
    use irys_testing_utils::TempDirBuilder;

    #[test]
    fn test_parse_mismatch_count_present() {
        let stderr = "some preamble\nwarning: 135 functions have mismatched data\nother line\n";
        assert_eq!(parse_mismatch_count_from_stderr(stderr), 135);
    }

    #[test]
    fn test_parse_mismatch_count_absent() {
        assert_eq!(
            parse_mismatch_count_from_stderr("no relevant lines here"),
            0
        );
        assert_eq!(parse_mismatch_count_from_stderr(""), 0);
    }

    #[test]
    fn test_parse_mismatch_count_zero() {
        let stderr = "warning: 0 functions have mismatched data\n";
        assert_eq!(parse_mismatch_count_from_stderr(stderr), 0);
    }

    #[test]
    fn test_collect_zero_coverage_from_json_basic() {
        let json = r#"{
            "data": [{
                "functions": [
                    {"name": "my_crate::foo", "count": 0},
                    {"name": "my_crate::bar", "count": 5},
                    {"name": "other_crate::baz", "count": 0},
                    {"name": "my_crate::qux", "count": 0}
                ]
            }]
        }"#;
        let crate_names = vec!["my_crate".to_owned()];
        let result = collect_zero_coverage_from_json(json, &crate_names).unwrap();
        assert_eq!(result.len(), 2);
        assert!(result.contains("my_crate::foo"));
        assert!(result.contains("my_crate::qux"));
        assert!(!result.contains("my_crate::bar")); // count > 0
        assert!(!result.contains("other_crate::baz")); // not in workspace
    }

    #[test]
    fn test_collect_zero_coverage_from_json_empty_functions() {
        let json = r#"{"data": [{"functions": []}]}"#;
        let crate_names = vec!["my_crate".to_owned()];
        let result = collect_zero_coverage_from_json(json, &crate_names).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn test_collect_zero_coverage_from_json_missing_path() {
        let json = r#"{"data": []}"#;
        let crate_names = vec!["my_crate".to_owned()];
        let result = collect_zero_coverage_from_json(json, &crate_names).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn test_find_latest_profdata_missing_dir() {
        let result = find_latest_profdata(PathBuf::from("/nonexistent/path/xyz"));
        assert!(result.is_none());
    }

    #[test]
    fn test_find_latest_profdata_empty_dir() {
        let tmp = TempDirBuilder::new().build();
        let result = find_latest_profdata(tmp.path().to_path_buf());
        assert!(result.is_none());
    }

    #[test]
    fn test_find_latest_profdata_picks_newest() {
        let tmp = TempDirBuilder::new().build();
        let old = tmp.path().join("old.profdata");
        let new = tmp.path().join("new.profdata");
        std::fs::write(&old, b"").unwrap();
        let old_mtime = std::fs::metadata(&old).unwrap().modified().unwrap();
        // Poll until new's mtime is strictly newer than old's — filesystem timestamp
        // granularity varies and a fixed sleep is unreliable.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            std::fs::write(&new, b"").unwrap();
            let new_mtime = std::fs::metadata(&new).unwrap().modified().unwrap();
            if new_mtime > old_mtime {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for filesystem mtime to advance"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let result = find_latest_profdata(tmp.path().to_path_buf()).unwrap();
        assert_eq!(result, new);
    }

    #[test]
    fn test_find_latest_profdata_ignores_non_profdata() {
        let tmp = TempDirBuilder::new().build();
        std::fs::write(tmp.path().join("coverage.txt"), b"").unwrap();
        std::fs::write(tmp.path().join("data.json"), b"").unwrap();
        let result = find_latest_profdata(tmp.path().to_path_buf());
        assert!(result.is_none());
    }

    #[test]
    fn test_collect_executed_from_profdata_basic() {
        let output = "  my_crate::foo:
    Hash: 0xabc
    Counters: 3
    Function count: 7
  my_crate::bar:
    Hash: 0xdef
    Counters: 1
    Function count: 0
  other_crate::baz:
    Hash: 0x111
    Counters: 2
    Function count: 4
";
        let crate_names = vec!["my_crate".to_owned()];
        let result = collect_executed_from_profdata(output, &crate_names);
        assert!(result.contains("my_crate::foo"));
        assert!(!result.contains("my_crate::bar")); // count == 0
        assert!(!result.contains("other_crate::baz")); // not in workspace
    }

    #[test]
    fn test_collect_executed_from_profdata_empty() {
        let result = collect_executed_from_profdata("", &["my_crate".to_owned()]);
        assert!(result.is_empty());
    }

    #[test]
    fn test_collect_executed_from_profdata_no_workspace_funcs() {
        let output = "\
  std::foo:\n\
    Hash: 0xabc\n\
    Function count: 10\n";
        let crate_names = vec!["my_crate".to_owned()];
        let result = collect_executed_from_profdata(output, &crate_names);
        assert!(result.is_empty());
    }

    #[test]
    fn prune_command_has_no_no_prune_switch() {
        match Args::try_parse_from(["xtask", "prune"]).unwrap().command {
            Commands::Prune { window } => {
                assert_eq!(window.prune_grace_minutes, DEFAULT_PRUNE_GRACE_MINUTES);
                assert_eq!(window.prune_unused_days, DEFAULT_PRUNE_UNUSED_DAYS);
            }
            other => panic!("expected prune, got {other:?}"),
        }
        assert!(Args::try_parse_from(["xtask", "prune", "--no-prune"]).is_err());
    }

    #[test]
    fn manual_prune_prunes_nothing_when_it_cannot_lock_the_target_dir() {
        let tmp = TempDirBuilder::new().build();
        // The lock file cannot be made: a file is where the target dir must be.
        let target = tmp.path().join("target");
        fs::write(&target, b"").unwrap();
        let window = PruneWindow {
            prune_grace_minutes: DEFAULT_PRUNE_GRACE_MINUTES,
            prune_unused_days: DEFAULT_PRUNE_UNUSED_DAYS,
        };

        // This is a warning: the call returns, and the command exits 0.
        manual_prune(tmp.path(), &target, &window);

        assert!(target.is_file());
    }

    #[test]
    fn manual_prune_runs_the_cache_pass_when_the_unit_pass_fails() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = TempDirBuilder::new().build();
        let target = tmp.path().join("target");
        let deps = target.join("debug/deps");
        fs::create_dir_all(&deps).unwrap();
        let three_days_ago = SystemTime::now() - Duration::from_secs(3 * 86_400);
        let age = |path: &std::path::Path| {
            let file = fs::File::open(path).unwrap();
            file.set_modified(three_days_ago).unwrap();
        };
        let used = deps.join("libused-0123456789abcdef.rmeta");
        let unused = deps.join("libunused-fedcba9876543210.rmeta");
        for unit in [&used, &unused] {
            fs::write(unit, b"").unwrap();
            age(unit);
        }
        prune::record_usage(&target, "check", &[used]).unwrap();
        fs::create_dir_all(target.join("debug/.fingerprint")).unwrap();
        let cache = target.join("debug/incremental/unused-1abc");
        let session = cache.join("s-hond61b5m7-1ou68uz-ajen328g");
        fs::create_dir_all(&session).unwrap();
        age(&session);
        age(&cache);
        // The unit pass cannot delete the unused unit from a read-only directory.
        fs::set_permissions(&deps, fs::Permissions::from_mode(0o555)).unwrap();
        if fs::write(deps.join("probe"), b"").is_ok() {
            // This user (root) can write to a read-only directory, so the unit pass cannot fail.
            return;
        }
        let window = PruneWindow {
            prune_grace_minutes: DEFAULT_PRUNE_GRACE_MINUTES,
            prune_unused_days: DEFAULT_PRUNE_UNUSED_DAYS,
        };

        // The failure of the unit pass is a warning.
        manual_prune(tmp.path(), &target, &window);

        fs::set_permissions(&deps, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(unused.exists());
        assert!(!session.exists());
    }

    #[test]
    fn test_only_packages_must_be_workspace_members() {
        let id = "path+file:///workspace/tests#irys-chain-tests@0.1.0";
        let mut metadata: cargo_metadata::Metadata = serde_json::from_value(serde_json::json!({
            "packages": [{
                "name": "irys-chain-tests", "version": "0.1.0", "id": id,
                "dependencies": [], "targets": [], "features": {},
                "manifest_path": "/workspace/tests/Cargo.toml"
            }],
            "workspace_members": [id], "workspace_root": "/workspace",
            "target_directory": "/workspace/target", "version": 1
        }))
        .unwrap();
        assert!(check_test_only_members(&metadata).is_ok());
        // A dependency with this name is not enough.
        metadata.workspace_members.clear();
        let error = check_test_only_members(&metadata).unwrap_err().to_string();
        assert!(error.contains("irys-chain-tests"), "{error}");
        assert!(error.contains("not a workspace member"), "{error}");
        metadata.packages.clear();
        assert!(check_test_only_members(&metadata).is_err());
    }

    #[test]
    fn target_dir_arguments_disable_prune_support() {
        for args in [
            vec!["--target-dir", "elsewhere"],
            vec!["--target-dir=elsewhere"],
        ] {
            let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
            assert!(!supports_prune(&args));
        }
        assert!(supports_prune(&[]));
        assert!(supports_prune(
            &["--target=x86_64-unknown-linux-gnu".into()]
        ));
        assert!(supports_prune(&["--".into(), "--target-dir=filter".into()]));
    }

    #[test]
    fn cargo_json_collection_preserves_user_message_formats() {
        for args in [
            vec!["--message-format", "short"],
            vec!["--message-format=json"],
        ] {
            let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
            let (forwarded, collect) = with_cargo_json(args.clone());
            assert!(!collect);
            assert_eq!(forwarded, args);
        }
        let (args, collect) = with_cargo_json(vec!["--tests".into()]);
        assert!(collect);
        assert_eq!(
            args,
            ["--message-format", "json-render-diagnostics", "--tests"]
        );
        let (_, collect) = with_cargo_json(vec!["--".into(), "--message-format=short".into()]);
        assert!(collect);
    }

    #[test]
    fn check_forwards_cargo_args_and_accepts_prune_flags() {
        match Args::try_parse_from([
            "xtask",
            "check",
            "--no-prune",
            "--prune-grace-minutes",
            "5",
            "--",
            "--tests",
        ])
        .unwrap()
        .command
        {
            Commands::Check { args, prune } => {
                assert_eq!(args, ["--tests"]);
                assert!(prune.no_prune);
                assert_eq!(prune.window.prune_grace_minutes, 5);
            }
            other => panic!("expected check, got {other:?}"),
        }
        assert!(matches!(
            Args::try_parse_from(["xtask", "check", "--", "--tests"])
                .unwrap()
                .command,
            Commands::Check { .. }
        ));
        assert!(matches!(
            Args::try_parse_from(["xtask", "clippy"]).unwrap().command,
            Commands::Clippy { .. }
        ));
    }
}
