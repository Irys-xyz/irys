use alloy_consensus::BlockHeader;
use alloy_genesis::GenesisAccount;
use alloy_primitives::{Address, B256, keccak256};
use irys_database::reth_db::{
    self, AccountsHistory, Bytecodes, HashedAccounts, HashedStorages, Metadata, PlainAccountState,
    PlainStorageState, StageCheckpoints, StoragesHistory, cursor::*,
    models::storage_sharded_key::StorageShardedKey, transaction::*,
};
use reth_provider::{HeaderProvider, RocksDBProviderFactory, StorageSettings};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};
use tracing::{info, warn};

// structs taken from  (ext)/reth/crates/storage/db-common/src/init.rs:607+
// these shouldn't ever change (as external dumps exist from other tooling)

/// Type to deserialize state root from state dump file.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StateRoot {
    pub root: B256,
}

/// An account as in the state dump file. This contains a [`GenesisAccount`] and the account's
/// address.
#[derive(Debug, Serialize, Deserialize)]
pub struct GenesisAccountWithAddress {
    /// The account's balance, nonce, code, and storage.
    #[serde(flatten)]
    genesis_account: GenesisAccount,
    /// The account's address.
    address: Address,
}

/// Writes a JSONL formatted dump of the current execution state (Balances, nonces, bytecode, storage)\
/// with the first line being a `state_root` entry to `<dump_base_path>/accounts-<latest_block_number>.jsonl`
/// returning the path to this file.\
/// This generated file is designed to be compatible with Reth's existing `init-state` command, for loading larger genesis states.
/// note: there is a (possible) hazard here where the latest reth block might not be the same state that's represented in the State tables\
/// so it is recommended you capture either when the node is off, or a few seconds after it's produced a block.
pub fn dump_state<P>(
    reth_db: impl reth_db::Database,
    header_provider: &P,
    dump_base_path: PathBuf,
) -> eyre::Result<PathBuf>
where
    P: HeaderProvider + RocksDBProviderFactory,
    P::Header: BlockHeader,
{
    let read_tx = reth_db.tx()?;
    let storage_settings = storage_settings_from_metadata(
        read_tx
            .get::<Metadata>(reth_storage_api::metadata::keys::STORAGE_SETTINGS.to_owned())?
            .as_deref(),
    )?;
    let latest_reth_block = read_tx
        .get::<StageCheckpoints>("Finish".to_owned())?
        .map(|ch| ch.block_number)
        .ok_or_else(|| eyre::eyre!("unable to get latest reth block from Finish checkpoint"))?;

    // Headers are stored in static files, so we need to use the HeaderProvider to access them
    let latest_reth_block_header = header_provider
        .header_by_number(latest_reth_block)?
        .ok_or_else(|| eyre::eyre!("latest block header not found at block {latest_reth_block}"))?;

    fs::create_dir_all(&dump_base_path)?;

    let dump_file_name = format!("accounts-{}.jsonl", latest_reth_block);
    let dump_path = dump_base_path.join(&dump_file_name);
    let tmp_path = dump_path.with_extension("jsonl.tmp");
    let file = File::create(&tmp_path)?;
    let mut incomplete = IncompleteDump {
        path: tmp_path.clone(),
    };
    let mut writer = BufWriter::new(file);

    serde_json::to_writer(
        &mut writer,
        &StateRoot {
            root: latest_reth_block_header.state_root(),
        },
    )?;
    writer.write_all(b"\n")?; // serde_json doesn't write a newline

    if storage_settings.use_hashed_state() {
        dump_accounts_v2(
            &read_tx,
            header_provider,
            latest_reth_block,
            &dump_path,
            &mut writer,
        )?;
    } else {
        let hashed_accounts = read_tx.entries::<HashedAccounts>()?;
        let plain_accounts = read_tx.entries::<PlainAccountState>()?;
        eyre::ensure!(
            plain_accounts > 0 || hashed_accounts == 0,
            "storage_settings indicate v1 but PlainAccountState is empty while \
             HashedAccounts has {hashed_accounts} entries; refusing an empty dump"
        );
        dump_accounts_v1(&read_tx, latest_reth_block, &dump_path, &mut writer)?;
    }

    writer.flush()?;
    fs::rename(&tmp_path, &dump_path)?;
    incomplete.persist();
    read_tx.commit()?;

    info!("Accounts saved to {:?}", &dump_path);

    Ok(dump_path)
}

/// Removes a partial dump file unless [`IncompleteDump::persist`] is called after a successful rename.
struct IncompleteDump {
    path: PathBuf,
}

impl IncompleteDump {
    fn persist(&mut self) {
        self.path.clear();
    }
}

impl Drop for IncompleteDump {
    fn drop(&mut self) {
        if self.path.as_os_str().is_empty() {
            return;
        }
        if let Err(error) = fs::remove_file(&self.path) {
            warn!(
                path = %self.path.display(),
                %error,
                "failed to remove incomplete state dump"
            );
        }
    }
}

/// Missing metadata means a pre-v2 database. Present but unparsable metadata is an error,
/// not a silent v1 fallback: that path would dump 0 accounts from empty `PlainAccountState`.
fn storage_settings_from_metadata(bytes: Option<&[u8]>) -> eyre::Result<StorageSettings> {
    match bytes {
        None => Ok(StorageSettings::v1()),
        Some(bytes) => serde_json::from_slice(bytes)
            .map_err(|err| eyre::eyre!("invalid storage_settings metadata: {err}")),
    }
}

fn dump_accounts_v1<TX: DbTx>(
    read_tx: &TX,
    latest_reth_block: u64,
    dump_path: &Path,
    writer: &mut BufWriter<File>,
) -> eyre::Result<()> {
    let row_count = read_tx.entries::<PlainAccountState>()?;
    info!(
        "Saving {} accounts @ block {} to {:?}",
        &row_count, &latest_reth_block, dump_path
    );

    let mut read_cursor = read_tx.cursor_read::<PlainAccountState>()?;
    let mut dup_read_cursor = read_tx.cursor_dup_read::<PlainStorageState>()?;
    let mut walker = read_cursor.walk(None)?;

    let mut accounts_saved = 0_usize;
    let log_batch = 100;

    while let Some((address, account)) = walker.next().transpose()? {
        let mut storage_map = BTreeMap::new();
        for v in dup_read_cursor.walk_dup(Some(address), None)? {
            let (_a, se) = v?;
            storage_map.insert(se.key, se.value.into());
        }

        write_account_entry(read_tx, writer, address, account, storage_map)?;
        accounts_saved += 1;

        if accounts_saved.is_multiple_of(log_batch) {
            info!("Saved {}/{} accounts", &accounts_saved, &row_count);
        }
    }

    Ok(())
}

/// Dumps accounts under Reth storage v2, where `PlainAccountState` / `PlainStorageState`
/// are not populated. Plain addresses and storage slot keys are recovered from RocksDB
/// history indices (`AccountsHistory`, `StoragesHistory`), and current values are read
/// from `HashedAccounts` / `HashedStorages`.
fn dump_accounts_v2<TX: DbTx, P: RocksDBProviderFactory>(
    read_tx: &TX,
    provider: &P,
    latest_reth_block: u64,
    dump_path: &Path,
    writer: &mut BufWriter<File>,
) -> eyre::Result<()> {
    let expected_accounts = read_tx.entries::<HashedAccounts>()?;
    let expected_storage_slots = read_tx.entries::<HashedStorages>()?;
    info!(
        "Saving {} accounts @ block {} to {:?}",
        &expected_accounts, &latest_reth_block, dump_path
    );

    let rocksdb = provider.rocksdb_provider();
    let mut hashed_storage_cursor = read_tx.cursor_dup_read::<HashedStorages>()?;

    let mut accounts_saved = 0_usize;
    let mut storage_slots_saved = 0_usize;
    let log_batch = 100;
    let mut last_address: Option<Address> = None;

    for entry in rocksdb.iter::<AccountsHistory>()? {
        let (sharded_key, _blocks) = entry?;
        let address = sharded_key.key;
        if last_address == Some(address) {
            continue;
        }
        last_address = Some(address);

        let hashed_address = keccak256(address);
        let Some(account) = read_tx.get::<HashedAccounts>(hashed_address)? else {
            continue;
        };

        let mut storage_map = BTreeMap::new();
        if hashed_storage_cursor.seek_exact(hashed_address)?.is_some() {
            let start_key = StorageShardedKey::new(address, B256::ZERO, 0);
            let mut last_slot: Option<B256> = None;
            for storage_entry in rocksdb.iter_from::<StoragesHistory>(start_key)? {
                let (storage_key, _blocks) = storage_entry?;
                if storage_key.address != address {
                    break;
                }
                let slot_key = storage_key.sharded_key.key;
                if last_slot == Some(slot_key) {
                    continue;
                }
                last_slot = Some(slot_key);

                let hashed_slot = keccak256(slot_key);
                if let Some(se) = hashed_storage_cursor
                    .seek_by_key_subkey(hashed_address, hashed_slot)?
                    .filter(|existing| existing.key == hashed_slot && !existing.value.is_zero())
                {
                    storage_map.insert(slot_key, se.value.into());
                    storage_slots_saved += 1;
                }
            }
        }

        write_account_entry(read_tx, writer, address, account, storage_map)?;
        accounts_saved += 1;

        if accounts_saved.is_multiple_of(log_batch) {
            info!("Saved {}/{} accounts", &accounts_saved, &expected_accounts);
        }
    }

    ensure_v2_dump_complete(
        accounts_saved,
        expected_accounts,
        storage_slots_saved,
        expected_storage_slots,
    )?;

    Ok(())
}

fn ensure_v2_dump_complete(
    accounts_saved: usize,
    expected_accounts: usize,
    storage_slots_saved: usize,
    expected_storage_slots: usize,
) -> eyre::Result<()> {
    eyre::ensure!(
        accounts_saved == expected_accounts,
        "storage v2 state dump recovered {accounts_saved}/{expected_accounts} accounts from \
         RocksDB AccountsHistory; ensure account history is not pruned"
    );
    eyre::ensure!(
        storage_slots_saved == expected_storage_slots,
        "storage v2 state dump recovered {storage_slots_saved}/{expected_storage_slots} storage \
         slots from RocksDB StoragesHistory; ensure storage history is not pruned"
    );
    Ok(())
}

fn write_account_entry<TX: DbTx>(
    read_tx: &TX,
    writer: &mut BufWriter<File>,
    address: Address,
    account: reth::primitives::Account,
    storage_map: BTreeMap<B256, B256>,
) -> eyre::Result<()> {
    let bytecode = account
        .bytecode_hash
        .map(|bch| read_tx.get::<Bytecodes>(bch))
        .transpose()?
        .flatten()
        .map(|bc| bc.original_bytes());

    let genesis_account = GenesisAccount {
        nonce: Some(account.nonce),
        balance: account.balance,
        code: bytecode,
        storage: Some(storage_map),
        private_key: None,
    };

    let account_with_address = GenesisAccountWithAddress {
        genesis_account,
        address,
    };

    serde_json::to_writer(&mut *writer, &account_with_address)?;
    writer.write_all(b"\n")?; // JSONL
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn state_root_json_roundtrip(bytes in any::<[u8; 32]>()) {
            let root = StateRoot { root: B256::from(bytes) };
            let json = serde_json::to_string(&root).unwrap();
            let decoded: StateRoot = serde_json::from_str(&json).unwrap();
            prop_assert_eq!(decoded, root);
        }

        #[test]
        fn storage_settings_json_roundtrip(storage_v2 in any::<bool>()) {
            let settings = if storage_v2 {
                StorageSettings::v2()
            } else {
                StorageSettings::v1()
            };
            let json = serde_json::to_vec(&settings).unwrap();
            let decoded = storage_settings_from_metadata(Some(&json)).unwrap();
            prop_assert_eq!(decoded, settings);
        }
    }

    #[test]
    fn missing_storage_settings_metadata_defaults_to_v1() {
        let settings = storage_settings_from_metadata(None).unwrap();
        assert!(!settings.use_hashed_state());
    }

    #[test]
    fn invalid_storage_settings_metadata_is_an_error() {
        let err = storage_settings_from_metadata(Some(b"not-json")).unwrap_err();
        assert!(
            err.to_string()
                .contains("invalid storage_settings metadata")
        );
    }

    #[test]
    fn v2_dump_completeness_rejects_account_and_slot_mismatches() {
        let err = ensure_v2_dump_complete(1, 2, 0, 0).unwrap_err();
        assert!(
            err.to_string().contains("recovered 1/2 accounts"),
            "got: {err}"
        );
        let err = ensure_v2_dump_complete(2, 2, 1, 4).unwrap_err();
        assert!(
            err.to_string().contains("recovered 1/4 storage"),
            "got: {err}"
        );
        ensure_v2_dump_complete(3, 3, 5, 5).unwrap();
    }

    #[test]
    fn incomplete_dump_is_removed_unless_persisted() {
        use irys_testing_utils::utils::TempDirBuilder;

        let dir = TempDirBuilder::new().build();
        let path = dir.path().join("accounts-1.jsonl.tmp");
        File::create(&path).unwrap();
        {
            let _incomplete = IncompleteDump { path: path.clone() };
        }
        assert!(
            !path.exists(),
            "failed dump must not leave the temporary JSONL"
        );

        File::create(&path).unwrap();
        {
            let mut incomplete = IncompleteDump { path: path.clone() };
            incomplete.persist();
        }
        assert!(path.exists(), "a persisted dump file must be kept");
    }
}
