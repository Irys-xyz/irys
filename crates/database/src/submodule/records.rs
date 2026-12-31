//! RocksDB v1 records.
//!
//! One fixed big-endian layout. No SCALE and no Compact. A row belongs to
//! one placement: the data-commitment point key is removed in the same batch as
//! its interval.

use std::collections::BTreeMap;

use irys_types::{DataCommitment, H256, PartitionChunkOffset};

use super::tables::OffsetMeta;

/// Format byte at the end of a RocksDB v1 offset value.
const OFFSET_META_FORMAT: u8 = 1;
/// The value begins with a data proof.
const OFFSET_FLAG_HAS_PROOF: u8 = 0x01;
/// The trailer contains the CRC32C of the packed chunk.
const OFFSET_FLAG_CRC_PRESENT: u8 = 0x02;

/// Encode one offset row: proof bytes (when stored), then a trailer of the
/// CRC32C (little-endian, when the flag is set), the flags byte, and
/// [`OFFSET_META_FORMAT`]. A stored CRC of zero is a real checksum; unknown
/// is the flag being unset. The proof is a data tree v2 chunk path:
/// `be32(c) ‖ R_c`, then the sibling hashes. A one-chunk upload's path is
/// 36 bytes. The encoder stores the bytes it is given.
///
/// The trailer follows the proof so LZ4 sees the upper siblings that
/// neighbouring proofs share. A measured checksum prefix costs more bytes
/// on that shape. The measurement predates the 36-byte prefix. Values are
/// length-delimited, so the format byte can sit last. The schema marker
/// names the layout.
pub fn encode_offset_meta(meta: &OffsetMeta) -> eyre::Result<Vec<u8>> {
    let proof = meta.proof.as_deref().unwrap_or(&[]);
    let has_proof = meta.proof.is_some();
    let has_crc = meta.crc.is_some();
    if !has_proof && !has_crc {
        eyre::bail!("offset row needs a proof or a checksum");
    }
    if has_proof && proof.is_empty() {
        eyre::bail!("offset row proof is empty");
    }
    let mut out = Vec::with_capacity(proof.len() + 6);
    if has_proof {
        out.extend_from_slice(proof);
    }
    let mut flags = 0_u8;
    if has_proof {
        flags |= OFFSET_FLAG_HAS_PROOF;
    }
    if let Some(crc) = meta.crc {
        flags |= OFFSET_FLAG_CRC_PRESENT;
        out.extend_from_slice(&crc.to_le_bytes());
    }
    out.push(flags);
    out.push(OFFSET_META_FORMAT);
    Ok(out)
}

/// Validate and slice one RocksDB v1 offset value without allocating.
fn parse_offset_meta_parts(bytes: &[u8]) -> eyre::Result<(Option<u32>, Option<&[u8]>)> {
    if bytes.len() < 2 {
        eyre::bail!("offset row is {} bytes", bytes.len());
    }
    let format = bytes[bytes.len() - 1];
    if format != OFFSET_META_FORMAT {
        eyre::bail!("offset row format {format} is not {OFFSET_META_FORMAT}");
    }
    let flags = bytes[bytes.len() - 2];
    if flags & !(OFFSET_FLAG_HAS_PROOF | OFFSET_FLAG_CRC_PRESENT) != 0 {
        eyre::bail!("offset row flags {flags:#x} are not known");
    }
    let has_proof = flags & OFFSET_FLAG_HAS_PROOF != 0;
    let has_crc = flags & OFFSET_FLAG_CRC_PRESENT != 0;
    if !has_proof && !has_crc {
        eyre::bail!("offset row has neither a proof nor a checksum");
    }
    let mut head = bytes.len() - 2;
    let crc = if has_crc {
        if head < 4 {
            eyre::bail!("offset row checksum is truncated");
        }
        head -= 4;
        let mut word = [0_u8; 4];
        word.copy_from_slice(&bytes[head..head + 4]);
        Some(u32::from_le_bytes(word))
    } else {
        None
    };
    let proof = if has_proof {
        if head == 0 {
            eyre::bail!("offset row proof is empty");
        }
        Some(&bytes[..head])
    } else if head != 0 {
        eyre::bail!("offset row has {head} bytes before a checksum-only trailer");
    } else {
        None
    };
    Ok((crc, proof))
}

/// Validate one RocksDB v1 offset value in place without copying proof bytes.
pub(super) fn validate_offset_meta(bytes: &[u8]) -> eyre::Result<()> {
    parse_offset_meta_parts(bytes).map(|_| ())
}

/// Decode one RocksDB v1 offset value.
pub fn decode_offset_meta(bytes: &[u8]) -> eyre::Result<OffsetMeta> {
    let (crc, proof) = parse_offset_meta_parts(bytes)?;
    Ok(OffsetMeta {
        crc,
        proof: proof.map(<[u8]>::to_vec),
    })
}

/// Stored chunk-type interval label in the dedicated RocksDB `ChunkIntervals` family.
///
/// Key layout: `start offset (u32 BE)` = 4 bytes.
/// Value layout: `end offset (u32 BE) | chunk_type (u8)` = 5 bytes.
pub(super) const CHUNK_INTERVAL_KEY_LEN: usize = 4;
pub(super) const CHUNK_INTERVAL_VAL_LEN: usize = 5;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkIntervalType {
    Uninitialized = 0,
    Entropy = 1,
    Data = 2,
    Interrupted = 3,
}

impl ChunkIntervalType {
    pub fn from_byte(byte: u8) -> eyre::Result<Self> {
        match byte {
            0 => Ok(Self::Uninitialized),
            1 => Ok(Self::Entropy),
            2 => Ok(Self::Data),
            3 => Ok(Self::Interrupted),
            _ => eyre::bail!("unknown chunk interval type byte {byte}"),
        }
    }
}

/// Inclusive chunk-type interval stored in a submodule's RocksDB index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChunkIntervalRow {
    pub start: PartitionChunkOffset,
    pub end: PartitionChunkOffset,
    pub chunk_type: ChunkIntervalType,
}

pub(super) fn chunk_interval_key(start: u32) -> [u8; CHUNK_INTERVAL_KEY_LEN] {
    start.to_be_bytes()
}

pub(super) fn decode_chunk_interval_key(bytes: &[u8]) -> eyre::Result<u32> {
    let arr: [u8; CHUNK_INTERVAL_KEY_LEN] = bytes
        .try_into()
        .map_err(|_| eyre::eyre!("invalid chunk interval key of {} bytes", bytes.len()))?;
    Ok(u32::from_be_bytes(arr))
}

pub(super) fn encode_chunk_interval_value(
    end: u32,
    chunk_type: ChunkIntervalType,
) -> [u8; CHUNK_INTERVAL_VAL_LEN] {
    let mut out = [0_u8; CHUNK_INTERVAL_VAL_LEN];
    out[0..4].copy_from_slice(&end.to_be_bytes());
    out[4] = chunk_type as u8;
    out
}

pub(super) fn decode_chunk_interval_value(bytes: &[u8]) -> eyre::Result<(u32, ChunkIntervalType)> {
    if bytes.len() != CHUNK_INTERVAL_VAL_LEN {
        eyre::bail!(
            "chunk interval value is {} bytes, expected {CHUNK_INTERVAL_VAL_LEN}",
            bytes.len()
        );
    }
    let end = u32::from_be_bytes(bytes[0..4].try_into().expect("4"));
    let chunk_type = ChunkIntervalType::from_byte(bytes[4])?;
    Ok((end, chunk_type))
}

/// Decode a `ChunkIntervals` key/value pair and reject inverted ranges (`start > end`).
pub(super) fn decode_chunk_interval_row(
    key: &[u8],
    value: &[u8],
) -> eyre::Result<ChunkIntervalRow> {
    let start = decode_chunk_interval_key(key)?;
    let (end, chunk_type) = decode_chunk_interval_value(value)?;
    if start > end {
        eyre::bail!("inverted chunk interval [{start}, {end}]");
    }
    Ok(ChunkIntervalRow {
        start: PartitionChunkOffset(start),
        end: PartitionChunkOffset(end),
        chunk_type,
    })
}

/// Enforce strictly increasing, disjoint chunk intervals on an ordered scan.
pub(super) fn check_chunk_interval_order(
    prev_end: &mut Option<u32>,
    row: ChunkIntervalRow,
) -> eyre::Result<()> {
    if let Some(prev) = *prev_end
        && row.start.0 <= prev
    {
        eyre::bail!(
            "overlapping or out-of-order chunk interval [{}, {}] after end {prev}",
            row.start.0,
            row.end.0
        );
    }
    *prev_end = Some(row.end.0);
    Ok(())
}

/// Decode a `ChunkIntervals` row and enforce strictly increasing, disjoint order.
pub(super) fn decode_ordered_chunk_interval(
    prev_end: &mut Option<u32>,
    key: &[u8],
    value: &[u8],
) -> eyre::Result<ChunkIntervalRow> {
    let row = decode_chunk_interval_row(key, value)?;
    check_chunk_interval_order(prev_end, row)?;
    Ok(row)
}

/// Validate that `rows` contains no inverted, duplicate-start, or overlapping
/// intervals, then sort and coalesce adjacent equal-type runs.
pub(super) fn validate_and_coalesce_chunk_intervals(
    mut rows: Vec<ChunkIntervalRow>,
) -> eyre::Result<Vec<ChunkIntervalRow>> {
    for row in &rows {
        if row.start > row.end {
            eyre::bail!("inverted chunk interval [{}, {}]", row.start.0, row.end.0);
        }
    }
    rows.sort_by_key(|row| (row.start.0, row.end.0));
    let mut merged: Vec<ChunkIntervalRow> = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(prev) = merged.last_mut() {
            if row.start == prev.start {
                eyre::bail!("duplicate chunk interval start {}", row.start.0);
            }
            if row.start <= prev.end {
                eyre::bail!(
                    "overlapping chunk intervals [{}, {}] and [{}, {}]",
                    prev.start.0,
                    prev.end.0,
                    row.start.0,
                    row.end.0
                );
            }
            if prev.chunk_type == row.chunk_type && prev.end.0.checked_add(1) == Some(row.start.0) {
                prev.end = row.end;
                continue;
            }
        }
        merged.push(row);
    }
    Ok(merged)
}

/// Apply `(start, end, chunk_type)` replacements over `existing`, coalesce
/// adjacent equal-type runs, and return `(delete_starts, put_rows)`.
///
/// Runs in `O((E + U) log(E + U))` via an ordered disjoint interval map: each
/// update splits or evicts only the intervals it overlaps, then a single linear
/// pass coalesces touching equal-type runs and diffs against `existing`.
pub(super) fn plan_chunk_intervals(
    existing: &[ChunkIntervalRow],
    updates: &[(u32, u32, ChunkIntervalType)],
) -> (Vec<u32>, Vec<ChunkIntervalRow>) {
    let mut current: BTreeMap<u32, (u32, ChunkIntervalType)> = BTreeMap::new();
    for row in existing {
        if row.start <= row.end {
            current.insert(row.start.0, (row.end.0, row.chunk_type));
        }
    }
    let mut to_remove = Vec::new();
    for &(start, end, chunk_type) in updates {
        if start > end {
            continue;
        }
        to_remove.clear();
        if let Some((&r_start, &(r_end, _))) = current.range(..=start).next_back()
            && r_end >= start
        {
            to_remove.push(r_start);
        }
        for (&r_start, _) in current.range(start..=end) {
            if to_remove.last() != Some(&r_start) {
                to_remove.push(r_start);
            }
        }
        let mut left_remnant = None;
        let mut right_remnant = None;
        for r_start in to_remove.drain(..) {
            let (r_end, r_type) = current.remove(&r_start).expect("collected key exists");
            if r_start < start {
                left_remnant = Some((r_start, start - 1, r_type));
            }
            if r_end > end {
                right_remnant = Some((end + 1, r_end, r_type));
            }
        }
        if let Some((ls, le, lt)) = left_remnant {
            current.insert(ls, (le, lt));
        }
        if let Some((rs, re, rt)) = right_remnant {
            current.insert(rs, (re, rt));
        }
        current.insert(start, (end, chunk_type));
    }

    let mut merged: Vec<ChunkIntervalRow> = Vec::with_capacity(current.len());
    for (start, (end, chunk_type)) in current {
        let row = ChunkIntervalRow {
            start: PartitionChunkOffset(start),
            end: PartitionChunkOffset(end),
            chunk_type,
        };
        if let Some(prev) = merged.last_mut()
            && prev.chunk_type == row.chunk_type
            && prev.end.0.checked_add(1) == Some(row.start.0)
        {
            prev.end = row.end;
            continue;
        }
        merged.push(row);
    }

    let mut old: BTreeMap<u32, ChunkIntervalRow> =
        existing.iter().map(|row| (row.start.0, *row)).collect();
    let mut put = Vec::new();
    for row in merged {
        match old.remove(&row.start.0) {
            Some(previous) if previous == row => {}
            Some(_) | None => put.push(row),
        }
    }
    let delete: Vec<u32> = old.into_keys().collect();
    (delete, put)
}

pub(super) fn finish_placement_plan(
    existing: &[PlacementSpan],
    kept: Vec<PlacementSpan>,
) -> (Vec<u32>, Vec<PlacementSpan>) {
    let merged = merge_adjacent(kept);
    diff(existing, &merged)
}

/// Fixed placement fields (64 bytes), then the `data_commitment` (32 bytes).
pub(super) const PLACEMENT_LEN: usize = 96;
pub(super) const DATA_ROOT_KEY_LEN: usize = 36;
/// End, tx start and `data_size` (16 bytes), then the data tree root (32 bytes).
pub(super) const DATA_ROOT_VALUE_LEN: usize = 48;
/// Stored when the writer did not name a ledger, a height, or a tx index.
pub(super) const UNSET_U32: u32 = u32::MAX;
pub(super) const UNSET_U64: u64 = u64::MAX;
/// A zero root is legal in a signed header; a zero commitment marks no placement.
const ABSENT_DATA_COMMITMENT: [u8; 32] = [0; 32];

/// Locator copied onto intervals assigned after a RocksDB v1 open sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PlacementOrigin {
    pub ledger: u32,
    pub block_height: u64,
    pub tx_index: u32,
}

/// Inclusive placement stored under its start offset.
///
/// `data_root` is the tx's data tree root, from its tx leaf binding.
/// `data_commitment` keys the placement's data-commitment row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PlacementRecord {
    pub end: u32,
    pub data_root: [u8; 32],
    pub tx_start: i32,
    pub data_size: u64,
    pub ledger: u32,
    pub block_height: u64,
    pub tx_index: u32,
    pub data_commitment: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PlacementSpan {
    pub start: u32,
    pub value: PlacementRecord,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DataRootPlacement {
    pub end: u32,
    pub tx_start: i32,
    pub data_size: u64,
    pub data_root: [u8; 32],
}

impl From<PlacementRecord> for DataRootPlacement {
    fn from(record: PlacementRecord) -> Self {
        Self {
            end: record.end,
            tx_start: record.tx_start,
            data_size: record.data_size,
            data_root: record.data_root,
        }
    }
}

pub(super) fn encode_placement(value: &PlacementRecord) -> [u8; PLACEMENT_LEN] {
    let mut out = [0_u8; PLACEMENT_LEN];
    out[0..4].copy_from_slice(&value.end.to_be_bytes());
    out[4..36].copy_from_slice(&value.data_root);
    out[36..40].copy_from_slice(&value.tx_start.to_be_bytes());
    out[40..48].copy_from_slice(&value.data_size.to_be_bytes());
    out[48..52].copy_from_slice(&value.ledger.to_be_bytes());
    out[52..60].copy_from_slice(&value.block_height.to_be_bytes());
    out[60..64].copy_from_slice(&value.tx_index.to_be_bytes());
    out[64..96].copy_from_slice(&value.data_commitment);
    out
}

pub(super) fn decode_placement(bytes: &[u8]) -> eyre::Result<PlacementRecord> {
    if bytes.len() != PLACEMENT_LEN {
        eyre::bail!(
            "placement interval value is {} bytes, expected {PLACEMENT_LEN}",
            bytes.len()
        );
    }
    Ok(PlacementRecord {
        end: u32::from_be_bytes(bytes[0..4].try_into().expect("4")),
        data_root: bytes[4..36].try_into().expect("32"),
        tx_start: i32::from_be_bytes(bytes[36..40].try_into().expect("4")),
        data_size: u64::from_be_bytes(bytes[40..48].try_into().expect("8")),
        ledger: u32::from_be_bytes(bytes[48..52].try_into().expect("4")),
        block_height: u64::from_be_bytes(bytes[52..60].try_into().expect("8")),
        tx_index: u32::from_be_bytes(bytes[60..64].try_into().expect("4")),
        data_commitment: bytes[64..96].try_into().expect("32"),
    })
}

/// Data-commitment row key: the placement's `data_commitment`, then its start.
pub(super) fn data_root_key(
    data_commitment: &DataCommitment,
    start: u32,
) -> [u8; DATA_ROOT_KEY_LEN] {
    let mut key = [0_u8; DATA_ROOT_KEY_LEN];
    key[..32].copy_from_slice(&data_commitment.0.0);
    key[32..].copy_from_slice(&start.to_be_bytes());
    key
}

pub(super) fn decode_data_root_key(bytes: &[u8]) -> eyre::Result<(DataCommitment, u32)> {
    if bytes.len() != DATA_ROOT_KEY_LEN {
        eyre::bail!(
            "data-root placement key is {} bytes, expected {DATA_ROOT_KEY_LEN}",
            bytes.len()
        );
    }
    let mut commitment = [0_u8; 32];
    commitment.copy_from_slice(&bytes[..32]);
    let start = u32::from_be_bytes(bytes[32..].try_into().expect("4"));
    Ok((DataCommitment(H256(commitment)), start))
}

pub(super) fn encode_data_root(value: &DataRootPlacement) -> [u8; DATA_ROOT_VALUE_LEN] {
    let mut out = [0_u8; DATA_ROOT_VALUE_LEN];
    out[0..4].copy_from_slice(&value.end.to_be_bytes());
    out[4..8].copy_from_slice(&value.tx_start.to_be_bytes());
    out[8..16].copy_from_slice(&value.data_size.to_be_bytes());
    out[16..48].copy_from_slice(&value.data_root);
    out
}

pub(super) fn decode_data_root(bytes: &[u8]) -> eyre::Result<DataRootPlacement> {
    if bytes.len() != DATA_ROOT_VALUE_LEN {
        eyre::bail!(
            "data-root placement value is {} bytes, expected {DATA_ROOT_VALUE_LEN}",
            bytes.len()
        );
    }
    Ok(DataRootPlacement {
        end: u32::from_be_bytes(bytes[0..4].try_into().expect("4")),
        tx_start: i32::from_be_bytes(bytes[4..8].try_into().expect("4")),
        data_size: u64::from_be_bytes(bytes[8..16].try_into().expect("8")),
        data_root: bytes[16..48].try_into().expect("32"),
    })
}

pub(super) fn fresh_placement(
    end: u32,
    data_root: H256,
    data_commitment: DataCommitment,
    origin: Option<PlacementOrigin>,
) -> PlacementRecord {
    let (ledger, block_height, tx_index) = match origin {
        Some(origin) => (origin.ledger, origin.block_height, origin.tx_index),
        None => (UNSET_U32, UNSET_U64, UNSET_U32),
    };
    PlacementRecord {
        end,
        data_root: data_root.0,
        tx_start: 0,
        data_size: 0,
        ledger,
        block_height,
        tx_index,
        data_commitment: data_commitment.0.0,
    }
}

/// A placement still waiting for its `DataRootInfo` in this batch.
pub(super) fn awaits_info(value: &PlacementRecord) -> bool {
    value.tx_start == 0 && value.data_size == 0 && value.data_commitment != ABSENT_DATA_COMMITMENT
}

pub(super) fn same_identity(left: &PlacementRecord, right: &PlacementRecord) -> bool {
    left.data_root == right.data_root
        && left.data_commitment == right.data_commitment
        && left.tx_start == right.tx_start
        && left.data_size == right.data_size
        && left.ledger == right.ledger
        && left.block_height == right.block_height
        && left.tx_index == right.tx_index
        && left.data_commitment != ABSENT_DATA_COMMITMENT
}

/// Split, replace, and merge so `[start, end]` has `next`.
///
/// `None` removes coverage. Fragments keep the parent record. Adjacent rows
/// merge when every identity field matches. An all-zero data commitment does
/// not merge: the caller did not name a placement.
pub(super) fn plan_placement(
    existing: &[PlacementSpan],
    start: u32,
    end: u32,
    next: Option<PlacementRecord>,
) -> (Vec<u32>, Vec<PlacementSpan>) {
    if start > end {
        return (Vec::new(), Vec::new());
    }
    let mut kept = Vec::new();
    for row in existing {
        if row.value.end < start || row.start > end {
            kept.push(*row);
            continue;
        }
        if row.start < start {
            let mut left = *row;
            left.value.end = start - 1;
            kept.push(left);
        }
        if row.value.end > end {
            let mut right = *row;
            right.start = end + 1;
            kept.push(right);
        }
    }
    if let Some(mut value) = next {
        value.end = end;
        kept.push(PlacementSpan { start, value });
    }
    finish_placement_plan(existing, kept)
}

fn merge_adjacent(mut rows: Vec<PlacementSpan>) -> Vec<PlacementSpan> {
    rows.sort_by_key(|row| row.start);
    let mut out: Vec<PlacementSpan> = Vec::new();
    for row in rows {
        if let Some(prev) = out.last_mut()
            && same_identity(&prev.value, &row.value)
            && prev.value.end.checked_add(1) == Some(row.start)
        {
            prev.value.end = row.value.end;
            continue;
        }
        out.push(row);
    }
    out
}

#[cfg(test)]
thread_local! {
    static DIFF_MERGED_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_diff_merged_rows() {
    DIFF_MERGED_ROWS.with(|cell| cell.set(0));
}

#[cfg(test)]
fn diff_merged_rows() -> usize {
    DIFF_MERGED_ROWS.with(std::cell::Cell::get)
}

#[cfg(test)]
fn note_diff_merged_row() {
    DIFF_MERGED_ROWS.with(|cell| cell.set(cell.get().saturating_add(1)));
}

fn diff(existing: &[PlacementSpan], merged: &[PlacementSpan]) -> (Vec<u32>, Vec<PlacementSpan>) {
    let mut old: BTreeMap<u32, &PlacementSpan> =
        existing.iter().map(|row| (row.start, row)).collect();
    let mut put = Vec::new();
    for row in merged {
        #[cfg(test)]
        note_diff_merged_row();
        match old.remove(&row.start) {
            Some(previous) if previous.value == row.value => {}
            Some(_) | None => put.push(*row),
        }
    }
    let delete: Vec<u32> = old.into_keys().collect();
    put.sort_by_key(|row| row.start);
    (delete, put)
}

pub(super) fn optional_u32(value: u32) -> Option<u32> {
    (value != UNSET_U32).then_some(value)
}

pub(super) fn optional_u64(value: u64) -> Option<u64> {
    (value != UNSET_U64).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offset_meta_round_trip_keeps_the_proof_as_a_prefix() {
        let proof = vec![0x11_u8; 80];
        let meta = OffsetMeta {
            crc: Some(0),
            proof: Some(proof.clone()),
        };
        let bytes = encode_offset_meta(&meta).unwrap();
        assert_eq!(&bytes[..proof.len()], proof.as_slice());
        assert_eq!(bytes[bytes.len() - 1], OFFSET_META_FORMAT);
        assert_eq!(
            bytes[bytes.len() - 2],
            OFFSET_FLAG_HAS_PROOF | OFFSET_FLAG_CRC_PRESENT
        );
        assert_eq!(decode_offset_meta(&bytes).unwrap(), meta);

        let crc_only = OffsetMeta {
            crc: Some(7),
            proof: None,
        };
        let only = encode_offset_meta(&crc_only).unwrap();
        assert_eq!(only.len(), 6);
        assert_eq!(decode_offset_meta(&only).unwrap(), crc_only);

        let proof_only = OffsetMeta {
            crc: None,
            proof: Some(b"proof".to_vec()),
        };
        assert_eq!(
            decode_offset_meta(&encode_offset_meta(&proof_only).unwrap()).unwrap(),
            proof_only
        );
        assert!(encode_offset_meta(&OffsetMeta::default()).is_err());
        assert!(decode_offset_meta(&[1, 0]).is_err());
        assert!(decode_offset_meta(&[OFFSET_FLAG_HAS_PROOF, OFFSET_META_FORMAT]).is_err());
    }

    fn placed(end: u32, byte: u8, size: u64) -> PlacementRecord {
        PlacementRecord {
            end,
            data_root: [byte; 32],
            tx_start: 0,
            data_size: size,
            ledger: 1,
            block_height: 4,
            tx_index: 2,
            data_commitment: [byte; 32],
        }
    }

    #[test]
    fn placement_bytes_round_trip() {
        let value = PlacementRecord {
            end: 9,
            data_root: [7; 32],
            tx_start: -3,
            data_size: 99,
            ledger: 20,
            block_height: 1_000,
            tx_index: 4,
            data_commitment: [8; 32],
        };
        assert_eq!(decode_placement(&encode_placement(&value)).unwrap(), value);
    }

    /// Two sizes of one root are two commitments: adjacent rows stay apart.
    #[test]
    fn a_different_data_commitment_does_not_merge() {
        let left = PlacementSpan {
            start: 0,
            value: placed(4, 1, 10),
        };
        let mut right = placed(0, 1, 10);
        right.data_commitment = [9; 32];
        let (_delete, put) = plan_placement(&[left], 5, 9, Some(right));
        assert_eq!(put.len(), 1);
        assert_eq!(put[0].start, 5);
    }

    #[test]
    fn adjacent_same_identity_is_one_interval() {
        let left = PlacementSpan {
            start: 0,
            value: placed(4, 1, 10),
        };
        let (delete, put) = plan_placement(&[left], 5, 9, Some(placed(0, 1, 10)));
        assert!(delete.is_empty());
        assert_eq!(put.len(), 1);
        assert_eq!(put[0].start, 0);
        assert_eq!(put[0].value.end, 9);
    }

    #[test]
    fn a_different_data_root_does_not_merge() {
        let left = PlacementSpan {
            start: 0,
            value: placed(4, 1, 10),
        };
        let (_delete, put) = plan_placement(&[left], 5, 9, Some(placed(0, 2, 10)));
        assert_eq!(put.len(), 1);
        assert_eq!(put[0].start, 5);
    }

    #[test]
    fn a_zero_root_is_a_real_placement_identity() {
        let mut value = placed(4, 1, 0);
        value.data_root = [0; 32];
        assert!(awaits_info(&value));

        value.data_size = 32;
        let left = PlacementSpan { start: 0, value };
        let (delete, put) = plan_placement(&[left], 5, 9, Some(value));
        assert!(delete.is_empty());
        assert_eq!(put.len(), 1);
        assert_eq!(put[0].start, 0);
        assert_eq!(put[0].value.end, 9);
    }

    #[test]
    fn a_zero_commitment_marks_an_absent_identity() {
        let mut value = placed(4, 1, 0);
        value.data_commitment = ABSENT_DATA_COMMITMENT;
        assert!(!awaits_info(&value));
        assert!(!same_identity(&value, &value));
    }

    #[test]
    fn plan_placement_stays_linear_in_fragment_count() {
        let n = 20_000_u32;
        let existing: Vec<_> = (0..n)
            .map(|i| PlacementSpan {
                start: i * 2,
                value: placed(i * 2, (i % 200) as u8, 32),
            })
            .collect();
        // A full wipe deletes every row, so this call does not walk the merge.
        let (delete, put) = plan_placement(&existing, 0, n * 2, None);
        assert_eq!(delete.len(), n as usize);
        assert!(put.is_empty());

        // The span sits past every point row. The merge keeps one row per
        // fragment, and each row matches the start already stored.
        // One step per merged row. A scan of every stored row for each
        // merged row counts n * n steps.
        let outside = n * 2 + 10;
        reset_diff_merged_rows();
        let started = std::time::Instant::now();
        let (delete, put) = plan_placement(&existing, outside, outside, None);
        let elapsed = started.elapsed();
        assert!(delete.is_empty());
        assert!(put.is_empty());
        assert_eq!(diff_merged_rows(), n as usize);
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "placement diff of {n} fragments took {elapsed:?}"
        );
    }

    fn apply_plan(
        existing: &[ChunkIntervalRow],
        delete: &[u32],
        put: &[ChunkIntervalRow],
    ) -> Vec<ChunkIntervalRow> {
        let mut map: BTreeMap<u32, ChunkIntervalRow> =
            existing.iter().map(|row| (row.start.0, *row)).collect();
        for start in delete {
            map.remove(start);
        }
        for row in put {
            map.insert(row.start.0, *row);
        }
        map.into_values().collect()
    }

    #[test]
    fn plan_chunk_intervals_handles_splits_overlaps_coalescing_and_u32_max() {
        let existing = vec![
            ChunkIntervalRow {
                start: PartitionChunkOffset(0),
                end: PartitionChunkOffset(10),
                chunk_type: ChunkIntervalType::Entropy,
            },
            ChunkIntervalRow {
                start: PartitionChunkOffset(11),
                end: PartitionChunkOffset(20),
                chunk_type: ChunkIntervalType::Data,
            },
            ChunkIntervalRow {
                start: PartitionChunkOffset(u32::MAX - 5),
                end: PartitionChunkOffset(u32::MAX),
                chunk_type: ChunkIntervalType::Entropy,
            },
        ];
        // Inverted update (ignored), middle split, out-of-order overlap, adjacent coalesce, u32::MAX touch.
        let updates = vec![
            (9, 4, ChunkIntervalType::Data),
            (3, 5, ChunkIntervalType::Interrupted),
            (8, 12, ChunkIntervalType::Data),
            (6, 7, ChunkIntervalType::Interrupted),
            (u32::MAX - 2, u32::MAX, ChunkIntervalType::Data),
            (u32::MAX - 3, u32::MAX - 3, ChunkIntervalType::Data),
        ];
        let (delete, put) = plan_chunk_intervals(&existing, &updates);
        let result = apply_plan(&existing, &delete, &put);
        assert_eq!(
            result,
            vec![
                ChunkIntervalRow {
                    start: PartitionChunkOffset(0),
                    end: PartitionChunkOffset(2),
                    chunk_type: ChunkIntervalType::Entropy,
                },
                ChunkIntervalRow {
                    start: PartitionChunkOffset(3),
                    end: PartitionChunkOffset(7),
                    chunk_type: ChunkIntervalType::Interrupted,
                },
                ChunkIntervalRow {
                    start: PartitionChunkOffset(8),
                    end: PartitionChunkOffset(20),
                    chunk_type: ChunkIntervalType::Data,
                },
                ChunkIntervalRow {
                    start: PartitionChunkOffset(u32::MAX - 5),
                    end: PartitionChunkOffset(u32::MAX - 4),
                    chunk_type: ChunkIntervalType::Entropy,
                },
                ChunkIntervalRow {
                    start: PartitionChunkOffset(u32::MAX - 3),
                    end: PartitionChunkOffset(u32::MAX),
                    chunk_type: ChunkIntervalType::Data,
                },
            ]
        );
    }

    #[test]
    fn plan_chunk_intervals_scales_subquadratically() {
        let n = 4_000_u32;
        let existing: Vec<ChunkIntervalRow> = (0..n)
            .map(|i| ChunkIntervalRow {
                start: PartitionChunkOffset(i * 2),
                end: PartitionChunkOffset(i * 2),
                chunk_type: ChunkIntervalType::Entropy,
            })
            .collect();
        let updates: Vec<(u32, u32, ChunkIntervalType)> = (0..n)
            .rev()
            .map(|i| (i * 2, i * 2 + 1, ChunkIntervalType::Data))
            .collect();
        let started = std::time::Instant::now();
        let (delete, put) = plan_chunk_intervals(&existing, &updates);
        let elapsed = started.elapsed();
        let result = apply_plan(&existing, &delete, &put);
        assert_eq!(
            result,
            vec![ChunkIntervalRow {
                start: PartitionChunkOffset(0),
                end: PartitionChunkOffset(n * 2 - 1),
                chunk_type: ChunkIntervalType::Data,
            }]
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "plan_chunk_intervals took {elapsed:?} for {n} updates"
        );
    }

    proptest::proptest! {
        #[test]
        fn plan_chunk_intervals_matches_pointwise_reference(
            init in proptest::collection::vec(0_u8..=4, 1..=64),
            updates in proptest::collection::vec((0_u32..64, 0_u32..64, 0_u8..4), 0..=32),
        ) {
            let byte_to_type = |b: u8| match b {
                0 => ChunkIntervalType::Uninitialized,
                1 => ChunkIntervalType::Entropy,
                2 => ChunkIntervalType::Data,
                _ => ChunkIntervalType::Interrupted,
            };
            let mut model: Vec<Option<ChunkIntervalType>> = init
                .iter()
                .map(|&b| (b < 4).then(|| byte_to_type(b)))
                .collect();
            let to_rows = |cells: &[Option<ChunkIntervalType>]| -> Vec<ChunkIntervalRow> {
                let mut rows: Vec<ChunkIntervalRow> = Vec::new();
                for (i, cell) in cells.iter().enumerate() {
                    let Some(ct) = *cell else { continue; };
                    let pos = u32::try_from(i).unwrap();
                    if let Some(last) = rows.last_mut()
                        && last.chunk_type == ct
                        && last.end.0 + 1 == pos
                    {
                        last.end = PartitionChunkOffset(pos);
                    } else {
                        rows.push(ChunkIntervalRow {
                            start: PartitionChunkOffset(pos),
                            end: PartitionChunkOffset(pos),
                            chunk_type: ct,
                        });
                    }
                }
                rows
            };
            let existing = to_rows(&model);
            let limit = u32::try_from(model.len()).unwrap();
            let mapped_updates: Vec<(u32, u32, ChunkIntervalType)> = updates
                .into_iter()
                .map(|(s, e, t)| (s % limit, e % limit, byte_to_type(t)))
                .collect();
            for &(s, e, ct) in &mapped_updates {
                if s <= e {
                    for cell in &mut model[s as usize..=e as usize] {
                        *cell = Some(ct);
                    }
                }
            }
            let (delete, put) = plan_chunk_intervals(&existing, &mapped_updates);
            let actual = apply_plan(&existing, &delete, &put);
            proptest::prop_assert_eq!(actual, to_rows(&model));
        }
    }
}
