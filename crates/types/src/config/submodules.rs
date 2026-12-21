use crate::NodeMode;
use eyre::bail;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};
use tracing::{debug, info};

/// Subsystem allowing for the configuration of storage submodules via a handy TOML file
///
/// Storage submodule path mappings are governed by a [`SUBMODULES_CONFIG_FILE_NAME`] file,
/// within the instance/base directory (typically `./.irys`).
///
/// This file is automatically created if it does not exist when the node starts, and is
/// populated with `submodule_paths` set to a default configuration of 3 storage modules
/// (This should be the same as the minimum required configuration to initiate a network genesis).
/// Modes that do not mine are assigned no partitions, so no file is created for them and
/// the config loads empty.
///
/// The `submodule_paths` items are expected to be paths to directories that can be
/// mounted as submodules. An absolute entry names its directory as is; a relative
/// entry is relative to the node's `base_directory` (the directory this file lives
/// in), and loading resolves it to `base_directory.join(entry)`. A newly generated
/// file records relative entries (`storage_modules/submodule_N`). The number
/// of paths in `submodule_paths` must exactly match the number of expected
/// submodules based on the current storage config, or an error will be thrown
/// and the process will abort.
/// During storage initialization - if `is_using_hardcoded_paths` is false -
/// symlinks will be created within the `storage_modules` directory,
/// linking the folder to each path in the config sequentially.
/// Otherwise, the paths in the config will be used as-is.
///
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct StorageSubmodulesConfig {
    #[serde(default)]
    pub is_using_hardcoded_paths: bool, // Defaults to false with default trait
    pub submodule_paths: Vec<PathBuf>,
}

pub const SUBMODULES_CONFIG_FILE_NAME: &str = ".irys_submodules.toml";

impl StorageSubmodulesConfig {
    /// Writes this config to [`SUBMODULES_CONFIG_FILE_NAME`] in
    /// `instance_dir`, creating the directory, and returns the file's path.
    pub fn write_to(&self, instance_dir: &Path) -> eyre::Result<PathBuf> {
        fs::create_dir_all(instance_dir)?;
        let path = instance_dir.join(SUBMODULES_CONFIG_FILE_NAME);
        fs::write(&path, toml::to_string(self)?)
            .map_err(|err| eyre::eyre!("failed to write {}: {err}", path.display()))?;
        Ok(path)
    }

    /// Loads the [`StorageSubmodulesConfig`] from a TOML file at the given path.
    ///
    /// Genesis nodes require at least 3 submodules to ensure minimum network
    /// capacity. Nodes joining an existing network have no minimum.
    pub fn from_toml(path: impl AsRef<Path>, node_mode: NodeMode) -> eyre::Result<Self> {
        let contents = fs::read_to_string(path)?;
        let config: Self = toml::from_str(&contents)?;

        if matches!(node_mode, NodeMode::Genesis) {
            let submodule_count = config.submodule_paths.len();
            if submodule_count < 3 {
                bail!(
                    "Insufficient submodules: found {}, but genesis nodes require at least 3 \
                     in .irys_submodules.toml for chain initialization",
                    submodule_count
                );
            }
        }

        Ok(config)
    }

    /// Every submodule path resolved to where its data lives:
    /// `instance_dir.join(path)`, with `instance_dir` made absolute against
    /// the process's current directory. An absolute configured path stays
    /// itself; a relative one names the directory under the node's base
    /// directory that open has always used. Every consumer then sees the same
    /// stable path.
    pub fn resolved(mut self, instance_dir: &Path) -> eyre::Result<Self> {
        let base = std::path::absolute(instance_dir).map_err(|err| {
            eyre::eyre!(
                "cannot resolve base directory {}: {err}",
                instance_dir.display()
            )
        })?;
        for path in &mut self.submodule_paths {
            *path = base.join(&*path);
        }
        Ok(self)
    }

    /// Writes a new config with `count` submodules at
    /// `storage_modules/submodule_N`, relative to the base directory
    /// (`instance_dir`, where the file lives), and creates
    /// each directory at the path that entry resolves to. Never used for an
    /// existing config.
    fn generate(instance_dir: &Path, count: usize) -> eyre::Result<()> {
        let config = Self {
            is_using_hardcoded_paths: true,
            submodule_paths: (0..count)
                .map(|i| PathBuf::from(format!("storage_modules/submodule_{i}")))
                .collect(),
        };
        config.write_to(instance_dir)?;
        for path in config.resolved(instance_dir)?.submodule_paths {
            fs::create_dir_all(&path).map_err(|err| {
                eyre::eyre!("failed to create submodule dir {}: {err}", path.display())
            })?;
        }
        Ok(())
    }

    pub fn load_for_test(instance_dir: PathBuf, num_submodules: usize) -> eyre::Result<Self> {
        let config_path_local = Path::new(&instance_dir).join(SUBMODULES_CONFIG_FILE_NAME);

        tracing::info!(
            "Creating test config at {:?} with {} submodule paths",
            config_path_local,
            num_submodules
        );
        Self::generate(&instance_dir, num_submodules)?;

        // Tests don't enforce genesis minimum — pass Miner to skip the check.
        Self::from_toml(config_path_local, NodeMode::Miner)?.resolved(&instance_dir)
    }

    /// Loads (or creates) the config in `instance_dir`, the node's base
    /// directory, with every submodule path resolved (see [`Self::resolved`]).
    pub fn load(instance_dir: PathBuf, node_mode: NodeMode) -> eyre::Result<Self> {
        let config_path_local = Path::new(&instance_dir).join(SUBMODULES_CONFIG_FILE_NAME);

        // A non-mining node is assigned no partitions, so the three default
        // submodules would only ever be empty directories. Return before any
        // filesystem write, so nothing is left behind. This runs only when no
        // config file exists; an existing one is always honored below, and the
        // symlink sweep it skips has nothing to sweep without one.
        if !config_path_local.exists() && !node_mode.mines() {
            tracing::info!(
                "node_mode does not mine — not creating a default submodule config at {:?}",
                config_path_local
            );
            return Ok(Self::default());
        }

        let base_path = instance_dir.join("storage_modules");
        fs::create_dir_all(&base_path).expect("to create storage_modules directory");

        fs::read_dir(&base_path)
            .expect("to read storage_modules dir")
            .filter_map(std::result::Result::ok)
            .filter(|e| e.file_type().map(|t| t.is_symlink()).unwrap_or(false))
            .for_each(|e| {
                debug!("removing symlink {:?}", e.path());
                fs::remove_dir_all(e.path()).unwrap()
            });

        if config_path_local.exists() {
            // Each entry names the directory open uses: the base joined with
            // it. The symlinks point there too.
            let config = Self::from_toml(config_path_local, node_mode)?.resolved(&instance_dir)?;
            if config.is_using_hardcoded_paths {
                return Ok(config);
            };
            let submodule_paths = &config.submodule_paths;
            for idx in 0..submodule_paths.len() {
                let dest = submodule_paths.get(idx).unwrap();
                if let Some(filename) = dest.components().next_back() {
                    let sm_path = base_path.join(filename.as_os_str());

                    if sm_path.exists() && sm_path.is_dir() && !sm_path.is_symlink() {
                        panic!(
                            "Found unexpected folder {:?} in storage submodule path {:?} - please remove this folder, or set `is_using_hardcoded_paths` to `true`",
                            sm_path, base_path
                        )
                    }

                    info!("Creating symlink from {:?} to {:?}", sm_path, dest);
                    debug_assert!(dest.exists());

                    #[cfg(unix)]
                    std::os::unix::fs::symlink(dest, &sm_path).expect("to create symlink");
                    #[cfg(windows)]
                    std::os::windows::fs::symlink_dir(&dest, &sm_path).expect("to create symlink");
                }
            }

            Ok(config)
        } else {
            tracing::info!("Creating default config at {:?}", config_path_local);
            Self::generate(&instance_dir, 3)?;
            Self::from_toml(config_path_local, node_mode)?.resolved(&instance_dir)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_testing_utils::utils::TempDirBuilder;
    use proptest::prelude::*;
    use rstest::rstest;

    fn arb_storage_submodules_config() -> impl Strategy<Value = StorageSubmodulesConfig> {
        (
            any::<bool>(),
            prop::collection::vec("[a-zA-Z0-9_/]{1,50}".prop_map(PathBuf::from), 0..10),
        )
            .prop_map(|(is_using_hardcoded_paths, submodule_paths)| {
                StorageSubmodulesConfig {
                    is_using_hardcoded_paths,
                    submodule_paths,
                }
            })
    }

    proptest! {
        #[test]
        fn serde_roundtrip(config in arb_storage_submodules_config()) {
            let toml_str = toml::to_string(&config)?;
            let decoded: StorageSubmodulesConfig = toml::from_str(&toml_str)?;
            prop_assert_eq!(config, decoded);
        }
    }

    proptest! {
        #[test]
        fn from_toml_never_panics_on_arbitrary_input(input in "\\PC{0,200}") {
            let dir = TempDirBuilder::new().build();
            let path = dir.path().join("test.toml");
            fs::write(&path, &input)?;
            let _result = StorageSubmodulesConfig::from_toml(&path, NodeMode::Genesis);
        }
    }

    fn write_config_toml(dir: &Path, count: usize) -> eyre::Result<PathBuf> {
        let paths: Vec<PathBuf> = (0..count).map(|i| dir.join(format!("sub_{}", i))).collect();
        StorageSubmodulesConfig {
            is_using_hardcoded_paths: true,
            submodule_paths: paths,
        }
        .write_to(dir)
    }

    #[rstest]
    #[case(0, true)]
    #[case(1, true)]
    #[case(2, true)]
    #[case(3, false)]
    #[case(10, false)]
    fn from_toml_submodule_count_boundary(
        #[case] count: usize,
        #[case] should_err: bool,
    ) -> eyre::Result<()> {
        let dir = TempDirBuilder::new().build();
        let path = write_config_toml(dir.path(), count)?;
        let result = StorageSubmodulesConfig::from_toml(&path, NodeMode::Genesis);
        assert_eq!(result.is_err(), should_err);
        if should_err {
            let err_msg = result.unwrap_err().to_string();
            assert!(
                err_msg.contains("Insufficient submodules"),
                "expected 'Insufficient submodules' in error, got: {err_msg}"
            );
        }
        Ok(())
    }

    #[rstest]
    #[case(0, false)]
    #[case(1, false)]
    #[case(2, false)]
    #[case(3, false)]
    #[case(10, false)]
    fn from_toml_submodule_count_boundary_miner(
        #[case] count: usize,
        #[case] should_err: bool,
    ) -> eyre::Result<()> {
        let dir = TempDirBuilder::new().build();
        let path = write_config_toml(dir.path(), count)?;
        let result = StorageSubmodulesConfig::from_toml(&path, NodeMode::Miner);
        assert_eq!(result.is_err(), should_err);
        Ok(())
    }

    #[test]
    fn load_creates_default_config_when_none_exists() -> eyre::Result<()> {
        let dir = TempDirBuilder::new().build();
        let config = StorageSubmodulesConfig::load(dir.path().to_path_buf(), NodeMode::Genesis)?;
        assert_eq!(config.submodule_paths.len(), 3);
        assert!(config.is_using_hardcoded_paths);
        let config_path = dir.path().join(SUBMODULES_CONFIG_FILE_NAME);
        assert!(config_path.exists());
        Ok(())
    }

    #[test]
    fn load_reads_existing_config() -> eyre::Result<()> {
        let dir = TempDirBuilder::new().build();
        let first = StorageSubmodulesConfig::load(dir.path().to_path_buf(), NodeMode::Genesis)?;
        let second = StorageSubmodulesConfig::load(dir.path().to_path_buf(), NodeMode::Genesis)?;
        assert_eq!(first, second);
        assert_eq!(second.submodule_paths.len(), 3);
        Ok(())
    }

    #[test]
    fn load_skips_default_config_for_observer() -> eyre::Result<()> {
        let dir = TempDirBuilder::new().build();
        let config = StorageSubmodulesConfig::load(dir.path().to_path_buf(), NodeMode::Observer)?;

        assert!(config.submodule_paths.is_empty());
        assert!(
            !dir.path().join(SUBMODULES_CONFIG_FILE_NAME).exists(),
            "observer must not write a submodules config file"
        );
        assert!(
            !dir.path().join("storage_modules").exists(),
            "observer must not touch the filesystem at all"
        );
        Ok(())
    }

    #[test]
    fn load_honors_an_existing_config_for_observer() -> eyre::Result<()> {
        let dir = TempDirBuilder::new().build();
        // A Miner run creates the file; a later Observer run must read it
        // rather than ignore it.
        let created = StorageSubmodulesConfig::load(dir.path().to_path_buf(), NodeMode::Miner)?;
        let reloaded = StorageSubmodulesConfig::load(dir.path().to_path_buf(), NodeMode::Observer)?;

        assert_eq!(created, reloaded);
        assert_eq!(reloaded.submodule_paths.len(), 3);
        Ok(())
    }

    /// A new config with a relative base directory records base-relative
    /// entries and creates the directories those entries resolve to.
    #[test]
    fn generated_config_creates_the_resolved_directories() -> eyre::Result<()> {
        let tmp = TempDirBuilder::new().build();
        let cwd = std::env::current_dir()?;
        // Build a genuine relative path from `cwd` to `tmp/node` without
        // calling `set_current_dir`, which would poison parallel `cargo test`
        // threads when `tmp` is dropped.
        let target_abs = tmp.path().join("node");
        let rel_base = {
            let cwd_comps: Vec<_> = cwd.components().collect();
            let tgt_comps: Vec<_> = target_abs.components().collect();
            let common = cwd_comps
                .iter()
                .zip(tgt_comps.iter())
                .take_while(|(a, b)| a == b)
                .count();
            let mut rel = PathBuf::new();
            for _ in common..cwd_comps.len() {
                rel.push("..");
            }
            for comp in &tgt_comps[common..] {
                rel.push(comp.as_os_str());
            }
            rel
        };
        assert!(rel_base.is_relative(), "{}", rel_base.display());

        let expected_base = std::path::absolute(&rel_base)?;
        let config = StorageSubmodulesConfig::load(rel_base, NodeMode::Miner)?;
        for (i, path) in config.submodule_paths.iter().enumerate() {
            let expected = expected_base.join(format!("storage_modules/submodule_{i}"));
            assert_eq!(path, &expected);
            assert!(expected.is_dir(), "{} was not created", expected.display());
        }
        assert!(
            !target_abs.join("node").exists(),
            "no double-joined directory"
        );
        let written = fs::read_to_string(target_abs.join(SUBMODULES_CONFIG_FILE_NAME))?;
        assert!(
            written.contains("\"storage_modules/submodule_0\""),
            "{written}"
        );
        Ok(())
    }

    /// A relative symlink-mode entry names a directory under the base. The
    /// link points there, and the loaded path is that directory.
    #[test]
    fn symlink_targets_resolve_against_the_base() -> eyre::Result<()> {
        let base = TempDirBuilder::new().build();
        let target = base.path().join("drives/d0");
        fs::create_dir_all(&target)?;
        StorageSubmodulesConfig {
            is_using_hardcoded_paths: false,
            submodule_paths: vec![PathBuf::from("drives/d0")],
        }
        .write_to(base.path())?;
        let config = StorageSubmodulesConfig::load(base.path().to_path_buf(), NodeMode::Miner)?;
        let resolved = std::path::absolute(base.path())?.join("drives/d0");
        assert_eq!(config.submodule_paths, vec![resolved.clone()]);
        let link = base.path().join("storage_modules/d0");
        assert_eq!(fs::read_link(&link)?, resolved);
        assert!(link.is_dir(), "the link resolves to the drive");
        Ok(())
    }
}
