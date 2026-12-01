use crate::utils::IrysNodeTest;
use actix_web::http::StatusCode;
use actix_web::test;
use alloy_core::primitives::U256;
use alloy_genesis::GenesisAccount;
use irys_packing::{PACKING_TYPE, PackingType, unpack};
use irys_types::{
    Base64, DataTransactionHeader, NodeConfig, PackedChunk, TxChunkOffset, UnpackedChunk,
    irys::IrysSigner,
};
use rand::Rng as _;
use std::time::Duration;
use tokio::time::sleep;
use tracing::{debug, info};

#[test_log::test(tokio::test)]
async fn spiky_heavy_api_end_to_end_test_32b() -> eyre::Result<()> {
    if PACKING_TYPE == PackingType::CPU {
        api_end_to_end_test(32).await?;
    } else {
        info!("C packing implementation does not support chunk size different from CHUNK_SIZE");
    }
    Ok(())
}

#[test_log::test(tokio::test)]
async fn spiky_heavy3_api_end_to_end_test_256kb() -> eyre::Result<()> {
    api_end_to_end_test(256 * 1024).await?;
    Ok(())
}

async fn api_end_to_end_test(chunk_size: usize) -> eyre::Result<()> {
    let entropy_packing_iterations = 1_000;
    let mut config = NodeConfig::testing();
    config.consensus.get_mut().chunk_size = chunk_size.try_into().unwrap();
    config.consensus.get_mut().entropy_packing_iterations = entropy_packing_iterations;
    let main_signer = IrysSigner::random_signer(&config.consensus_config());
    config.consensus.extend_genesis_accounts(vec![(
        main_signer.address(),
        GenesisAccount {
            balance: U256::from(10_000_000_000_000_000_000_u128), // 10 IRYS worth
            ..Default::default()
        },
    )]);
    let chain_id = config.consensus_config().chain_id;
    let node = IrysNodeTest::new_genesis(config.clone()).start().await;

    node.node_ctx.start_mining()?;

    let app = node.start_public_api().await;

    node.node_ctx
        .packing_waiter
        .wait_for_idle(Some(Duration::from_secs(10)))
        .await?;

    // Create 2.5 chunks worth of data *  fill the data with random bytes
    let data_size = chunk_size * 2_usize;
    let mut data_bytes = vec![0_u8; data_size];
    rand::thread_rng().fill(&mut data_bytes[..]);

    // Create a new Irys API instance & a signed transaction
    // First, get the price from the API endpoint
    let price_info = node
        .get_data_price(irys_types::DataLedger::Publish, data_size as u64)
        .await
        .expect("Failed to get price");

    let tx = main_signer
        .create_publish_transaction(
            data_bytes.clone(),
            node.get_anchor().await?,
            price_info.perm_fee.into(),
            price_info.term_fee.into(),
        )
        .unwrap();
    let tx = main_signer.sign_transaction(tx).unwrap();

    // Make a POST request with JSON payload
    let req = test::TestRequest::post()
        .uri("/v1/tx")
        .set_json(&tx.header)
        .to_request();

    info!("{}", serde_json::to_string_pretty(&tx.header)?);

    // Call the service
    let resp = test::call_service(&app, req).await;
    let status = resp.status();
    let body = test::read_body(resp).await;
    info!("Response body: {:#?}", body);
    assert_eq!(status, StatusCode::OK);
    info!("Transaction was posted");

    // Loop though each of the transaction chunks
    for (index, chunk_node) in tx.chunks.iter().enumerate() {
        let data_root = tx.header.data_root;
        let data_size = tx.header.data_size;
        let min = chunk_node.min_byte_range;
        let max = chunk_node.max_byte_range;
        let data_path = Base64(tx.proofs[index].proof.clone());

        let chunk = UnpackedChunk {
            data_root,
            data_size,
            data_path,
            bytes: Base64(data_bytes[min..max].to_vec()),
            tx_offset: TxChunkOffset::from(
                TryInto::<u32>::try_into(index).expect("Value exceeds u32::MAX"),
            ),
        };

        // Make a POST request with JSON payload
        let req = test::TestRequest::post()
            .uri("/v1/chunk")
            .set_json(&chunk)
            .to_request();

        let resp = test::call_service(&app, req).await;
        let status = resp.status();
        let body = test::read_body(resp).await;
        debug!("Response body: {:#?}", body);
        assert_eq!(status, StatusCode::OK);
    }
    let id: String = tx.header.id.to_string();
    let mut attempts = 1;
    let max_attempts = 40;

    let delay = Duration::from_secs(1);

    // polls for tx being stored
    while attempts < max_attempts {
        let req = test::TestRequest::get()
            .uri(&format!("/v1/tx/{}", id))
            .to_request();

        let resp = test::call_service(&app, req).await;

        if resp.status() == StatusCode::OK {
            let result: DataTransactionHeader = test::read_body_json(resp).await;
            assert!(tx.header.eq_tx(&result));
            info!("Transaction was retrieved ok after {} attempts", attempts);
            break;
        }

        attempts += 1;
        sleep(delay).await;
    }

    assert!(
        attempts < max_attempts,
        "Transaction was not stored in after {} attempts",
        attempts
    );

    attempts = 1;

    let mut missing_chunks = vec![1, 0];
    let ledger = 0; // Publish ledger

    // polls for chunk being available
    while attempts < max_attempts {
        let chunk = missing_chunks.pop().unwrap();
        info!("Retrieving chunk: {} attempt: {}", chunk, attempts);
        let req = test::TestRequest::get()
            .uri(&format!("/v1/chunk/ledger/{}/{}", ledger, chunk))
            .to_request();

        let resp = test::call_service(&app, req).await;

        if resp.status() == StatusCode::OK {
            let packed_chunk: PackedChunk = test::read_body_json(resp).await;
            assert_eq!(
                chunk, *packed_chunk.tx_offset as usize,
                "Got different chunk index"
            );
            let snapshot = node.get_canonical_epoch_snapshot();
            let slot_index = usize::try_from(
                u64::try_from(chunk).expect("chunk index fits u64") / snapshot.partition_chunks(),
            )
            .expect("slot index fits usize");
            let assignment = snapshot
                .partition_assignments
                .data_partitions
                .values()
                .find(|assignment| {
                    assignment.ledger_id == Some(u32::try_from(ledger).expect("ledger id"))
                        && assignment.slot_index == Some(slot_index)
                })
                .expect("the ledger slot has an assignment");
            assert_eq!(packed_chunk.packing, assignment.packing);

            let unpacked_chunk = unpack(&packed_chunk, chunk_size, chain_id)
                .expect("stored chunk fits the entropy buffer");
            assert_eq!(
                unpacked_chunk.bytes.0,
                data_bytes[chunk * chunk_size..(chunk + 1) * chunk_size],
                "Got different chunk data"
            );
            info!(
                "Chunk {} was retrieved ok after {} attempts",
                chunk, attempts
            );
            attempts = 0;
            if missing_chunks.is_empty() {
                break;
            }
        } else {
            let body = test::read_body(resp).await;
            debug!("Chunk not available. Response body: {:#?}", body);
            missing_chunks.push(chunk);
        }

        attempts += 1;
        sleep(delay).await;
    }

    assert!(
        attempts < max_attempts,
        "Chunk could not be retrieved after {} attempts",
        attempts
    );

    node.stop().await;

    Ok(())
}
