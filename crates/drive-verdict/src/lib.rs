//! Deterministic drive ownership and placement rules.
#![forbid(unsafe_code)]

#[derive(Debug, Clone, PartialEq, Eq)]
/// Relationship of a drive to the canonical assignments.
pub enum DriveVerdict<H> {
    Ours,
    Empty,
    Released,
    Wait(WaitReason<H>),
}

/// Why a drive is left idle and untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitReason<H> {
    /// Another drive holds the same assigned partition and was chosen to
    /// keep it (see [`decide`]).
    DuplicateHolder(H),
    /// The drive's file records an assignment installed after the epoch it
    /// is judged on (for example a reorg that orphaned the epoch the drive
    /// applied). Only a later epoch can make it leave its slot or change
    /// its packing.
    RecordedNewerThanEpoch(H),
    /// The file records no trusted assigned height. An out-of-sync epoch
    /// cannot make it leave a slot or change its packing, and an unassigned
    /// release cannot be proven. An in-sync assigned epoch stamps one.
    NoTrustedHeight(H),
    /// The drive is unassigned and its file is v1 or has an incomplete v2
    /// chain identity.
    NotProvablyReleased(H),
}

impl<H: std::fmt::Display> std::fmt::Display for WaitReason<H> {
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
/// Transition to apply to one configured drive.
pub enum DriveAction<A> {
    /// Open (or keep) with no assignment; file untouched.
    Idle,
    /// The file records this assignment exactly. Keep the bytes.
    Keep(A),
    /// The file records this partition as capacity. Add its ledger slot.
    GainLedger(A),
    /// The file records this partition on another ledger slot. Keep entropy.
    LeaveSlot(A),
    /// Wipe and install this assignment. `replaces` says the file records a partition.
    Reset { assignment: A, replaces: bool },
    /// Released and receiving nothing: wipe, file becomes v2 with no partition.
    Release,
}

impl<H: std::fmt::Display> DriveVerdict<H> {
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

impl<A: Copy> DriveAction<A> {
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
    pub fn assignment(&self) -> Option<A> {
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

/// Current packing_params.toml format version.
pub const PACKING_PARAMS_VERSION: u32 = 2;

/// Chain fields may be absent on legacy drives and during early startup.
#[derive(Debug, Clone, Copy)]
pub struct Identity<H, M> {
    pub chain_id: Option<u64>,
    pub genesis_hash: Option<H>,
    pub miner: M,
}

/// Reason for refusing to open a recorded drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Foreign {
    Version,
    Chain,
    Genesis,
    Miner,
}

/// Refuse the first incompatible drive, preserving its configured index.
///
/// # Errors
/// Returns the index and reason for a newer version or conflicting identity.
pub fn refuse_foreign_drives<H: Eq, M: Eq>(
    drives: impl IntoIterator<Item = Option<(Option<u32>, Identity<H, M>)>>,
    expected: &Identity<H, M>,
) -> Result<(), (usize, Foreign)> {
    for (i, entry) in drives.into_iter().enumerate() {
        let Some((version, record)) = entry else {
            continue;
        };
        let why = if version.is_some_and(|v| v > PACKING_PARAMS_VERSION) {
            Foreign::Version
        } else if record.chain_id.is_some() && record.chain_id != expected.chain_id {
            Foreign::Chain
        } else if expected.genesis_hash.is_some()
            && record.genesis_hash.is_some()
            && record.genesis_hash != expected.genesis_hash
        {
            Foreign::Genesis
        } else if record.miner != expected.miner {
            Foreign::Miner
        } else {
            continue;
        };
        return Err((i, why));
    }
    Ok(())
}

/// How the recorded bytes compare with the assignment for the same hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Exact,
    Gain,
    Leave,
    Repack,
}

/// A partition recorded on disk, after checking chain identity.
#[derive(Debug, Clone, Copy)]
pub struct Record<H> {
    pub hash: H,
    pub complete_v2: bool,
    pub trusted_height: Option<u64>,
    /// Index in the placement-ordered assignments and comparison with that entry.
    pub target: Option<(usize, Change)>,
}

/// One drive's decision, in configuration order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision<H, A> {
    pub verdict: DriveVerdict<H>,
    pub action: DriveAction<A>,
    pub stamp_v2: bool,
}

impl<H, A> Decision<H, A> {
    fn idle(verdict: DriveVerdict<H>) -> Self {
        Self {
            verdict,
            action: DriveAction::Idle,
            stamp_v2: false,
        }
    }
}

/// The epoch used for all comparisons in a single placement pass.
#[derive(Debug, Clone, Copy)]
pub struct Epoch {
    pub height: u64,
    pub in_sync: bool,
}

impl Epoch {
    // Gaining a slot overwrites only entropy. Leaving one would relabel data,
    // so a reorg or an untrusted height must hold destructive changes back.
    fn blocked<H: Copy>(self, record: Record<H>) -> Option<WaitReason<H>> {
        match record.trusted_height {
            Some(h) if h > self.height => Some(WaitReason::RecordedNewerThanEpoch(record.hash)),
            None if !self.in_sync || record.target.is_none() => {
                Some(WaitReason::NoTrustedHeight(record.hash))
            }
            _ => None,
        }
    }

    fn priority<H: Copy>(self, record: Record<H>, change: Change) -> u8 {
        match change {
            Change::Exact => 3,
            Change::Leave if self.blocked(record).is_some() => 1,
            Change::Leave | Change::Gain => 2,
            Change::Repack => 0,
        }
    }

    fn classify<H: Copy, A: Copy>(self, record: Record<H>, assigned: Option<A>) -> Decision<H, A> {
        let wait = |why| Decision::idle(DriveVerdict::Wait(why));
        let Some((_, change)) = record.target else {
            if !record.complete_v2 {
                return wait(WaitReason::NotProvablyReleased(record.hash));
            }
            if let Some(why) = self.blocked(record) {
                return wait(why);
            }
            return Decision {
                verdict: DriveVerdict::Released,
                action: DriveAction::Release,
                stamp_v2: false,
            };
        };
        let Some(assignment) = assigned else {
            return wait(WaitReason::DuplicateHolder(record.hash));
        };
        if matches!(change, Change::Leave | Change::Repack)
            && let Some(why) = self.blocked(record)
        {
            return wait(why);
        }
        Decision {
            verdict: DriveVerdict::Ours,
            action: match change {
                Change::Exact => DriveAction::Keep(assignment),
                Change::Gain => DriveAction::GainLedger(assignment),
                Change::Leave => DriveAction::LeaveSlot(assignment),
                Change::Repack => DriveAction::Reset {
                    assignment,
                    replaces: true,
                },
            },
            stamp_v2: self.in_sync
                && (change == Change::Repack
                    || !record.complete_v2
                    || record.trusted_height.is_none()),
        }
    }
}

/// Choose one holder per canonical assignment. Reserve even a waiting holder's
/// slot, then fill empty drives before released drives. Ties use config order.
/// Each assignment occurs once, sorted by placement priority. A missing drive
/// or one with no partition is represented by None.
pub fn decide<H: Copy, A: Copy>(
    drives: &[Option<Record<H>>],
    assignments: &[A],
    epoch: Epoch,
) -> (Vec<Decision<H, A>>, Vec<A>) {
    let mut holders = vec![None; assignments.len()];
    for (id, drive) in drives.iter().enumerate() {
        if let Some(record) = *drive
            && let Some((index, change)) = record.target
            && let Some(holder) = holders.get_mut(index)
        {
            let priority = epoch.priority(record, change);
            if holder.is_none_or(|(previous, _)| priority > previous) {
                *holder = Some((priority, id));
            }
        }
    }
    let mut decisions = Vec::with_capacity(drives.len());
    for (id, drive) in drives.iter().enumerate() {
        let decision = match *drive {
            None => Decision::idle(DriveVerdict::Empty),
            Some(record) => {
                let assigned = record.target.and_then(|(index, _)| {
                    let (_, holder) = holders.get(index).copied().flatten()?;
                    (holder == id).then(|| assignments[index])
                });
                epoch.classify(record, assigned)
            }
        };
        decisions.push(decision);
    }

    let mut queue = assignments
        .iter()
        .zip(&holders)
        .filter_map(|(&a, holder)| holder.is_none().then_some(a));
    for replaces in [false, true] {
        for d in &mut decisions {
            if matches!(
                (&d.verdict, replaces),
                (DriveVerdict::Empty, false) | (DriveVerdict::Released, true)
            ) && let Some(assignment) = queue.next()
            {
                d.action = DriveAction::Reset {
                    assignment,
                    replaces,
                };
                d.stamp_v2 = epoch.in_sync;
            }
        }
    }
    (decisions, queue.collect())
}
