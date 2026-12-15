use crate::IrysAddress;
use crate::partition_packing::{PackingFormatTag, PartitionPacking};
use crate::{
    Base64, ChunkKey, DataCommitment, DataTreeRoot, H256, LedgerChunkOffset, PartitionChunkOffset,
    hash_sha256, partition::PartitionHash, string_u64,
};
use core::fmt;
use derive_more::{Add, From, Into};
use eyre::eyre;
use reth_codecs::Compact;
use serde::{Deserialize, Serialize};
use std::hash::{Hash, Hasher};
use std::ops::{Add, Deref, DerefMut};

/// Returns the maximum valid chunk offset (0-indexed) for a given data_size and chunk_size.
/// Returns None if data_size is 0.
#[must_use]
pub fn max_chunk_offset(data_size: u64, chunk_size: u64) -> Option<u64> {
    if data_size == 0 {
        return None;
    }
    let num_chunks = data_size.div_ceil(chunk_size);
    Some(num_chunks.saturating_sub(1))
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
// tag is to produce better JSON serialization, it flattens { "Packed": {...}} to {type: "packed", ... }
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ChunkFormat {
    Unpacked(UnpackedChunk),
    Packed(PackedChunk),
}

impl ChunkFormat {
    pub fn as_packed(self) -> Option<PackedChunk> {
        match self {
            Self::Unpacked(_) => None,
            Self::Packed(packed_chunk) => Some(packed_chunk),
        }
    }

    pub fn as_unpacked(self) -> Option<UnpackedChunk> {
        match self {
            Self::Unpacked(unpacked_chunk) => Some(unpacked_chunk),
            Self::Packed(_) => None,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UnpackedChunk {
    /// The data tree root from the transaction header.
    /// The root, size, and consensus geometry define the data commitment.
    #[serde(rename = "dataRoot")]
    pub data_tree_root: DataTreeRoot,
    /// Total data size in bytes.
    /// The size identifies the last chunk, which can be shorter than `CHUNK_SIZE`.
    #[serde(with = "string_u64")]
    pub data_size: u64,
    /// The chunk proof: the sibling hashes from the chunk to the data tree
    /// root, then the size witness (data tree spec §5)
    pub data_path: Base64,
    /// Raw bytes to be stored, should be CHUNK_SIZE in length unless it is the
    /// last chunk in the transaction
    pub bytes: Base64,
    /// Index of the chunk in the transaction starting with 0
    pub tx_offset: TxChunkOffset,
}

impl UnpackedChunk {
    pub fn chunk_path_hash(&self) -> ChunkPathHash {
        Self::hash_data_path(&self.data_path.0)
    }

    /// The commitment this chunk claims: its `data_tree_root` and `data_size`
    /// under `geometry`. Data caches and parking key the chunk by it.
    pub fn data_commitment(&self, geometry: &irys_data_tree::Geometry) -> DataCommitment {
        crate::data_tree::data_commitment(geometry, self.data_tree_root, self.data_size)
    }

    /// Identity of this chunk: its commitment and index.
    /// The proof bytes are not part of the identity.
    /// Two uploads that differ only at this index can share these proof bytes.
    pub fn chunk_key(&self, geometry: &irys_data_tree::Geometry) -> ChunkKey {
        crate::data_tree::chunk_key(self.data_commitment(geometry), self.tx_offset)
    }

    /// `sha256(proof)`. The submodule index uses it to store identical proof
    /// bytes once; it is not chunk identity.
    pub fn hash_data_path(data_path: &ChunkDataPath) -> ChunkPathHash {
        hash_sha256(data_path).into()
    }

    /// Returns the maximum valid tx_offset for this chunk's data_size.
    /// Returns None if data_size is 0.
    pub fn max_valid_offset(&self, chunk_size: u64) -> Option<u64> {
        max_chunk_offset(self.data_size, chunk_size)
    }

    /// Validates that tx_offset is within valid bounds for the claimed data_size.
    ///
    /// Returns `true` if:
    /// - data_size > 0 AND tx_offset <= max_valid_offset
    /// - data_size == 0 AND tx_offset == 0
    ///
    /// Returns `false` otherwise (offset exceeds valid chunk count).
    pub fn is_valid_offset(&self, chunk_size: u64) -> bool {
        let offset_u64 = u64::from(self.tx_offset.0);

        match self.max_valid_offset(chunk_size) {
            Some(max_offset) => offset_u64 <= max_offset,
            None => offset_u64 == 0,
        }
    }

    /// Returns the end byte offset for this chunk, or None if calculation would overflow
    /// or if the offset is invalid for the data_size.
    pub fn end_byte_offset_checked(&self, chunk_size: u64) -> Option<u64> {
        if self.data_size == 0 {
            return Some(0);
        }
        crate::expected_chunk_byte_range(self.tx_offset, self.data_size, chunk_size)
            .ok()
            .map(|(_, max)| max - 1)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(try_from = "PackedChunkWire", into = "PackedChunkWire")]
pub struct PackedChunk {
    /// The data tree root from the transaction header.
    /// The root, size, and consensus geometry define the data commitment.
    #[serde(rename = "dataRoot")]
    pub data_tree_root: DataTreeRoot,
    /// Total data size in bytes.
    /// The size identifies the last chunk, which can be shorter than `CHUNK_SIZE`.
    pub data_size: u64,
    /// The chunk proof: the sibling hashes from the chunk to the data tree
    /// root, then the size witness (data tree spec §5)
    pub data_path: Base64,
    /// Raw bytes to be stored, should be CHUNK_SIZE in length unless it is the
    /// last chunk in the transaction
    pub bytes: Base64,
    /// the Address used to pack this chunk
    // #[serde(default, with = "address_base58_stringify")]
    pub packing_address: IrysAddress,
    /// the partition relative chunk offset
    pub partition_offset: PartitionChunkOffset,
    /// Index of the chunk in the transaction starting with 0
    pub tx_offset: TxChunkOffset,
    /// The hash of the partition containing this chunk
    pub partition_hash: PartitionHash,
    /// Packing that produced `bytes`. Unpack reads it from the chunk.
    /// JSON is the flat fields `packingFormat` and `packingIterations`.
    pub packing: PartitionPacking,
}

impl PackedChunk {
    /// Zero-filled chunk for tests. `packing` is the only set field.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_test(packing: PartitionPacking) -> Self {
        Self {
            data_tree_root: DataTreeRoot::default(),
            data_size: 0,
            data_path: Base64::default(),
            bytes: Base64::default(),
            packing_address: IrysAddress::default(),
            partition_offset: PartitionChunkOffset::default(),
            tx_offset: TxChunkOffset::default(),
            partition_hash: PartitionHash::default(),
            packing,
        }
    }
}

/// Flat JSON for a packed chunk. A missing `packingFormat` reads as
/// sha256Matrix. A missing `packingIterations` is 0, which [`PackedChunk`] rejects.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase", default)]
struct PackedChunkWire {
    #[serde(rename = "dataRoot")]
    data_tree_root: DataTreeRoot,
    data_size: u64,
    data_path: Base64,
    bytes: Base64,
    packing_address: IrysAddress,
    partition_offset: PartitionChunkOffset,
    tx_offset: TxChunkOffset,
    partition_hash: PartitionHash,
    packing_format: Option<PackingFormatTag>,
    packing_iterations: u32,
}

impl TryFrom<PackedChunkWire> for PackedChunk {
    type Error = &'static str;

    fn try_from(wire: PackedChunkWire) -> Result<Self, Self::Error> {
        let tag = wire.packing_format.unwrap_or_default();
        let packing = PartitionPacking::from_flat(tag, wire.packing_iterations)
            .ok_or("packingIterations must be greater than zero")?;
        Ok(Self {
            data_tree_root: wire.data_tree_root,
            data_size: wire.data_size,
            data_path: wire.data_path,
            bytes: wire.bytes,
            packing_address: wire.packing_address,
            partition_offset: wire.partition_offset,
            tx_offset: wire.tx_offset,
            partition_hash: wire.partition_hash,
            packing,
        })
    }
}

impl From<PackedChunk> for PackedChunkWire {
    fn from(chunk: PackedChunk) -> Self {
        Self {
            data_tree_root: chunk.data_tree_root,
            data_size: chunk.data_size,
            data_path: chunk.data_path,
            bytes: chunk.bytes,
            packing_address: chunk.packing_address,
            partition_offset: chunk.partition_offset,
            tx_offset: chunk.tx_offset,
            partition_hash: chunk.partition_hash,
            packing_format: Some(chunk.packing.format_tag()),
            packing_iterations: chunk.packing.iterations(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
/// A "partial chunk" that allows you to build up a chunk piece by piece
/// type alignment with the Packed and Unpacked chunk structs is enforced by the TryInto methods
pub struct PartialChunk {
    /// The data tree root from the transaction header.
    /// The root, size, and consensus geometry define the data commitment.
    #[serde(rename = "data_root")]
    pub data_tree_root: Option<DataTreeRoot>,
    /// Total data size in bytes.
    /// The size identifies the last chunk, which can be shorter than `CHUNK_SIZE`.
    pub data_size: Option<u64>,
    /// The chunk proof: the sibling hashes from the chunk to the data tree
    /// root, then the size witness (data tree spec §5)
    pub data_path: Option<Base64>,
    /// Raw bytes to be stored, should be CHUNK_SIZE in length unless it is the
    /// last chunk in the transaction
    pub bytes: Option<Base64>,
    /// the partition relative chunk offset
    pub partition_relative_offset: Option<PartitionChunkOffset>,
    /// the Address used to pack this chunk
    // #[serde(with = "option_address_base58_stringify")]
    pub packing_address: Option<IrysAddress>,
    // Index of the chunk in the transaction starting with 0
    pub tx_offset: Option<TxChunkOffset>,
    /// The hash of the partition containing this chunk
    pub partition_hash: Option<PartitionHash>,
    /// Packing that produced the bytes, when this partial is a packed chunk.
    pub packing: Option<PartitionPacking>,
}

impl PartialChunk {
    /// Check if this partial chunk has enough fields populated to become an unpacked chunk
    pub fn is_full_unpacked_chunk(&self) -> bool {
        self.data_tree_root.is_some()
            && self.data_size.is_some()
            && self.data_path.is_some()
            && self.bytes.is_some()
            && self.tx_offset.is_some()
    }

    pub fn is_full_packed_chunk(&self) -> bool {
        self.is_full_unpacked_chunk()
            && self.packing_address.is_some()
            && self.partition_relative_offset.is_some()
            && self.partition_hash.is_some()
            && self.packing.is_some()
    }
}

impl TryInto<UnpackedChunk> for PartialChunk {
    type Error = eyre::Error;

    fn try_into(self) -> Result<UnpackedChunk, Self::Error> {
        let err_fn = |s: &str| {
            eyre!(
                "Partial chunk is missing required field {} for UnpackedChunk",
                s
            )
        };

        Ok(UnpackedChunk {
            data_tree_root: self.data_tree_root.ok_or(err_fn("data_root"))?,
            data_size: self.data_size.ok_or(err_fn("data_size"))?,
            data_path: self.data_path.ok_or(err_fn("data_path"))?,
            bytes: self.bytes.ok_or(err_fn("bytes"))?,
            tx_offset: self.tx_offset.ok_or(err_fn("tx_offset"))?,
        })
    }
}

impl TryInto<PackedChunk> for PartialChunk {
    type Error = eyre::Error;

    fn try_into(self) -> Result<PackedChunk, Self::Error> {
        let err_fn = |s: &str| {
            eyre!(
                "Partial chunk is missing required field {} for PackedChunk",
                s
            )
        };

        Ok(PackedChunk {
            data_tree_root: self.data_tree_root.ok_or(err_fn("data_root"))?,
            data_size: self.data_size.ok_or(err_fn("data_size"))?,
            data_path: self.data_path.ok_or(err_fn("data_path"))?,
            bytes: self.bytes.ok_or(err_fn("bytes"))?,
            tx_offset: self.tx_offset.ok_or(err_fn("tx_offset"))?,
            packing_address: self.packing_address.ok_or(err_fn("packing_address"))?,
            partition_offset: self
                .partition_relative_offset
                .ok_or(err_fn("partition_relative_offset"))?,
            partition_hash: self.partition_hash.ok_or(err_fn("partition_hash"))?,
            packing: self.packing.ok_or(err_fn("packing"))?,
        })
    }
}

// #[test]
// fn chunk_json() {
//     let chunk = PackedChunk::for_test(PartitionPacking::Sha256Matrix { iterations: 1 });
//     println!("{:?}", serde_json::to_string_pretty(&chunk));
//     let wrapped = ChunkFormat::Packed(chunk);
//     println!("{:?}", serde_json::to_string_pretty(&wrapped));
// }

/// An (unpacked) chunk's raw bytes
/// this type is unsized (i.e not a [u8; N]) as chunks can have variable sizes
/// either for testing or due to it being the last unpadded chunk
pub type ChunkBytes = Vec<u8>;

/// sha256(chunk_data_path). Not chunk identity (see `ChunkKey`): the submodule index
/// uses it only to store identical proof bytes once.
pub type ChunkPathHash = H256;

/// The offset of the chunk relative to the first (0th) chunk of the data tree
#[derive(
    Default,
    Debug,
    Serialize,
    Deserialize,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Add,
    From,
    Into,
)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
pub struct TxChunkOffset(pub u32);
impl TxChunkOffset {
    pub fn from_be_bytes(bytes: [u8; 4]) -> Self {
        Self(u32::from_be_bytes(bytes))
    }
}

/// Fixed four bytes, big-endian, so a struct that derives `Compact` reads it
/// without a length.
impl Compact for TxChunkOffset {
    fn to_compact<B>(&self, buf: &mut B) -> usize
    where
        B: bytes::BufMut + AsMut<[u8]>,
    {
        buf.put_u32(self.0);
        4
    }

    fn from_compact(mut buf: &[u8], _len: usize) -> (Self, &[u8]) {
        use bytes::Buf as _;
        let value = buf.get_u32();
        (Self(value), buf)
    }
}

impl Hash for TxChunkOffset {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl Deref for TxChunkOffset {
    type Target = u32;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl DerefMut for TxChunkOffset {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl From<LedgerChunkOffset> for TxChunkOffset {
    fn from(ledger: LedgerChunkOffset) -> Self {
        Self::from(*ledger)
    }
}

impl From<u64> for TxChunkOffset {
    fn from(value: u64) -> Self {
        Self(value as u32)
    }
}
impl From<i32> for TxChunkOffset {
    fn from(value: i32) -> Self {
        Self(value.try_into().unwrap())
    }
}
impl From<RelativeChunkOffset> for TxChunkOffset {
    fn from(value: RelativeChunkOffset) -> Self {
        Self::from(*value)
    }
}

impl fmt::Display for TxChunkOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// the Block relative chunk offset
#[derive(
    Default, Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, From, Into,
)]
pub struct BlockChunkOffset(u64);

/// Used to track chunk offset ranges that span storage modules
///  a negative offset means the range began in a prior partition/storage module
#[derive(
    Default,
    Debug,
    Serialize,
    Deserialize,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Add,
    From,
    Into,
    Compact,
)]
pub struct RelativeChunkOffset(pub i32);

impl Deref for RelativeChunkOffset {
    type Target = i32;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl DerefMut for RelativeChunkOffset {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl RelativeChunkOffset {
    pub fn from_be_bytes(bytes: [u8; 4]) -> Self {
        Self(i32::from_be_bytes(bytes))
    }
}

impl Add<i32> for RelativeChunkOffset {
    type Output = Self;

    fn add(self, rhs: i32) -> Self::Output {
        Self(self.0 + rhs)
    }
}

impl fmt::Display for RelativeChunkOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl TryFrom<RelativeChunkOffset> for u32 {
    type Error = &'static str;

    fn try_from(offset: RelativeChunkOffset) -> Result<Self, Self::Error> {
        if offset.0 >= 0 {
            Ok(offset.0 as Self)
        } else {
            Err("Cannot convert negative RelativeChunkOffset to u32")
        }
    }
}

/// A chunks's data path
pub type ChunkDataPath = Vec<u8>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::partition_packing::PartitionPacking;

    fn chunk_packed_at_seven() -> PackedChunk {
        PackedChunk::for_test(PartitionPacking::Sha256Matrix { iterations: 7 })
    }

    #[test]
    fn packed_chunk_json_carries_packing_fields() {
        let chunk = chunk_packed_at_seven();
        let json = serde_json::to_value(ChunkFormat::Packed(chunk.clone())).unwrap();
        assert_eq!(json["packingFormat"], "sha256Matrix");
        assert_eq!(json["packingIterations"], 7);
        assert!(json.get("packing").is_none());
        assert_eq!(
            serde_json::from_value::<ChunkFormat>(json).unwrap(),
            ChunkFormat::Packed(chunk)
        );
    }

    #[test]
    fn packed_chunk_without_format_reads_sha256_matrix() {
        let chunk = chunk_packed_at_seven();
        let mut json = serde_json::to_value(ChunkFormat::Packed(chunk)).unwrap();
        json.as_object_mut().unwrap().remove("packingFormat");
        let ChunkFormat::Packed(read) = serde_json::from_value(json).unwrap() else {
            panic!("expected a packed chunk");
        };
        assert_eq!(
            read.packing,
            PartitionPacking::Sha256Matrix { iterations: 7 }
        );
    }

    #[test]
    fn packed_chunk_without_iterations_is_rejected() {
        let chunk = chunk_packed_at_seven();
        let mut json = serde_json::to_value(ChunkFormat::Packed(chunk)).unwrap();
        json.as_object_mut().unwrap().remove("packingIterations");
        assert!(serde_json::from_value::<ChunkFormat>(json.clone()).is_err());
        json["packingIterations"] = serde_json::json!(0);
        assert!(serde_json::from_value::<ChunkFormat>(json).is_err());
    }

    #[test]
    fn packed_chunk_unknown_format_is_rejected() {
        let chunk = chunk_packed_at_seven();
        let mut json = serde_json::to_value(ChunkFormat::Packed(chunk)).unwrap();
        json["packingFormat"] = serde_json::json!("vde");
        assert!(serde_json::from_value::<ChunkFormat>(json).is_err());
    }

    mod offset_validation {
        use super::*;
        use rstest::rstest;

        const CHUNK_SIZE: u64 = 256 * 1024;

        #[rstest]
        #[case(0, None)]
        #[case(1000, Some(0))]
        #[case(CHUNK_SIZE * 10, Some(9))]
        #[case(CHUNK_SIZE * 10 + CHUNK_SIZE / 2, Some(10))]
        fn max_valid_offset_cases(#[case] data_size: u64, #[case] expected: Option<u64>) {
            let chunk = UnpackedChunk {
                data_size,
                ..Default::default()
            };
            assert_eq!(chunk.max_valid_offset(CHUNK_SIZE), expected);
        }

        #[rstest]
        #[case(0, 0, true)]
        #[case(0, 1, false)]
        #[case(1000, 0, true)]
        #[case(1000, 1, false)]
        #[case(CHUNK_SIZE * 10, 0, true)]
        #[case(CHUNK_SIZE * 10, 9, true)]
        #[case(CHUNK_SIZE * 10, 10, false)]
        #[case(CHUNK_SIZE * 10, u32::MAX, false)]
        #[case(CHUNK_SIZE * 2 + CHUNK_SIZE / 2, 0, true)]
        #[case(CHUNK_SIZE * 2 + CHUNK_SIZE / 2, 2, true)]
        #[case(CHUNK_SIZE * 2 + CHUNK_SIZE / 2, 3, false)]
        fn is_valid_offset_cases(
            #[case] data_size: u64,
            #[case] tx_offset: u32,
            #[case] expected: bool,
        ) {
            let chunk = UnpackedChunk {
                data_size,
                tx_offset: TxChunkOffset(tx_offset),
                ..Default::default()
            };
            assert_eq!(chunk.is_valid_offset(CHUNK_SIZE), expected);
        }

        #[rstest]
        #[case(1000, 5, None)]
        #[case(CHUNK_SIZE * 3, 0, Some(CHUNK_SIZE - 1))]
        #[case(CHUNK_SIZE * 3, 2, Some(CHUNK_SIZE * 3 - 1))]
        #[case(0, 0, Some(0))]
        fn end_byte_offset_checked_cases(
            #[case] data_size: u64,
            #[case] tx_offset: u32,
            #[case] expected: Option<u64>,
        ) {
            let chunk = UnpackedChunk {
                data_size,
                tx_offset: TxChunkOffset(tx_offset),
                ..Default::default()
            };
            assert_eq!(chunk.end_byte_offset_checked(CHUNK_SIZE), expected);
        }
    }

    #[test]
    fn chunk_json_keeps_the_data_root_key() {
        let root = DataTreeRoot(H256::from([5_u8; 32]));
        let unpacked = UnpackedChunk {
            data_tree_root: root,
            ..Default::default()
        };
        let json = serde_json::to_value(&unpacked).unwrap();
        assert_eq!(json["dataRoot"], serde_json::to_value(root.0).unwrap());
        assert!(json.get("dataTreeRoot").is_none());

        let packed = PackedChunk {
            data_tree_root: root,
            ..PackedChunk::for_test(PartitionPacking::Sha256Matrix { iterations: 1 })
        };
        let json = serde_json::to_value(&packed).unwrap();
        assert_eq!(json["dataRoot"], serde_json::to_value(root.0).unwrap());

        let partial = PartialChunk {
            data_tree_root: Some(root),
            ..Default::default()
        };
        let json = serde_json::to_value(&partial).unwrap();
        assert_eq!(json["data_root"], serde_json::to_value(root.0).unwrap());
    }
}
