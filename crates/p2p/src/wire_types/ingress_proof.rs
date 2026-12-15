use irys_types::{DataRoot, H256, IngressRoot, IrysSignature};
use serde::{Deserialize, Serialize};

use super::impl_json_version_tagged_serde;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct IngressProofV2Inner {
    pub signature: IrysSignature,
    pub tx_id: H256,
    #[serde(rename = "dataTreeRoot")]
    pub data_root: DataRoot,
    pub data_size: u64,
    pub chunk_start: u32,
    pub chunk_end: u32,
    pub ingress_root: IngressRoot,
    pub chain_id: u64,
    pub anchor: H256,
}

#[derive(Debug, Clone, PartialEq)]
pub enum IngressProof {
    V2(IngressProofV2Inner),
}

impl_json_version_tagged_serde!(IngressProof { 2 => V2(IngressProofV2Inner) });

super::impl_mirror_from!(irys_types::ingress::IngressProofV2 => IngressProofV2Inner {
    signature, tx_id, data_root, data_size, chunk_start, chunk_end, ingress_root, chain_id, anchor,
});

super::impl_mirror_enum_from!(
    irys_types::IngressProof, IngressProof mixed {
        convert: V2;
    }
);
