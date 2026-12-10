//! Find compilation units that one cargo command builds again because it resolved other features
//! than another command.
//!
//! Cargo resolves features from the packages a command selects. A unit whose features, profile or
//! dependencies differ gets another hash, so `cargo test -p <crate>` can rebuild units that
//! `--workspace` already built. This reads cargo's build plan (`--unit-graph`, unstable, enabled
//! with `RUSTC_BOOTSTRAP=1`) and compiles nothing.
//!
//! The plan does not show every input of a unit's hash: check units built with and without
//! `--test` both read `"check"`. Compare commands of the same kind (`--tests` with `--tests`).

use eyre::{WrapErr as _, bail};
use serde::Deserialize;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::hash::{Hash as _, Hasher as _};
use std::path::Path;
use std::process::Command;

#[derive(Debug, Deserialize)]
pub struct UnitGraph {
    units: Vec<Unit>,
}

#[derive(Debug, Deserialize)]
struct Unit {
    pkg_id: String,
    target: UnitTarget,
    profile: serde_json::Value,
    platform: Option<String>,
    #[serde(default)]
    is_std: bool,
    mode: String,
    features: Vec<String>,
    dependencies: Vec<UnitDep>,
}

#[derive(Debug, Deserialize)]
struct UnitTarget {
    kind: Vec<String>,
    name: String,
}

#[derive(Debug, Deserialize)]
struct UnitDep {
    index: usize,
}

/// `(name, version)` from a cargo package id `<source>#name@version`. Cargo writes
/// `<source>#version` when the name is the last path segment of the source.
fn package_name_version(pkg_id: &str) -> (&str, &str) {
    let (source, fragment) = pkg_id.rsplit_once('#').unwrap_or(("", pkg_id));
    match fragment.split_once('@') {
        Some((name, version)) => (name, version),
        None => {
            let path = source.split('?').next().unwrap_or(source);
            (path.rsplit('/').next().unwrap_or(fragment), fragment)
        }
    }
}

pub fn package_name(pkg_id: &str) -> &str {
    package_name_version(pkg_id).0
}

/// Package ids of the workspace members, as `cargo metadata` and cargo's JSON messages write them.
/// A path dependency that is not a member (a local Reth checkout) is not in it.
pub type MemberIds = HashSet<String>;

impl Unit {
    fn package_name(&self) -> &str {
        package_name(&self.pkg_id)
    }

    fn is_member(&self, members: &MemberIds) -> bool {
        members.contains(&self.pkg_id)
    }

    fn is_lib(&self) -> bool {
        self.target
            .kind
            .iter()
            .any(|kind| kind == "lib" || kind == "proc-macro")
    }
}

impl UnitGraph {
    /// One key per unit: equal keys mean cargo builds the unit once. The key covers what cargo
    /// hashes into a unit's metadata: package, target, mode, profile (not its name, which cargo
    /// leaves out), features, platform, std flag and the keys of its dependencies.
    fn unit_keys(&self) -> Vec<u64> {
        fn key(graph: &UnitGraph, index: usize, memo: &mut Vec<Option<u64>>) -> u64 {
            if let Some(key) = memo[index] {
                return key;
            }
            let unit = &graph.units[index];
            let mut deps: Vec<u64> = unit
                .dependencies
                .iter()
                .map(|dep| key(graph, dep.index, memo))
                .collect();
            deps.sort_unstable();
            let mut features = unit.features.clone();
            features.sort();
            let mut hasher = DefaultHasher::new();
            unit.pkg_id.hash(&mut hasher);
            unit.target.name.hash(&mut hasher);
            unit.target.kind.hash(&mut hasher);
            unit.mode.hash(&mut hasher);
            let mut profile = unit.profile.clone();
            if let Some(fields) = profile.as_object_mut() {
                fields.remove("name");
            }
            profile.to_string().hash(&mut hasher);
            features.hash(&mut hasher);
            unit.platform.hash(&mut hasher);
            unit.is_std.hash(&mut hasher);
            deps.hash(&mut hasher);
            let value = hasher.finish();
            memo[index] = Some(value);
            value
        }
        let mut memo = vec![None; self.units.len()];
        (0..self.units.len())
            .map(|index| key(self, index, &mut memo))
            .collect()
    }

    /// Features of each member library in `mode`, keyed by package name.
    fn member_lib_features(
        &self,
        mode: &str,
        members: &MemberIds,
    ) -> BTreeMap<String, BTreeSet<String>> {
        let mut features: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for unit in &self.units {
            if unit.is_member(members) && unit.is_lib() && unit.mode == mode {
                features
                    .entry(unit.package_name().to_string())
                    .or_default()
                    .extend(unit.features.iter().cloned());
            }
        }
        features
    }
}

/// Units of one command that no reference command builds.
#[derive(Debug, Default)]
pub struct ExtraUnits {
    pub dependency_units: usize,
    pub workspace_units: usize,
    /// Packages whose build script runs again.
    pub build_scripts: BTreeSet<String>,
}

impl ExtraUnits {
    pub fn is_empty(&self) -> bool {
        self.dependency_units == 0 && self.workspace_units == 0
    }
}

/// The unit keys of the reference commands.
pub fn known_units(references: &[&UnitGraph]) -> HashSet<u64> {
    references
        .iter()
        .flat_map(|reference| reference.unit_keys())
        .collect()
}

pub fn extra_units(graph: &UnitGraph, known: &HashSet<u64>, members: &MemberIds) -> ExtraUnits {
    let mut extra = ExtraUnits::default();
    for (unit, key) in graph.units.iter().zip(graph.unit_keys()) {
        if known.contains(&key) {
            continue;
        }
        if unit.is_member(members) {
            extra.workspace_units += 1;
        } else {
            extra.dependency_units += 1;
        }
        if unit.mode == "run-custom-build" {
            extra.build_scripts.insert(unit.package_name().to_string());
        }
    }
    extra
}

/// Member features that `reference` gives a library and `graph` does not.
pub fn missing_member_features(
    graph: &UnitGraph,
    reference: &UnitGraph,
    mode: &str,
    members: &MemberIds,
) -> BTreeMap<String, BTreeSet<String>> {
    let reference_features = reference.member_lib_features(mode, members);
    graph
        .member_lib_features(mode, members)
        .into_iter()
        .filter_map(|(name, features)| {
            let missing: BTreeSet<String> = reference_features
                .get(&name)?
                .difference(&features)
                .cloned()
                .collect();
            (!missing.is_empty()).then_some((name, missing))
        })
        .collect()
}

/// `cargo <args> --locked --unit-graph`, run in `workspace_root`. `--locked`: the plan of the
/// committed lock file, as the `--locked` image builds use it.
pub fn unit_graph(workspace_root: &Path, args: &[&str]) -> eyre::Result<UnitGraph> {
    let output = Command::new("cargo")
        .args(args)
        .args(["--locked", "--unit-graph", "-Z", "unstable-options"])
        .env("RUSTC_BOOTSTRAP", "1")
        .current_dir(workspace_root)
        .output()
        .wrap_err("run cargo --unit-graph")?;
    if !output.status.success() {
        bail!(
            "cargo {} --unit-graph failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    serde_json::from_slice(&output.stdout).wrap_err("parse cargo --unit-graph output")
}

/// A feature name that only tests, benches or fuzzing should turn on.
fn is_test_only(feature: &str) -> bool {
    feature == "arbitrary"
        || ["test", "bench", "fuzz", "mock"]
            .iter()
            .any(|word| feature.contains(word))
}

/// Test-only `(package@version, feature)` pairs the release binaries had when this guard was
/// added. Remove an entry once its cause is gone (the guard fails on a stale entry). Add one only
/// after review: it ships test code in the node. A version bump of a listed crate needs the new
/// version here.
const RELEASE_ALLOWED: &[(&str, &str)] = &[
    // In quanta 0.13's own default features (pulled in by reth-primitives-traits 0.9).
    ("quanta@0.13.0", "flaky_tests"),
    ("quanta@0.13.0", "mock"),
];

/// `(package, binary)` built for release, each checked with default and with all features
/// (`docker/Dockerfile.debug` accepts `CARGO_FEATURES`).
pub const RELEASE_BINARIES: &[(&str, &str)] = &[("irys-node", "irys"), ("irys-cli", "irys-cli")];

/// The test-only `(package@version, feature)` pairs in a build, and whether workspace-hack is in it.
pub fn test_only_features(graph: &UnitGraph) -> (BTreeSet<(String, String)>, bool) {
    let mut found = BTreeSet::new();
    let mut has_hack = false;
    for unit in &graph.units {
        let (name, version) = package_name_version(&unit.pkg_id);
        has_hack |= name == "workspace-hack";
        for feature in unit.features.iter().filter(|f| is_test_only(f)) {
            found.insert((format!("{name}@{version}"), feature.clone()));
        }
    }
    (found, has_hack)
}

fn is_allowed((package, feature): &(String, String)) -> bool {
    RELEASE_ALLOWED.contains(&(package.as_str(), feature.as_str()))
}

/// Release binaries contain no test-only feature beyond `RELEASE_ALLOWED`, and every entry there
/// is still needed.
pub fn check_release(workspace_root: &Path) -> eyre::Result<()> {
    #[derive(Deserialize)]
    struct Platforms {
        platforms: Vec<String>,
    }
    // Use Hakari's list so the release guard covers the same platforms.
    let config: Platforms = toml::from_str(&std::fs::read_to_string(
        workspace_root.join(".config/hakari.toml"),
    )?)?;
    let mut failed = Vec::new();
    let mut seen_allowed = BTreeSet::new();
    for (package, binary) in RELEASE_BINARIES {
        for all_features in [false, true] {
            // `None`: the host build, as the release image builds it.
            for target in std::iter::once(None).chain(config.platforms.iter().map(Some)) {
                let mut options = Vec::new();
                if all_features {
                    options.push("--all-features");
                }
                if let Some(target) = target {
                    options.extend(["--target", target.as_str()]);
                }
                let mut args = vec!["build", "--release", "--bin", binary, "-p", package];
                args.extend(&options);
                let (found, has_hack) = test_only_features(&unit_graph(workspace_root, &args)?);
                let mut violations: Vec<String> = found
                    .iter()
                    .filter(|pair| !is_allowed(pair))
                    .map(|(package, feature)| format!("{package}/{feature}"))
                    .collect();
                if has_hack {
                    violations.push("workspace-hack is in the build".to_string());
                }
                seen_allowed.extend(found.into_iter().filter(is_allowed));
                let label = [*binary]
                    .into_iter()
                    .chain(options)
                    .collect::<Vec<_>>()
                    .join(" ");
                if violations.is_empty() {
                    println!("release {label}: no new test-only features");
                } else {
                    failed.push(format!("{label}: {}", violations.join(", ")));
                }
            }
        }
    }
    if !failed.is_empty() {
        bail!(
            "release binaries get test-only features. A normal dependency turns them on; move it \
             to [dev-dependencies]. `cargo tree -p <package> -e features -i <crate>` shows which \
             one. After a version bump of an allowed crate, update RELEASE_ALLOWED.\n{}",
            failed.join("\n")
        );
    }
    let stale: Vec<String> = RELEASE_ALLOWED
        .iter()
        .filter(|(package, feature)| {
            !seen_allowed.contains(&(package.to_string(), feature.to_string()))
        })
        .map(|(package, feature)| format!("{package}/{feature}"))
        .collect();
    if !stale.is_empty() {
        bail!(
            "remove from RELEASE_ALLOWED in xtask/src/build_dups.rs, no release build has them: {}",
            stale.join(", ")
        );
    }
    Ok(())
}

/// The workspace as [`check_members`] needs it.
pub struct Workspace {
    /// `(package name, manifest path relative to the root)` of each member.
    pub members: Vec<(String, String)>,
    pub member_ids: MemberIds,
    /// Keys of `[workspace.dependencies]`: a hint says `workspace = true` only for these.
    pub dependency_keys: BTreeSet<String>,
}

/// Compare `cargo check|build -p <member> --tests` with the workspace build, for every member.
pub fn check_members(workspace_root: &Path, workspace: &Workspace) -> eyre::Result<()> {
    let mut found = false;
    let mut hints: BTreeMap<String, BTreeMap<String, BTreeSet<String>>> = BTreeMap::new();
    let mut third_party = BTreeSet::new();
    for mode in ["check", "build"] {
        let tests = unit_graph(workspace_root, &[mode, "--workspace", "--tests"])?;
        let all_targets = unit_graph(workspace_root, &[mode, "--workspace", "--all-targets"])?;
        let known = known_units(&[&tests, &all_targets]);
        for (member, manifest) in &workspace.members {
            let graph = unit_graph(workspace_root, &[mode, "-p", member, "--tests"])?;
            let extra = extra_units(&graph, &known, &workspace.member_ids);
            if extra.is_empty() {
                continue;
            }
            found = true;
            let scripts = if extra.build_scripts.is_empty() {
                String::new()
            } else {
                let names: Vec<_> = extra.build_scripts.iter().cloned().collect();
                format!("; build scripts run again: {}", names.join(", "))
            };
            println!(
                "{mode} -p {member} --tests: {} dependency and {} workspace unit(s) not in the \
                 workspace build{scripts}",
                extra.dependency_units, extra.workspace_units
            );
            if extra.dependency_units > 0 {
                third_party.insert(member.clone());
            }
            let missing = missing_member_features(&graph, &tests, mode, &workspace.member_ids);
            for (crate_name, features) in missing {
                hints
                    .entry(manifest.clone())
                    .or_default()
                    .entry(crate_name)
                    .or_default()
                    .extend(features);
            }
        }
    }
    if !found {
        println!("No member's test build differs from the workspace build.");
        return Ok(());
    }
    for (manifest, crates) in &hints {
        println!("In {manifest} [dev-dependencies] (merge into an existing entry for the crate):");
        for (crate_name, features) in crates {
            let list: Vec<String> = features.iter().map(|f| format!("\"{f}\"")).collect();
            if workspace.dependency_keys.contains(crate_name) {
                println!(
                    "  {crate_name} = {{ workspace = true, features = [{}] }}",
                    list.join(", ")
                );
            } else {
                println!("  {crate_name}: add features [{}]", list.join(", "));
            }
        }
    }
    if !third_party.is_empty() {
        println!(
            "Dependency units differ for: {}. Run `cargo xtask workspace-hack --fix`.",
            third_party.into_iter().collect::<Vec<_>>().join(", ")
        );
    }
    bail!("single-crate test builds rebuild units the workspace build already has")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn unit(
        pkg_id: &str,
        kind: &str,
        mode: &str,
        features: &[&str],
        deps: &[usize],
    ) -> serde_json::Value {
        json!({
            "pkg_id": pkg_id,
            "target": { "kind": [kind], "name": "t" },
            "profile": { "name": "dev" },
            "platform": null,
            "mode": mode,
            "features": features,
            "dependencies": deps.iter().map(|i| json!({ "index": i })).collect::<Vec<_>>(),
        })
    }

    fn graph(units: Vec<serde_json::Value>) -> UnitGraph {
        serde_json::from_value(json!({ "units": units })).unwrap()
    }

    const SERDE: &str = "registry+https://github.com/rust-lang/crates.io-index#serde@1.0.0";
    const TYPES: &str = "path+file:///ws/crates/types#irys-types@0.1.0";
    const LOCAL_RETH: &str = "path+file:///ws/ext/reth/crates/db#reth-db@1.11.1";

    fn members() -> MemberIds {
        MemberIds::from([TYPES.to_string()])
    }

    fn extra(narrow: &UnitGraph, reference: &UnitGraph) -> ExtraUnits {
        extra_units(narrow, &known_units(&[reference]), &members())
    }

    #[test]
    fn package_name_reads_every_pkg_id_form() {
        assert_eq!(package_name(SERDE), "serde");
        assert_eq!(
            package_name("path+file:///ws/crates/workspace-hack#0.1.0"),
            "workspace-hack"
        );
        assert_eq!(
            package_name("git+https://github.com/foo/serde?rev=abc#1.0.0"),
            "serde"
        );
        assert_eq!(package_name_version(TYPES), ("irys-types", "0.1.0"));
    }

    #[test]
    fn a_dependency_feature_change_makes_its_dependents_extra_too() {
        let reference = graph(vec![
            unit(SERDE, "lib", "build", &["std", "rc"], &[]),
            unit(TYPES, "lib", "build", &[], &[0]),
        ]);
        let narrow = graph(vec![
            unit(SERDE, "lib", "build", &["std"], &[]),
            unit(TYPES, "lib", "build", &[], &[0]),
        ]);

        let found = extra(&narrow, &reference);

        assert_eq!(found.dependency_units, 1);
        assert_eq!(found.workspace_units, 1);
        assert!(extra(&reference, &reference).is_empty());
    }

    #[test]
    fn a_path_dependency_that_is_not_a_member_counts_as_a_dependency() {
        let reference = graph(vec![unit(LOCAL_RETH, "lib", "build", &["std"], &[])]);
        let narrow = graph(vec![unit(LOCAL_RETH, "lib", "build", &[], &[])]);
        assert_eq!(extra(&narrow, &reference).dependency_units, 1);
    }

    #[test]
    fn feature_order_and_profile_name_do_not_make_a_unit_extra() {
        let reference = graph(vec![unit(SERDE, "lib", "build", &["rc", "std"], &[])]);
        let mut narrow_unit = unit(SERDE, "lib", "build", &["std", "rc"], &[]);
        // `cargo test` names the profile "test", `cargo build --tests` names it "dev"; cargo
        // reuses the artifact.
        narrow_unit["profile"]["name"] = json!("test");
        assert!(extra(&graph(vec![narrow_unit]), &reference).is_empty());
    }

    #[test]
    fn reports_missing_member_features_and_build_scripts() {
        let reference = graph(vec![
            unit(TYPES, "lib", "check", &["test-utils"], &[]),
            unit(SERDE, "custom-build", "run-custom-build", &["std"], &[]),
        ]);
        let narrow = graph(vec![
            unit(TYPES, "lib", "check", &[], &[]),
            unit(SERDE, "custom-build", "run-custom-build", &[], &[]),
        ]);

        let missing = missing_member_features(&narrow, &reference, "check", &members());

        assert_eq!(
            missing["irys-types"],
            BTreeSet::from(["test-utils".to_string()])
        );
        assert_eq!(
            extra(&narrow, &reference).build_scripts,
            BTreeSet::from(["serde".to_string()])
        );
    }

    #[test]
    fn finds_test_only_features_and_the_hack_crate() {
        let build = graph(vec![
            unit(TYPES, "lib", "build", &["test-utils", "db"], &[]),
            unit(
                SERDE,
                "lib",
                "build",
                &["std", "arbitrary", "bench-hooks"],
                &[],
            ),
            unit(
                "path+file:///ws/crates/workspace-hack#0.1.0",
                "lib",
                "build",
                &[],
                &[],
            ),
        ]);

        let (found, has_hack) = test_only_features(&build);

        let pairs: Vec<(&str, &str)> = found
            .iter()
            .map(|(p, f)| (p.as_str(), f.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("irys-types@0.1.0", "test-utils"),
                ("serde@1.0.0", "arbitrary"),
                ("serde@1.0.0", "bench-hooks"),
            ]
        );
        assert!(has_hack);
        assert!(is_allowed(&("quanta@0.13.0".into(), "flaky_tests".into())));
        assert!(is_allowed(&("quanta@0.13.0".into(), "mock".into())));
        assert!(!is_allowed(&("quanta@0.12.6".into(), "flaky_tests".into())));
        assert!(!is_allowed(&(
            "irys-types@0.1.0".into(),
            "test-utils".into()
        )));
    }
}
