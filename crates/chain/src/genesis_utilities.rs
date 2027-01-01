use irys_types::{CommitmentTransaction, IrysBlockHeader, VersionDiscriminant as _};
use std::{
    fs::{File, OpenOptions, create_dir_all},
    io::Write as _,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

/// A genesis header is version 1, also when a later block is version 2.
pub fn ensure_genesis_header_version(header: &IrysBlockHeader) -> eyre::Result<()> {
    let version = header.version();
    eyre::ensure!(
        version == 1,
        "genesis header must be version 1, found version {version}"
    );
    Ok(())
}

const GENESIS_BLOCK_FILENAME: &str = ".irys_genesis.json";
const GENESIS_COMMITMENTS_FILENAME: &str = ".irys_genesis_commitments.json";

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Write `bytes` atomically to `base_directory/filename` via a sibling temp file,
/// `sync_all`, and `rename`, removing the temp file on any error.
fn write_file_atomically(base_directory: &Path, filename: &str, bytes: &[u8]) -> eyre::Result<()> {
    create_dir_all(base_directory)
        .map_err(|e| eyre::eyre!("failed to create directory {:?}: {e}", base_directory))?;
    let target_path = base_directory.join(filename);
    let pid = std::process::id();

    let (mut tmp_file, tmp_path): (File, PathBuf) = loop {
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = base_directory.join(format!("{filename}.tmp.{pid}.{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (file, candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(eyre::eyre!(
                    "failed to create temp file {:?}: {err}",
                    candidate
                ));
            }
        }
    };

    let write_result = (|| -> std::io::Result<()> {
        tmp_file.write_all(bytes)?;
        tmp_file.sync_all()?;
        drop(tmp_file);
        std::fs::rename(&tmp_path, &target_path)?;
        Ok(())
    })();

    if let Err(err) = write_result {
        if let Err(cleanup_err) = std::fs::remove_file(&tmp_path)
            && cleanup_err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                path = %tmp_path.display(),
                error = %cleanup_err,
                "failed to remove temporary genesis file after write error"
            );
        }
        return Err(eyre::eyre!(
            "failed to atomically write {:?}: {err}",
            target_path
        ));
    }

    Ok(())
}

/// Write genesis block to disk atomically.
pub fn save_genesis_block_to_disk(
    genesis_block: Arc<IrysBlockHeader>,
    base_directory: &Path,
) -> eyre::Result<()> {
    let json = serde_json::to_string_pretty(&genesis_block)
        .map_err(|e| eyre::eyre!("failed to serialize genesis block: {e}"))?;
    write_file_atomically(base_directory, GENESIS_BLOCK_FILENAME, json.as_bytes())
}

/// Read genesis block from disk
pub fn load_genesis_block_from_disk(base_directory: &Path) -> eyre::Result<Arc<IrysBlockHeader>> {
    let file = File::open(Path::new(&base_directory).join(GENESIS_BLOCK_FILENAME))?;
    let reader = std::io::BufReader::new(file);
    // Deserialize directly as IrysBlockHeader (the enum) to support future versions.
    // If an incompatible version is encountered, deserialization will fail, which is
    // the intended behavior — running mismatched versions is unsafe.
    let genesis: IrysBlockHeader = serde_json::from_reader(reader)
        .map_err(|e| eyre::eyre!("failed to parse {}: {e}", GENESIS_BLOCK_FILENAME))?;

    Ok(Arc::new(genesis))
}

/// Write genesis commitment transactions to disk as JSON atomically.
pub fn save_genesis_commitments_to_disk(
    commitments: &[CommitmentTransaction],
    base_directory: &Path,
) -> eyre::Result<()> {
    let json = serde_json::to_string_pretty(commitments)
        .map_err(|e| eyre::eyre!("failed to serialize genesis commitments: {e}"))?;
    write_file_atomically(
        base_directory,
        GENESIS_COMMITMENTS_FILENAME,
        json.as_bytes(),
    )
}

/// Read genesis commitment transactions from disk.
pub fn load_genesis_commitments_from_disk(
    base_directory: &Path,
) -> eyre::Result<Vec<CommitmentTransaction>> {
    let file = File::open(Path::new(base_directory).join(GENESIS_COMMITMENTS_FILENAME))?;
    let reader = std::io::BufReader::new(file);
    let commitments: Vec<CommitmentTransaction> = serde_json::from_reader(reader)
        .map_err(|e| eyre::eyre!("failed to parse {}: {e}", GENESIS_COMMITMENTS_FILENAME))?;
    Ok(commitments)
}

#[cfg(test)]
mod tests {
    use super::ensure_genesis_header_version;
    use irys_types::{IrysBlockHeader, IrysBlockHeaderV1};

    #[test]
    fn genesis_header_must_be_version_1() {
        let version_1 = IrysBlockHeader::new_mock_header();
        assert!(ensure_genesis_header_version(&version_1).is_ok());

        let version_2 = IrysBlockHeader::V2(IrysBlockHeaderV1::new_mock_header());
        let error = ensure_genesis_header_version(&version_2).unwrap_err();
        assert!(error.to_string().contains("version 1"), "{error}");
    }

    #[test]
    fn atomic_genesis_save_roundtrip_leaves_no_temp_files() {
        use super::{load_genesis_block_from_disk, save_genesis_block_to_disk};
        use std::sync::Arc;

        let dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let header = Arc::new(IrysBlockHeader::new_mock_header());
        save_genesis_block_to_disk(header.clone(), dir.path()).expect("save genesis");

        let loaded = load_genesis_block_from_disk(dir.path()).expect("load genesis");
        assert_eq!(*loaded, *header);

        let entries: Vec<String> = std::fs::read_dir(dir.path())
            .expect("read dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec![".irys_genesis.json"]);
    }
}
