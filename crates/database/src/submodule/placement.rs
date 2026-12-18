//! Schema v2 placement reads.
//!
//! A placement is the tx-path interval, the data root and data commitment
//! recovered from the stored path and its leaf binding, and the
//! [`DataRootInfo`] that covers the probe offset. The returned placement omits
//! the ledger, the block height, and the tx index. The leaf binding still
//! stores the ledger.

use eyre::eyre;
use irys_types::{
    DataCommitment, DataRoot, H256, PartitionChunkOffset, RelativeChunkOffset, data_tree::Geometry,
};

use super::interval::IntervalRow;
use super::store::SubmoduleRead;
use super::tables::{DataRootInfo, Placement, TxLeafBinding};

pub(super) fn read_placement_at<R: SubmoduleRead + ?Sized>(
    reader: &R,
    offset: PartitionChunkOffset,
    geometry: &Geometry,
) -> eyre::Result<Option<Placement>> {
    let Some(interval) = reader.tx_interval_at(offset)? else {
        return Ok(None);
    };
    placement_for(reader, &interval, offset, geometry)
}

pub(super) fn read_placements_in_range<R: SubmoduleRead + ?Sized>(
    reader: &R,
    start: PartitionChunkOffset,
    end: PartitionChunkOffset,
    geometry: &Geometry,
) -> eyre::Result<Vec<Placement>> {
    if start > end {
        return Ok(Vec::new());
    }
    let intervals = reader.tx_intervals_in_range(start, end)?;
    let mut out = Vec::with_capacity(intervals.len());
    for interval in intervals {
        out.extend(placements_for_interval(
            reader, &interval, start, end, geometry,
        )?);
    }
    Ok(out)
}

pub(super) fn read_placements_for_data_commitment<R: SubmoduleRead + ?Sized>(
    reader: &R,
    data_commitment: DataCommitment,
    geometry: &Geometry,
) -> eyre::Result<Vec<Placement>> {
    let Some(infos) = reader.get_data_root_infos_for_commitment(data_commitment)? else {
        return Ok(Vec::new());
    };
    let mut infos = infos.0;
    if infos.is_empty() {
        return Ok(Vec::new());
    }
    infos.sort_unstable();

    let mut out = Vec::new();
    let mut seen_starts = Vec::new();
    let mut missed = Vec::new();
    for info in &infos {
        let probe = probe_offset(info.start_offset);
        if let Some(found) = reader.placement_at(probe, geometry)?
            && found.data_commitment == data_commitment
            && found.tx_start_offset == info.start_offset
        {
            // A middle hole leaves a second segment with the same tx start.
            // The probe only sees the left one. `data_size` is bytes. Counting
            // those bytes as offsets covers every chunk of this info, because
            // a chunk is at least one byte.
            let spanned = reader.placements_in_range(probe, scan_end_for_info(info), geometry)?;
            for found in spanned {
                if found.data_commitment == data_commitment
                    && found.tx_start_offset == info.start_offset
                {
                    push_unique(&mut out, &mut seen_starts, found);
                }
            }
            continue;
        }
        // The interval starts after the probe when this submodule clipped the
        // tx, or a later write covered the probe offset.
        missed.push(info.start_offset);
    }
    if missed.is_empty() {
        return Ok(out);
    }

    let all = reader.placements_in_range(
        PartitionChunkOffset(0),
        PartitionChunkOffset(u32::MAX),
        geometry,
    )?;
    for start_offset in missed {
        for found in &all {
            if found.data_commitment == data_commitment && found.tx_start_offset == start_offset {
                push_unique(&mut out, &mut seen_starts, found.clone());
            }
        }
    }
    out.sort_by_key(|placement| placement.start);
    Ok(out)
}

fn push_unique(
    out: &mut Vec<Placement>,
    seen: &mut Vec<PartitionChunkOffset>,
    placement: Placement,
) {
    if seen.contains(&placement.start) {
        return;
    }
    seen.push(placement.start);
    out.push(placement);
}

fn probe_offset(start: RelativeChunkOffset) -> PartitionChunkOffset {
    if start.0 < 0 {
        PartitionChunkOffset(0)
    } else {
        PartitionChunkOffset(start.0 as u32)
    }
}

/// Last offset a one-byte chunk of this info could occupy.
fn scan_end_for_info(info: &DataRootInfo) -> PartitionChunkOffset {
    let start = probe_offset(info.start_offset).0;
    let extra = u32::try_from(info.data_size.saturating_sub(1)).unwrap_or(u32::MAX);
    PartitionChunkOffset(start.saturating_add(extra))
}

fn placement_for<R: SubmoduleRead + ?Sized>(
    reader: &R,
    interval: &IntervalRow,
    probe: PartitionChunkOffset,
    geometry: &Geometry,
) -> eyre::Result<Option<Placement>> {
    Ok(
        placements_for_interval(reader, interval, probe, probe, geometry)?
            .into_iter()
            .next(),
    )
}

/// One placement per data-commitment info whose start falls inside `interval`.
///
/// Adjacent rows merge only when they share a tx-path hash. A start inside
/// that span is the next placement. A negative start does not split: the tx
/// began before this partition, and the first segment keeps that info.
fn placements_for_interval<R: SubmoduleRead + ?Sized>(
    reader: &R,
    interval: &IntervalRow,
    query_start: PartitionChunkOffset,
    query_end: PartitionChunkOffset,
    geometry: &Geometry,
) -> eyre::Result<Vec<Placement>> {
    let Some(binding) = stored_tx_binding(reader, interval.tx_path_hash)? else {
        return Ok(Vec::new());
    };
    let data_root = DataRoot(binding.data_root);
    let data_commitment = binding.data_commitment(geometry);
    let Some(infos) = reader.get_data_root_infos_for_commitment(data_commitment)? else {
        return Ok(Vec::new());
    };
    let mut cuts = vec![interval.start];
    for info in &infos.0 {
        let Ok(at) = u32::try_from(info.start_offset.0) else {
            continue;
        };
        if at > interval.start.0 && at <= interval.end.0 {
            cuts.push(PartitionChunkOffset(at));
        }
    }
    cuts.sort_unstable();
    cuts.dedup();
    let mut out = Vec::new();
    for (index, cut) in cuts.iter().enumerate() {
        let seg_end = match cuts.get(index + 1) {
            Some(next) => PartitionChunkOffset(next.0 - 1),
            None => interval.end,
        };
        if seg_end < query_start || *cut > query_end {
            continue;
        }
        let Some(info) = covering_info(&infos.0, *cut)? else {
            continue;
        };
        // The commitment came from the binding. The info row is a second
        // copy of the root and the size. A stale copy must not be returned.
        if info.data_root != data_root || info.data_size != binding.data_size {
            return Err(eyre!("data root info does not match the tx binding"));
        }
        out.push(Placement {
            data_root,
            data_commitment,
            tx_start_offset: info.start_offset,
            data_size: info.data_size,
            ledger: None,
            start: *cut,
            end: seg_end,
            block_height: None,
            tx_index: None,
        });
    }
    Ok(out)
}

/// Greatest `start_offset` that is still `<= probe`.
///
/// This is the same selection `StorageModule::resolve_placement` used before
/// the placement read lived here. An empty list, or a list whose first start
/// is still above the probe, is not a covering placement.
fn covering_info(
    infos: &[DataRootInfo],
    probe: PartitionChunkOffset,
) -> eyre::Result<Option<DataRootInfo>> {
    if infos.is_empty() {
        return Ok(None);
    }
    let mut sorted = infos.to_vec();
    sorted.sort_unstable();
    let probe_rel = RelativeChunkOffset(
        i32::try_from(probe.0)
            .map_err(|_| eyre!("partition offset {} does not fit in i32", probe.0))?,
    );
    let index = sorted
        .partition_point(|info| info.start_offset <= probe_rel)
        .saturating_sub(1);
    let Some(info) = sorted.get(index) else {
        return Ok(None);
    };
    Ok((info.start_offset <= probe_rel).then(|| info.clone()))
}

/// Binding for a stored tx path.
///
/// The stored-path check rebuilds the tx-entry hash and compares the storage
/// key. It does not walk siblings or check a ledger root. `Ok(None)` means
/// that the path bytes are absent. A missing binding or a key mismatch is
/// corruption.
fn stored_tx_binding<R: SubmoduleRead + ?Sized>(
    reader: &R,
    tx_path_hash: H256,
) -> eyre::Result<Option<TxLeafBinding>> {
    let Some(tx_path) = reader.get_full_tx_path(tx_path_hash)? else {
        return Ok(None);
    };
    let binding = reader
        .get_tx_leaf_binding(tx_path_hash)?
        .ok_or_else(|| eyre!("missing tx_path binding for stored tx_path"))?;
    binding.check_stored_path(tx_path_hash, &tx_path)?;
    Ok(Some(binding))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn covering_info_rejects_an_offset_above_i32_max() {
        let infos = [DataRootInfo {
            start_offset: RelativeChunkOffset(0),
            data_size: 1,
            data_root: DataRoot::default(),
        }];
        let err = covering_info(&infos, PartitionChunkOffset((i32::MAX as u32) + 1))
            .expect_err("offset above i32::MAX");
        assert!(err.to_string().contains("does not fit in i32"), "{err}");
    }
}
