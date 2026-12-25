use crate::mempool_service::{AtomicMempoolState, MempoolError};
use irys_domain::BlockTreeReadGuard;
use irys_types::{
    CommitmentTransaction, CommitmentTypeV2, H256, IrysAddress, transaction::PledgeDataProvider,
};
use std::collections::HashSet;
use tracing::warn;

/// A pledge data provider that combines both canonical chain state and mempool pending transactions
/// to provide an accurate count of pledges for fee calculation.
#[derive(Debug)]
pub struct MempoolPledgeProvider {
    mempool_state: AtomicMempoolState,
    block_tree_read_guard: BlockTreeReadGuard,
}

impl MempoolPledgeProvider {
    pub fn new(
        mempool_state: AtomicMempoolState,
        block_tree_read_guard: BlockTreeReadGuard,
    ) -> Self {
        Self {
            mempool_state,
            block_tree_read_guard,
        }
    }

    /// True when an unstake or an unpledge from `user_address` waits for the next epoch, in the
    /// canonical commitment snapshot or in the mempool.
    /// An error means that the mempool could not be read, so the answer is not known.
    pub async fn has_pending_unstake_or_unpledge(
        &self,
        user_address: &IrysAddress,
    ) -> Result<bool, MempoolError> {
        // Read the mempool first, see `pledge_count`.
        let pending_ids = self
            .mempool_state
            .pending_commitment_ids(user_address, |ct| {
                matches!(
                    ct,
                    CommitmentTypeV2::Unstake | CommitmentTypeV2::Unpledge { .. }
                )
            })
            .await?;

        Ok(!pending_ids.is_empty()
            || self
                .block_tree_read_guard
                .read()
                .canonical_commitment_snapshot()
                .commitments
                .get(user_address)
                .is_some_and(|miner| miner.unstake.is_some() || !miner.unpledges.is_empty()))
    }

    /// Unconfirmed commitments in the mempool. None when the mempool could not be read.
    async fn pending_ids_or_none(
        &self,
        user_address: &IrysAddress,
        commitment_type_filter: impl Fn(CommitmentTypeV2) -> bool,
    ) -> HashSet<H256> {
        self.mempool_state
            .pending_commitment_ids(user_address, commitment_type_filter)
            .await
            .unwrap_or_else(|error| {
                warn!(
                    ?error,
                    "Mempool read failed, counting only chain commitments"
                );
                HashSet::new()
            })
    }
}

#[async_trait::async_trait]
impl PledgeDataProvider for MempoolPledgeProvider {
    async fn pledge_count(&self, user_address: IrysAddress) -> u64 {
        // Read the mempool before the block tree. A tx that is confirmed between the two reads is
        // then seen in both, and the id sets count it once. In the other order it is missed.
        let mut pledge_ids = self
            .pending_ids_or_none(&user_address, |ct| {
                matches!(ct, CommitmentTypeV2::Pledge { .. })
            })
            .await;
        let mut unpledge_ids = self
            .pending_ids_or_none(&user_address, |ct| {
                matches!(ct, CommitmentTypeV2::Unpledge { .. })
            })
            .await;

        let block_tree_guard = self.block_tree_read_guard.clone();
        let (epoch, commitments) = tokio::task::spawn_blocking(move || {
            let block_tree = block_tree_guard.read();
            let epoch = block_tree.canonical_epoch_snapshot();
            let commitment = block_tree.canonical_commitment_snapshot();
            (epoch, commitment)
        })
        .await
        .expect("pledge snapshot blocking task must not panic");

        // Epoch pledges are already net of executed unpledges. Unpledges in the
        // canonical commitment snapshot are not.
        if let Some(epoch_pledges) = epoch.commitment_state.pledge_commitments.get(&user_address) {
            pledge_ids.extend(epoch_pledges.iter().map(|pledge| pledge.id));
        }
        if let Some(miner) = commitments.commitments.get(&user_address) {
            pledge_ids.extend(miner.pledges.iter().map(CommitmentTransaction::id));
            unpledge_ids.extend(miner.unpledges.iter().map(CommitmentTransaction::id));
        }

        pledge_ids.len().saturating_sub(unpledge_ids.len()) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mempool_service::{AtomicMempoolState, create_state};
    use irys_domain::{
        BlockTree, ChainState, CommitmentSnapshot, EpochSnapshot, MinerCommitments, PledgeEntry,
        dummy_ema_snapshot,
    };
    use irys_testing_utils::IrysBlockHeaderTestExt as _;
    use irys_types::{
        BlockBody, CommitmentStatus, ConsensusConfig, IrysBlockHeader, MempoolConfig, SealedBlock,
        U256,
    };
    use std::sync::{Arc, RwLock};

    fn unpledge(id: H256) -> CommitmentTransaction {
        let mut tx = CommitmentTransaction::new(&ConsensusConfig::testing());
        tx.set_id(id);
        tx.set_commitment_type(CommitmentTypeV2::Unpledge {
            pledge_count_before_executing: 2,
            partition_hash: H256::repeat_byte(0x11),
        });
        tx
    }

    /// Two active epoch pledges, and `unpledges` on the canonical commitment snapshot.
    fn tree_with_two_pledges(
        address: IrysAddress,
        unpledges: Vec<CommitmentTransaction>,
    ) -> BlockTreeReadGuard {
        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.height = 0;
        genesis.cumulative_diff = U256::zero();
        genesis.test_sign();

        let mut tree = BlockTree::new(&genesis, ConsensusConfig::testing());

        let mut epoch = EpochSnapshot::default();
        epoch.commitment_state.pledge_commitments.insert(
            address,
            vec![
                PledgeEntry {
                    id: H256::repeat_byte(0xA1),
                    commitment_status: CommitmentStatus::Active,
                    signer: address,
                    amount: U256::from(1),
                    partition_hash: Some(H256::repeat_byte(0x11)),
                },
                PledgeEntry {
                    id: H256::repeat_byte(0xA2),
                    commitment_status: CommitmentStatus::Active,
                    signer: address,
                    amount: U256::from(1),
                    partition_hash: None,
                },
            ],
        );

        let mut commitments = CommitmentSnapshot::default();
        commitments.commitments.insert(
            address,
            Arc::new(MinerCommitments {
                unpledges,
                ..MinerCommitments::default()
            }),
        );

        let mut child = IrysBlockHeader::new_mock_header();
        child.height = 1;
        child.previous_block_hash = genesis.block_hash;
        child.cumulative_diff = U256::from(1);
        child.test_sign();
        let sealed = Arc::new(
            SealedBlock::new(
                child.clone(),
                BlockBody {
                    block_hash: child.block_hash,
                    ..BlockBody::default()
                },
                ConsensusConfig::testing().chain_id,
            )
            .expect("seal child"),
        );
        tree.add_common(
            child.block_hash,
            &sealed,
            Arc::new(commitments),
            Arc::new(epoch),
            dummy_ema_snapshot(),
            ChainState::Onchain,
        )
        .expect("add child");
        assert!(
            tree.mark_tip(&child.block_hash).expect("mark tip"),
            "the child must be the canonical tip, or its snapshots are not read"
        );

        BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)))
    }

    fn provider(
        guard: BlockTreeReadGuard,
        address: IrysAddress,
        mempool_txs: Vec<CommitmentTransaction>,
    ) -> MempoolPledgeProvider {
        let mut state = create_state(&MempoolConfig::testing(), &[]);
        if !mempool_txs.is_empty() {
            state.valid_commitment_tx.insert(address, mempool_txs);
        }
        MempoolPledgeProvider::new(AtomicMempoolState::new(state), guard)
    }

    /// An unpledge that is only in the canonical commitment snapshot lowers the count.
    /// The same tx also sitting in the mempool is not subtracted a second time.
    #[tokio::test]
    async fn pledge_count_subtracts_a_confirmed_unpledge_once() {
        let address = IrysAddress::repeat_byte(0x11);
        let unpledge_tx = unpledge(H256::repeat_byte(0xB1));
        let guard = tree_with_two_pledges(address, vec![unpledge_tx.clone()]);

        let snapshot_only = provider(guard.clone(), address, Vec::new());
        assert_eq!(snapshot_only.pledge_count(address).await, 1);

        let in_both = provider(guard, address, vec![unpledge_tx]);
        assert_eq!(
            in_both.pledge_count(address).await,
            1,
            "an unpledge in both the snapshot and the mempool is subtracted once"
        );
    }

    /// Confirmed txs stay in the mempool after the epoch executed them. The epoch snapshot
    /// already has their effect, so they do not change the count and are not pending.
    #[tokio::test]
    async fn executed_commitments_in_the_mempool_are_ignored() {
        let address = IrysAddress::repeat_byte(0x11);
        let guard = tree_with_two_pledges(address, Vec::new());

        let unconfirmed = unpledge(H256::repeat_byte(0xB1));
        let mut executed_unpledge = unconfirmed.clone();
        executed_unpledge.metadata_mut().included_height = Some(1);
        let mut executed_pledge = executed_unpledge.clone();
        executed_pledge.set_id(H256::repeat_byte(0xB2));
        executed_pledge.set_commitment_type(CommitmentTypeV2::Pledge {
            pledge_count_before_executing: 2,
        });

        for executed in [executed_unpledge, executed_pledge] {
            let after_epoch = provider(guard.clone(), address, vec![executed]);
            assert_eq!(after_epoch.pledge_count(address).await, 2);
            assert!(
                !after_epoch
                    .has_pending_unstake_or_unpledge(&address)
                    .await
                    .unwrap()
            );
        }

        let before_inclusion = provider(guard, address, vec![unconfirmed]);
        assert_eq!(before_inclusion.pledge_count(address).await, 1);
        assert!(
            before_inclusion
                .has_pending_unstake_or_unpledge(&address)
                .await
                .unwrap()
        );
    }
}
