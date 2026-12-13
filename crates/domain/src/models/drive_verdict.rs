//! Pure verdict on what each configured drive should hold.
//!
//! The verdict depends only on what is recorded on each drive and on the
//! canonical epoch assignments, never on drive order, except which duplicate
//! holder wins and which free drive receives a new placement. So appending,
//! removing or reordering drives cannot change which partition a drive keeps.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use irys_types::{
    Config, DataLedger, H256, IrysAddress, PartitionChunkOffset, partition::PartitionAssignment,
    partition_chunk_offset_ie,
};

use super::storage_module::{PACKING_PARAMS_FILE_NAME, PackingParams, StorageModuleInfo};

/// What was found at a drive's `packing_params.toml`. A file that cannot be
/// read or parsed is not a drive state: it stops the node (see
/// [`drive_verdict_inputs_from_disk`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriveFile {
    Missing,
    Recorded(PackingParams),
}

/// Who and what chain this node is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChainIdentity {
    pub chain_id: u64,
    pub genesis_hash: H256,
    pub miner: IrysAddress,
}

impl ChainIdentity {
    /// This node's identity on the chain whose genesis block is `genesis_hash`.
    pub fn new(config: &Config, genesis_hash: H256) -> Self {
        Self {
            chain_id: config.consensus.chain_id,
            genesis_hash,
            miner: config.node_config.miner_address(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct VerdictInputs<'a> {
    /// Configured order; index = module id.
    pub drives: &'a [(PathBuf, DriveFile)],
    /// This miner's assignments, from the canonical epoch snapshot.
    pub assignments: &'a [PartitionAssignment],
    pub epoch_height: u64,
    /// Node is in sync with the network head (false at startup).
    pub in_sync: bool,
    pub identity: &'a ChainIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriveVerdict {
    Ours,
    Empty,
    Released,
    Wait(WaitReason),
}

/// Why a drive is left idle and untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitReason {
    /// Another drive holds the same assigned partition and was chosen to
    /// keep it (see [`first_holders`]).
    DuplicateHolder(H256),
    /// The drive's file records an assignment installed after the epoch it
    /// is judged on (for example a reorg that orphaned the epoch the drive
    /// applied). Only a later epoch can make it leave its slot or change
    /// its packing.
    RecordedNewerThanEpoch(H256),
    /// The file records no trusted assigned height. An out-of-sync epoch
    /// cannot make it leave a slot or change its packing, and an unassigned
    /// release cannot be proven. An in-sync assigned epoch stamps one.
    NoTrustedHeight(H256),
    /// The drive is unassigned and its file is v1 or has an incomplete v2
    /// chain identity.
    NotProvablyReleased(H256),
}

impl std::fmt::Display for WaitReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DuplicateHolder(hash) => {
                write!(f, "recorded partition {hash} has another holder")
            }
            Self::RecordedNewerThanEpoch(hash) => {
                write!(
                    f,
                    "recorded partition {hash} is newer than the epoch; it cannot leave its slot or change its packing"
                )
            }
            Self::NoTrustedHeight(hash) => {
                write!(
                    f,
                    "recorded partition {hash} has no trusted assigned height; it cannot leave its slot or change its packing out of sync or prove release"
                )
            }
            Self::NotProvablyReleased(hash) => {
                write!(
                    f,
                    "recorded partition {hash} is unassigned but not provably released on this chain"
                )
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriveAction {
    /// Open (or keep) with no assignment; file untouched.
    Idle,
    /// The file records this assignment exactly. Keep the bytes.
    Keep(PartitionAssignment),
    /// The file records this partition as capacity. Add its ledger slot.
    GainLedger(PartitionAssignment),
    /// The file records this partition on another ledger slot. Keep entropy.
    LeaveSlot(PartitionAssignment),
    /// Wipe and install this assignment. `replaces` says the file records a partition.
    Reset {
        assignment: PartitionAssignment,
        replaces: bool,
    },
    /// Released and receiving nothing: wipe, file becomes v2 with no partition.
    Release,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveDecision {
    pub id: usize,
    pub path: PathBuf,
    pub verdict: DriveVerdict,
    pub action: DriveAction,
    /// The epoch is in sync, so the drive's file may become v2 with this
    /// epoch's height. For a drive that keeps or takes back its partition
    /// it is set only when the file needs that stamp (and the file is then
    /// rewritten even with no other change). A v2 file of this chain is
    /// stamped on any store whatever this says.
    pub stamp_v2: bool,
}

impl DriveVerdict {
    /// Lower-case name for logs.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Ours => "ours",
            Self::Empty => "empty",
            Self::Released => "released",
            Self::Wait(_) => "wait",
        }
    }

    /// Why a drive waits; empty otherwise.
    pub fn reason(&self) -> String {
        match self {
            Self::Wait(why) => why.to_string(),
            Self::Ours | Self::Empty | Self::Released => String::new(),
        }
    }
}

impl DriveAction {
    /// Lower-case name for logs.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Keep(_) => "keep",
            Self::GainLedger(_) => "gain-ledger",
            Self::LeaveSlot(_) => "leave-slot",
            Self::Reset { .. } => "reset",
            Self::Release => "release",
        }
    }

    /// The assignment this move leaves in memory, if any.
    pub fn assignment(&self) -> Option<PartitionAssignment> {
        match self {
            Self::Keep(assignment)
            | Self::GainLedger(assignment)
            | Self::LeaveSlot(assignment)
            | Self::Reset { assignment, .. } => Some(*assignment),
            Self::Idle | Self::Release => None,
        }
    }

    /// Whether this move destroys bytes or relabels data from a ledger slot.
    pub fn is_destructive(&self) -> bool {
        matches!(
            self,
            Self::LeaveSlot(_) | Self::Release | Self::Reset { replaces: true, .. }
        )
    }
}

/// An error naming the first drive whose recorded file is foreign (newer
/// version, other chain id, other genesis hash, or other packing address).
/// The node does not start with such a drive, and no drive is skipped. Open
/// runs the checks it can before the actual genesis hash is installed, and
/// every runtime store records this node's identity, so [`decide`] never sees
/// a foreign file.
pub fn refuse_foreign_drives(
    drives: &[(PathBuf, DriveFile)],
    identity: &ChainIdentity,
) -> eyre::Result<()> {
    for (path, file) in drives {
        if let DriveFile::Recorded(p) = file
            && let Some(why) = p.foreign_reason(
                identity.chain_id,
                Some(identity.genesis_hash),
                identity.miner,
            )
        {
            eyre::bail!(
                "drive {} is not this node's: {why} (packing params at {})",
                path.display(),
                path.join(PACKING_PARAMS_FILE_NAME).display()
            );
        }
    }
    Ok(())
}

/// Ledger priority for placement: known ledgers in id order (Publish, Submit,
/// OneYear, ThirtyDay), then other ids, then capacity.
fn placement_key(a: &PartitionAssignment) -> (u32, H256) {
    let rank = match a.ledger_id {
        Some(l) if l == DataLedger::Publish => 0,
        Some(l) if l == DataLedger::Submit => 1,
        Some(l) if l == DataLedger::OneYear => 2,
        Some(l) if l == DataLedger::ThirtyDay => 3,
        Some(l) => 4_u32.saturating_add(l),
        None => u32::MAX,
    };
    (rank, a.partition_hash)
}

/// The drive chosen to keep each assigned hash when several hold it.
///
/// A drive whose recorded packing matches the assignment is preferred over
/// one whose packing does not. Choosing the mismatch resets that drive and
/// parks the drive that has the right bytes. A match is preferred so those
/// bytes are not repacked for nothing. Among matches, a drive that can take
/// the assignment now is preferred over one that must wait before it leaves
/// its slot: otherwise the first drive in config order would wait and leave
/// the partition unserved. Among those, one whose
/// recorded slot already matches is preferred: another holder would have to
/// leave its slot first. Config order only breaks ties, and it is the only
/// rank when no packing matches.
fn first_holders(inputs: &VerdictInputs<'_>) -> HashMap<H256, usize> {
    let by_hash: HashMap<H256, PartitionAssignment> = inputs
        .assignments
        .iter()
        .map(|a| (a.partition_hash, *a))
        .collect();
    let mut exact = HashMap::new();
    let mut eligible = HashMap::new();
    let mut matching = HashMap::new();
    let mut first = HashMap::new();
    for (i, (_, f)) in inputs.drives.iter().enumerate() {
        if let DriveFile::Recorded(p) = f
            && let Some(h) = p.partition_hash
            && let Some(new) = by_hash.get(&h)
        {
            first.entry(h).or_insert(i);
            if p.recorded_packing() != Some(new.packing) {
                continue;
            }
            matching.entry(h).or_insert(i);
            if !(p.leaves_ledger_for(new) && slot_exit_must_wait(inputs, p)) {
                eligible.entry(h).or_insert(i);
                if (p.ledger, p.slot) == (new.ledger_id, new.slot_index) {
                    exact.entry(h).or_insert(i);
                }
            }
        }
    }
    first.extend(matching);
    first.extend(eligible);
    first.extend(exact);
    first
}

/// The file records an assignment installed after the epoch judged here.
///
/// A drive that records `new`'s partition on another ledger slot, or with
/// another packing, waits for a later epoch when this is true. Leaving a
/// ledger slot or changing packing waits. A drive that records capacity and
/// is given a ledger slot by an older epoch takes it: a reorg made that
/// epoch canonical again, the slot is this drive's on that chain, and
/// gaining a slot destroys nothing (data is written over entropy only where
/// data goes). Leaving would relabel and repack the slot's data, so it is
/// held back. Foreign genesis files are refused before verdicts are computed.
fn recorded_newer(inputs: &VerdictInputs<'_>, p: &PackingParams) -> bool {
    p.trusted_assigned_height()
        .is_some_and(|h| h > inputs.epoch_height)
}

/// Whether leaving the recorded ledger slot must wait for a later epoch.
fn slot_exit_must_wait(inputs: &VerdictInputs<'_>, p: &PackingParams) -> bool {
    recorded_newer(inputs, p) || (!inputs.in_sync && p.trusted_assigned_height().is_none())
}

/// Every drive's decision, in id order, and the assignments no drive holds
/// or receives, in placement order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub decisions: Vec<DriveDecision>,
    pub unplaced: Vec<PartitionAssignment>,
}

/// Decide, for every drive, what it keeps or receives. Exactly one decision per
/// drive, in id order. Pure: no I/O, clocks or global state. Foreign drives
/// are refused before this runs (see [`refuse_foreign_drives`]).
pub fn decide(inputs: &VerdictInputs<'_>) -> Verdict {
    let holders = first_holders(inputs);
    let by_hash: HashMap<H256, PartitionAssignment> = inputs
        .assignments
        .iter()
        .map(|a| (a.partition_hash, *a))
        .collect();

    let mut decisions: Vec<DriveDecision> = inputs
        .drives
        .iter()
        .enumerate()
        .map(|(id, (path, file))| {
            let c = match file {
                DriveFile::Missing => Classified::new(DriveVerdict::Empty, DriveAction::Idle),
                DriveFile::Recorded(p) => classify(inputs, id, p, &holders, &by_hash),
            };
            DriveDecision {
                id,
                path: path.clone(),
                verdict: c.verdict,
                action: c.action,
                stamp_v2: c.stamp_v2,
            }
        })
        .collect();

    // Assignments no drive holds, in placement order: empty drives first,
    // then released ones, receive them. What is left is unplaced.
    let mut queue: Vec<_> = inputs
        .assignments
        .iter()
        .filter(|a| !holders.contains_key(&a.partition_hash))
        .copied()
        .collect();
    queue.sort_by_key(placement_key);
    let mut queue = queue.into_iter();
    for want in [DriveVerdict::Empty, DriveVerdict::Released] {
        for d in decisions.iter_mut().filter(|d| d.verdict == want) {
            if let Some(a) = queue.next() {
                let replaces = matches!(
                    inputs.drives[d.id].1,
                    DriveFile::Recorded(params) if params.partition_hash.is_some()
                );
                d.action = DriveAction::Reset {
                    assignment: a,
                    replaces,
                };
                d.stamp_v2 = inputs.in_sync;
            }
        }
    }
    Verdict {
        decisions,
        unplaced: queue.collect(),
    }
}

/// One drive's verdict, action and stamp flags.
struct Classified {
    verdict: DriveVerdict,
    action: DriveAction,
    stamp_v2: bool,
}

impl Classified {
    fn new(verdict: DriveVerdict, action: DriveAction) -> Self {
        Self {
            verdict,
            action,
            stamp_v2: false,
        }
    }

    fn wait(reason: WaitReason) -> Self {
        Self::new(DriveVerdict::Wait(reason), DriveAction::Idle)
    }
}

fn classify(
    inputs: &VerdictInputs<'_>,
    id: usize,
    p: &PackingParams,
    holders: &HashMap<H256, usize>,
    by_hash: &HashMap<H256, PartitionAssignment>,
) -> Classified {
    let Some(hash) = p.partition_hash else {
        return Classified::new(DriveVerdict::Empty, DriveAction::Idle);
    };
    let recorded_newer = recorded_newer(inputs, p);
    if let Some(&new) = by_hash.get(&hash) {
        if holders.get(&hash) != Some(&id) {
            return Classified::wait(WaitReason::DuplicateHolder(hash));
        }
        // The bytes were packed for another packing. Taking the assignment
        // wipes them, so the same waits as a slot exit apply, whatever the
        // ledger and slot.
        if p.recorded_packing() != Some(new.packing) {
            if recorded_newer {
                return Classified::wait(WaitReason::RecordedNewerThanEpoch(hash));
            }
            if !inputs.in_sync && p.trusted_assigned_height().is_none() {
                return Classified::wait(WaitReason::NoTrustedHeight(hash));
            }
            return Classified {
                verdict: DriveVerdict::Ours,
                action: DriveAction::Reset {
                    assignment: new,
                    replaces: true,
                },
                stamp_v2: inputs.in_sync,
            };
        }
        if p.leaves_ledger_for(&new) && recorded_newer {
            return Classified::wait(WaitReason::RecordedNewerThanEpoch(hash));
        }
        if p.leaves_ledger_for(&new) && !inputs.in_sync && p.trusted_assigned_height().is_none() {
            return Classified::wait(WaitReason::NoTrustedHeight(hash));
        }
        // A v1 file or a v2 file with incomplete trusted identity is stamped
        // only at an in-sync epoch: at startup or while catching up the epoch
        // may not be the network's. Another genesis was refused at startup.
        let needs_stamp = !p.is_v2()
            || p.chain_id.is_none()
            || p.genesis_hash.is_none()
            || p.trusted_assigned_height().is_none();
        return Classified {
            verdict: DriveVerdict::Ours,
            action: if p.records(&new) {
                DriveAction::Keep(new)
            } else if p.leaves_ledger_for(&new) {
                DriveAction::LeaveSlot(new)
            } else {
                DriveAction::GainLedger(new)
            },
            stamp_v2: inputs.in_sync && needs_stamp,
        };
    }
    // Not assigned to this miner.
    // A different recorded identity was refused before this function. A v2
    // file is trusted here only when it records a complete chain identity.
    let same_chain = p.is_v2() && p.chain_id.is_some() && p.genesis_hash.is_some();
    if !same_chain {
        return Classified::wait(WaitReason::NotProvablyReleased(hash));
    }
    if p.trusted_assigned_height().is_none() {
        return Classified::wait(WaitReason::NoTrustedHeight(hash));
    }
    if recorded_newer {
        return Classified::wait(WaitReason::RecordedNewerThanEpoch(hash));
    }
    Classified::new(DriveVerdict::Released, DriveAction::Release)
}

/// Reads each configured drive's `packing_params.toml`, in configured order
/// (index = module id). `paths` are resolved as the storage submodules
/// config resolves them at load, the paths open reads and stores write. No
/// file is `Missing` (a fresh drive). A file that cannot be checked, read
/// or parsed is an error naming the drive: the node stops rather than skip a
/// drive whose contents it cannot know. Never writes.
pub fn drive_verdict_inputs_from_disk(
    paths: &[PathBuf],
) -> eyre::Result<Vec<(PathBuf, DriveFile)>> {
    paths
        .iter()
        .map(|path| {
            let file = path.join(PACKING_PARAMS_FILE_NAME);
            // The entry itself, not its target: a dangling symlink is a
            // record that cannot be read, not a fresh drive.
            let found = match std::fs::symlink_metadata(&file) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => DriveFile::Missing,
                Ok(_) => DriveFile::Recorded(PackingParams::from_toml(&file).map_err(|err| {
                    eyre::eyre!(
                        "drive {}: packing params at {} cannot be read: {err:#}",
                        path.display(),
                        file.display()
                    )
                })?),
                Err(err) => eyre::bail!(
                    "drive {}: packing params at {} cannot be checked: {err}",
                    path.display(),
                    file.display()
                ),
            };
            Ok((path.clone(), found))
        })
        .collect()
}

/// One parked [`StorageModuleInfo`] per configured drive, in id order: every
/// drive is opened with no assignment, so open never changes what a drive
/// holds, and a module id is its configured path index. The storage module
/// service applies the startup verdict from the first assignment update.
pub fn parked_storage_module_infos(paths: &[PathBuf], num_chunks: u32) -> Vec<StorageModuleInfo> {
    paths
        .iter()
        .enumerate()
        .map(|(id, path)| StorageModuleInfo {
            id,
            partition_assignment: None,
            submodules: vec![(partition_chunk_offset_ie!(0, num_chunks), path.clone())],
        })
        .collect()
}

/// What startup knows before any module opens: this node's chain identity,
/// every configured drive's packing params file, and one parked module per
/// drive in `paths`.
#[derive(Debug, Clone)]
pub struct StartupDrives {
    pub identity: ChainIdentity,
    pub drives: Vec<(PathBuf, DriveFile)>,
    pub parked: Vec<StorageModuleInfo>,
}

/// The directory a configured drive path names: the nearest existing
/// ancestor after `canonicalize`, joined with the part not created yet. A
/// path with no existing ancestor is returned as written. A `..` in the part
/// not created yet is an error: it cannot be resolved before the directory
/// exists, so two spellings of one directory could pass as different.
fn resolve_drive_path(path: &Path) -> std::io::Result<PathBuf> {
    let mut missing = Vec::new();
    let mut ancestor = path;
    loop {
        match std::fs::canonicalize(ancestor) {
            Ok(resolved) => {
                return Ok(missing
                    .iter()
                    .rev()
                    .fold(resolved, |resolved, name| resolved.join(name)));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                match (ancestor.parent(), ancestor.file_name()) {
                    (Some(parent), Some(name)) => {
                        missing.push(name);
                        ancestor = parent;
                    }
                    _ if ancestor.ends_with("..") => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "`..` follows a directory that does not exist yet; write the path without it",
                        ));
                    }
                    _ => return Ok(path.to_path_buf()),
                }
            }
            Err(err) => return Err(err),
        }
    }
}

/// Two configured entries that name one directory are an error naming both.
/// Paths are compared after [`resolve_drive_path`], so `dir/../dir` and a
/// symlink match `dir`, also for a drive directory not created yet.
fn refuse_duplicate_drive_paths(paths: &[PathBuf]) -> eyre::Result<()> {
    let mut seen = HashMap::new();
    for (index, path) in paths.iter().enumerate() {
        let resolved = match resolve_drive_path(path) {
            Ok(path) => path,
            Err(err) => eyre::bail!(
                "configured drive {index} at {} cannot be canonicalized: {err}",
                path.display()
            ),
        };
        if let Some((other_index, other_path)) = seen.insert(resolved, (index, path)) {
            eyre::bail!(
                "configured drives {other_index} ({}) and {index} ({}) name the same directory; remove one",
                other_path.display(),
                path.display()
            );
        }
    }
    Ok(())
}

/// Reads every configured drive's packing params before any is opened. A
/// drive whose file cannot be read or parsed, or that is foreign (newer
/// version, other chain, other genesis, or other miner), is an error naming
/// it: no drive is skipped. Each module opens parked (open never changes a
/// drive's assignment, but a finalized partition resize truncates it); the
/// storage module service applies the startup verdict from the first
/// assignment update. Nothing is written here.
pub fn read_startup_drives(
    config: &Config,
    paths: &[PathBuf],
    genesis_hash: H256,
) -> eyre::Result<StartupDrives> {
    refuse_duplicate_drive_paths(paths)?;
    let identity = ChainIdentity::new(config, genesis_hash);
    let drives = drive_verdict_inputs_from_disk(paths)?;
    refuse_foreign_drives(&drives, &identity)?;
    // Existing module paths retain their physical layout; logical bounds are
    // resolved separately and the finalized migration removes their suffix.
    let num_chunks = u32::try_from(config.consensus.num_chunks_in_partition)
        .map_err(|_| eyre::eyre!("num_chunks_in_partition exceeds u32"))?;
    Ok(StartupDrives {
        identity,
        drives,
        parked: parked_storage_module_infos(paths, num_chunks),
    })
}

/// For tests without a running node or service: [`read_startup_drives`],
/// then the startup verdict for `snapshot`'s assignments to this miner
/// applied where open accepts it: a `Keep`, or a non-replacing `Reset` on a
/// drive with no packing file. Other drives stay parked because open refuses
/// an assignment the file does not record (a file with no partition records
/// none). This judges the raw files. A file with no iterations does not
/// match, so it stays parked; open fills that count later. Panics where
/// startup would fail.
#[cfg(any(test, feature = "test-utils"))]
pub fn startup_storage_module_infos(
    snapshot: &crate::EpochSnapshot,
    paths: &[PathBuf],
    genesis_hash: H256,
) -> Vec<StorageModuleInfo> {
    let StartupDrives {
        identity,
        drives,
        mut parked,
    } = read_startup_drives(&snapshot.config, paths, genesis_hash)
        .expect("drive files are readable and this node's");
    let assignments = snapshot.get_partition_assignments(identity.miner);
    let verdict = decide(&VerdictInputs {
        drives: &drives,
        assignments: &assignments,
        epoch_height: snapshot.epoch_height,
        in_sync: false,
        identity: &identity,
    });
    for ((info, decision), (_, file)) in parked.iter_mut().zip(&verdict.decisions).zip(&drives) {
        let open_assignment = match &decision.action {
            DriveAction::Keep(assignment) => Some(*assignment),
            DriveAction::Reset {
                assignment,
                replaces: false,
            } if *file == DriveFile::Missing => Some(*assignment),
            DriveAction::Reset {
                replaces: false, ..
            }
            | DriveAction::Idle
            | DriveAction::GainLedger(_)
            | DriveAction::LeaveSlot(_)
            | DriveAction::Reset { replaces: true, .. }
            | DriveAction::Release => None,
        };
        if let Some(assignment) = open_assignment {
            info.partition_assignment = Some(assignment);
        }
    }
    parked
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_types::{DataLedger, NodeConfig};

    const CHAIN: u64 = 1270;

    fn miner() -> IrysAddress {
        IrysAddress::from([0xAA; 20])
    }
    fn genesis() -> H256 {
        H256::from([0x77; 32])
    }
    fn ident() -> ChainIdentity {
        ChainIdentity {
            chain_id: CHAIN,
            genesis_hash: genesis(),
            miner: miner(),
        }
    }
    /// Hash whose byte order equals `n` order.
    fn h(n: u32) -> H256 {
        let mut b = [0_u8; 32];
        b[28..].copy_from_slice(&n.to_be_bytes());
        H256::from(b)
    }
    fn legacy_iterations() -> u32 {
        irys_types::partition_packing::PartitionPacking::legacy(
            &irys_types::ConsensusConfig::testing(),
        )
        .iterations()
    }
    fn pa(n: u32, ledger: Option<DataLedger>, slot: Option<usize>) -> PartitionAssignment {
        PartitionAssignment {
            partition_hash: h(n),
            miner_address: miner(),
            ledger_id: ledger.map(Into::into),
            slot_index: slot,
            packing: irys_types::partition_packing::PartitionPacking::legacy(
                &irys_types::ConsensusConfig::testing(),
            ),
        }
    }
    fn with_iterations(mut params: PackingParams, iterations: u32) -> PackingParams {
        params.entropy_packing_iterations = Some(iterations);
        params
    }
    fn v1(n: u32, ledger: Option<DataLedger>, slot: Option<usize>) -> PackingParams {
        PackingParams {
            packing_address: miner(),
            partition_hash: Some(h(n)),
            ledger: ledger.map(Into::into),
            slot,
            last_updated_height: Some(5),
            // The verdict reads the file after open has backfilled this field.
            // Pre-Fission bytes are the legacy count.
            entropy_packing_iterations: Some(legacy_iterations()),
            ..Default::default()
        }
    }
    fn v2(n: u32, ledger: Option<DataLedger>, slot: Option<usize>, at: u64) -> PackingParams {
        PackingParams {
            version: Some(2),
            chain_id: Some(CHAIN),
            genesis_hash: Some(genesis()),
            assigned_height: Some(at),
            ..v1(n, ledger, slot)
        }
    }
    fn rec(p: PackingParams) -> DriveFile {
        DriveFile::Recorded(p)
    }
    fn drive(i: usize, f: DriveFile) -> (PathBuf, DriveFile) {
        (PathBuf::from(format!("/d{i}")), f)
    }
    fn run(
        drives: &[(PathBuf, DriveFile)],
        assignments: &[PartitionAssignment],
        sync: bool,
    ) -> (Vec<DriveDecision>, Vec<PartitionAssignment>) {
        let id = ident();
        let inputs = VerdictInputs {
            drives,
            assignments,
            epoch_height: 100,
            in_sync: sync,
            identity: &id,
        };
        let verdict = decide(&inputs);
        (verdict.decisions, verdict.unplaced)
    }
    fn assigned_hash(d: &DriveDecision) -> Option<H256> {
        d.action.assignment().map(|p| p.partition_hash)
    }

    fn startup_config() -> Config {
        Config::new_with_random_peer_id(NodeConfig::testing())
    }

    /// A foreign drive file (other miner, other chain, other genesis, or newer
    /// version) is an error naming the drive: the node does not start with it,
    /// and no drive is skipped.
    #[test]
    fn foreign_drive_is_an_error_naming_the_drive() {
        let mut other_miner = v2(1, Some(DataLedger::Publish), Some(0), 10);
        other_miner.packing_address = IrysAddress::from([0xBB; 20]);
        let mut other_chain = v2(1, Some(DataLedger::Publish), Some(0), 10);
        other_chain.chain_id = Some(CHAIN + 1);
        let mut newer = v2(1, Some(DataLedger::Publish), Some(0), 10);
        newer.version = Some(3);
        let mut other_genesis = v2(1, Some(DataLedger::Publish), Some(0), 10);
        other_genesis.genesis_hash = Some(H256::from([0x11; 32]));
        for (params, why) in [
            (other_miner, "other packing address"),
            (other_chain, "other chain id"),
            (other_genesis, "other genesis hash"),
            (newer, "newer file version"),
        ] {
            let drives = [drive(0, DriveFile::Missing), drive(1, rec(params))];
            let err = format!(
                "{:#}",
                refuse_foreign_drives(&drives, &ident())
                    .expect_err("a foreign drive stops the node")
            );
            assert!(err.contains("/d1"), "{err}");
            assert!(err.contains(why), "{err}");
        }
    }

    #[test]
    fn held_partition_stays_whatever_the_order() {
        let files: Vec<(usize, DriveFile)> = vec![
            (0, rec(v1(1, Some(DataLedger::Publish), Some(0)))),
            (1, rec(v2(2, Some(DataLedger::Submit), Some(0), 10))),
            (2, rec(v1(3, None, None))),
            (3, DriveFile::Missing),
            (4, rec(v1(4, Some(DataLedger::OneYear), Some(1)))),
            (5, rec(v2(60, Some(DataLedger::Submit), Some(9), 10))),
        ];
        let a = [
            pa(1, Some(DataLedger::Publish), Some(0)),
            pa(2, Some(DataLedger::Submit), Some(0)),
            pa(3, None, None),
            pa(4, Some(DataLedger::OneYear), Some(1)),
            pa(50, None, None),
        ];
        let by_path = |order: &[usize]| {
            let drives: Vec<_> = order
                .iter()
                .map(|&i| drive(i, files[i].1.clone()))
                .collect();
            let (d, _) = run(&drives, &a, true);
            // Only held drives: which free drive takes the unheld assignment
            // legitimately depends on order.
            let mut m: Vec<_> = d
                .into_iter()
                .filter(|x| x.verdict == DriveVerdict::Ours)
                .map(|x| (x.path, x.verdict, x.action, x.stamp_v2))
                .collect();
            m.sort_by(|a, b| a.0.cmp(&b.0));
            m
        };
        let base = by_path(&[0, 1, 2, 3, 4, 5]);
        assert_eq!(base.len(), 4);
        assert_eq!(base, by_path(&[5, 4, 3, 2, 1, 0]));
        assert_eq!(base, by_path(&[2, 5, 4, 0, 3, 1]));
        assert_eq!(base[0].2, DriveAction::Keep(a[0]));
    }

    fn node1(orphan: PartitionAssignment) -> (Vec<(PathBuf, DriveFile)>, Vec<PartitionAssignment>) {
        let mut drives = vec![];
        let mut a = vec![];
        for i in 0..43_u32 {
            let n = 100 + i;
            let (l, s) = if i % 2 == 0 {
                (Some(DataLedger::Submit), Some(i as usize))
            } else {
                (None, None)
            };
            let mut p = v1(n, l, s);
            p.last_updated_height = [None, Some(2_073_600), Some(2_822_400)][(i % 3) as usize];
            drives.push(drive(i as usize, rec(p)));
            a.push(pa(n, l, s));
        }
        a.push(orphan);
        (drives, a)
    }

    /// A restart changes nothing whether the unheld assignment is capacity
    /// or on a data ledger.
    #[test]
    fn node1_shape_restart_changes_nothing() {
        for orphan in [
            pa(9_999, None, None),
            pa(1, Some(DataLedger::Publish), Some(7)),
        ] {
            let (drives, a) = node1(orphan);
            let (d, u) = run(&drives, &a, false);
            assert_eq!(d.len(), 43);
            for (i, x) in d.iter().enumerate() {
                assert_eq!(x.verdict, DriveVerdict::Ours);
                assert_eq!(assigned_hash(x), Some(h(100 + i as u32)));
                assert!(!x.stamp_v2, "not in sync, never stamp");
            }
            assert_eq!(u, vec![orphan]);
        }
    }

    #[test]
    fn appended_empty_drive_takes_only_the_orphan() {
        let orphan = pa(9_999, None, None);
        let (mut drives, a) = node1(orphan);
        drives.push(drive(43, DriveFile::Missing));
        let (d, u) = run(&drives, &a, true);
        assert_eq!(d.len(), 44);
        for (i, x) in d.iter().take(43).enumerate() {
            assert_eq!(assigned_hash(x), Some(h(100 + i as u32)));
        }
        assert_eq!(d[43].verdict, DriveVerdict::Empty);
        assert_eq!(
            d[43].action,
            DriveAction::Reset {
                assignment: orphan,
                replaces: false,
            }
        );
        assert!(u.is_empty());
    }

    /// A drive holding a partition this epoch does not assign (old format with
    /// no height, an older or a newer height) is never given the unheld
    /// partition, whatever the drive order: only the empty drive takes it.
    #[test]
    fn unassigned_holder_is_not_reused_whatever_the_order() {
        let mut legacy = v1(9, None, None);
        legacy.last_updated_height = None;
        let mut newer = v1(8, None, None);
        newer.last_updated_height = Some(200);
        let files = [
            rec(legacy),
            rec(newer),
            rec(v1(7, None, None)),
            rec(v1(2, None, None)),
            DriveFile::Missing,
        ];
        let a = [pa(1, None, None), pa(2, None, None)];
        for order in [[0, 1, 2, 3, 4], [4, 3, 2, 1, 0], [2, 4, 0, 3, 1]] {
            let drives: Vec<_> = order.iter().map(|&i| drive(i, files[i].clone())).collect();
            let (d, u) = run(&drives, &a, true);
            for x in &d {
                let (verdict, action) = match x.path.to_str().unwrap() {
                    "/d0" => (
                        DriveVerdict::Wait(WaitReason::NotProvablyReleased(h(9))),
                        DriveAction::Idle,
                    ),
                    "/d1" => (
                        DriveVerdict::Wait(WaitReason::NotProvablyReleased(h(8))),
                        DriveAction::Idle,
                    ),
                    "/d2" => (
                        DriveVerdict::Wait(WaitReason::NotProvablyReleased(h(7))),
                        DriveAction::Idle,
                    ),
                    "/d3" => (DriveVerdict::Ours, DriveAction::Keep(a[1])),
                    "/d4" => (
                        DriveVerdict::Empty,
                        DriveAction::Reset {
                            assignment: a[0],
                            replaces: false,
                        },
                    ),
                    other => panic!("unexpected drive {other}"),
                };
                assert_eq!((&x.verdict, &x.action), (&verdict, &action), "{order:?}");
            }
            assert!(u.is_empty(), "{order:?}: {u:?}");
        }
    }

    #[test]
    fn released_is_cleared() {
        let f = rec(v2(1, Some(DataLedger::Publish), Some(0), 10));
        let (d, _) = run(&[drive(0, f)], &[], true);
        assert_eq!(d[0].verdict, DriveVerdict::Released);
        assert_eq!(d[0].action, DriveAction::Release);
    }

    #[test]
    fn ledger_exit_applies_now() {
        let f = rec(v2(1, Some(DataLedger::Submit), Some(0), 10));
        let a = [pa(1, Some(DataLedger::Publish), Some(0))];
        let (d, _) = run(&[drive(0, f)], &a, true);
        assert_eq!(d[0].verdict, DriveVerdict::Ours);
        assert_eq!(d[0].action, DriveAction::LeaveSlot(a[0]));
    }

    #[test]
    fn out_of_sync_v1_slot_exit_waits_for_a_trusted_height() {
        let f = rec(v1(1, Some(DataLedger::Publish), Some(1)));
        let a = [pa(1, Some(DataLedger::Publish), Some(0))];
        let (d, _) = run(&[drive(0, f)], &a, false);
        assert_eq!(
            d[0].verdict,
            DriveVerdict::Wait(WaitReason::NoTrustedHeight(h(1)))
        );
        assert_eq!(d[0].action, DriveAction::Idle);
    }

    #[test]
    fn in_sync_v1_slot_exit_applies_and_stamps() {
        let f = rec(v1(1, Some(DataLedger::Publish), Some(1)));
        let a = [pa(1, Some(DataLedger::Publish), Some(0))];
        let (d, _) = run(&[drive(0, f)], &a, true);
        assert_eq!(d[0].verdict, DriveVerdict::Ours);
        assert_eq!(d[0].action, DriveAction::LeaveSlot(a[0]));
        assert!(d[0].stamp_v2);
    }

    #[test]
    fn duplicate_that_can_leave_its_slot_wins_over_waiting_v1() {
        let waiting = rec(v1(1, Some(DataLedger::Submit), Some(1)));
        let eligible = rec(v2(1, Some(DataLedger::Publish), Some(2), 10));
        let a = [pa(1, Some(DataLedger::Publish), Some(0))];
        let (d, u) = run(&[drive(0, waiting), drive(1, eligible)], &a, false);
        assert_eq!(
            d[0].verdict,
            DriveVerdict::Wait(WaitReason::DuplicateHolder(h(1)))
        );
        assert_eq!(d[0].action, DriveAction::Idle);
        assert_eq!(d[1].verdict, DriveVerdict::Ours);
        assert_eq!(d[1].action, DriveAction::LeaveSlot(a[0]));
        assert!(u.is_empty());
    }

    #[test]
    fn capacity_gaining_ledger_applies_now() {
        let f = rec(v2(1, None, None, 10));
        let a = [pa(1, Some(DataLedger::Publish), Some(3))];
        let (d, _) = run(&[drive(0, f)], &a, true);
        assert_eq!(d[0].verdict, DriveVerdict::Ours);
        assert_eq!(d[0].action, DriveAction::GainLedger(a[0]));
    }

    #[test]
    fn duplicate_holder_waits() {
        let f = rec(v2(1, Some(DataLedger::Publish), Some(0), 10));
        let a = [pa(1, Some(DataLedger::Publish), Some(0))];
        let (d, u) = run(&[drive(0, f.clone()), drive(1, f)], &a, true);
        assert_eq!(d[0].verdict, DriveVerdict::Ours);
        assert!(matches!(d[1].verdict, DriveVerdict::Wait(_)));
        assert_eq!(d[1].action, DriveAction::Idle);
        assert!(u.is_empty());
    }

    #[test]
    fn placement_order_is_ledger_then_hash() {
        let a = [
            pa(5, None, None),
            pa(9, Some(DataLedger::ThirtyDay), Some(0)),
            pa(8, Some(DataLedger::Submit), Some(0)),
            pa(7, Some(DataLedger::Publish), Some(0)),
            pa(6, Some(DataLedger::Submit), Some(1)),
            pa(4, Some(DataLedger::OneYear), Some(0)),
        ];
        let drives: Vec<_> = (0..4).map(|i| drive(i, DriveFile::Missing)).collect();
        let (d, u) = run(&drives, &a, true);
        let got: Vec<_> = d.iter().map(|x| assigned_hash(x).unwrap()).collect();
        assert_eq!(got, vec![h(7), h(6), h(8), h(4)]);
        assert_eq!(u, vec![a[1], a[0]]);
    }

    #[test]
    fn empty_fills_before_released_and_released_then_gets_assign() {
        let a = [
            pa(2, Some(DataLedger::Submit), Some(0)),
            pa(1, Some(DataLedger::Publish), Some(0)),
        ];
        // Released listed first; Empty must still be filled first.
        let drives = [
            drive(0, rec(v2(60, Some(DataLedger::Submit), Some(9), 10))),
            drive(1, DriveFile::Missing),
        ];
        let (d, u) = run(&drives, &a, true);
        assert_eq!(d[1].verdict, DriveVerdict::Empty);
        assert_eq!(
            d[1].action,
            DriveAction::Reset {
                assignment: a[1],
                replaces: false,
            }
        );
        assert_eq!(d[0].verdict, DriveVerdict::Released);
        assert_eq!(
            d[0].action,
            DriveAction::Reset {
                assignment: a[0],
                replaces: true,
            }
        );
        assert!(u.is_empty());
    }

    #[test]
    fn duplicate_with_ledger_exit_keeps_hash_held() {
        let f = rec(v2(1, Some(DataLedger::Submit), Some(0), 10));
        let a = [pa(1, Some(DataLedger::Publish), Some(0))];
        let (d, u) = run(&[drive(0, f.clone()), drive(1, f)], &a, true);
        assert_eq!(d[0].verdict, DriveVerdict::Ours);
        assert_eq!(d[0].action, DriveAction::LeaveSlot(a[0]));
        assert_eq!(
            d[1].verdict,
            DriveVerdict::Wait(WaitReason::DuplicateHolder(h(1)))
        );
        assert_eq!(d[1].action, DriveAction::Idle);
        assert!(u.is_empty());
    }

    #[test]
    fn stamp_only_when_in_sync() {
        let a = [pa(1, Some(DataLedger::Publish), Some(0))];
        let f = rec(v1(1, Some(DataLedger::Publish), Some(0)));
        let (d, _) = run(&[drive(0, f.clone())], &a, false);
        assert!(!d[0].stamp_v2);
        let (d, _) = run(&[drive(0, f)], &a, true);
        assert!(d[0].stamp_v2);
        let ok = rec(v2(1, Some(DataLedger::Publish), Some(0), 10));
        let (d, _) = run(&[drive(0, ok)], &a, true);
        assert!(!d[0].stamp_v2);
    }

    /// A drive whose file records a ledger slot installed after the epoch it
    /// is judged on (the orphaned-epoch resend: a snapshot older than the
    /// drive's own state) does not leave that ledger: it waits, idle. A drive
    /// that keeps its ledger stays ours whatever its recorded height.
    #[test]
    fn ledger_exit_against_an_older_epoch_waits() {
        let newer = rec(v2(1, Some(DataLedger::Publish), Some(1), 150));
        let a = [pa(1, None, None)];
        let (d, _) = run(&[drive(0, newer.clone())], &a, true);
        assert_eq!(
            d[0].verdict,
            DriveVerdict::Wait(WaitReason::RecordedNewerThanEpoch(h(1)))
        );
        assert_eq!(
            d[0].verdict.reason(),
            format!(
                "recorded partition {} is newer than the epoch; it cannot leave its slot or change its packing",
                h(1)
            )
        );
        assert_eq!(d[0].action, DriveAction::Idle);
        assert!(!d[0].stamp_v2);
        let keep = [pa(1, Some(DataLedger::Publish), Some(1))];
        let (d, _) = run(&[drive(0, newer)], &keep, true);
        assert_eq!(d[0].verdict, DriveVerdict::Ours);
        assert_eq!(d[0].action, DriveAction::Keep(keep[0]));
    }

    /// A v2 file that records no trusted assigned height (open rebound it) is
    /// re-stamped when it is ours at an in-sync epoch. Unassigned, it waits
    /// with its own reason: its release cannot be proven.
    #[test]
    fn v2_without_a_trusted_height_is_restamped() {
        let mut p = v2(1, Some(DataLedger::Publish), Some(0), 10);
        p.assigned_height = None;
        let a = [pa(1, Some(DataLedger::Publish), Some(0))];
        let (d, _) = run(&[drive(0, rec(p))], &a, true);
        assert_eq!(d[0].verdict, DriveVerdict::Ours);
        assert!(d[0].stamp_v2, "a missing trusted height is stamped");

        let (d, _) = run(&[drive(0, rec(p))], &[], true);
        assert_eq!(
            d[0].verdict,
            DriveVerdict::Wait(WaitReason::NoTrustedHeight(h(1)))
        );
        assert_eq!(
            d[0].verdict.reason(),
            format!(
                "recorded partition {} has no trusted assigned height; it cannot leave its slot or change its packing out of sync or prove release",
                h(1)
            )
        );
        assert_eq!(d[0].action, DriveAction::Idle);
    }

    /// A release judged on an epoch older than the drive's assigned height
    /// waits: only a later epoch can prove it.
    #[test]
    fn release_against_an_older_epoch_waits() {
        let f = rec(v2(1, Some(DataLedger::Publish), Some(0), 150));
        let (d, _) = run(&[drive(0, f)], &[], true);
        assert_eq!(
            d[0].verdict,
            DriveVerdict::Wait(WaitReason::RecordedNewerThanEpoch(h(1)))
        );
        assert_eq!(
            d[0].verdict.reason(),
            format!(
                "recorded partition {} is newer than the epoch; it cannot leave its slot or change its packing",
                h(1)
            )
        );
    }

    #[test]
    fn startup_refuses_identical_drive_entries() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("duplicate_drive_entries")
            .build();
        let drive = tmp.path().join("fresh");
        let err = read_startup_drives(
            &startup_config(),
            &[drive.clone(), drive.clone()],
            genesis(),
        )
        .expect_err("duplicate drive entries must stop startup");
        let message = format!("{err:#}");
        assert!(message.contains("configured drives 0 ("), "{message}");
        assert!(message.contains("and 1 ("), "{message}");
        assert!(message.contains(&drive.display().to_string()), "{message}");
        assert!(message.contains("remove one"), "{message}");
        assert!(!drive.exists());
    }

    #[test]
    fn startup_refuses_two_spellings_of_an_existing_drive() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("duplicate_drive_spellings")
            .build();
        let drive = tmp.path().join("drive");
        std::fs::create_dir(&drive).unwrap();
        let other_spelling = drive.join("..").join("drive");
        let err = read_startup_drives(
            &startup_config(),
            &[drive.clone(), other_spelling.clone()],
            genesis(),
        )
        .expect_err("two spellings of one drive must stop startup");
        let message = format!("{err:#}");
        assert!(message.contains("configured drives 0 ("), "{message}");
        assert!(message.contains("and 1 ("), "{message}");
        assert!(message.contains(&drive.display().to_string()), "{message}");
        assert!(
            message.contains(&other_spelling.display().to_string()),
            "{message}"
        );
        assert!(message.contains("remove one"), "{message}");
    }

    /// Two paths through a symlink to one drive directory not created yet.
    #[cfg(unix)]
    #[test]
    fn startup_refuses_two_spellings_of_a_missing_drive() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("duplicate_missing_drive_spellings")
            .build();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let drive = real.join("fresh");
        let other_spelling = link.join("fresh");
        let err = read_startup_drives(
            &startup_config(),
            &[drive.clone(), other_spelling.clone()],
            genesis(),
        )
        .expect_err("two spellings of one missing drive must stop startup");
        let message = format!("{err:#}");
        assert!(message.contains("configured drives 0 ("), "{message}");
        assert!(
            message.contains(&other_spelling.display().to_string()),
            "{message}"
        );
        assert!(!drive.exists());
    }

    /// `..` after a directory not created yet cannot be resolved, so it could
    /// hide that two entries name one directory: startup refuses it. A `..`
    /// inside the existing part still resolves.
    #[test]
    fn startup_refuses_dot_dot_after_a_missing_directory() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("dot_dot_after_missing")
            .build();
        let modules = tmp.path().join("storage_modules");
        std::fs::create_dir(&modules).unwrap();
        let hidden_alias = modules.join("new").join("..").join("drive");
        let drive = modules.join("drive");
        let err = read_startup_drives(&startup_config(), &[hidden_alias, drive.clone()], genesis())
            .expect_err("`..` after a missing directory must stop startup");
        let message = format!("{err:#}");
        assert!(message.contains("configured drive 0"), "{message}");
        assert!(message.contains("does not exist yet"), "{message}");
        assert!(!modules.join("new").exists());
        assert!(!drive.exists());

        let resolvable = modules.join("..").join("storage_modules").join("other");
        read_startup_drives(&startup_config(), &[resolvable, drive], genesis())
            .expect("`..` inside the existing part resolves");
    }

    #[test]
    fn startup_accepts_distinct_missing_drive_directories() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("distinct_missing_drive_entries")
            .build();
        let first = tmp.path().join("missing/first");
        let second = tmp.path().join("missing/second");
        let startup = read_startup_drives(
            &startup_config(),
            &[first.clone(), second.clone()],
            genesis(),
        )
        .expect("distinct missing drives must pass startup");
        assert_eq!(
            startup.drives,
            vec![(first, DriveFile::Missing), (second, DriveFile::Missing)]
        );
    }

    #[test]
    fn startup_accepts_distinct_drive_directories() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("distinct_drive_entries")
            .build();
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        let startup = read_startup_drives(
            &startup_config(),
            &[first.clone(), second.clone()],
            genesis(),
        )
        .expect("distinct drives must pass startup");
        assert_eq!(
            startup.drives,
            vec![(first, DriveFile::Missing), (second, DriveFile::Missing)]
        );
    }

    /// Startup reads each drive's file without writing: no file is Missing.
    /// A corrupt
    /// file is an error naming the drive and its file.
    #[test]
    fn inputs_from_disk_reads_missing_and_recorded_and_fails_on_corrupt() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("drive_inputs")
            .build();
        let missing = tmp.path().join("missing");
        let corrupt = tmp.path().join("corrupt");
        let held = tmp.path().join("held");
        for dir in [&missing, &corrupt, &held] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let corrupt_file = corrupt.join(PACKING_PARAMS_FILE_NAME);
        std::fs::write(&corrupt_file, b"not = toml [[[").unwrap();
        let params = v2(1, Some(DataLedger::Publish), Some(0), 10);
        let held_file = held.join(PACKING_PARAMS_FILE_NAME);
        params.write_to_disk(&held_file).unwrap();
        let held_bytes = std::fs::read(&held_file).unwrap();

        let inputs = drive_verdict_inputs_from_disk(&[missing.clone(), held.clone()])
            .expect("readable drives");
        assert_eq!(inputs[0], (missing.clone(), DriveFile::Missing));
        assert_eq!(inputs[1], (held.clone(), DriveFile::Recorded(params)));
        assert!(!missing.join(PACKING_PARAMS_FILE_NAME).exists());
        assert_eq!(std::fs::read(&held_file).unwrap(), held_bytes);

        let err = drive_verdict_inputs_from_disk(&[missing, corrupt.clone(), held])
            .expect_err("a corrupt file stops the node");
        let err = format!("{err:#}");
        assert!(
            err.contains(&format!("drive {}", corrupt.display())),
            "{err}"
        );
        assert!(err.contains(&corrupt_file.display().to_string()), "{err}");
    }

    /// An unreadable file (an I/O error, here a directory in its place) is an
    /// error naming the drive.
    #[test]
    fn inputs_from_disk_fails_on_an_unreadable_file() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("drive_inputs_eio")
            .build();
        let unreadable = tmp.path().join("unreadable");
        std::fs::create_dir_all(unreadable.join(PACKING_PARAMS_FILE_NAME)).unwrap();
        let err = drive_verdict_inputs_from_disk(std::slice::from_ref(&unreadable))
            .expect_err("an unreadable file stops the node");
        let err = format!("{err:#}");
        assert!(
            err.contains(&format!("drive {}", unreadable.display())),
            "{err}"
        );
    }

    /// Two eligible holders of one partition: the drive whose recorded slot
    /// already matches the assignment keeps it, whatever the config order.
    /// The other waits, so no drive leaves its slot and repacks for nothing.
    #[test]
    fn duplicate_holder_on_the_assigned_slot_wins_whatever_the_order() {
        let on_slot = rec(v2(1, Some(DataLedger::Publish), Some(0), 100));
        let off_slot = rec(v2(1, Some(DataLedger::Submit), Some(3), 50));
        let a = [pa(1, Some(DataLedger::Publish), Some(0))];
        for on_slot_first in [true, false] {
            let drives = if on_slot_first {
                [drive(0, on_slot.clone()), drive(1, off_slot.clone())]
            } else {
                [drive(0, off_slot.clone()), drive(1, on_slot.clone())]
            };
            let (on, off) = if on_slot_first { (0, 1) } else { (1, 0) };
            let (d, u) = run(&drives, &a, true);
            assert_eq!(d[on].verdict, DriveVerdict::Ours, "{on_slot_first}");
            assert_eq!(d[on].action, DriveAction::Keep(a[0]), "{on_slot_first}");
            assert_eq!(
                d[off].verdict,
                DriveVerdict::Wait(WaitReason::DuplicateHolder(h(1))),
                "{on_slot_first}"
            );
            assert_eq!(d[off].action, DriveAction::Idle, "{on_slot_first}");
            assert!(u.is_empty());
        }
    }

    /// Two drives record the same assigned partition. The one that must wait
    /// (it leaves its recorded slot with a record newer than the epoch) does
    /// not shadow the one that can take the assignment, in either order.
    #[test]
    fn eligible_duplicate_holder_wins_whatever_the_order() {
        let newer = rec(v2(1, Some(DataLedger::Publish), Some(1), 150));
        let current = rec(v2(1, Some(DataLedger::Publish), Some(0), 100));
        let assigned = [pa(1, Some(DataLedger::Publish), Some(0))];
        for (files, holder) in [
            ([newer.clone(), current.clone()], 1_usize),
            ([current, newer], 0_usize),
        ] {
            let drives: Vec<_> = files
                .into_iter()
                .enumerate()
                .map(|(i, f)| drive(i, f))
                .collect();
            let (d, u) = run(&drives, &assigned, false);
            assert_eq!(d[holder].verdict, DriveVerdict::Ours, "{d:?}");
            assert_eq!(assigned_hash(&d[holder]), Some(h(1)));
            assert_eq!(
                d[1 - holder].verdict,
                DriveVerdict::Wait(WaitReason::DuplicateHolder(h(1))),
                "{d:?}"
            );
            assert!(u.is_empty(), "the partition is served");
        }
    }

    /// A packing params entry that is a dangling symlink is not a fresh drive:
    /// it is an error naming the drive.
    #[test]
    fn inputs_from_disk_fails_on_a_dangling_symlink() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("drive_inputs_symlink")
            .build();
        let linked = tmp.path().join("linked");
        std::fs::create_dir_all(&linked).unwrap();
        std::os::unix::fs::symlink(
            tmp.path().join("unmounted").join(PACKING_PARAMS_FILE_NAME),
            linked.join(PACKING_PARAMS_FILE_NAME),
        )
        .unwrap();
        let err = drive_verdict_inputs_from_disk(std::slice::from_ref(&linked))
            .expect_err("a dangling record is not a fresh drive");
        let err = format!("{err:#}");
        assert!(
            err.contains(&format!("drive {}", linked.display())),
            "{err}"
        );
    }

    #[test]
    fn destructive_classification_covers_every_action() {
        let assignment = pa(1, Some(DataLedger::Publish), Some(0));
        for (action, destructive) in [
            (DriveAction::Idle, false),
            (DriveAction::Keep(assignment), false),
            (DriveAction::GainLedger(assignment), false),
            (DriveAction::LeaveSlot(assignment), true),
            (
                DriveAction::Reset {
                    assignment,
                    replaces: false,
                },
                false,
            ),
            (
                DriveAction::Reset {
                    assignment,
                    replaces: true,
                },
                true,
            ),
            (DriveAction::Release, true),
        ] {
            assert_eq!(action.is_destructive(), destructive, "{action:?}");
        }
    }

    /// Same hash and miner, different packing: the bytes are the wrong entropy.
    /// Wipe and install the new assignment, whatever the ledger and slot.
    #[test]
    fn same_hash_different_packing_resets() {
        let other = legacy_iterations() + 1;
        let cases = [
            (
                Some(DataLedger::Publish),
                Some(0_usize),
                Some(DataLedger::Publish),
                Some(0_usize),
            ),
            (
                Some(DataLedger::Submit),
                Some(0),
                Some(DataLedger::Publish),
                Some(0),
            ),
            (None, None, Some(DataLedger::Publish), Some(3)),
            (Some(DataLedger::Publish), Some(0), None, None),
        ];
        for (recorded_ledger, recorded_slot, new_ledger, new_slot) in cases {
            let file = with_iterations(v2(1, recorded_ledger, recorded_slot, 10), other);
            let assignment = pa(1, new_ledger, new_slot);
            let (d, unplaced) = run(&[drive(0, rec(file))], &[assignment], true);
            assert_eq!(d[0].verdict, DriveVerdict::Ours, "{recorded_ledger:?}");
            assert_eq!(
                d[0].action,
                DriveAction::Reset {
                    assignment,
                    replaces: true,
                },
                "{recorded_ledger:?} {recorded_slot:?} -> {new_ledger:?} {new_slot:?}"
            );
            assert!(d[0].stamp_v2, "{recorded_ledger:?}");
            assert!(unplaced.is_empty(), "{recorded_ledger:?}");
        }
    }

    /// A packing change destroys bytes, so a record newer than the epoch waits.
    #[test]
    fn same_hash_different_packing_waits_when_recorded_is_newer() {
        let file = with_iterations(
            v2(1, Some(DataLedger::Publish), Some(0), 150),
            legacy_iterations() + 1,
        );
        let assigned = [pa(1, Some(DataLedger::Publish), Some(0))];
        for in_sync in [true, false] {
            let (d, _) = run(&[drive(0, rec(file))], &assigned, in_sync);
            assert_eq!(
                d[0].verdict,
                DriveVerdict::Wait(WaitReason::RecordedNewerThanEpoch(h(1))),
                "in_sync={in_sync}"
            );
            assert_eq!(d[0].action, DriveAction::Idle, "in_sync={in_sync}");
        }
    }

    /// Out of sync, a packing change with no trusted height waits. In sync, it resets.
    #[test]
    fn same_hash_different_packing_waits_out_of_sync_without_a_trusted_height() {
        let file = with_iterations(
            v1(1, Some(DataLedger::Publish), Some(0)),
            legacy_iterations() + 1,
        );
        let assigned = [pa(1, Some(DataLedger::Publish), Some(0))];
        let (d, _) = run(&[drive(0, rec(file))], &assigned, false);
        assert_eq!(
            d[0].verdict,
            DriveVerdict::Wait(WaitReason::NoTrustedHeight(h(1)))
        );
        assert_eq!(d[0].action, DriveAction::Idle);

        let (d, _) = run(&[drive(0, rec(file))], &assigned, true);
        assert_eq!(
            d[0].action,
            DriveAction::Reset {
                assignment: assigned[0],
                replaces: true,
            }
        );
        assert!(d[0].stamp_v2);
    }

    /// The same packing still keeps, leaves a slot, or gains a ledger.
    #[test]
    fn same_packing_keeps_or_moves_the_slot() {
        let keep = [pa(1, Some(DataLedger::Publish), Some(0))];
        let (d, _) = run(
            &[drive(0, rec(v2(1, Some(DataLedger::Publish), Some(0), 10)))],
            &keep,
            true,
        );
        assert_eq!(d[0].action, DriveAction::Keep(keep[0]));

        let leave = [pa(1, Some(DataLedger::Publish), Some(0))];
        let (d, _) = run(
            &[drive(0, rec(v2(1, Some(DataLedger::Submit), Some(2), 10)))],
            &leave,
            true,
        );
        assert_eq!(d[0].action, DriveAction::LeaveSlot(leave[0]));

        let gain = [pa(1, Some(DataLedger::Publish), Some(3))];
        let (d, _) = run(&[drive(0, rec(v2(1, None, None, 10)))], &gain, true);
        assert_eq!(d[0].action, DriveAction::GainLedger(gain[0]));
    }

    /// A drive whose packing matches is chosen over an earlier drive whose
    /// packing does not, even when the mismatch already sits on the slot.
    #[test]
    fn matching_packing_is_preferred_over_an_earlier_mismatch() {
        let wrong = with_iterations(
            v2(1, Some(DataLedger::Publish), Some(0), 50),
            legacy_iterations() + 1,
        );
        let right = v2(1, Some(DataLedger::Submit), Some(3), 50);
        let assigned = [pa(1, Some(DataLedger::Publish), Some(0))];
        let (d, unplaced) = run(
            &[drive(0, rec(wrong)), drive(1, rec(right))],
            &assigned,
            true,
        );
        assert_eq!(d[1].verdict, DriveVerdict::Ours);
        assert_eq!(d[1].action, DriveAction::LeaveSlot(assigned[0]));
        assert_eq!(
            d[0].verdict,
            DriveVerdict::Wait(WaitReason::DuplicateHolder(h(1)))
        );
        assert_eq!(d[0].action, DriveAction::Idle);
        assert!(unplaced.is_empty());
    }

    /// No drive has the assignment's packing. Config order chooses the reset.
    /// The other holder waits. Swapping the drives swaps which file is reset,
    /// and the first drive in the slice is still the one that resets.
    #[test]
    fn config_order_resets_the_first_mismatch_when_none_match() {
        let earlier = with_iterations(
            v2(1, Some(DataLedger::Publish), Some(0), 50),
            legacy_iterations() + 1,
        );
        let later = with_iterations(
            v2(1, Some(DataLedger::Submit), Some(3), 50),
            legacy_iterations() + 2,
        );
        let assigned = [pa(1, Some(DataLedger::Publish), Some(0))];
        let (d, unplaced) = run(
            &[drive(0, rec(earlier)), drive(1, rec(later))],
            &assigned,
            true,
        );
        assert_eq!(
            d[0].action,
            DriveAction::Reset {
                assignment: assigned[0],
                replaces: true,
            }
        );
        assert_eq!(
            d[1].verdict,
            DriveVerdict::Wait(WaitReason::DuplicateHolder(h(1)))
        );
        assert_eq!(d[1].action, DriveAction::Idle);
        assert!(unplaced.is_empty());

        let (swapped, _) = run(
            &[drive(0, rec(later)), drive(1, rec(earlier))],
            &assigned,
            true,
        );
        assert_eq!(
            swapped[0].action,
            DriveAction::Reset {
                assignment: assigned[0],
                replaces: true,
            }
        );
        assert_eq!(
            swapped[1].verdict,
            DriveVerdict::Wait(WaitReason::DuplicateHolder(h(1)))
        );
        assert_eq!(swapped[1].action, DriveAction::Idle);
    }

    /// A packing match that must wait still beats a mismatch.
    /// Choosing the mismatch would reset that drive and park the matching
    /// one. The match is preferred so the right entropy is not repacked.
    #[test]
    fn waiting_packing_match_beats_a_mismatch() {
        let wrong = with_iterations(
            v2(1, Some(DataLedger::Publish), Some(0), 50),
            legacy_iterations() + 1,
        );
        let waiting = v2(1, Some(DataLedger::Submit), Some(3), 150);
        let assigned = [pa(1, Some(DataLedger::Publish), Some(0))];
        let (d, _) = run(
            &[drive(0, rec(wrong)), drive(1, rec(waiting))],
            &assigned,
            true,
        );
        assert_eq!(
            d[1].verdict,
            DriveVerdict::Wait(WaitReason::RecordedNewerThanEpoch(h(1)))
        );
        assert_eq!(d[1].action, DriveAction::Idle);
        assert_eq!(
            d[0].verdict,
            DriveVerdict::Wait(WaitReason::DuplicateHolder(h(1)))
        );
    }

    /// Startup does not install an assignment whose packing differs from the file.
    /// The same packing is installed.
    #[test]
    fn startup_does_not_install_a_packing_mismatch() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("startup_packing_mismatch")
            .build();
        let path = tmp.path().join("drive");
        std::fs::create_dir_all(&path).unwrap();
        let mut snapshot = crate::EpochSnapshot {
            epoch_height: 10,
            ..Default::default()
        };
        let miner = snapshot.config.node_config.miner_address();
        let hash = h(1);
        let legacy = legacy_iterations();
        let params = PackingParams {
            packing_address: miner,
            partition_hash: Some(hash),
            ledger: None,
            slot: None,
            version: Some(2),
            chain_id: Some(snapshot.config.consensus.chain_id),
            genesis_hash: Some(genesis()),
            assigned_height: Some(0),
            last_updated_height: Some(0),
            entropy_packing_iterations: Some(legacy),
            ..Default::default()
        };
        params
            .write_to_disk(&path.join(PACKING_PARAMS_FILE_NAME))
            .unwrap();
        let mismatch = PartitionAssignment {
            partition_hash: hash,
            miner_address: miner,
            ledger_id: None,
            slot_index: None,
            packing: irys_types::partition_packing::PartitionPacking::Sha256Matrix {
                iterations: legacy + 1,
            },
        };
        snapshot
            .partition_assignments
            .capacity_partitions
            .insert(hash, mismatch);
        let infos = startup_storage_module_infos(&snapshot, std::slice::from_ref(&path), genesis());
        assert_eq!(infos[0].partition_assignment, None);

        let matched = PartitionAssignment {
            packing: irys_types::partition_packing::PartitionPacking::Sha256Matrix {
                iterations: legacy,
            },
            ..mismatch
        };
        snapshot
            .partition_assignments
            .capacity_partitions
            .insert(hash, matched);
        let infos = startup_storage_module_infos(&snapshot, &[path], genesis());
        assert_eq!(infos[0].partition_assignment, Some(matched));
    }

    /// Startup opens every drive parked, with its path index as module id.
    #[test]
    fn startup_opens_every_drive_parked() {
        let paths = [PathBuf::from("/d0"), PathBuf::from("/d1")];
        let infos = parked_storage_module_infos(&paths, 10);
        let got: Vec<(usize, Option<PartitionAssignment>, PathBuf)> = infos
            .iter()
            .map(|i| (i.id, i.partition_assignment, i.submodules[0].1.clone()))
            .collect();
        assert_eq!(
            got,
            vec![
                (0, None, PathBuf::from("/d0")),
                (1, None, PathBuf::from("/d1")),
            ]
        );
    }
}
