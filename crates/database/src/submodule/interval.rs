//! Tx-path coverage helpers for one submodule.

use irys_types::{H256, PartitionChunkOffset};

use super::tables::ChunkPathHashes;

/// Inclusive tx-path coverage in one submodule, and the owning data root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntervalRow {
    pub start: PartitionChunkOffset,
    pub end: PartitionChunkOffset,
    pub tx_path_hash: H256,
}

/// Half-open holes in `[start, end)` that no interval covers.
pub(super) fn coverage_gaps(
    start: PartitionChunkOffset,
    end: PartitionChunkOffset,
    intervals: &[IntervalRow],
) -> Vec<(PartitionChunkOffset, PartitionChunkOffset)> {
    if start >= end {
        return Vec::new();
    }
    let mut gaps = Vec::new();
    let mut expected = start.0;
    let window_end = end.0;
    for row in intervals {
        if row.end.0 < start.0 {
            continue;
        }
        if row.start.0 >= window_end {
            break;
        }
        let cover_from = row.start.0.max(start.0);
        if cover_from > expected {
            gaps.push((
                PartitionChunkOffset(expected),
                PartitionChunkOffset(cover_from),
            ));
        }
        let next = row.end.0.saturating_add(1);
        if next > expected {
            expected = next;
        }
        if expected >= window_end {
            return gaps;
        }
    }
    if expected < window_end {
        gaps.push((PartitionChunkOffset(expected), end));
    }
    gaps
}

/// Tx hash comes from the interval. The offset row only contributes its data-path hash.
pub(super) fn combine_hashes(
    stored: Option<ChunkPathHashes>,
    tx_path_hash: Option<H256>,
) -> Option<ChunkPathHashes> {
    let data_path_hash = stored.and_then(|hashes| hashes.data_path_hash);
    if data_path_hash.is_none() && tx_path_hash.is_none() {
        None
    } else {
        Some(ChunkPathHashes {
            data_path_hash,
            tx_path_hash,
        })
    }
}

/// Overlapping or touching inclusive spans become one span. Inverted spans drop.
///
/// Touching means the next start is `end + 1`. A gap stays a gap: the offset
/// in that gap is still live and must not share a range tombstone.
pub(super) fn coalesce_inclusive_spans(
    spans: &[(PartitionChunkOffset, PartitionChunkOffset)],
) -> Vec<(PartitionChunkOffset, PartitionChunkOffset)> {
    let mut ordered: Vec<(u32, u32)> = spans
        .iter()
        .filter(|(start, end)| start.0 <= end.0)
        .map(|(start, end)| (start.0, end.0))
        .collect();
    ordered.sort_unstable();
    let mut out: Vec<(u32, u32)> = Vec::new();
    for (start, end) in ordered {
        if let Some(prev) = out.last_mut() {
            let touches = match prev.1.checked_add(1) {
                Some(next) => start <= next,
                // `prev` already ends at `u32::MAX`, so it covers every later offset.
                None => true,
            };
            if touches {
                if end > prev.1 {
                    prev.1 = end;
                }
                continue;
            }
        }
        out.push((start, end));
    }
    out.into_iter()
        .map(|(start, end)| (PartitionChunkOffset(start), PartitionChunkOffset(end)))
        .collect()
}

/// Span index that contains `offset`. `spans` is the output of [`coalesce_inclusive_spans`].
#[cfg(test)]
pub(super) fn coalesced_span_index(
    spans: &[(PartitionChunkOffset, PartitionChunkOffset)],
    offset: u32,
) -> Option<usize> {
    let idx = spans.partition_point(|(start, _)| start.0 <= offset);
    idx.checked_sub(1)
        .filter(|&index| spans[index].1.0 >= offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(start: u32, end: u32, byte: u8) -> IntervalRow {
        IntervalRow {
            start: PartitionChunkOffset(start),
            end: PartitionChunkOffset(end),
            tx_path_hash: H256::repeat_byte(byte),
        }
    }

    fn at(offset: u32) -> PartitionChunkOffset {
        PartitionChunkOffset(offset)
    }

    #[test]
    fn gaps_follow_coverage() {
        assert!(coverage_gaps(at(0), at(5), &[row(0, 4, 1)]).is_empty());
        assert_eq!(
            coverage_gaps(at(0), at(5), &[row(0, 1, 1), row(3, 4, 1)]),
            vec![(at(2), at(3))]
        );
        assert_eq!(coverage_gaps(at(5), at(10), &[]), vec![(at(5), at(10))]);
        assert!(coverage_gaps(at(5), at(10), &[row(0, 9, 1)]).is_empty());
    }

    #[test]
    fn touching_spans_coalesce_and_a_gap_stays_open() {
        let spans = coalesce_inclusive_spans(&[
            (at(3), at(4)),
            (at(0), at(1)),
            (at(8), at(7)),
            (at(2), at(2)),
        ]);
        assert_eq!(spans, vec![(at(0), at(4))]);
        let split = coalesce_inclusive_spans(&[(at(0), at(1)), (at(8), at(8)), (at(6), at(6))]);
        assert_eq!(split, vec![(at(0), at(1)), (at(6), at(6)), (at(8), at(8))]);
        assert_eq!(coalesced_span_index(&split, 6), Some(1));
        assert_eq!(coalesced_span_index(&split, 5), None);
        assert_eq!(coalesced_span_index(&split, 7), None);
        // A span that already ends at u32::MAX covers every later offset.
        // [1, 2] and [u32::MAX, u32::MAX] do not touch: the gap between them stays.
        let maxed = coalesce_inclusive_spans(&[(at(0), at(u32::MAX)), (at(5), at(5))]);
        assert_eq!(maxed, vec![(at(0), at(u32::MAX))]);
        let split_max = coalesce_inclusive_spans(&[(at(1), at(2)), (at(u32::MAX), at(u32::MAX))]);
        assert_eq!(
            split_max,
            vec![(at(1), at(2)), (at(u32::MAX), at(u32::MAX))]
        );
    }

    #[test]
    fn combine_ignores_a_tx_hash_stored_on_the_offset_row() {
        let stored = ChunkPathHashes {
            data_path_hash: Some(H256::repeat_byte(4)),
            tx_path_hash: Some(H256::repeat_byte(9)),
        };
        let combined = combine_hashes(Some(stored), Some(H256::repeat_byte(3))).unwrap();
        assert_eq!(combined.data_path_hash, Some(H256::repeat_byte(4)));
        assert_eq!(combined.tx_path_hash, Some(H256::repeat_byte(3)));
        assert!(combine_hashes(None, None).is_none());
    }
}
