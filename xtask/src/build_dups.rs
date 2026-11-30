//! Find compilation units that one cargo command builds again because it resolved other features
//! than another command.
//!
//! Cargo resolves features from the packages a command selects. A unit whose features, profile or
//! dependencies differ gets another hash, so `cargo test -p <crate>` can rebuild units that
//! `--workspace` already built. This reads cargo's build plan (`--unit-graph`, unstable, enabled
//! with `RUSTC_BOOTSTRAP=1`) and compiles nothing.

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

/// `name` from a cargo package id `<source>#name@version`. Cargo writes `<source>#version` when
/// the name is the last path segment of the source.
pub fn package_name(pkg_id: &str) -> &str {
    let (source, fragment) = pkg_id.rsplit_once('#').unwrap_or(("", pkg_id));
    match fragment.split_once('@') {
        Some((name, _)) => name,
        None => source.rsplit('/').next().unwrap_or(fragment),
    }
}

/// Workspace members (and other path dependencies) have a `path+file://` package id.
pub fn is_workspace_package(pkg_id: &str) -> bool {
    pkg_id.starts_with("path+file://")
}

impl Unit {
    fn package_name(&self) -> &str {
        package_name(&self.pkg_id)
    }

    fn is_workspace(&self) -> bool {
        is_workspace_package(&self.pkg_id)
    }

    fn is_lib(&self) -> bool {
        self.target.kind.iter().any(|kind| kind == "lib")
    }
}

impl UnitGraph {
    /// One key per unit: equal keys mean cargo builds the unit once. The key covers what cargo
    /// hashes into a unit's metadata: package, target, mode, profile, features, platform and the
    /// keys of its dependencies.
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
            unit.profile.to_string().hash(&mut hasher);
            features.hash(&mut hasher);
            unit.platform.hash(&mut hasher);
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

    /// Features of each workspace library in `mode`, keyed by package name.
    fn workspace_lib_features(&self, mode: &str) -> BTreeMap<String, BTreeSet<String>> {
        let mut features: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for unit in &self.units {
            if unit.is_workspace() && unit.is_lib() && unit.mode == mode {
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

pub fn extra_units(graph: &UnitGraph, references: &[&UnitGraph]) -> ExtraUnits {
    let known: HashSet<u64> = references
        .iter()
        .flat_map(|reference| reference.unit_keys())
        .collect();
    let mut extra = ExtraUnits::default();
    for (unit, key) in graph.units.iter().zip(graph.unit_keys()) {
        if known.contains(&key) {
            continue;
        }
        if unit.is_workspace() {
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

/// Workspace features that `reference` gives a library and `graph` does not.
pub fn missing_workspace_features(
    graph: &UnitGraph,
    reference: &UnitGraph,
    mode: &str,
) -> BTreeMap<String, BTreeSet<String>> {
    let reference_features = reference.workspace_lib_features(mode);
    graph
        .workspace_lib_features(mode)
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

/// `cargo <args> --unit-graph`, run in `workspace_root`.
pub fn unit_graph(workspace_root: &Path, args: &[&str]) -> eyre::Result<UnitGraph> {
    let output = Command::new("cargo")
        .args(args)
        .args(["--unit-graph", "-Z", "unstable-options"])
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

/// Features that only tests or fuzzing should turn on.
const TEST_ONLY_FEATURES: &[&str] = &["test-utils", "test-util", "testing", "arbitrary"];

/// Test-only features the release binaries had when this guard was added. Remove an entry once
/// its cause is gone. Add one only after review: it ships test code in the node.
const RELEASE_ALLOWED: &[(&str, &str)] = &[
    // irys-chain and irys-storage depend on irys-types with `test-utils`.
    ("irys-types", "test-utils"),
    // Several workspace crates turn on `alloy-primitives/arbitrary`.
    ("alloy-primitives", "arbitrary"),
    ("indexmap", "arbitrary"),
    ("ruint", "arbitrary"),
];

/// `(package, binary)` built for release.
pub const RELEASE_BINARIES: &[(&str, &str)] = &[("irys-node", "irys"), ("irys-cli", "irys-cli")];

/// Test-only features in a release build that `RELEASE_ALLOWED` does not list, and whether the
/// workspace-hack crate is in the build.
pub fn release_violations(graph: &UnitGraph) -> Vec<String> {
    let mut violations = BTreeSet::new();
    for unit in &graph.units {
        let package = unit.package_name();
        if package == "workspace-hack" {
            violations.insert("workspace-hack is in the build".to_string());
        }
        for feature in &unit.features {
            if TEST_ONLY_FEATURES.contains(&feature.as_str())
                && !RELEASE_ALLOWED.contains(&(package, feature.as_str()))
            {
                violations.insert(format!("{package}/{feature}"));
            }
        }
    }
    violations.into_iter().collect()
}

/// Release binaries contain no test-only feature beyond `RELEASE_ALLOWED`.
pub fn check_release(workspace_root: &Path) -> eyre::Result<()> {
    let mut failed = Vec::new();
    for (package, binary) in RELEASE_BINARIES {
        let graph = unit_graph(
            workspace_root,
            &["build", "--release", "--bin", binary, "-p", package],
        )?;
        let violations = release_violations(&graph);
        if violations.is_empty() {
            println!("release {binary}: no new test-only features");
        } else {
            failed.push(format!("{binary}: {}", violations.join(", ")));
        }
    }
    if !failed.is_empty() {
        bail!(
            "release binaries get test-only features. A normal dependency turns them on; move it \
             to [dev-dependencies]. `cargo tree -p <package> -e features -i <crate>` shows which \
             one.\n{}",
            failed.join("\n")
        );
    }
    Ok(())
}

/// Compare `cargo check|build -p <member> --tests` with the workspace build, for every member.
pub fn check_members(workspace_root: &Path, members: &[(String, String)]) -> eyre::Result<()> {
    let mut found = false;
    let mut hints: BTreeMap<String, BTreeMap<String, BTreeSet<String>>> = BTreeMap::new();
    let mut third_party = BTreeSet::new();
    for mode in ["check", "build"] {
        let tests = unit_graph(workspace_root, &[mode, "--workspace", "--tests"])?;
        let all_targets = unit_graph(workspace_root, &[mode, "--workspace", "--all-targets"])?;
        for (member, manifest) in members {
            let graph = unit_graph(workspace_root, &[mode, "-p", member, "--tests"])?;
            let extra = extra_units(&graph, &[&tests, &all_targets]);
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
            for (crate_name, features) in missing_workspace_features(&graph, &tests, mode) {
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
        println!("Add under [dev-dependencies] in {manifest}:");
        for (crate_name, features) in crates {
            let list: Vec<String> = features.iter().map(|f| format!("\"{f}\"")).collect();
            println!(
                "  {crate_name} = {{ workspace = true, features = [{}] }}",
                list.join(", ")
            );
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

    #[test]
    fn package_name_reads_both_pkg_id_forms() {
        let named = graph(vec![unit(SERDE, "lib", "build", &[], &[])]);
        let unnamed = graph(vec![unit(
            "path+file:///ws/crates/workspace-hack#0.1.0",
            "lib",
            "build",
            &[],
            &[],
        )]);
        assert_eq!(named.units[0].package_name(), "serde");
        assert_eq!(unnamed.units[0].package_name(), "workspace-hack");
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

        let extra = extra_units(&narrow, &[&reference]);

        assert_eq!(extra.dependency_units, 1);
        assert_eq!(extra.workspace_units, 1);
        assert!(extra_units(&reference, &[&reference]).is_empty());
    }

    #[test]
    fn feature_order_does_not_make_a_unit_extra() {
        let reference = graph(vec![unit(SERDE, "lib", "build", &["rc", "std"], &[])]);
        let narrow = graph(vec![unit(SERDE, "lib", "build", &["std", "rc"], &[])]);
        assert!(extra_units(&narrow, &[&reference]).is_empty());
    }

    #[test]
    fn reports_missing_workspace_features_and_build_scripts() {
        let reference = graph(vec![
            unit(TYPES, "lib", "check", &["test-utils"], &[]),
            unit(SERDE, "custom-build", "run-custom-build", &["std"], &[]),
        ]);
        let narrow = graph(vec![
            unit(TYPES, "lib", "check", &[], &[]),
            unit(SERDE, "custom-build", "run-custom-build", &[], &[]),
        ]);

        let missing = missing_workspace_features(&narrow, &reference, "check");
        let extra = extra_units(&narrow, &[&reference]);

        assert_eq!(
            missing["irys-types"],
            BTreeSet::from(["test-utils".to_string()])
        );
        assert_eq!(extra.build_scripts, BTreeSet::from(["serde".to_string()]));
    }

    #[test]
    fn release_guard_allows_the_listed_features_only() {
        let allowed = graph(vec![
            unit(TYPES, "lib", "build", &["test-utils"], &[]),
            unit(SERDE, "lib", "build", &["std"], &[]),
        ]);
        let leaked = graph(vec![
            unit(SERDE, "lib", "build", &["arbitrary"], &[]),
            unit(
                "path+file:///ws/crates/workspace-hack#0.1.0",
                "lib",
                "build",
                &[],
                &[],
            ),
        ]);

        assert!(release_violations(&allowed).is_empty());
        assert_eq!(
            release_violations(&leaked),
            vec!["serde/arbitrary", "workspace-hack is in the build"]
        );
    }
}
