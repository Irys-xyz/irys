use crate::mempool_service::AtomicMempoolState;
use irys_domain::BlockTreeReadGuard;
use irys_types::CommitmentTypeV2;
use irys_types::{H256, IrysAddress, transaction::PledgeDataProvider};
use std::collections::HashSet;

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

    /// Counts commitment transactions of a specific type in the mempool
    /// Optionally tracks seen transaction IDs to avoid duplicates
    async fn count_mempool_commitments(
        &self,
        user_address: &IrysAddress,
        commitment_type_filter: impl Fn(CommitmentTypeV2) -> bool,
        seen_ids: &mut HashSet<H256>,
    ) -> u64 {
        self.mempool_state
            .count_mempool_commitments(user_address, commitment_type_filter, seen_ids)
            .await
    }

    /// True when the mempool holds a commitment from `user_address` that the filter accepts.
    pub async fn has_mempool_commitment(
        &self,
        user_address: &IrysAddress,
        commitment_type_filter: impl Fn(CommitmentTypeV2) -> bool,
    ) -> bool {
        let mut seen_ids = HashSet::new();
        self.count_mempool_commitments(user_address, commitment_type_filter, &mut seen_ids)
            .await
            > 0
    }
}

#[async_trait::async_trait]
impl PledgeDataProvider for MempoolPledgeProvider {
    async fn pledge_count(&self, user_address: IrysAddress) -> u64 {
        let mut seen_ids = HashSet::<H256>::new();

        let (epoch, commitments) = {
            let block_tree = self.block_tree_read_guard.read();
            let epoch = block_tree.canonical_epoch_snapshot();
            let commitment = block_tree.canonical_commitment_snapshot();
            (epoch, commitment)
        };

        // Collect pledges from both snapshots
        let (epoch_pledges, commitment_pledges) = {
            let epoch_pledges = epoch
                .commitment_state
                .pledge_commitments
                .get(&user_address)
                .cloned()
                .unwrap_or_default();

            let commitment_pledges = commitments
                .commitments
                .get(&user_address)
                .map(|commitments| commitments.pledges.clone())
                .unwrap_or_default();

            (epoch_pledges, commitment_pledges)
        };

        // Count unique pledges from chain state
        // Deduplication is necessary as pledges may appear in both snapshots
        let chain_pledge_count = epoch_pledges
            .into_iter()
            .map(|p| p.id)
            .chain(commitment_pledges.into_iter().map(|p| p.id()))
            .filter(|id| seen_ids.insert(*id))
            .count() as u64;

        // Count unique pending pledges from mempool
        let mempool_pledge_count = self
            .count_mempool_commitments(
                &user_address,
                |ct| matches!(ct, CommitmentTypeV2::Pledge { .. }),
                &mut seen_ids,
            )
            .await;

        // Epoch pledges are already net of executed unpledges. Unpledges in the
        // canonical commitment snapshot are not. A tx that is also in the mempool
        // must be subtracted once.
        let snapshot_unpledges = commitments
            .commitments
            .get(&user_address)
            .map(|miner| miner.unpledges.clone())
            .unwrap_or_default();
        let snapshot_unpledge_count = snapshot_unpledges
            .into_iter()
            .filter(|tx| seen_ids.insert(tx.id()))
            .count() as u64;

        let mempool_unpledge_count = self
            .count_mempool_commitments(
                &user_address,
                |ct| matches!(ct, CommitmentTypeV2::Unpledge { .. }),
                &mut seen_ids,
            )
            .await;

        (chain_pledge_count + mempool_pledge_count)
            .saturating_sub(snapshot_unpledge_count + mempool_unpledge_count)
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
        BlockBody, CommitmentStatus, CommitmentTransaction, ConsensusConfig, IrysBlockHeader,
        MempoolConfig, SealedBlock, U256,
    };
    use std::sync::{Arc, RwLock};

    fn unpledge(id: H256) -> CommitmentTransaction {
        let mut tx = CommitmentTransaction::new(&ConsensusConfig::testing());
        tx.set_id(id);
        tx.set_commitment_type(CommitmentTypeV2::Unpledge {
            pledge_count_before_executing: 2,
            partition_hash: H256::repeat_byte(0x01),
        });
        tx
    }

    /// Two active epoch pledges and one unpledge on the canonical commitment snapshot.
    fn tree_with_confirmed_unpledge(
        address: IrysAddress,
        unpledge_tx: CommitmentTransaction,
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
            MinerCommitments {
                unpledges: vec![unpledge_tx],
                ..MinerCommitments::default()
            },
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
        let guard = tree_with_confirmed_unpledge(address, unpledge_tx.clone());

        let snapshot_only = provider(guard.clone(), address, Vec::new());
        assert_eq!(snapshot_only.pledge_count(address).await, 1);

        let in_both = provider(guard, address, vec![unpledge_tx]);
        assert_eq!(
            in_both.pledge_count(address).await,
            1,
            "an unpledge in both the snapshot and the mempool is subtracted once"
        );
    }
}
