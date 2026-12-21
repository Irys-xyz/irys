/// Test helpers for constructing minimal packing/service wiring without
/// booting the full packing service. Useful across unit and integration tests.
pub mod test_helpers {

    use crate::services::{ServiceReceivers, ServiceSenders};

    /// Build a pair of `ServiceSenders`/`ServiceReceivers` pre-wired with a packing sender channel
    /// for tests. This eliminates boilerplate across tests that need a `ServiceSenders` instance.
    pub fn build_test_service_senders() -> (ServiceSenders, ServiceReceivers) {
        // packing channel created internally by ServiceSenders::new()

        let (service_senders, receivers) = ServiceSenders::new();

        (service_senders, receivers)
    }
}

/// Replace `proof.signature` with a signature of the version-2 RLP preimage.
///
/// The tagged digest does not use this encoding.
#[cfg(test)]
pub(crate) fn replace_ingress_signature_with_old_rlp(
    signer: &irys_types::irys::IrysSigner,
    proof: &mut irys_types::IngressProof,
) {
    irys_types::ingress::resign_ingress_proof_with_legacy_rlp(signer, proof)
        .expect("old preimage signs");
}

pub use test_helpers::build_test_service_senders;

/// Fission parameters valid against `consensus` (including `ConsensusConfig::testing()`).
#[cfg(test)]
pub(crate) fn fission_params_for_testing(
    consensus: &irys_types::ConsensusConfig,
) -> irys_types::hardfork_config::Fission {
    let params = irys_types::hardfork_config::Fission {
        activation_timestamp: irys_types::UnixTimestamp::from_secs(0),
        partition_chunks: consensus.num_chunks_in_partition,
        recall_chunks: consensus.num_chunks_in_recall_range,
        target_ingress_bytes_per_second: 1,
        minimum_partition_ids: 0,
        entropy_packing_iterations: consensus.entropy_packing_iterations,
        activation_difficulty: None,
    };
    params
        .validate(consensus)
        .expect("test Fission parameters must pass validation");
    params
}

/// Returns `snapshot` with Fission activated on its branch via `PartitionResizeState::activate`.
#[cfg(test)]
pub(crate) fn with_fission_activated(
    mut snapshot: irys_domain::EpochSnapshot,
) -> irys_domain::EpochSnapshot {
    use irys_types::partition_resize::PartitionResizeState;
    use irys_types::{H256, IrysBlockHeader};

    let consensus = &snapshot.config.consensus;
    let params = fission_params_for_testing(consensus);
    let mut activation_block = IrysBlockHeader::new_mock_header();
    activation_block.height = consensus.epoch.num_blocks_in_epoch;
    activation_block.block_hash = H256::repeat_byte(3);
    snapshot.partition_resize = Some(
        PartitionResizeState::activate(params, consensus, &activation_block, 0)
            .expect("activate Fission on test epoch snapshot"),
    );
    snapshot
}
