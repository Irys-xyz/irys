use crate::ApiState;
use crate::error::ApiError;
use actix_web::{
    Result,
    web::{self, Json},
};
use irys_actors::block_tree_service;
use irys_database::db::IrysDatabaseExt as _;
use irys_types::ToBase58 as _;
use irys_types::{CombinedBlockHeader, ExecutionHeader, H256};
use reth::{providers::BlockReader as _, revm::primitives::alloy_primitives::TxHash};
use serde::{Deserialize, Serialize};
use std::{fmt::Display, str::FromStr};

pub async fn get_block_with_poa(
    state: web::Data<ApiState>,
    path: web::Path<String>,
) -> Result<Json<CombinedBlockHeader>, ApiError> {
    get_block(state, path, true).await
}

pub async fn get_block_without_poa(
    state: web::Data<ApiState>,
    path: web::Path<String>,
) -> Result<Json<CombinedBlockHeader>, ApiError> {
    get_block(state, path, false).await
}

pub async fn get_block(
    state: web::Data<ApiState>,
    path: web::Path<String>,
    with_poa: bool,
) -> Result<Json<CombinedBlockHeader>, ApiError> {
    let path_str = path.into_inner();
    let tag_param = BlockParam::from_str(&path_str).map_err(|_| ApiError::ErrNoId {
        id: path_str.clone(),
        err: String::from("Invalid block tag"),
    })?;
    if matches!(tag_param, BlockParam::Finalized | BlockParam::Pending) {
        return Err(ApiError::NotImplemented {
            feature: format!("Block tag '{tag_param}' is not yet supported"),
        });
    }
    let state = state.into_inner();

    // Block-tree lock, MDBX header/index reads, and Reth block lookups are
    // synchronous: keep them off the Actix worker thread.
    let cbh = tokio::task::spawn_blocking(move || {
        let block_hash: H256 = match tag_param {
            BlockParam::Latest => state.block_tree.read().tip,
            BlockParam::BlockHeight(height) => 'outer: {
                let in_block_tree = state
                    .block_tree
                    .read()
                    .get_canonical_chain()
                    .0
                    .iter()
                    .find_map(|e| {
                        if e.height() == height {
                            Some(e.block_hash())
                        } else {
                            None
                        }
                    });
                if let Some(hash) = in_block_tree {
                    break 'outer hash;
                }
                hash_from_migrated_index(
                    height,
                    state
                        .db
                        .view_eyre(|tx| irys_database::block_index_hash_by_height(tx, height)),
                    path_str.as_str(),
                )?
            }
            BlockParam::Finalized | BlockParam::Pending => unreachable!("rejected above"),
            BlockParam::Hash(hash) => hash,
        };
        get_block_by_hash(&state, block_hash, with_poa)
    })
    .await
    .map_err(|e| ApiError::Internal {
        err: format!("block lookup task failed: {e}"),
    })??;

    Ok(web::Json(cbh))
}

/// The height route needs the hash only. `None` is a missing row.
/// A database error is not absence.
fn hash_from_migrated_index(
    height: u64,
    read: eyre::Result<Option<H256>>,
    id: &str,
) -> Result<H256, ApiError> {
    let hash = read.map_err(|error| {
        tracing::error!("block index read failed at height {height}: {error}");
        ApiError::Internal {
            err: "DB error".to_string(),
        }
    })?;
    hash.ok_or(ApiError::ErrNoId {
        id: id.to_string(),
        err: String::from("Invalid block height"),
    })
}

fn get_block_by_hash(
    state: &ApiState,
    block_hash: H256,
    with_poa: bool,
) -> Result<CombinedBlockHeader, ApiError> {
    let irys_header =
        block_tree_service::get_block_header(&state.block_tree, &state.db, block_hash, with_poa)
            .map_err(|e| {
                tracing::error!("Error looking up block header for {block_hash}: {e}");
                ApiError::Internal {
                    err: "DB error".to_string(),
                }
            })?
            .ok_or_else(|| {
                tracing::warn!("No block header found for hash {}", block_hash);
                ApiError::ErrNoId {
                    id: block_hash.to_string(),
                    err: "block hash not found".to_string(),
                }
            })?;

    let reth_block = match state
        .reth_provider
        .provider
        .block_by_hash(irys_header.evm_block_hash)
        .ok()
        .flatten()
    {
        Some(r) => r,
        None => {
            return Err(ApiError::Internal {
                err: String::from("db error"),
            });
        }
    };

    let exec_txs = reth_block
        .body
        .transactions
        .iter()
        .map(|tx| *tx.hash())
        .collect::<Vec<TxHash>>();

    Ok(CombinedBlockHeader {
        irys: irys_header,
        execution: ExecutionHeader {
            header: reth_block.header,
            transactions: exec_txs,
        },
    })
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum BlockParam {
    Latest,
    Pending,
    Finalized,
    BlockHeight(u64),
    Hash(H256),
}

impl FromStr for BlockParam {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "latest" => Ok(Self::Latest),
            "pending" => Ok(Self::Pending),
            "finalized" => Ok(Self::Finalized),
            _ => {
                if let Ok(block_height) = s.parse::<u64>() {
                    return Ok(Self::BlockHeight(block_height));
                }
                irys_types::decode_base58_exact(s)
                    .map(|bytes| Self::Hash(H256(bytes)))
                    .map_err(|e| format!("Invalid block tag parameter: {e}"))
            }
        }
    }
}

impl Display for BlockParam {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Latest => write!(f, "latest"),
            Self::Pending => write!(f, "pending"),
            Self::Finalized => write!(f, "finalized"),
            Self::BlockHeight(height) => write!(f, "{height}"),
            Self::Hash(hash) => write!(f, "{}", hash.0.to_base58()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::ResponseError as _;
    use proptest::prelude::*;

    #[test]
    fn height_route_maps_a_read_error_to_500_and_a_missing_row_to_404() {
        // Break: mapping a database error to 404. The wording of the error
        // is not part of the decision.
        let read_error = hash_from_migrated_index(
            9,
            Err(eyre::eyre!("synthetic block index read failure")),
            "9",
        )
        .expect_err("a read error is not a missing row");
        assert_eq!(read_error.status_code().as_u16(), 500);

        let missing = hash_from_migrated_index(9, Ok(None), "9").expect_err("missing row");
        assert_eq!(missing.status_code().as_u16(), 404);

        let present = H256::repeat_byte(0x44);
        assert_eq!(
            hash_from_migrated_index(9, Ok(Some(present)), "9").expect("present row"),
            present
        );
    }

    proptest! {
        #[test]
        fn block_param_roundtrip_keywords(variant in prop_oneof![
            Just("latest"),
            Just("pending"),
            Just("finalized"),
        ]) {
            let parsed = BlockParam::from_str(variant).unwrap();
            let displayed = parsed.to_string();
            prop_assert_eq!(displayed.as_str(), variant);

            let reparsed = BlockParam::from_str(&displayed).unwrap();
            prop_assert_eq!(reparsed, parsed);
        }

        #[test]
        fn block_param_roundtrip_height(height: u64) {
            let param = BlockParam::BlockHeight(height);
            let displayed = param.to_string();
            let reparsed = BlockParam::from_str(&displayed).unwrap();
            prop_assert_eq!(reparsed, param);
        }

        #[test]
        fn block_param_roundtrip_hash(bytes in proptest::collection::vec(any::<u8>(), 32)) {
            let mut arr = [0_u8; 32];
            arr.copy_from_slice(&bytes);
            let param = BlockParam::Hash(H256(arr));
            let displayed = param.to_string();
            let reparsed = BlockParam::from_str(&displayed).unwrap();
            prop_assert_eq!(reparsed, param);
        }

        #[test]
        fn block_param_rejects_invalid_base58(s in "[^0-9a-zA-Z]+") {
            if s.parse::<u64>().is_err()
                && !matches!(s.as_str(), "latest" | "pending" | "finalized")
            {
                let result = BlockParam::from_str(&s);
                prop_assert!(result.is_err());
            }
        }
    }
}
