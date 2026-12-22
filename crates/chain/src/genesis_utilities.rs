use irys_types::{CommitmentTransaction, IrysBlockHeader, VersionDiscriminant as _};
use std::{
    fs::{File, create_dir_all},
    io::Write as _,
    path::Path,
    sync::Arc,
};

/// A genesis header is version 1, also when a later block is version 2.
pub fn ensure_genesis_header_version(header: &IrysBlockHeader) -> eyre::Result<()> {
    let version = header.version();
    eyre::ensure!(
        version == 1,
        "genesis header must be version 1, found version {version}"
    );
    for ledger in &header.data_ledgers {
        eyre::ensure!(
            ledger.block_chunks.is_none(),
            "version 1 genesis header data ledger {} must omit block_chunks",
            ledger.ledger_id
        );
    }
    Ok(())
}

const GENESIS_BLOCK_FILENAME: &str = ".irys_genesis.json";
const GENESIS_COMMITMENTS_FILENAME: &str = ".irys_genesis_commitments.json";

/// Write genesis block to disk
pub fn save_genesis_block_to_disk(
    genesis_block: Arc<IrysBlockHeader>,
    base_directory: &Path,
) -> eyre::Result<()> {
    let json = serde_json::to_string_pretty(&genesis_block)
        .map_err(|e| eyre::eyre!("failed to serialize genesis block: {e}"))?;
    create_dir_all(base_directory)
        .map_err(|e| eyre::eyre!("failed to create directory {:?}: {e}", base_directory))?;
    let mut file = File::create(Path::new(&base_directory).join(GENESIS_BLOCK_FILENAME))?;
    file.write_all(json.as_bytes())?;

    Ok(())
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

/// Write genesis commitment transactions to disk as JSON.
pub fn save_genesis_commitments_to_disk(
    commitments: &[CommitmentTransaction],
    base_directory: &Path,
) -> eyre::Result<()> {
    let json = serde_json::to_string_pretty(commitments)
        .map_err(|e| eyre::eyre!("failed to serialize genesis commitments: {e}"))?;
    create_dir_all(base_directory)
        .map_err(|e| eyre::eyre!("failed to create directory {:?}: {e}", base_directory))?;
    let mut file = File::create(Path::new(base_directory).join(GENESIS_COMMITMENTS_FILENAME))?;
    file.write_all(json.as_bytes())?;
    Ok(())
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

        let mut v1_with_block_chunks = IrysBlockHeader::new_mock_header();
        v1_with_block_chunks.data_ledgers[0].block_chunks = Some(0);
        let error = ensure_genesis_header_version(&v1_with_block_chunks).unwrap_err();
        assert!(error.to_string().contains("block_chunks"), "{error}");
    }
}
