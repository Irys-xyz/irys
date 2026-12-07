//! Shared helpers used across xtask commands.

use crate::{build_dups, prune};
use cargo_metadata::{Message, MetadataCommand, TargetKind};
use std::collections::HashSet;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::PathBuf;
use std::process::Stdio;
use xshell::{Cmd, Shell, cmd};

/// Pinned cargo-nextest version, shared by `xtask test` and `xtask flaky` so the
/// two install the same binary whenever the version changes.
pub const NEXTEST_VERSION: &str = "0.9.124";

/// Env vars that Ring's build.rs emits rerun conditions for, many of which are
/// absent under a regular `cargo check`, causing unnecessary rebuilds when
/// alternating between `cargo check` and xtask commands.
// TODO: remove once briansmith/ring#2454 is resolved and released; that issue
// tracks spurious rebuilds caused by ring's build.rs rerun conditions
pub const RING_ENV_VARS: &[&str] = &[
    "CARGO_MANIFEST_DIR",
    "CARGO_PKG_NAME",
    "CARGO_PKG_VERSION_MAJOR",
    "CARGO_PKG_VERSION_MINOR",
    "CARGO_PKG_VERSION_PATCH",
    "CARGO_PKG_VERSION_PRE",
    "CARGO_MANIFEST_LINKS",
    "RING_PREGENERATE_ASM",
    // "OUT_DIR",
    "CARGO_CFG_TARGET_ARCH",
    "CARGO_CFG_TARGET_OS",
    "CARGO_CFG_TARGET_ENV",
    "CARGO_CFG_TARGET_ENDIAN",
    // "DEBUG",
];

pub fn remove_ring_env_vars(cmd: Cmd<'_>) -> Cmd<'_> {
    let mut c = cmd;
    for k in RING_ENV_VARS {
        c = c.env_remove(k);
    }
    c
}

/// Append `-- -D warnings` so clippy fails on rustc/clippy warnings without
/// putting that flag in `RUSTFLAGS` (Cargo fingerprints rustflags on every
/// crate, including git deps).
pub fn with_deny_warnings(mut args: Vec<String>) -> Vec<String> {
    if !args.iter().any(|a| a == "--") {
        args.push("--".into());
    }
    let already = args
        .iter()
        .any(|a| a == "-Dwarnings" || a == "-D=warnings" || a == "--deny=warnings")
        || args
            .windows(2)
            .any(|w| (w[0] == "-D" || w[0] == "--deny") && w[1] == "warnings");
    if !already {
        args.push("-D".into());
        args.push("warnings".into());
    }
    args
}

pub trait CmdExt {
    fn remove_and_run(self) -> Result<(), xshell::Error>;
    fn remove_and_read(self) -> Result<String, xshell::Error>;
}

impl CmdExt for Cmd<'_> {
    fn remove_and_run(self) -> Result<(), xshell::Error> {
        remove_ring_env_vars(self).run()
    }

    fn remove_and_read(self) -> Result<String, xshell::Error> {
        remove_ring_env_vars(self).read()
    }
}

/// Prepend `--workspace` unless `args` already select packages: cargo accepts `--workspace` with
/// `-p` and then checks every member, so `-p foo` passed through to
/// `check` or `flaky` would no longer narrow the run.
pub fn with_workspace(args: Vec<String>) -> Vec<String> {
    let selects_packages = args.iter().any(|a| {
        a == "-p"
            || a == "--package"
            || a == "--workspace"
            || a == "--all"
            || a.starts_with("--package=")
            || (a.starts_with("-p") && a.len() > 2)
    });
    if selects_packages {
        args
    } else {
        std::iter::once("--workspace".to_string())
            .chain(args)
            .collect()
    }
}

/// Quote a string for safe inclusion in a `bash -c` command line.
/// Wraps in single quotes; embedded single quotes become `'\''`.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// What one cargo invocation reported building or reusing.
#[derive(Default)]
pub struct Collected {
    /// Test executables, bin targets left out: a bin's unit-test executable shares its crate
    /// root with the bin itself, which the run still needs.
    pub test_executables: Vec<PathBuf>,
    /// Every artifact file and build-script output dir.
    pub artifacts: Vec<PathBuf>,
    /// Cargo reported a successful build. A failed build lists only the units it reached, so its
    /// artifacts must not replace a complete usage record.
    pub build_succeeded: bool,
    /// Package id of each unit that cargo compiled, not reused.
    pub rebuilt_units: Vec<String>,
}

/// Run a cargo command with its JSON on stdout: echo every other stdout line, and collect what
/// cargo reports.
pub fn run_collecting(cmd: Cmd<'_>) -> eyre::Result<(Collected, eyre::Result<()>)> {
    let mut command: std::process::Command = remove_ring_env_vars(cmd).into();
    let display = format!("{command:?}");
    eprintln!("$ {display}");
    let mut child = command.stdout(Stdio::piped()).spawn()?;
    let mut reader = BufReader::new(child.stdout.take().expect("stdout is piped"));
    let mut collected = Collected::default();
    let mut out = std::io::stdout().lock();
    // Lines are bytes, not strings: test output under `--no-capture` need not be UTF-8. After a
    // failed echo (stdout closed, as under `| head`) keep draining, so nextest never hits a full
    // or broken pipe.
    let mut echo_ok = true;
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                // Nothing drains the pipe any more, so waiting alone could block forever.
                let _ = child.kill();
                let _ = child.wait();
                return Err(e.into());
            }
        }
        match serde_json::from_slice::<Message>(&line) {
            Ok(Message::CompilerArtifact(artifact)) => {
                if !artifact.fresh {
                    collected
                        .rebuilt_units
                        .push(artifact.package_id.repr.clone());
                }
                let test_exe = artifact.profile.test && !artifact.target.is_kind(TargetKind::Bin);
                if let Some(exe) = artifact.executable {
                    if test_exe {
                        collected
                            .test_executables
                            .push(exe.clone().into_std_path_buf());
                    }
                    collected.artifacts.push(exe.into_std_path_buf());
                }
                collected.artifacts.extend(
                    artifact
                        .filenames
                        .into_iter()
                        .map(cargo_metadata::camino::Utf8PathBuf::into_std_path_buf),
                );
            }
            Ok(Message::BuildScriptExecuted(script)) => {
                collected.artifacts.push(script.out_dir.into_std_path_buf());
            }
            Ok(Message::BuildFinished(finished)) => {
                collected.build_succeeded = finished.success;
            }
            Ok(Message::TextLine(_)) | Err(_) => {
                echo_ok = echo_ok && out.write_all(&line).is_ok();
            }
            Ok(_) => {}
        }
    }
    let status = child.wait()?;
    report_rebuilt_dependencies(&collected.rebuilt_units);
    let result = if status.success() {
        Ok(())
    } else {
        Err(eyre::eyre!("command exited with {status}: {display}"))
    };
    Ok((collected, result))
}

/// Say which dependency units (not workspace members) a build compiled. Expected on a cold target
/// dir, after a dependency change, and between check, build and clippy; otherwise it is duplicate
/// work.
fn report_rebuilt_dependencies(rebuilt_units: &[String]) {
    if rebuilt_units.is_empty() {
        return;
    }
    // Members by id: a local Reth checkout is a path dependency, not a member, and stays listed.
    let members: HashSet<String> = match MetadataCommand::new().no_deps().exec() {
        Ok(metadata) => metadata
            .workspace_members
            .into_iter()
            .map(|id| id.repr)
            .collect(),
        Err(e) => {
            tracing::debug!("rebuild report skipped: {e}");
            return;
        }
    };
    let rebuilt: Vec<&str> = rebuilt_units
        .iter()
        .filter(|id| !members.contains(*id))
        .map(|id| build_dups::package_name(id))
        .collect();
    if rebuilt.is_empty() {
        return;
    }
    let mut names = rebuilt.clone();
    names.sort_unstable();
    names.dedup();
    const SHOWN: usize = 10;
    let more = names.len().saturating_sub(SHOWN);
    let suffix = if more > 0 {
        format!(" and {more} more packages")
    } else {
        String::new()
    };
    eprintln!(
        "Rebuilt {} dependency unit(s): {}{suffix}. Expected on a cold target dir, after a \
         dependency change, or between check, build and clippy; otherwise \
         `cargo xtask build-dups` finds feature differences.",
        rebuilt.len(),
        names[..names.len().min(SHOWN)].join(", ")
    );
}

/// Run a cargo build command through [`run_collecting`] and record what it used, so the unit
/// prune keeps it. A failed build keeps the previous record; a failed record only warns. The
/// shared run lock is held from before the build until the record is written, so no prune runs
/// while the build's units are in use but not yet recorded.
pub fn run_recorded(cmd: Cmd<'_>, invocation: &str) -> eyre::Result<()> {
    let _run_lock = lock_target_dir();
    let (collected, result) = run_collecting(cmd)?;
    if collected.build_succeeded {
        record_run(invocation, &collected.artifacts);
    }
    result
}

/// This workspace's root: the nearest ancestor directory (the start included) that holds a
/// `Cargo.lock`.
///
/// The search starts at `CARGO_MANIFEST_DIR` when set (`cargo xtask` and `cargo test` set it),
/// else at the current directory, so the xtask binary also works when run directly. Both are read
/// at run time, not with `env!`, which would compile the checkout path into xtask so the build
/// cache could not share it across worktrees.
pub fn workspace_root() -> PathBuf {
    let start = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::current_dir()
                .expect("current directory is readable when CARGO_MANIFEST_DIR is unset")
        });
    start
        .ancestors()
        .find(|dir| dir.join("Cargo.lock").is_file())
        .unwrap_or_else(|| {
            panic!(
                "no Cargo.lock in {} or any parent directory: run xtask inside the workspace",
                start.display()
            )
        })
        .to_path_buf()
}

/// This workspace's target dir, as cargo resolves it.
pub fn target_dir() -> eyre::Result<PathBuf> {
    Ok(MetadataCommand::new()
        .no_deps()
        .exec()?
        .target_directory
        .into_std_path_buf())
}

/// Hold the shared run lock on this workspace's target dir (see [`prune::lock_run_shared`]), so
/// no other xtask run prunes what this one builds and runs. A run that cannot take it only warns.
pub fn lock_target_dir() -> Option<std::fs::File> {
    let locked =
        target_dir().and_then(|dir| prune::lock_run_shared(&dir).map_err(eyre::Report::from));
    match locked {
        Ok(lock) => Some(lock),
        Err(e) => {
            eprintln!(
                "Warning: target dir not locked; a concurrent prune may remove its files: {e}"
            );
            None
        }
    }
}

pub fn record_run(invocation: &str, artifacts: &[PathBuf]) {
    if artifacts.is_empty() {
        return;
    }
    let recorded = MetadataCommand::new()
        .no_deps()
        .exec()
        .map_err(eyre::Report::from)
        .and_then(|m| {
            prune::record_usage(m.target_directory.as_std_path(), invocation, artifacts)
                .map_err(eyre::Report::from)
        });
    if let Err(e) = recorded {
        eprintln!("Warning: artifact usage not recorded: {e}");
    }
}

/// Build the nextest-wrapper binary, optionally with additional features.
/// Returns the path to the built binary.
pub fn build_wrapper(sh: &Shell, features: Option<&str>) -> eyre::Result<PathBuf> {
    println!("Building nextest-wrapper...");
    let mut build_args = vec![
        "build".to_string(),
        "--message-format".to_string(),
        "json-render-diagnostics".to_string(),
        "--package".to_string(),
        "nextest-monitor".to_string(),
        "--bin".to_string(),
        "nextest-wrapper".to_string(),
    ];
    if let Some(feat) = features {
        build_args.push("--features".to_string());
        build_args.push(feat.to_string());
    }
    let invocation = format!("nextest-wrapper {}", features.unwrap_or_default());
    run_recorded(cmd!(sh, "cargo {build_args...}"), &invocation)?;

    // Get the target directory
    let metadata = MetadataCommand::new().exec()?;
    let target_dir = metadata.target_directory.as_std_path();
    let wrapper_path = target_dir.join("debug").join("nextest-wrapper");

    if !wrapper_path.exists() {
        return Err(eyre::eyre!(
            "Failed to find built wrapper at {}",
            wrapper_path.display()
        ));
    }

    Ok(wrapper_path)
}

#[cfg(test)]
mod tests {
    use super::{with_deny_warnings, with_workspace};

    #[test]
    fn adds_deny_when_empty() {
        assert_eq!(with_deny_warnings(vec![]), ["--", "-D", "warnings"]);
    }

    #[test]
    fn keeps_cargo_args_before_dashdash() {
        assert_eq!(
            with_deny_warnings(vec!["--all-features".into()]),
            ["--all-features", "--", "-D", "warnings"]
        );
    }

    #[test]
    fn does_not_duplicate_existing_deny() {
        assert_eq!(
            with_deny_warnings(vec![
                "--all-features".into(),
                "--".into(),
                "-Dwarnings".into()
            ]),
            ["--all-features", "--", "-Dwarnings"]
        );
    }

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| (*a).to_string()).collect()
    }

    #[test]
    fn adds_workspace_without_a_package_selection() {
        assert_eq!(
            with_workspace(strings(&["--tests"])),
            ["--workspace", "--tests"]
        );
    }

    #[test]
    fn keeps_a_package_selection() {
        for args in [
            &["-p", "xtask"][..],
            &["-pxtask"],
            &["--package", "xtask"],
            &["--package=xtask"],
            &["--workspace"],
        ] {
            assert_eq!(with_workspace(strings(args)), strings(args), "{args:?}");
        }
    }
}
