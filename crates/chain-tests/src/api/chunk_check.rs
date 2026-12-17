//! The chunk POST checks the body before it replies.

use std::time::Duration;

use actix_web::http::StatusCode as ActixStatus;
use actix_web::{App, test, web};
use irys_api_server::routes;
use irys_types::serialization::Base64;
use irys_types::{DataRoot, H256, NodeConfig, ToBase58 as _, TxChunkOffset, UnpackedChunk};
use reqwest::StatusCode;
use serde_json::Value;

use crate::utils::IrysNodeTest;

fn one_chunk(byte: u8, chunk_size: usize) -> Vec<u8> {
    vec![byte; chunk_size]
}

async fn post(client: &reqwest::Client, url: &str, chunk: &UnpackedChunk) -> (StatusCode, String) {
    let response = client
        .post(url)
        .json(chunk)
        .send()
        .await
        .expect("chunk POST");
    let status = response.status();
    let body = response.text().await.expect("chunk POST body");
    (status, body)
}

fn assert_reject(status: StatusCode, body: &str, code: &str) {
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let problem: Value = serde_json::from_str(body).expect("problem JSON");
    assert_eq!(problem["code"], code, "{body}");
}

async fn readable(client: &reqwest::Client, url: &str) -> bool {
    client.get(url).send().await.expect("chunk GET").status() == StatusCode::OK
}

async fn wait_until_readable(client: &reqwest::Client, url: &str) -> bool {
    for _ in 0..50 {
        if readable(client, url).await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

/// `POST /v1/chunks` answers 204, 202, or 400 from the check.
/// `POST /v1/chunk` runs the same check and keeps 200 for every accepted chunk.
#[test_log::test(tokio::test)]
async fn chunk_post_checks_before_it_replies() -> eyre::Result<()> {
    let node = IrysNodeTest::new_genesis(NodeConfig::testing())
        .start()
        .await;
    let signer = node.node_ctx.config.irys_signer();
    let chunk_size =
        usize::try_from(node.node_ctx.config.consensus.chunk_size).expect("chunk size");
    let base = node.node_ctx.config.node_config.local_api_url();
    let chunks_url = format!("{base}/v1/chunks");
    let legacy_url = format!("{base}/v1/chunk");
    let client = reqwest::Client::new();
    let geometry = node.node_ctx.config.data_tree_geometry();

    let stored = node
        .post_publish_data_tx(&signer, one_chunk(1, chunk_size))
        .await
        .expect("publish one chunk");
    let stored_chunk = stored
        .data_chunks()
        .expect("chunk")
        .into_iter()
        .next()
        .expect("one chunk");
    let commitment = stored_chunk.data_commitment(&geometry);
    let read_url = format!(
        "{base}/v1/chunks/data-commitment/0/{}/0",
        commitment.0.0.to_base58()
    );

    // A key that was already accepted is a duplicate and is not verified again.
    // The bad proof has to arrive first, while the header is known and the key is new.
    let mut bad_proof = stored_chunk.clone();
    bad_proof.bytes.0[0] ^= 0x5a;
    let (status, body) = post(&client, &chunks_url, &bad_proof).await;
    assert_reject(status, &body, "INVALID_PROOF");
    let (status, body) = post(&client, &legacy_url, &bad_proof).await;
    assert_reject(status, &body, "INVALID_PROOF");

    let (status, body) = post(&client, &chunks_url, &stored_chunk).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(
        wait_until_readable(&client, &read_url).await,
        "a checked chunk becomes readable"
    );

    let (again, again_body) = post(&client, &chunks_url, &stored_chunk).await;
    assert_eq!(again, StatusCode::NO_CONTENT, "{again_body}");

    let unposted = node
        .create_signed_data_tx(&signer, one_chunk(2, chunk_size))
        .await
        .expect("sign one chunk");
    let mut unposted_bad = unposted
        .data_chunks()
        .expect("chunk")
        .into_iter()
        .next()
        .expect("one chunk");
    unposted_bad.bytes.0[0] ^= 0x5a;
    let (status, body) = post(&client, &chunks_url, &unposted_bad).await;
    assert_reject(status, &body, "INVALID_PROOF");
    let (status, body) = post(&client, &legacy_url, &unposted_bad).await;
    assert_reject(status, &body, "INVALID_PROOF");

    let mut wrong_offset = stored_chunk.clone();
    wrong_offset.tx_offset = TxChunkOffset::from(5);
    let (status, body) = post(&client, &chunks_url, &wrong_offset).await;
    assert_reject(status, &body, "INVALID_OFFSET");
    let (status, body) = post(&client, &legacy_url, &wrong_offset).await;
    assert_reject(status, &body, "INVALID_OFFSET");

    let mut zero_size = stored_chunk.clone();
    zero_size.data_size = 0;
    zero_size.tx_offset = TxChunkOffset::from(0);
    let (status, body) = post(&client, &chunks_url, &zero_size).await;
    assert_reject(status, &body, "INVALID_DATA_SIZE");
    let (status, body) = post(&client, &legacy_url, &zero_size).await;
    assert_reject(status, &body, "INVALID_DATA_SIZE");

    let parked_tx = node
        .create_signed_data_tx(&signer, one_chunk(3, chunk_size))
        .await
        .expect("sign parked chunk");
    let parked = parked_tx
        .data_chunks()
        .expect("chunk")
        .into_iter()
        .next()
        .expect("one chunk");
    let parked_commitment = parked.data_commitment(&geometry);
    let parked_url = format!(
        "{base}/v1/chunks/data-commitment/0/{}/0",
        parked_commitment.0.0.to_base58()
    );
    let (status, body) = post(&client, &chunks_url, &parked).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert!(
        !readable(&client, &parked_url).await,
        "a parked chunk is not stored yet"
    );
    node.post_publish_data_tx(&signer, one_chunk(3, chunk_size))
        .await
        .expect("header for the parked chunk");
    assert!(
        wait_until_readable(&client, &parked_url).await,
        "the parked chunk is stored after its header arrives"
    );

    let legacy_tx = node
        .create_signed_data_tx(&signer, one_chunk(4, chunk_size))
        .await
        .expect("sign legacy chunk");
    let legacy_chunk = legacy_tx
        .data_chunks()
        .expect("chunk")
        .into_iter()
        .next()
        .expect("one chunk");
    let legacy_commitment = legacy_chunk.data_commitment(&geometry);
    let legacy_read = format!(
        "{base}/v1/chunks/data-commitment/0/{}/0",
        legacy_commitment.0.0.to_base58()
    );
    let (status, body) = post(&client, &legacy_url, &legacy_chunk).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    node.post_publish_data_tx(&signer, one_chunk(4, chunk_size))
        .await
        .expect("header for the legacy chunk");
    assert!(
        wait_until_readable(&client, &legacy_read).await,
        "a legacy 200 chunk is stored after its header arrives"
    );

    let checked_legacy = node
        .post_publish_data_tx(&signer, one_chunk(6, chunk_size))
        .await
        .expect("publish for the legacy path");
    let checked_legacy_chunk = checked_legacy
        .data_chunks()
        .expect("chunk")
        .into_iter()
        .next()
        .expect("one chunk");
    let (status, body) = post(&client, &legacy_url, &checked_legacy_chunk).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let oversized = UnpackedChunk {
        data_root: DataRoot(H256::repeat_byte(9)),
        data_size: u64::try_from(chunk_size + 1).expect("size"),
        data_path: Base64(Vec::new()),
        bytes: Base64(vec![9_u8; chunk_size + 1]),
        tx_offset: TxChunkOffset::from(0),
    };
    let (status, body) = post(&client, &chunks_url, &oversized).await;
    assert_reject(status, &body, "OVERSIZED_BYTES");
    let (status, body) = post(&client, &legacy_url, &oversized).await;
    assert_reject(status, &body, "OVERSIZED_BYTES");

    node.stop().await;
    Ok(())
}

/// A full proof group answers 503 and gives the admission permit back.
#[test_log::test(tokio::test)]
async fn a_full_proof_group_is_503_and_frees_the_admission_permit() -> eyre::Result<()> {
    let mut config = NodeConfig::testing();
    config.http.blocking_pools.proof = 1;
    let node = IrysNodeTest::new_genesis(config).start().await;
    let state = node.node_ctx.get_api_state();
    let (started, has_started) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let proof_group = state.blocking_pools.proof.clone();
    let holder = tokio::spawn(async move {
        proof_group
            .run(move || {
                started.send(()).expect("signal start");
                let _ = released.recv();
            })
            .await
    });
    has_started.await.expect("the proof group is full");

    let admission = state.http_chunk_admission.clone();
    let before = admission.available_permits();
    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(state))
            .wrap(actix_web::middleware::from_fn(
                irys_api_server::conventions::problem_layer,
            ))
            .service(routes()),
    )
    .await;

    let chunk = UnpackedChunk {
        data_root: DataRoot(H256::repeat_byte(7)),
        data_size: 32,
        data_path: Base64(Vec::new()),
        bytes: Base64(vec![7_u8; 32]),
        tx_offset: TxChunkOffset::from(0),
    };
    let request = test::TestRequest::post()
        .uri("/v1/chunks")
        .set_json(&chunk)
        .to_request();

    let mut call = std::pin::pin!(test::call_service(&app, request));
    tokio::time::timeout(Duration::from_millis(900), async {
        loop {
            if admission.available_permits() < before {
                return;
            }
            tokio::select! {
                biased;
                _ = tokio::task::yield_now() => {}
                _ = &mut call => panic!("the reply arrived before admission was taken"),
            }
        }
    })
    .await
    .expect("the handler takes an admission permit before it waits for the proof group");

    let response = call.await;
    assert_eq!(response.status(), ActixStatus::SERVICE_UNAVAILABLE);
    assert_eq!(
        response
            .headers()
            .get(actix_web::http::header::RETRY_AFTER)
            .expect("Retry-After"),
        "1"
    );
    let body = test::read_body(response).await;
    let problem: Value = serde_json::from_slice(&body).expect("problem JSON");
    assert_eq!(problem["code"], "UNAVAILABLE");
    assert_eq!(
        admission.available_permits(),
        before,
        "a full proof group releases the admission permit"
    );
    drop(release);
    holder.await?.expect("the holder ends");

    node.stop().await;
    Ok(())
}
