use crate::{ApiState, error::ApiError};
use actix_web::{
    HttpRequest, HttpResponse,
    http::header::ContentType,
    web::{self},
};

use actix_web::http::StatusCode;
use irys_domain::{ChunkProvider, RequestedChunkFormat};
use irys_types::{ChunkFormat, DataCommitment, H256};
use serde::Deserialize;
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::debug;

/// Chunk reads running at once across the ledger-offset and data-commitment
/// chunk GET routes. Each read can touch RocksDB/MDBX and disk storage
/// modules, so bounding concurrency protects both the Actix workers (via
/// `spawn_blocking`) and the shared blocking thread pool / disk queue.
pub const MAX_IN_FLIGHT_CHUNK_READS: usize = 16;

fn admit_chunk_read(admission: &Arc<Semaphore>) -> Result<OwnedSemaphorePermit, ApiError> {
    Arc::clone(admission).try_acquire_owned().map_err(|_| {
        ApiError::from((
            "Too many chunk reads in flight. Please try again later.",
            StatusCode::SERVICE_UNAVAILABLE,
        ))
    })
}

#[derive(Deserialize)]
pub struct LedgerChunkApiPath {
    ledger_id: u32,
    ledger_offset: u64,
}

pub async fn get_chunk_by_ledger_offset(
    state: web::Data<ApiState>,
    path: web::Path<LedgerChunkApiPath>,
) -> Result<HttpResponse, ApiError> {
    let ledger = crate::routes::parse_ledger_id(path.ledger_id)?;
    let permit = admit_chunk_read(&state.chunk_read_admission)?;
    let provider = Arc::clone(&state.chunk_provider);
    let ledger_id = path.ledger_id;
    let ledger_offset = path.ledger_offset;

    // Storage-module and RocksDB/MDBX chunk reads perform blocking disk I/O:
    // keep them off the Actix worker. The blocking task owns the permit so a
    // client disconnect does not free it while disk I/O is still in flight.
    let lookup = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        provider.get_chunk_by_ledger_offset(ledger, ledger_offset.into())
    })
    .await
    .map_err(|e| ApiError::Internal {
        err: format!("chunk read task failed: {e}"),
    })?;

    match lookup {
        Ok(Some(chunk)) => Ok(HttpResponse::Ok()
            .content_type(ContentType::json())
            .json(ChunkFormat::Packed(chunk))),
        Ok(None) => Err(("Chunk not found", StatusCode::NOT_FOUND).into()),
        Err(e) => {
            debug!(
                "Error retrieving chunk: ledger_id:{} chunk_offset: {} {}",
                ledger_id, ledger_offset, e
            );
            Err((
                format!("Error retrieving chunk: {e}"),
                StatusCode::INTERNAL_SERVER_ERROR,
            )
                .into())
        }
    }
}

#[derive(Deserialize)]
pub struct DataCommitmentChunkApiPath {
    ledger_id: u32,
    data_commitment: String,
    offset: u32,
}

/// Parses the base58 text of a data commitment. A malformed one is the
/// client's error.
fn parse_data_commitment(text: &str) -> Result<DataCommitment, ApiError> {
    let invalid = |reason: String| -> ApiError {
        (
            format!("Invalid data commitment: {reason}"),
            StatusCode::BAD_REQUEST,
        )
            .into()
    };
    let hash = irys_types::decode_base58_exact::<32>(text).map_err(|e| invalid(e.to_string()))?;
    Ok(DataCommitment(H256(hash)))
}

#[derive(Debug, Default, Deserialize)]
pub struct ChunkFormatQuery {
    /// `prefer-packed`, `prefer-unpacked`, `unpacked`, or `packed`.
    /// Absent means `prefer-packed`.
    #[serde(default)]
    format: Option<String>,
}

/// The `format` query selects a store. It does not unpack.
fn parse_chunk_format(value: Option<&str>) -> Result<RequestedChunkFormat, ApiError> {
    match value {
        None | Some("prefer-packed") => Ok(RequestedChunkFormat::PreferPacked),
        Some("prefer-unpacked") => Ok(RequestedChunkFormat::PreferUnpacked),
        Some("unpacked") => Ok(RequestedChunkFormat::Unpacked),
        Some("packed") => Ok(RequestedChunkFormat::Packed),
        Some(other) => Err((
            format!("unknown chunk format \"{other}\""),
            StatusCode::BAD_REQUEST,
        )
            .into()),
    }
}

/// Chunk `offset` of the data with `data_commitment`.
///
/// Data is keyed by the data commitment, which fixes the tree root and the
/// data size. `format` selects the storage module, the chunk cache, or a
/// preference between them. The route returns the stored bytes. It does not
/// unpack.
pub async fn get_chunk_by_data_commitment_offset(
    request: HttpRequest,
    path: web::Path<DataCommitmentChunkApiPath>,
    query: web::Query<ChunkFormatQuery>,
) -> Result<HttpResponse, ApiError> {
    let (provider, admission) = chunk_read_state(&request)?;
    let ledger = crate::routes::parse_ledger_id(path.ledger_id)?;
    let data_commitment = parse_data_commitment(&path.data_commitment)?;
    let order = parse_chunk_format(query.format.as_deref())?;
    let permit = admission.as_ref().map(admit_chunk_read).transpose()?;
    let offset = path.offset;

    // Storage-module and chunk-cache reads perform blocking DB/disk I/O:
    // keep them off the Actix worker. The blocking task owns the permit so a
    // client disconnect does not free it while I/O is still in flight.
    let lookup = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        provider.get_chunk_by_commitment_with_order(ledger, data_commitment, offset.into(), order)
    })
    .await
    .map_err(|e| ApiError::Internal {
        err: format!("chunk read task failed: {e}"),
    })?;

    data_commitment_chunk_response(lookup)
}

/// The node stores [`ApiState`]. A route test may store the provider alone
/// (or a provider + semaphore pair for admission tests). Both call this handler.
fn chunk_read_state(
    request: &HttpRequest,
) -> Result<(Arc<ChunkProvider>, Option<Arc<Semaphore>>), ApiError> {
    if let Some(state) = request.app_data::<web::Data<ApiState>>() {
        return Ok((
            Arc::clone(&state.chunk_provider),
            Some(Arc::clone(&state.chunk_read_admission)),
        ));
    }
    #[cfg(test)]
    if let Some(route) = request.app_data::<web::Data<ChunkReadTestState>>() {
        return Ok((
            Arc::clone(&route.provider),
            Some(Arc::clone(&route.admission)),
        ));
    }
    #[cfg(test)]
    if let Some(provider) = request.app_data::<web::Data<ChunkProvider>>() {
        return Ok((provider.clone().into_inner(), None));
    }
    Err((
        "chunk provider is not configured",
        StatusCode::INTERNAL_SERVER_ERROR,
    )
        .into())
}

#[cfg(test)]
struct ChunkReadTestState {
    provider: Arc<ChunkProvider>,
    admission: Arc<Semaphore>,
}

/// HTTP response for a data commitment chunk lookup.
fn data_commitment_chunk_response(
    lookup: eyre::Result<Option<ChunkFormat>>,
) -> Result<HttpResponse, ApiError> {
    match lookup {
        Ok(Some(chunk)) => Ok(HttpResponse::Ok()
            .content_type(ContentType::json())
            .json(chunk)),
        Ok(None) => Err(("Chunk not found", StatusCode::NOT_FOUND).into()),
        Err(e) => Err((
            format!("Error retrieving chunk: {e}"),
            StatusCode::INTERNAL_SERVER_ERROR,
        )
            .into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{App, ResponseError as _, test};
    use irys_types::ToBase58 as _;

    async fn commitment_status(uri: &str) -> StatusCode {
        async fn handler(
            path: web::Path<DataCommitmentChunkApiPath>,
        ) -> Result<HttpResponse, ApiError> {
            let data_commitment = parse_data_commitment(&path.data_commitment)?;
            // Only the known commitment has a chunk.
            let known = DataCommitment(H256::repeat_byte(1));
            data_commitment_chunk_response(Ok((data_commitment == known).then(|| {
                ChunkFormat::Packed(irys_types::PackedChunk::for_test(
                    irys_types::partition_packing::PartitionPacking::Sha256Matrix { iterations: 1 },
                ))
            })))
        }
        let app = test::init_service(App::new().route(
            "/chunk/data-commitment/{ledger_id}/{data_commitment}/{offset}",
            web::get().to(handler),
        ))
        .await;
        test::call_service(&app, test::TestRequest::get().uri(uri).to_request())
            .await
            .status()
    }

    #[actix_web::test]
    async fn commitment_path_is_ok_for_a_known_commitment() {
        let known = H256::repeat_byte(1).0.to_base58();
        let uri = format!("/chunk/data-commitment/1/{known}/0");
        assert_eq!(commitment_status(&uri).await, StatusCode::OK);
    }

    #[actix_web::test]
    async fn unknown_commitment_is_not_found() {
        let unknown = H256::repeat_byte(2).0.to_base58();
        let uri = format!("/chunk/data-commitment/1/{unknown}/0");
        assert_eq!(commitment_status(&uri).await, StatusCode::NOT_FOUND);
    }

    #[actix_web::test]
    async fn malformed_commitment_is_a_bad_request() {
        for malformed in ["not-base58-0OIl", "abc", ""] {
            let error = parse_data_commitment(malformed).expect_err("malformed commitment");
            assert_eq!(error.status_code(), StatusCode::BAD_REQUEST, "{malformed}");
        }
        assert_eq!(
            commitment_status("/chunk/data-commitment/1/abc/0").await,
            StatusCode::BAD_REQUEST
        );
    }

    #[actix_web::test]
    async fn storage_error_is_an_internal_error() {
        let error = data_commitment_chunk_response(Err(eyre::eyre!("disk"))).expect_err("error");
        assert_eq!(error.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    /// One commitment stored in both the packed storage module (0x11) and the
    /// unpacked cache (0x22), so the wire body names the store.
    struct StoredCommitment {
        provider: std::sync::Arc<irys_domain::ChunkProvider>,
        commitment: DataCommitment,
        _tmp: irys_testing_utils::utils::tempfile::TempDir,
    }

    fn stored_commitment() -> StoredCommitment {
        use irys_database::DatabaseProviderTestExt as _;
        use irys_database::db::DatabaseProviderCacheExt as _;
        use irys_testing_utils::TempDirBuilder;
        use irys_types::{
            Base64, Config, ConsensusConfig, ConsensusOptions, DataLedger, DataTransactionLedger,
            LedgerChunkOffset, LedgerChunkRange, NodeConfig, PartitionChunkOffset, UnpackedChunk,
            ii, irys::IrysSigner, ledger_chunk_offset_ii, partition::PartitionAssignment,
            partition_chunk_offset_ie, partition_packing::PartitionPacking,
        };
        use std::sync::{Arc, RwLock};

        let tmp = TempDirBuilder::new()
            .prefix("chunk-format-route")
            .with_tracing()
            .build();
        let mut consensus = ConsensusConfig::testing();
        consensus.chunk_size = 32;
        consensus.num_chunks_in_partition = 10;
        consensus.entropy_packing_iterations = 1;
        if let Some(fission) = consensus.hardforks.fission.as_mut() {
            fission.entropy_packing_iterations = 1;
        }
        let config = Config::new_with_random_peer_id(NodeConfig {
            consensus: ConsensusOptions::Custom(consensus),
            base_directory: tmp.path().to_path_buf(),
            ..NodeConfig::testing()
        });
        let signer = IrysSigner::random_signer(&config.consensus);
        let bytes = vec![0x11_u8; config.consensus.chunk_size as usize];
        let tx = signer
            .create_transaction(bytes, H256::zero())
            .expect("transaction");
        let tx = signer.sign_transaction(tx).expect("sign");
        let chunks = tx.data_chunks().expect("one chunk");
        let commitment = tx.header.data_commitment(&config.data_tree_geometry());
        let db = irys_database::DatabaseProvider::for_testing(
            &tmp.path().join("irys_db"),
            &tmp.path().join("irys_db").join("cache"),
        )
        .expect("db");

        let info = irys_domain::StorageModuleInfo {
            id: 0,
            partition_assignment: Some(PartitionAssignment {
                partition_hash: H256::zero(),
                miner_address: irys_types::IrysAddress::ZERO,
                ledger_id: Some(u32::from(DataLedger::Publish)),
                slot_index: Some(0),
                packing: PartitionPacking::Sha256Matrix { iterations: 1 },
            }),
            submodules: vec![(partition_chunk_offset_ie!(0, 10), "hdd0".into())],
        };
        let module = irys_domain::StorageModule::new(&info, &config).expect("module");
        module.pack_with_zeros();
        let (_root, proofs) = DataTransactionLedger::merklize_tx_root(
            tx.header.ledger_id,
            std::slice::from_ref(&tx.header),
            &config.data_tree_geometry(),
        )
        .expect("tx root");
        let range = LedgerChunkRange(ledger_chunk_offset_ii!(0, 0));
        module
            .index_transaction_data(&tx.header, &proofs[0].proof, range, 0, DataLedger::Publish)
            .expect("index");
        for chunk in &chunks {
            module.write_data_chunk(chunk).expect("write");
        }
        module.sync_pending_chunks().expect("sync");

        let cached = UnpackedChunk {
            bytes: Base64(vec![0x22_u8; chunks[0].bytes.0.len()]),
            ..chunks[0].clone()
        };
        let geometry = config.data_tree_geometry();
        db.update_cache_eyre(|write| {
            irys_database::cache_data_root(write, &tx.header, None, &geometry)?;
            irys_database::cache_chunk(write, &cached, &geometry)?;
            Ok(())
        })
        .expect("cache");

        let provider = Arc::new(irys_domain::ChunkProvider::new(
            config,
            irys_domain::StorageModulesReadGuard::new(Arc::new(RwLock::new(vec![Arc::new(
                module,
            )]))),
            db,
        ));
        StoredCommitment {
            provider,
            commitment,
            _tmp: tmp,
        }
    }

    #[actix_web::test]
    async fn chunk_format_on_the_real_handler_selects_the_store() {
        // Break: this handler ignores `format` and always uses PreferPacked.
        use irys_types::DataLedger;

        let fixture = stored_commitment();
        let app = test::init_service(
            App::new()
                .app_data(web::Data::from(std::sync::Arc::clone(&fixture.provider)))
                .route(
                    "/chunk/data-commitment/{ledger_id}/{data_commitment}/{offset}",
                    web::get().to(get_chunk_by_data_commitment_offset),
                ),
        )
        .await;
        let ledger = u32::from(DataLedger::Publish);
        let app = &app;
        let call = |uri: String| async move {
            let response =
                test::call_service(app, test::TestRequest::get().uri(&uri).to_request()).await;
            let status = response.status();
            let body = test::read_body(response).await;
            (status, String::from_utf8(body.to_vec()).expect("utf8"))
        };

        for (format, want_packed) in [
            (None, true),
            (Some("prefer-packed"), true),
            (Some("prefer-unpacked"), false),
            (Some("unpacked"), false),
            (Some("packed"), true),
        ] {
            let query = format.map_or_else(String::new, |v| format!("?format={v}"));
            let uri = format!(
                "/chunk/data-commitment/{ledger}/{}/0{query}",
                fixture.commitment
            );
            let (status, body) = call(uri).await;
            let label = format!("format={format:?} want_packed={want_packed}");
            let (wire_type, byte) = if want_packed {
                ("packed", 0x11_u8)
            } else {
                ("unpacked", 0x22_u8)
            };
            assert_eq!(status, StatusCode::OK, "{label}: {body}");
            let json: serde_json::Value = serde_json::from_str(&body).expect("chunk json");
            assert_eq!(json["type"], wire_type, "{label}: {body}");
            let chunk: ChunkFormat = serde_json::from_str(&body).expect("chunk format");
            let bytes = match (&chunk, want_packed) {
                (ChunkFormat::Packed(chunk), true) => &chunk.bytes.0,
                (ChunkFormat::Unpacked(chunk), false) => &chunk.bytes.0,
                _ => panic!("{label}: wrong variant {chunk:?}"),
            };
            assert_eq!(bytes, &vec![byte; 32], "{label}");
        }

        let (status, body) = call(format!(
            "/chunk/data-commitment/{ledger}/{}/0?format=raw",
            fixture.commitment
        ))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("unknown chunk format"), "{body}");

        let (status, body) = call(format!(
            "/chunk/data-commitment/{ledger}/{}/0",
            H256::repeat_byte(9)
        ))
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert!(body.contains("Chunk not found"), "{body}");
    }

    #[actix_web::test]
    async fn chunk_read_admission_returns_503_when_saturated_and_recovers() {
        use irys_types::DataLedger;

        let fixture = stored_commitment();
        let admission = Arc::new(Semaphore::new(1));
        let test_state = web::Data::new(ChunkReadTestState {
            provider: Arc::clone(&fixture.provider),
            admission: Arc::clone(&admission),
        });
        let app = test::init_service(App::new().app_data(test_state).route(
            "/chunk/data-commitment/{ledger_id}/{data_commitment}/{offset}",
            web::get().to(get_chunk_by_data_commitment_offset),
        ))
        .await;

        let ledger = u32::from(DataLedger::Publish);
        let uri = format!("/chunk/data-commitment/{ledger}/{}/0", fixture.commitment);

        let held = admission.try_acquire().expect("single permit");
        let resp = test::call_service(&app, test::TestRequest::get().uri(&uri).to_request()).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = String::from_utf8(test::read_body(resp).await.to_vec()).expect("utf8");
        assert!(body.contains("Too many chunk reads in flight"), "{body}");

        drop(held);
        let resp = test::call_service(&app, test::TestRequest::get().uri(&uri).to_request()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            admission.available_permits(),
            1,
            "permit must be released after blocking chunk read completes"
        );
    }
}
