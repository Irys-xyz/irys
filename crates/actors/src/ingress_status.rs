//! Read-only Submit-ledger ingress assessment for one data root.
//!
//! Expiry, signer dedup, and anchor filtering are the functions promotion uses.
//! This module applies them to the proofs
//! stored for one data root and names the miner each stored proof belongs to.

use crate::block_producer::ledger_expiry::resolve_promotion_heights_on_branch;
use crate::block_validation::submit_assignees_for_range;
use crate::ingress_proof_coverage::{IngressProofGroup, coverage_segments};
use crate::tx_selector::helpers::{
    PublishCoverageInput, build_publish_coverage_input, keep_first_per_address,
};
use eyre::eyre;
use irys_database::db::DatabaseProviderCacheExt as _;
use irys_database::tables::CompactCachedIngressProof;
use irys_database::{DatabaseProvider, ingress_proofs_by_tx};
use irys_domain::{BlockTreeReadGuard, EpochSnapshot};
use irys_types::{Config, DataTransactionHeader, H256, IrysAddress, UnixTimestamp};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};

/// Chain and epoch inputs for one assessment.
///
/// `parent_height` is the canonical block the next produced block would extend.
/// `requirement_timestamp` is the timestamp that block would carry. Hardfork
/// rules switch on that wall-clock timestamp.
pub struct IngressStatusQuery<'a> {
    pub parent_height: u64,
    pub requirement_timestamp: UnixTimestamp,
    pub block_tree: &'a BlockTreeReadGuard,
    pub db: &'a DatabaseProvider,
    pub config: &'a Config,
    pub epoch_snapshot: &'a EpochSnapshot,
}

/// Unpromoted proofs for one data root.
///
/// `signers` names every observed stored address, in first-seen cache order.
/// `required_assigned` is the largest per-slot assignee requirement when the
/// Submit placement is known. Before placement it is the configured requirement,
/// so assignee readiness remains unmet. Deficits are computed from `coverage`.
/// Readiness is the result of the producer's proof selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngressProofAssessment {
    pub required_total: u64,
    pub required_assigned: u64,
    pub coverage: Option<IngressCoverage>,
    pub signers: Vec<IngressProofSigner>,
    pub selector_ready: bool,
}

/// Per-chunk and per-slot coverage in this node's eligible proof cache.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IngressCoverage {
    pub lowest_chunk_coverage: u64,
    pub required: u64,
    pub assignees_required: u64,
    pub assigned_slots: Vec<AssignedSlotIngressProofs>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssignedSlotIngressProofs {
    pub slot_index: u64,
    pub chunk_start: u32,
    pub chunk_end: u32,
    pub assignees: Vec<IrysAddress>,
    pub proofs: Vec<IrysAddress>,
}

impl IngressProofAssessment {
    pub fn observed(&self) -> u64 {
        self.signers.len() as u64
    }

    pub fn assigned(&self) -> u64 {
        self.signers.iter().filter(|signer| signer.assigned).count() as u64
    }

    pub fn unassigned(&self) -> u64 {
        self.signers
            .iter()
            .filter(|signer| !signer.assigned)
            .count() as u64
    }

    pub fn eligible_assigned(&self) -> u64 {
        self.signers
            .iter()
            .filter(|signer| signer.assigned && signer.eligible)
            .count() as u64
    }

    pub fn eligible_unassigned(&self) -> u64 {
        self.signers
            .iter()
            .filter(|signer| !signer.assigned && signer.eligible)
            .count() as u64
    }

    pub fn eligible(&self) -> u64 {
        self.eligible_assigned() + self.eligible_unassigned()
    }

    pub fn remaining_total(&self) -> u64 {
        self.coverage
            .as_ref()
            .map(|coverage| {
                coverage
                    .required
                    .saturating_sub(coverage.lowest_chunk_coverage)
            })
            .unwrap_or(self.required_total)
    }

    pub fn remaining_assigned(&self) -> u64 {
        let Some(coverage) = self.coverage.as_ref() else {
            return self.required_assigned;
        };
        if coverage.assigned_slots.is_empty() {
            return self.required_assigned;
        }
        coverage
            .assigned_slots
            .iter()
            .map(|slot| {
                coverage
                    .assignees_required
                    .min(slot.assignees.len() as u64)
                    .saturating_sub(slot.proofs.len() as u64)
            })
            .max()
            .unwrap_or(0)
    }

    /// True when the producer's selector can build a valid proof set.
    pub fn proof_requirements_met(&self) -> bool {
        self.selector_ready
    }
}

/// One stored miner for the assessed data commitment.
///
/// `address` is the cache subkey promotion deduplicates on: the miner who owns
/// the proof, not a peer that only relayed it. Duplicate proofs from one
/// address are one row.
///
/// `eligible` means the proof currently qualifies toward promotion. `assigned`
/// is Submit-range assignment and includes proofs that are not eligible.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IngressProofSigner {
    pub address: IrysAddress,
    pub assigned: bool,
    pub eligible: bool,
}

/// Load the cache rows for the data commitment of `tx_header` and assess them.
///
/// A cache read error is returned. An empty walker is a confirmed empty set.
pub fn load_submit_ingress_assessment(
    tx_header: &DataTransactionHeader,
    query: &IngressStatusQuery<'_>,
) -> eyre::Result<IngressProofAssessment> {
    let stored = query
        .db
        .view_cache_eyre(|read_tx| ingress_proofs_by_tx(read_tx, tx_header.id))?;
    let proofs = stored.into_iter().map(|(_, proof)| proof).collect();
    assess_submit_ingress_proofs(tx_header, proofs, query)
}

/// Assess an already loaded proof set.
///
/// The caller supplies every cached proof for this data commitment. Signers are the
/// addresses stored with those proofs.
///
/// A corrupt canonical Submit range, or an anchor read that returns a database
/// error, is `Err`. A resolved empty range is a real answer: nobody is
/// assigned, and the assignee gate clamps to 0. The range is read even when
/// `stored_proofs` is empty.
///
/// A stored proof that fails transaction-bound prevalidation is not observed.
pub(crate) fn assess_submit_ingress_proofs(
    tx_header: &DataTransactionHeader,
    stored_proofs: Vec<CompactCachedIngressProof>,
    query: &IngressStatusQuery<'_>,
) -> eyre::Result<IngressProofAssessment> {
    let geometry = query.config.data_tree_geometry();
    let observed_proofs = stored_proofs.iter().filter(|cached| {
        cached.proof.chain_id == query.config.consensus.chain_id
            && cached
                .proof
                .pre_validate(tx_header, &geometry)
                .is_ok_and(|signer| signer == cached.address)
    });
    let (observed, _) = keep_first_per_address(
        observed_proofs.map(|proof| proof.address).collect(),
        |address| *address,
    );
    let block_range = crate::tx_inclusion::find_canonical_ledger_range(
        &tx_header.id,
        query.parent_height,
        query.config.consensus.block_migration_depth,
        query.config.consensus.chunk_size,
        query.block_tree,
        query.db,
    )
    .map_err(|e| eyre!("canonical submit range lookup failed: {e:#}"))?;
    let Some(input) = build_publish_coverage_input(
        tx_header,
        stored_proofs,
        block_range.as_ref().map(|range| *range.start()),
        query.parent_height + 1,
        query.requirement_timestamp,
        query.epoch_snapshot,
        query.block_tree,
        query.db,
        query.config,
    )?
    else {
        return Err(eyre!(
            "transaction cannot be represented by ingress coverage"
        ));
    };
    // A signer is assigned when it holds a Submit slot intersecting the tx's
    // canonical range, and the assignee gate clamps to the number of such miners.
    let assignees = block_range
        .as_ref()
        .map(|range| submit_assignees_for_range(range, query.epoch_snapshot))
        .unwrap_or_default();
    let candidate_assigned: HashMap<IrysAddress, bool> = input
        .candidates
        .iter()
        .map(|(_, address)| (*address, assignees.contains(address)))
        .collect();

    let signers = observed
        .into_iter()
        .map(|address| {
            // A stored proof that is not a candidate (expired or bad anchor)
            // has no recovered signer, so its stored address is checked directly.
            let (assigned, eligible) = match candidate_assigned.get(&address) {
                Some(&assigned) => (assigned, true),
                None => (assignees.contains(&address), false),
            };
            IngressProofSigner {
                address,
                assigned,
                eligible,
            }
        })
        .collect();

    let configured_assigned = u64::from(
        query
            .config
            .number_of_ingress_proofs_from_assignees_at(query.requirement_timestamp),
    );
    let required_total = input.coverage_tx.requirement.required_count as u64;
    let coverage = assess_coverage(tx_header, &input, query)?;
    let required_assigned = if block_range.is_some() {
        coverage.assignees_required
    } else {
        configured_assigned
    };
    let selector_ready = block_range.is_some() && input.select(&geometry).is_some();
    Ok(IngressProofAssessment {
        required_total,
        required_assigned,
        coverage: Some(coverage),
        signers,
        selector_ready,
    })
}

fn assess_coverage(
    tx_header: &DataTransactionHeader,
    input: &PublishCoverageInput,
    query: &IngressStatusQuery<'_>,
) -> eyre::Result<IngressCoverage> {
    eyre::ensure!(
        query.config.consensus.chunk_size > 0,
        "chunk size must be nonzero"
    );
    let chunk_count = u32::try_from(
        tx_header
            .data_size
            .div_ceil(query.config.consensus.chunk_size),
    )
    .map_err(|_| eyre!("transaction chunk count exceeds ingress proof range encoding"))?;
    let coverage_tx = &input.coverage_tx;
    let candidates = &input.candidates;
    let proofs = candidates
        .iter()
        .map(|(proof, _)| proof.clone())
        .collect::<Vec<_>>();
    let group = IngressProofGroup {
        tx_id: tx_header.id,
        tx_index: 0,
        data_root: tx_header.data_root,
        data_size: tx_header.data_size,
        proofs: proofs.as_slice().into(),
    };
    let lowest_chunk_coverage = coverage_segments(chunk_count, &group, &coverage_tx.slot_ranges)
        .into_iter()
        .map(|(chunk_start, chunk_end)| {
            candidates
                .iter()
                .filter_map(|(proof, signer)| {
                    (proof.chunk_start <= chunk_start && proof.chunk_end >= chunk_end)
                        .then_some(*signer)
                })
                .collect::<BTreeSet<_>>()
                .len()
        })
        .min()
        .unwrap_or(0);
    let assignees_required = coverage_tx
        .requirement
        .required_assignee_counts
        .iter()
        .copied()
        .max()
        .unwrap_or(0);
    let assigned_slots = coverage_tx
        .slot_ranges
        .iter()
        .zip(&coverage_tx.slot_assignees)
        .map(|(range, assignees)| {
            let proofs = candidates
                .iter()
                .filter_map(|(proof, signer)| {
                    (assignees.contains(signer)
                        && proof.chunk_start <= range.chunk_start
                        && proof.chunk_end >= range.chunk_end)
                        .then_some(*signer)
                })
                .collect::<BTreeSet<_>>();
            AssignedSlotIngressProofs {
                slot_index: range.slot_index,
                chunk_start: range.chunk_start,
                chunk_end: range.chunk_end,
                assignees: assignees.iter().copied().collect(),
                proofs: proofs.into_iter().collect(),
            }
        })
        .collect();

    Ok(IngressCoverage {
        lowest_chunk_coverage: lowest_chunk_coverage as u64,
        required: coverage_tx.requirement.required_count as u64,
        assignees_required: assignees_required as u64,
        assigned_slots,
    })
}

/// Height of the Publish block that promoted `tx_id` on the canonical branch
/// ending at `tip_hash`, or `None`.
///
/// Same branch-correct check the selector uses to skip an already promoted
/// candidate. The mempool and metadata `promoted_height` hint is branch-variant
/// and is not consulted. The walk starts at the tip, so a promotion that has
/// not migrated is visible.
pub fn canonical_promotion_height(
    tx_id: H256,
    tip_hash: H256,
    tip_height: u64,
    config: &Config,
    block_tree: &BlockTreeReadGuard,
    db: &DatabaseProvider,
) -> eyre::Result<Option<u64>> {
    Ok(resolve_promotion_heights_on_branch(
        &[tx_id],
        tip_hash,
        tip_height + 1,
        config,
        block_tree,
        db,
    )?
    .remove(&tx_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block_tree_service::test_utils::build_genesis_tree_with_n_blocks;
    use irys_database::db::IrysDatabaseExt as _;
    use irys_database::tables::{IngressProofs, IrysBlockHeaders, MigratedBlockHashes};
    use irys_database::{
        DatabaseProvider, DatabaseProviderTestExt as _, insert_tx_header,
        set_data_tx_included_height,
    };
    use irys_domain::{EpochSnapshot, StakeEntry};
    use irys_testing_utils::IrysBlockHeaderTestExt as _;
    use irys_testing_utils::tempfile::TempDir;
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::ingress::{
        CachedIngressProof, generate_ingress_proof, generate_ingress_proof_from_root,
    };
    use irys_types::irys::IrysSigner;
    use irys_types::partition::PartitionAssignment;
    use irys_types::{
        CommitmentStatus, Config, ConsensusConfig, DataLedger, DataRoot, DataTransactionHeader,
        DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata, DataTransactionMetadata,
        H256, H256List, IrysBlockHeader, NodeConfig, U256,
    };
    use reth_db::transaction::DbTxMut as _;

    const TS: u64 = 1_700_000_000;

    struct Harness {
        _tmp: TempDir,
        db: DatabaseProvider,
        config: Config,
        block_tree: BlockTreeReadGuard,
        epoch: EpochSnapshot,
        parent_height: u64,
    }

    impl Harness {
        fn testing() -> eyre::Result<Self> {
            Self::open(Config::new_with_random_peer_id(NodeConfig::testing()), 0, 5)
        }

        fn open(config: Config, tree_tip: u64, parent_height: u64) -> eyre::Result<Self> {
            assert_eq!(
                config.consensus.num_chunks_in_partition, 10,
                "slot fixtures assume the testing partition size"
            );
            let tmp = TempDirBuilder::new().prefix("ingress-status-").build();
            let db = DatabaseProvider::for_testing(tmp.path(), &tmp.path().join("cache"))?;
            let (block_tree, _) = build_genesis_tree_with_n_blocks(tree_tip);
            // The builder marks genesis as the tip. Expiry reads that tip, so a
            // tall fixture has to move the tip or every anchor looks current.
            if tree_tip > 0 {
                let tip_hash = {
                    let tree = block_tree.read();
                    tree.get_hashes_for_height(tree_tip)
                        .and_then(|hashes| hashes.iter().copied().next())
                        .ok_or_else(|| eyre!("block tree is missing height {tree_tip}"))?
                };
                block_tree
                    .write()
                    .mark_tip(&tip_hash)
                    .map_err(|e| eyre!("mark canonical tip: {e:#}"))?;
            }
            Ok(Self {
                _tmp: tmp,
                db,
                config,
                block_tree,
                epoch: EpochSnapshot::default(),
                parent_height,
            })
        }

        fn anchor_at(&self, height: u64) -> H256 {
            // The canonical window is only `block_tree_depth` blocks. Height
            // index still holds every block the fixture inserted.
            let tree = self.block_tree.read();
            let hashes = tree
                .get_hashes_for_height(height)
                .unwrap_or_else(|| panic!("block tree has no block at height {height}"));
            let hash = hashes
                .iter()
                .copied()
                .next()
                .unwrap_or_else(|| panic!("height {height} has no block hash"));
            assert_eq!(hashes.len(), 1, "fixture has one block per height");
            hash
        }

        fn signer(&self) -> IrysSigner {
            IrysSigner::random_signer(&self.config.consensus)
        }

        fn stake(&mut self, address: IrysAddress) {
            self.epoch.commitment_state.stake_commitments.insert(
                address,
                StakeEntry {
                    id: H256::random(),
                    commitment_status: CommitmentStatus::Active,
                    signer: address,
                    amount: U256::from(1),
                    reward_address: address,
                },
            );
        }

        fn assign_slot(&mut self, address: IrysAddress, slot: usize) {
            let assignment = PartitionAssignment {
                partition_hash: H256::random(),
                miner_address: address,
                ledger_id: Some(u32::from(DataLedger::Submit)),
                slot_index: Some(slot),
                packing: irys_types::partition_packing::PartitionPacking::legacy(
                    &self.config.consensus,
                ),
            };
            self.epoch
                .partition_assignments
                .data_partitions
                .insert(assignment.partition_hash, assignment);
        }

        fn proof(
            &self,
            signer: &IrysSigner,
            data_root: H256,
            anchor: H256,
            marker: u8,
        ) -> eyre::Result<CompactCachedIngressProof> {
            let chunk = [marker; 32];
            let proof = generate_ingress_proof(
                signer,
                data_root,
                DataRoot(data_root),
                32,
                0,
                1,
                std::iter::once(Ok(chunk.as_slice())),
                self.config.consensus.chain_id,
                anchor,
            )?;
            Ok(CompactCachedIngressProof(CachedIngressProof {
                address: signer.address(),
                proof,
            }))
        }

        fn proof_for_range(
            &self,
            signer: &IrysSigner,
            data_root: H256,
            data_size: u64,
            chunk_start: u32,
            chunk_end: u32,
            anchor: H256,
            marker: u8,
        ) -> eyre::Result<CompactCachedIngressProof> {
            let proof = generate_ingress_proof_from_root(
                signer,
                data_root,
                DataRoot(data_root),
                data_size,
                chunk_start,
                chunk_end,
                irys_types::IngressRoot(H256::repeat_byte(marker)),
                self.config.consensus.chain_id,
                anchor,
            )?;
            Ok(CompactCachedIngressProof(CachedIngressProof {
                address: signer.address(),
                proof,
            }))
        }

        fn query(&self, secs: u64) -> IngressStatusQuery<'_> {
            IngressStatusQuery {
                parent_height: self.parent_height,
                requirement_timestamp: UnixTimestamp::from_secs(secs),
                block_tree: &self.block_tree,
                db: &self.db,
                config: &self.config,
                epoch_snapshot: &self.epoch,
            }
        }

        fn assess(
            &self,
            header: &DataTransactionHeader,
            proofs: &[CompactCachedIngressProof],
            secs: u64,
        ) -> eyre::Result<IngressProofAssessment> {
            assess_submit_ingress_proofs(header, proofs.to_vec(), &self.query(secs))
        }
    }

    fn config_with(total: u8, assigned: u8) -> Config {
        let node = NodeConfig::testing().with_consensus(|consensus| {
            consensus.hardforks.frontier.number_of_ingress_proofs_total = total;
            consensus
                .hardforks
                .frontier
                .number_of_ingress_proofs_from_assignees = assigned;
        });
        Config::new_with_random_peer_id(node)
    }

    fn data_header(data_root: H256) -> DataTransactionHeader {
        data_header_with_size(data_root, 32)
    }

    fn data_header_with_size(data_root: H256, data_size: u64) -> DataTransactionHeader {
        DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: data_root,
                data_root: DataRoot(data_root),
                data_size,
                ledger_id: u32::from(DataLedger::Submit),
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        })
    }

    fn write_submit_range(
        db: &DatabaseProvider,
        header: &DataTransactionHeader,
        prev_total: u64,
        total: u64,
    ) -> eyre::Result<IrysBlockHeader> {
        let mut h0 = IrysBlockHeader::new_mock_header();
        h0.height = 0;
        h0.previous_block_hash = H256::zero();
        h0.cumulative_diff = U256::from(0);
        h0.data_ledgers[DataLedger::Submit as usize].total_chunks = prev_total;
        h0.data_ledgers[DataLedger::Submit as usize].tx_ids = H256List(vec![]);
        h0.test_sign();

        let mut h1 = IrysBlockHeader::new_mock_header();
        h1.height = 1;
        h1.previous_block_hash = h0.block_hash;
        h1.cumulative_diff = U256::from(1);
        h1.data_ledgers[DataLedger::Submit as usize].total_chunks = total;
        h1.data_ledgers[DataLedger::Submit as usize].tx_ids = H256List(vec![header.id]);
        h1.test_sign();

        let h0_hash = h0.block_hash;
        let h1_hash = h1.block_hash;
        let stored = h1.clone();
        db.update_eyre(|tx| {
            tx.put::<IrysBlockHeaders>(
                h0_hash,
                irys_database::tables::CompactIrysBlockHeader::for_key(h0, h0_hash)?,
            )?;
            tx.put::<IrysBlockHeaders>(
                h1_hash,
                irys_database::tables::CompactIrysBlockHeader::for_key(h1, h1_hash)?,
            )?;
            tx.put::<MigratedBlockHashes>(0, h0_hash)?;
            tx.put::<MigratedBlockHashes>(1, h1_hash)?;
            insert_tx_header(tx, header)?;
            set_data_tx_included_height(tx, &header.id, 1)?;
            Ok(())
        })?;
        Ok(stored)
    }

    fn persist_tree_block_as_canonical(harness: &Harness, height: u64) -> eyre::Result<()> {
        let header = {
            let hash = harness.anchor_at(height);
            harness
                .block_tree
                .read()
                .get_block(&hash)
                .cloned()
                .ok_or_else(|| eyre!("block tree is missing the header at height {height}"))?
        };
        let hash = header.block_hash;
        let stored_height = header.height;
        harness.db.update_eyre(|tx| {
            tx.put::<IrysBlockHeaders>(
                hash,
                irys_database::tables::CompactIrysBlockHeader::for_key(header, hash)?,
            )?;
            tx.put::<MigratedBlockHashes>(stored_height, hash)?;
            Ok(())
        })?;
        Ok(())
    }

    fn signer_row(got: &IngressProofAssessment, address: IrysAddress) -> &IngressProofSigner {
        got.signers
            .iter()
            .find(|signer| signer.address == address)
            .unwrap_or_else(|| panic!("missing signer {address}"))
    }

    fn clear_submit_membership(db: &DatabaseProvider, block: &IrysBlockHeader) -> eyre::Result<()> {
        let mut rewritten = block.clone();
        // Same block hash, so the migrated-hash row still points here. Empty
        // Submit membership is the canonical "this tx is not in the block" answer.
        rewritten.data_ledgers[DataLedger::Submit as usize].tx_ids = H256List(vec![]);
        let hash = rewritten.block_hash;
        db.update_eyre(|tx| {
            tx.put::<IrysBlockHeaders>(
                hash,
                irys_database::tables::CompactIrysBlockHeader::for_key(rewritten, hash)?,
            )?;
            Ok(())
        })?;
        Ok(())
    }

    fn assert_readiness_matches_selector(
        harness: &Harness,
        header: &DataTransactionHeader,
        proofs: &[CompactCachedIngressProof],
        expected: bool,
    ) -> eyre::Result<()> {
        let query = harness.query(TS);
        let block_range = crate::tx_inclusion::find_canonical_ledger_range(
            &header.id,
            query.parent_height,
            query.config.consensus.block_migration_depth,
            query.config.consensus.chunk_size,
            query.block_tree,
            query.db,
        )?;
        let input = build_publish_coverage_input(
            header,
            proofs.to_vec(),
            block_range.as_ref().map(|range| *range.start()),
            query.parent_height + 1,
            query.requirement_timestamp,
            query.epoch_snapshot,
            query.block_tree,
            query.db,
            query.config,
        )?
        .expect("valid coverage geometry");
        let selected =
            block_range.is_some() && input.select(&query.config.data_tree_geometry()).is_some();
        let assessment = harness.assess(header, proofs, TS)?;
        assert_eq!(assessment.proof_requirements_met(), selected);
        assert_eq!(selected, expected);
        Ok(())
    }

    #[test]
    fn ingress_status_zero_proofs_is_confirmed_empty() -> eyre::Result<()> {
        let harness = Harness::testing()?;
        let header = data_header(H256::random());

        let empty = harness.assess(&header, &[], TS)?;
        assert_eq!(empty.observed(), 0);
        assert_eq!(empty.assigned(), 0);
        assert_eq!(empty.unassigned(), 0);
        assert_eq!(empty.eligible(), 0);
        assert_eq!(empty.required_total, 1);
        assert_eq!(empty.required_assigned, 0);
        assert_eq!(empty.remaining_total(), 1);
        assert_eq!(empty.remaining_assigned(), 0);
        assert!(empty.signers.is_empty());
        let coverage = empty.coverage.as_ref().expect("coverage assessment");
        assert_eq!(coverage.lowest_chunk_coverage, 0);
        assert!(coverage.assigned_slots.is_empty());
        assert!(!empty.proof_requirements_met());

        write_submit_range(&harness.db, &header, 10, 25)?;
        let still_empty = harness.assess(&header, &[], TS)?;
        assert_eq!(still_empty.observed(), empty.observed());
        assert_eq!(still_empty.required_total, empty.required_total);
        assert_eq!(still_empty.required_assigned, empty.required_assigned);
        let coverage = still_empty.coverage.expect("coverage assessment");
        assert_eq!(coverage.lowest_chunk_coverage, 0);
        assert_eq!(coverage.required, 1);
        Ok(())
    }

    /// The total requirement is clamped to the active stakes: with 2 stakes and
    /// a configured total of 6, two eligible proofs meet it.
    #[test]
    fn ingress_status_total_clamped_to_active_stakes() -> eyre::Result<()> {
        let node = NodeConfig::testing().with_consensus(|consensus| {
            consensus.hardforks.frontier.number_of_ingress_proofs_total = 6;
        });
        let mut harness = Harness::open(Config::new_with_random_peer_id(node), 0, 5)?;
        let data_root = H256::random();
        let header = data_header(data_root);
        write_submit_range(&harness.db, &header, 10, 25)?;
        let anchor = harness.anchor_at(0);
        let mut proofs = Vec::new();
        for marker in 1_u8..=2 {
            let signer = harness.signer();
            harness.stake(signer.address());
            proofs.push(harness.proof(&signer, data_root, anchor, marker)?);
        }

        let got = harness.assess(&header, &proofs, TS)?;
        assert_eq!(got.required_total, 2, "6 clamps to the 2 active stakes");
        assert_eq!(got.eligible(), 2);
        assert!(got.proof_requirements_met());
        Ok(())
    }

    #[test]
    fn ingress_status_partial_eligible_proofs() -> eyre::Result<()> {
        let mut harness = Harness::open(config_with(6, 2), 0, 5)?;
        let data_root = H256::random();
        let header = data_header(data_root);
        write_submit_range(&harness.db, &header, 10, 25)?;
        let anchor = harness.anchor_at(0);

        let mut proofs = Vec::new();
        let mut assigned_addresses = Vec::new();
        for (marker, stake_signer) in [(1_u8, true), (2, false)] {
            let signer = harness.signer();
            if stake_signer {
                harness.stake(signer.address());
            }
            harness.assign_slot(signer.address(), 1);
            assigned_addresses.push(signer.address());
            proofs.push(harness.proof(&signer, data_root, anchor, marker)?);
        }
        let mut unassigned_staked = Vec::new();
        for marker in 3_u8..=4 {
            let signer = harness.signer();
            harness.stake(signer.address());
            unassigned_staked.push(signer.address());
            proofs.push(harness.proof(&signer, data_root, anchor, marker)?);
        }
        let unstaked = harness.signer();
        proofs.push(harness.proof(&unstaked, data_root, anchor, 5)?);
        // Three stakes that sign nothing keep the total at 6.
        for _ in 0..3 {
            harness.stake(IrysAddress::random());
        }

        let got = harness.assess(&header, &proofs, TS)?;
        assert_eq!(got.observed(), 5);
        assert_eq!(
            got.assigned(),
            2,
            "assigned and unassigned partition observed"
        );
        assert_eq!(got.unassigned(), 3);
        assert_eq!(got.eligible(), 3);
        assert_eq!(
            got.eligible_assigned(),
            1,
            "assigned proofs also require stake"
        );
        assert_eq!(
            got.eligible_unassigned(),
            2,
            "unstaked unassigned proof does not"
        );
        assert_eq!(got.required_total, 6);
        assert_eq!(got.required_assigned, 2);
        assert_eq!(
            got.remaining_total(),
            3,
            "the unstaked assigned signer does not provide chunk coverage"
        );
        assert_eq!(got.remaining_assigned(), 1);
        assert!(!got.proof_requirements_met());
        assert_eq!(
            got.signers
                .iter()
                .map(|signer| signer.address)
                .collect::<Vec<_>>(),
            {
                let mut addresses = assigned_addresses.clone();
                addresses.extend(unassigned_staked.iter().copied());
                addresses.push(unstaked.address());
                addresses
            },
            "miners follow first-seen cache order"
        );
        let active_assignee = signer_row(&got, assigned_addresses[0]);
        assert!(active_assignee.assigned && active_assignee.eligible);
        let inactive_assignee = signer_row(&got, assigned_addresses[1]);
        assert!(inactive_assignee.assigned && !inactive_assignee.eligible);
        for address in &unassigned_staked {
            let signer = signer_row(&got, *address);
            assert!(!signer.assigned && signer.eligible);
        }
        let inactive = signer_row(&got, unstaked.address());
        assert!(!inactive.assigned && !inactive.eligible);
        let active = got
            .signers
            .iter()
            .filter(|signer| signer.eligible)
            .map(|signer| signer.address)
            .collect::<Vec<_>>();
        assert_eq!(active.len(), 3, "the three active proofs name their miners");
        assert_eq!(got.eligible(), active.len() as u64);
        Ok(())
    }

    #[test]
    fn ingress_status_sufficient_eligible_proofs() -> eyre::Result<()> {
        let mut harness = Harness::testing()?;
        let data_root = H256::random();
        let header = data_header(data_root);
        write_submit_range(&harness.db, &header, 0, 1)?;
        let anchor = harness.anchor_at(0);
        let signer = harness.signer();
        harness.stake(signer.address());
        let proof = harness.proof(&signer, data_root, anchor, 1)?;

        let exact = harness.assess(&header, std::slice::from_ref(&proof), TS)?;
        assert_eq!(exact.eligible(), 1);
        assert_eq!(exact.eligible_unassigned(), 1);
        assert_eq!(exact.remaining_total(), 0);
        assert_eq!(exact.remaining_assigned(), 0);
        assert!(exact.proof_requirements_met());

        let extra_signer = harness.signer();
        harness.stake(extra_signer.address());
        let extra = harness.proof(&extra_signer, data_root, anchor, 2)?;
        let surplus = harness.assess(&header, &[proof, extra], TS)?;
        assert_eq!(surplus.eligible(), 2);
        assert_eq!(
            surplus.remaining_total(),
            0,
            "the deficit saturates at zero"
        );
        assert!(surplus.proof_requirements_met());
        Ok(())
    }

    #[test]
    fn ingress_status_readiness_matches_producer_selector() -> eyre::Result<()> {
        let mut enough = Harness::testing()?;
        let root = H256::random();
        let header = data_header_with_size(root, enough.config.consensus.chunk_size);
        write_submit_range(&enough.db, &header, 0, 1)?;
        let signer = enough.signer();
        enough.stake(signer.address());
        let proofs = vec![enough.proof_for_range(
            &signer,
            root,
            header.data_size,
            0,
            1,
            enough.anchor_at(0),
            1,
        )?];
        assert_readiness_matches_selector(&enough, &header, &proofs, true)?;

        let mut per_tx_cap = Harness::testing()?;
        let root = H256::random();
        let data_size = 81 * per_tx_cap.config.consensus.chunk_size;
        let header = data_header_with_size(root, data_size);
        write_submit_range(&per_tx_cap.db, &header, 0, 81)?;
        let mut proofs = Vec::new();
        for chunk in 0_u32..81 {
            let signer = per_tx_cap.signer();
            per_tx_cap.stake(signer.address());
            proofs.push(per_tx_cap.proof_for_range(
                &signer,
                root,
                data_size,
                chunk,
                chunk + 1,
                per_tx_cap.anchor_at(0),
                chunk as u8,
            )?);
        }
        assert_readiness_matches_selector(&per_tx_cap, &header, &proofs, false)?;

        let mut per_signer_cap = Harness::testing()?;
        let root = H256::random();
        let data_size = 9 * per_signer_cap.config.consensus.chunk_size;
        let header = data_header_with_size(root, data_size);
        write_submit_range(&per_signer_cap.db, &header, 0, 9)?;
        let signer = per_signer_cap.signer();
        per_signer_cap.stake(signer.address());
        let proofs = (0_u32..9)
            .map(|chunk| {
                per_signer_cap.proof_for_range(
                    &signer,
                    root,
                    data_size,
                    chunk,
                    chunk + 1,
                    per_signer_cap.anchor_at(0),
                    chunk as u8,
                )
            })
            .collect::<eyre::Result<Vec<_>>>()?;
        assert_readiness_matches_selector(&per_signer_cap, &header, &proofs, false)?;

        let mut unstaked_assignee = Harness::open(config_with(1, 1), 0, 5)?;
        let root = H256::random();
        let header = data_header_with_size(root, unstaked_assignee.config.consensus.chunk_size);
        write_submit_range(&unstaked_assignee.db, &header, 0, 1)?;
        let signer = unstaked_assignee.signer();
        unstaked_assignee.assign_slot(signer.address(), 0);
        let proofs = vec![unstaked_assignee.proof_for_range(
            &signer,
            root,
            header.data_size,
            0,
            1,
            unstaked_assignee.anchor_at(0),
            1,
        )?];
        assert_readiness_matches_selector(&unstaked_assignee, &header, &proofs, false)?;

        let mut missing_slot = Harness::open(config_with(1, 1), 0, 5)?;
        let root = H256::random();
        let data_size = 12 * missing_slot.config.consensus.chunk_size;
        let header = data_header_with_size(root, data_size);
        write_submit_range(&missing_slot.db, &header, 0, 12)?;
        let first = missing_slot.signer();
        missing_slot.stake(first.address());
        missing_slot.assign_slot(first.address(), 0);
        let second = missing_slot.signer();
        missing_slot.stake(second.address());
        missing_slot.assign_slot(second.address(), 1);
        let proofs = vec![missing_slot.proof_for_range(
            &first,
            root,
            data_size,
            0,
            12,
            missing_slot.anchor_at(0),
            1,
        )?];
        assert_readiness_matches_selector(&missing_slot, &header, &proofs, false)?;
        Ok(())
    }

    #[test]
    fn ingress_status_duplicate_signers_count_once() -> eyre::Result<()> {
        let mut harness = Harness::testing()?;
        let data_root = H256::random();
        let header = data_header(data_root);
        let anchor = harness.anchor_at(0);
        let signer = harness.signer();
        harness.stake(signer.address());
        let first = harness.proof(&signer, data_root, anchor, 1)?;
        let second = harness.proof(&signer, data_root, anchor, 2)?;
        let geometry = harness.config.data_tree_geometry();
        let first_id = first.proof.id(&geometry);

        let (kept, dropped) = crate::tx_selector::helpers::dedup_ingress_proofs_by_signer(vec![
            first.0.clone(),
            second.0.clone(),
        ]);
        assert_eq!(dropped, 1);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].proof.id(&geometry), first_id);

        let got = harness.assess(&header, &[first, second], TS)?;
        assert_eq!(got.observed(), 1);
        assert_eq!(got.eligible(), 1);
        assert_eq!(
            got.signers,
            vec![IngressProofSigner {
                address: signer.address(),
                assigned: false,
                eligible: true,
            }]
        );
        Ok(())
    }

    #[test]
    fn ingress_status_later_valid_proof_replaces_an_expired_duplicate() -> eyre::Result<()> {
        let mut harness = Harness::testing()?;
        let data_root = H256::random();
        let header = data_header(data_root);
        let signer = harness.signer();
        harness.stake(signer.address());
        let expired = harness.proof(&signer, data_root, H256::random(), 1)?;
        let valid = harness.proof(&signer, data_root, harness.anchor_at(0), 2)?;

        let got = harness.assess(&header, &[expired, valid], TS)?;
        assert_eq!(got.observed(), 1);
        assert_eq!(got.eligible(), 1, "expiry runs before signer dedup");
        Ok(())
    }

    #[test]
    fn ingress_status_filters_anchors_before_signer_dedup() -> eyre::Result<()> {
        let mut harness = Harness::open(config_with(1, 0), 201, 201)?;
        let data_root = H256::random();
        let data_size = 2 * harness.config.consensus.chunk_size;
        let header = data_header_with_size(data_root, data_size);
        let signer = harness.signer();
        harness.stake(signer.address());
        // Height 1 is inside the expiry window (min 1) and outside the inclusion
        // window (min 2) at tip 201. The canonical window does not reach height 1,
        // so persist that header or inclusion treats the anchor as unknown.
        persist_tree_block_as_canonical(&harness, 1)?;
        let too_old_for_inclusion = harness.proof_for_range(
            &signer,
            data_root,
            data_size,
            0,
            1,
            harness.anchor_at(1),
            1,
        )?;
        let valid = harness.proof_for_range(
            &signer,
            data_root,
            data_size,
            1,
            2,
            harness.anchor_at(201),
            2,
        )?;

        let got = harness.assess(&header, &[too_old_for_inclusion, valid], TS)?;
        assert_eq!(got.observed(), 1);
        assert_eq!(got.eligible(), 1);
        assert_eq!(got.unassigned(), 1);
        Ok(())
    }

    #[test]
    fn ingress_status_foreign_chain_proof_is_not_observed() -> eyre::Result<()> {
        let mut harness = Harness::testing()?;
        let data_root = H256::random();
        let header = data_header(data_root);
        let signer = harness.signer();
        harness.stake(signer.address());
        let mut proof = harness.proof(&signer, data_root, harness.anchor_at(0), 1)?;
        proof.0.proof.chain_id += 1;

        let got = harness.assess(&header, &[proof], TS)?;
        assert_eq!(got.observed(), 0);
        assert_eq!(got.eligible(), 0);
        Ok(())
    }

    #[test]
    fn ingress_status_unknown_anchor_is_observed_not_eligible() -> eyre::Result<()> {
        let mut harness = Harness::testing()?;
        let data_root = H256::random();
        let header = data_header(data_root);
        let signer = harness.signer();
        harness.stake(signer.address());
        let proof = harness.proof(&signer, data_root, H256::random(), 1)?;

        let got = harness.assess(&header, &[proof], TS)?;
        assert_eq!(got.observed(), 1);
        assert_eq!(got.eligible(), 0);
        assert_eq!(got.unassigned(), 1);
        assert_eq!(got.assigned(), 0);
        Ok(())
    }

    #[test]
    fn ingress_status_expired_assigned_signer_still_owes_the_assignee_proof() -> eyre::Result<()> {
        let mut harness = Harness::open(config_with(1, 2), 201, 201)?;
        let data_root = H256::random();
        let header = data_header(data_root);
        write_submit_range(&harness.db, &header, 10, 25)?;
        let signer = harness.signer();
        harness.stake(signer.address());
        harness.assign_slot(signer.address(), 1);
        // Genesis height is below the expiry minimum once the tip is 201.
        let expired = harness.proof(&signer, data_root, harness.anchor_at(0), 1)?;

        let got = harness.assess(&header, &[expired], TS)?;
        assert_eq!(got.observed(), 1);
        assert_eq!(
            got.assigned(),
            1,
            "the stored address still partitions observed"
        );
        assert_eq!(got.eligible(), 0);
        assert_eq!(got.eligible_assigned(), 0);
        assert_eq!(
            got.required_assigned, 1,
            "one miner holds the intersecting slot, so 2 clamps to 1 with or without a candidate"
        );
        assert_eq!(got.remaining_assigned(), 1);
        assert!(!got.proof_requirements_met());
        Ok(())
    }

    #[test]
    fn ingress_status_assigned_deficit_with_enough_total_proofs() -> eyre::Result<()> {
        let mut harness = Harness::open(config_with(6, 2), 0, 5)?;
        let data_root = H256::random();
        let header = data_header(data_root);
        write_submit_range(&harness.db, &header, 10, 25)?;
        let anchor = harness.anchor_at(0);

        let assigned_signer = harness.signer();
        harness.stake(assigned_signer.address());
        harness.assign_slot(assigned_signer.address(), 1);
        let other_miner = harness.signer();
        harness.assign_slot(other_miner.address(), 1);
        let mut proofs = vec![harness.proof(&assigned_signer, data_root, anchor, 1)?];
        for marker in 2_u8..=6 {
            let signer = harness.signer();
            harness.stake(signer.address());
            proofs.push(harness.proof(&signer, data_root, anchor, marker)?);
        }

        let got = harness.assess(&header, &proofs, TS)?;
        assert_eq!(got.observed(), 6);
        assert_eq!(got.eligible(), 6);
        assert_eq!(got.eligible_assigned(), 1);
        assert_eq!(got.eligible_unassigned(), 5);
        assert_eq!(got.required_total, 6);
        assert_eq!(
            got.required_assigned, 2,
            "two slot miners, so the gate is not clamped"
        );
        assert_eq!(got.remaining_total(), 0);
        assert_eq!(got.remaining_assigned(), 1);
        assert!(!got.proof_requirements_met());
        Ok(())
    }

    #[test]
    fn ingress_status_multi_slot_assignment_and_clamp() -> eyre::Result<()> {
        let mut harness = Harness::open(config_with(2, 2), 0, 5)?;
        let data_root = H256::random();
        let header = data_header(data_root);
        // [5, 24] intersects slots 0, 1, and 2 when a partition is 10 chunks.
        write_submit_range(&harness.db, &header, 5, 25)?;
        let anchor = harness.anchor_at(0);

        let low = harness.signer();
        harness.stake(low.address());
        harness.assign_slot(low.address(), 0);
        let high = harness.signer();
        harness.stake(high.address());
        harness.assign_slot(high.address(), 2);
        for _ in 0..2 {
            let extra = harness.signer();
            harness.assign_slot(extra.address(), 2);
        }
        let low_proof = harness.proof(&low, data_root, anchor, 1)?;
        let high_proof = harness.proof(&high, data_root, anchor, 2)?;

        let low_then_high =
            harness.assess(&header, &[low_proof.clone(), high_proof.clone()], TS)?;
        assert_eq!(
            low_then_high.assigned(),
            2,
            "both slots intersect the submit range"
        );
        assert_eq!(low_then_high.eligible_assigned(), 2);
        assert_eq!(
            low_then_high.required_assigned, 1,
            "the tx touches one slot with one assignee"
        );

        // The gate is a property of the range and the epoch, not of proof order.
        // `signers` keeps first-seen order, so compare the order-free fields.
        let high_then_low = harness.assess(&header, &[high_proof, low_proof], TS)?;
        assert_eq!(high_then_low.assigned(), 2);
        assert_eq!(high_then_low.eligible_assigned(), 2);
        assert_eq!(
            high_then_low.required_assigned, low_then_high.required_assigned,
            "proof order must not change the assignee gate"
        );
        Ok(())
    }

    #[test]
    fn ingress_status_no_canonical_range_keeps_assignee_readiness_unmet() -> eyre::Result<()> {
        let mut harness = Harness::open(config_with(1, 2), 0, 5)?;
        let data_root = H256::random();
        let header = data_header(data_root);
        let signer = harness.signer();
        harness.stake(signer.address());
        let proof = harness.proof(&signer, data_root, harness.anchor_at(0), 1)?;

        let got = harness.assess(&header, &[proof], TS)?;
        assert_eq!(got.assigned(), 0);
        assert_eq!(got.unassigned(), 1);
        assert_eq!(got.eligible_unassigned(), 1);
        assert_eq!(got.required_assigned, 2);
        assert_eq!(got.remaining_assigned(), 2);
        assert!(got.coverage.as_ref().unwrap().assigned_slots.is_empty());
        assert!(!got.proof_requirements_met());
        Ok(())
    }

    #[test]
    fn ingress_status_reorg_drops_assignment() -> eyre::Result<()> {
        let mut harness = Harness::open(config_with(1, 2), 0, 5)?;
        let data_root = H256::random();
        let header = data_header(data_root);
        let inclusion = write_submit_range(&harness.db, &header, 10, 25)?;
        let signer = harness.signer();
        harness.stake(signer.address());
        harness.assign_slot(signer.address(), 1);
        let proof = harness.proof(&signer, data_root, harness.anchor_at(0), 1)?;

        let assigned = harness.assess(&header, std::slice::from_ref(&proof), TS)?;
        assert_eq!(assigned.assigned(), 1);
        assert_eq!(assigned.eligible_assigned(), 1);
        assert_eq!(assigned.required_assigned, 1);

        clear_submit_membership(&harness.db, &inclusion)?;
        let unassigned = harness.assess(&header, &[proof], TS)?;
        assert_eq!(unassigned.assigned(), 0);
        assert_eq!(unassigned.unassigned(), 1);
        assert_eq!(unassigned.eligible_unassigned(), 1);
        assert_eq!(unassigned.required_assigned, 2);
        assert!(
            unassigned
                .coverage
                .as_ref()
                .unwrap()
                .assigned_slots
                .is_empty()
        );
        assert!(!unassigned.proof_requirements_met());
        Ok(())
    }

    #[test]
    fn ingress_status_corrupt_submit_range_is_an_error() -> eyre::Result<()> {
        let harness = Harness::testing()?;
        let data_root = H256::random();
        let header = data_header(data_root);
        write_submit_range(&harness.db, &header, 10, 5)?;

        let empty = harness.assess(&header, &[], TS);
        let empty_err = empty.expect_err("corrupt metadata is not a zero count");
        assert!(
            empty_err.to_string().contains("total_chunks"),
            "unexpected error: {empty_err:#}"
        );

        let signer = IrysSigner::random_signer(&ConsensusConfig::testing());
        let proof = harness.proof(&signer, data_root, harness.anchor_at(0), 1)?;
        let with_proof = harness.assess(&header, &[proof], TS);
        let with_proof_err = with_proof.expect_err("a stored proof does not hide corruption");
        assert!(with_proof_err.to_string().contains("total_chunks"));
        Ok(())
    }

    #[test]
    fn status_reports_lowest_chunk_coverage() -> eyre::Result<()> {
        let mut harness = Harness::open(config_with(2, 0), 0, 5)?;
        let data_root = H256::random();
        let data_size = 10 * harness.config.consensus.chunk_size;
        let header = data_header_with_size(data_root, data_size);
        write_submit_range(&harness.db, &header, 0, 10)?;
        let anchor = harness.anchor_at(0);

        let whole_range_signer = harness.signer();
        harness.stake(whole_range_signer.address());
        let partial_range_signer = harness.signer();
        harness.stake(partial_range_signer.address());
        let proofs = vec![
            harness.proof_for_range(&whole_range_signer, data_root, data_size, 0, 10, anchor, 1)?,
            harness.proof_for_range(
                &partial_range_signer,
                data_root,
                data_size,
                0,
                7,
                anchor,
                2,
            )?,
        ];

        let assessment = harness.assess(&header, &proofs, TS)?;
        let coverage = assessment.coverage.as_ref().expect("coverage assessment");
        assert_eq!(coverage.lowest_chunk_coverage, 1);
        assert_eq!(coverage.required, 2);
        assert!(!assessment.proof_requirements_met());
        Ok(())
    }

    #[test]
    fn status_lists_assignees_with_containing_proofs() -> eyre::Result<()> {
        let mut harness = Harness::open(config_with(2, 1), 0, 5)?;
        let data_root = H256::random();
        let data_size = 12 * harness.config.consensus.chunk_size;
        let header = data_header_with_size(data_root, data_size);
        write_submit_range(&harness.db, &header, 8, 20)?;
        let anchor = harness.anchor_at(0);

        let first_slot_signer = harness.signer();
        harness.stake(first_slot_signer.address());
        harness.assign_slot(first_slot_signer.address(), 0);
        let second_slot_signer = harness.signer();
        harness.stake(second_slot_signer.address());
        harness.assign_slot(second_slot_signer.address(), 1);
        let unassigned_signer = harness.signer();
        harness.stake(unassigned_signer.address());

        let proofs = vec![
            harness.proof_for_range(&first_slot_signer, data_root, data_size, 0, 2, anchor, 1)?,
            harness.proof_for_range(&second_slot_signer, data_root, data_size, 2, 12, anchor, 2)?,
            harness.proof_for_range(&unassigned_signer, data_root, data_size, 0, 12, anchor, 3)?,
        ];

        let assessment = harness.assess(&header, &proofs, TS)?;
        let coverage = assessment.coverage.as_ref().expect("coverage assessment");
        assert_eq!(coverage.assigned_slots.len(), 2);
        assert_eq!(coverage.assigned_slots[0].slot_index, 0);
        assert_eq!(coverage.assigned_slots[0].chunk_start, 0);
        assert_eq!(coverage.assigned_slots[0].chunk_end, 2);
        assert_eq!(
            coverage.assigned_slots[0].assignees,
            vec![first_slot_signer.address()]
        );
        assert_eq!(
            coverage.assigned_slots[0].proofs,
            vec![first_slot_signer.address()]
        );
        assert_eq!(coverage.assigned_slots[1].slot_index, 1);
        assert_eq!(coverage.assigned_slots[1].chunk_start, 2);
        assert_eq!(coverage.assigned_slots[1].chunk_end, 12);
        assert_eq!(
            coverage.assigned_slots[1].assignees,
            vec![second_slot_signer.address()]
        );
        assert_eq!(
            coverage.assigned_slots[1].proofs,
            vec![second_slot_signer.address()]
        );
        Ok(())
    }

    #[test]
    fn ingress_status_reports_a_missing_assigned_slot() -> eyre::Result<()> {
        let mut harness = Harness::open(config_with(2, 1), 0, 5)?;
        let data_root = H256::random();
        let data_size = 12 * harness.config.consensus.chunk_size;
        let header = data_header_with_size(data_root, data_size);
        write_submit_range(&harness.db, &header, 8, 20)?;
        let anchor = harness.anchor_at(0);

        let first_slot_signer = harness.signer();
        harness.stake(first_slot_signer.address());
        harness.assign_slot(first_slot_signer.address(), 0);
        let second_slot_signer = harness.signer();
        harness.stake(second_slot_signer.address());
        harness.assign_slot(second_slot_signer.address(), 1);
        let unassigned_signer = harness.signer();
        harness.stake(unassigned_signer.address());

        let proofs = vec![
            harness.proof_for_range(&first_slot_signer, data_root, data_size, 0, 2, anchor, 1)?,
            harness.proof_for_range(&unassigned_signer, data_root, data_size, 0, 12, anchor, 2)?,
        ];

        let assessment = harness.assess(&header, &proofs, TS)?;
        let coverage = assessment.coverage.as_ref().expect("coverage assessment");
        assert_eq!(coverage.lowest_chunk_coverage, 1);
        assert_eq!(coverage.required, 2);
        assert_eq!(coverage.assignees_required, 1);
        assert_eq!(coverage.assigned_slots.len(), 2);
        assert_eq!(
            coverage.assigned_slots[0].proofs,
            vec![first_slot_signer.address()]
        );
        assert!(coverage.assigned_slots[1].proofs.is_empty());
        assert_eq!(assessment.remaining_assigned(), 1);
        assert!(!assessment.proof_requirements_met());
        Ok(())
    }

    #[test]
    fn ingress_status_pre_validate_failure_is_filtered_before_dedup() -> eyre::Result<()> {
        let mut harness = Harness::testing()?;
        let data_root = H256::random();
        let header = data_header(data_root);
        let anchor = harness.anchor_at(0);
        let signer = harness.signer();
        harness.stake(signer.address());
        let good = harness.proof(&signer, data_root, anchor, 1)?;
        let mut bad = harness.proof(&signer, data_root, anchor, 2)?;
        bad.0.proof.data_root = DataRoot(H256::random());

        let got = harness.assess(&header, &[bad, good], TS)?;
        assert_eq!(got.observed(), 1);
        assert_eq!(got.eligible(), 1);
        assert_eq!(got.unassigned(), 1);
        assert_eq!(
            got.signers,
            vec![IngressProofSigner {
                address: signer.address(),
                assigned: false,
                eligible: true,
            }]
        );
        Ok(())
    }

    #[test]
    fn ingress_status_load_reads_only_the_transaction() -> eyre::Result<()> {
        let mut harness = Harness::testing()?;
        let data_root = H256::random();
        let header = data_header(data_root);
        let anchor = harness.anchor_at(0);
        let signer = harness.signer();
        harness.stake(signer.address());
        let proof = harness.proof(&signer, data_root, anchor, 1)?;
        let other_root = H256::random();
        let other_signer = harness.signer();
        let other = harness.proof(&other_signer, other_root, anchor, 2)?;

        harness.db.update_cache_eyre(|tx| {
            tx.put::<IngressProofs>(proof.proof.tx_id, proof.clone())?;
            tx.put::<IngressProofs>(other.proof.tx_id, other)?;
            Ok(())
        })?;

        let loaded = load_submit_ingress_assessment(&header, &harness.query(TS))?;
        let in_memory = harness.assess(&header, std::slice::from_ref(&proof), TS)?;
        assert_eq!(loaded, in_memory);
        assert_eq!(loaded.observed(), 1);
        Ok(())
    }
}
