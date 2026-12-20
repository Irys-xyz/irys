//! A reader checks a segment range against the block transaction root.
//! The node has chunk paths and no bytes. The holder has only the two end chunks.

use irys_data_tree::{
    DataCommitment, DataPath, DataRoot, DataTree, Geometry, HASH_SIZE, NotedError, NotedProof,
    NotedRoot, NotedTree, NotedVerifyError, TxRootDomain, TxRootEntry, VerifyError,
    chunk_root_range_proof, data_commitment, segment_range_proof_from_chunk_range_part,
    verify_noted_path,
};

use super::{verify_segment, verify_segment_range};

const LEDGER: u32 = 0;
const TARGET: usize = 1;
const ROOT_MISMATCH: Reject = Reject::TxPath(NotedVerifyError::Noted(NotedError::RootMismatch));
const CHUNK_MISMATCH: Reject = Reject::Segment(VerifyError::ChunkRootMismatch);

struct Produced {
    tx_root: NotedRoot<TxRootDomain>,
    block_total: u64,
    entries: Vec<TxRootEntry>,
}

struct NodeAnswer {
    entry: TxRootEntry,
    index: usize,
    tx_count: usize,
    tx_path: Vec<u8>,
    part: DataPath,
}

#[derive(Clone, Copy)]
struct Trusted<'a> {
    geometry: &'a Geometry,
    tx_root: &'a NotedRoot<TxRootDomain>,
    block_total: u64,
    tx_id: &'a [u8; HASH_SIZE],
    first: u64,
    count: u64,
}

#[derive(Clone, Copy)]
struct Untrusted<'a> {
    entry: &'a TxRootEntry,
    index: usize,
    tx_count: usize,
    tx_path: &'a [u8],
    bytes: &'a [u8],
    proof: &'a [u8],
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Reject {
    TxId,
    TxPath(NotedVerifyError),
    BlockTotal,
    Segment(VerifyError),
    /// The segment bytes cover a different count from the one requested.
    SegmentCount,
}

fn pattern(len: u64) -> Vec<u8> {
    (0..len)
        .map(|index| u8::try_from(index % 251).expect("byte"))
        .collect()
}

fn tx_id(index: usize) -> [u8; HASH_SIZE] {
    let mut id = [0; HASH_SIZE];
    id[31] = u8::try_from(index + 1).expect("index");
    id
}

fn flipped(bytes: &[u8], index: usize) -> Vec<u8> {
    let mut out = bytes.to_vec();
    out[index] ^= 1;
    out
}

/// Tail of 3 bytes: shorter than a segment, so the last chunk and segment are partial.
fn bodies(geometry: &Geometry) -> [Vec<u8>; 3] {
    let chunk = geometry.chunk_size();
    [pattern(chunk), pattern(3 * chunk + 3), pattern(4 * chunk)]
}

fn commitment(geometry: &Geometry, entry: &TxRootEntry) -> DataCommitment {
    data_commitment(geometry, &DataRoot::from(entry.data_root), entry.data_size)
}

fn span(geometry: &Geometry, first: u64, count: u64) -> (u32, u32) {
    let per_chunk = u64::from(geometry.segments_per_chunk());
    (
        u32::try_from(first / per_chunk).expect("chunk"),
        u32::try_from((first + count - 1) / per_chunk).expect("chunk"),
    )
}

fn segments<'a>(geometry: &Geometry, body: &'a [u8], first: u64, count: u64) -> &'a [u8] {
    let width = geometry.segment_size();
    let start = usize::try_from(first * width).expect("offset");
    let end = usize::try_from((first + count) * width).expect("offset");
    &body[start..end.min(body.len())]
}

fn one_chunk<'a>(geometry: &Geometry, body: &'a [u8], index: u32) -> &'a [u8] {
    let width = usize::try_from(geometry.chunk_size()).expect("chunk size");
    let start = usize::try_from(index).expect("index") * width;
    &body[start..(start + width).min(body.len())]
}

fn block_producer(geometry: Geometry, bodies: &[Vec<u8>]) -> Produced {
    let entries = bodies
        .iter()
        .enumerate()
        .map(|(index, body)| {
            let tree = DataTree::from_bytes(geometry, body).expect("tree");
            TxRootEntry {
                ledger_id: LEDGER,
                tx_id: tx_id(index),
                data_root: *tree.data_root().as_bytes(),
                data_size: tree.data_size(),
                prefix_size: 0,
                metadata_format: 0,
                chunk_size: geometry.chunk_size(),
            }
        })
        .collect::<Vec<_>>();
    let tree = NotedTree::<TxRootDomain>::from_entries(&entries).expect("block");
    let block_total = entries
        .iter()
        .map(|entry| entry.data_size.div_ceil(entry.chunk_size))
        .sum();
    Produced {
        tx_root: tree.root(),
        block_total,
        entries,
    }
}

fn chunk_paths(geometry: Geometry, body: &[u8]) -> Vec<DataPath> {
    let tree = DataTree::from_bytes(geometry, body).expect("tree");
    (0..tree.chunk_count())
        .map(|index| tree.chunk_proof(index).expect("path"))
        .collect()
}

fn node(
    geometry: &Geometry,
    entries: &[TxRootEntry],
    paths: &[DataPath],
    tx_id: &[u8; HASH_SIZE],
    first: u64,
    count: u64,
) -> NodeAnswer {
    let index = entries
        .iter()
        .position(|entry| entry.tx_id == *tx_id)
        .expect("tx");
    let entry = entries[index];
    let (start, last) = span(geometry, first, count);
    let covered = &paths[usize::try_from(start).expect("i")..=usize::try_from(last).expect("i")];
    let part = chunk_root_range_proof(
        geometry,
        &commitment(geometry, &entry),
        entry.data_size,
        start,
        covered,
    )
    .expect("paths");
    let tx_path = NotedTree::<TxRootDomain>::from_entries(entries)
        .expect("block")
        .proof(index)
        .expect("path")
        .into_bytes();
    NodeAnswer {
        entry,
        index,
        tx_count: entries.len(),
        tx_path,
        part,
    }
}

fn holder(
    geometry: &Geometry,
    answer: &NodeAnswer,
    first: u64,
    count: u64,
    first_chunk: &[u8],
    last_chunk: &[u8],
) -> Result<DataPath, VerifyError> {
    segment_range_proof_from_chunk_range_part(
        geometry,
        &commitment(geometry, &answer.entry),
        answer.entry.data_size,
        first,
        count,
        &answer.part,
        first_chunk,
        last_chunk,
    )
}

fn reader(trusted: &Trusted<'_>, got: &Untrusted<'_>) -> Result<(), Reject> {
    if got.entry.tx_id != *trusted.tx_id {
        return Err(Reject::TxId);
    }
    // The entry hash does not include chunk size. The width comes from the
    // geometry the caller trusts, not from the answer.
    let mut entry = *got.entry;
    entry.chunk_size = trusted.geometry.chunk_size();
    let opened = verify_noted_path::<TxRootDomain>(
        trusted.tx_root,
        got.index,
        got.tx_count,
        &NotedProof::from_receipt(got.tx_path.to_vec()),
        &entry,
    )
    .map_err(Reject::TxPath)?;
    if opened.end > trusted.block_total
        || (got.index + 1 == got.tx_count && opened.end != trusted.block_total)
    {
        return Err(Reject::BlockTotal);
    }
    let commitment = commitment(trusted.geometry, &entry);
    verify_segment_range(
        trusted.geometry,
        &commitment,
        entry.data_size,
        trusted.first,
        got.bytes,
        got.proof,
    )
    .map_err(Reject::Segment)?;
    let derived = (got.bytes.len() as u64).div_ceil(trusted.geometry.segment_size());
    if derived != trusted.count {
        return Err(Reject::SegmentCount);
    }
    // A one-segment range proof is that segment's proof without the leading `be16(s)`.
    if trusted.count == 1 {
        let per_chunk = u64::from(trusted.geometry.segments_per_chunk());
        let local_segment = u32::try_from(trusted.first % per_chunk).expect("segment");
        let mut single_proof =
            Vec::with_capacity(irys_data_tree::SEGMENT_INDEX_LEN + got.proof.len());
        single_proof.extend_from_slice(
            &u16::try_from(local_segment)
                .expect("segment fits u16")
                .to_be_bytes(),
        );
        single_proof.extend_from_slice(got.proof);
        verify_segment(
            trusted.geometry,
            &commitment,
            got.entry.data_size,
            u32::try_from(trusted.first / per_chunk).expect("chunk"),
            local_segment,
            got.bytes,
            &single_proof,
        )
        .map_err(Reject::Segment)?;
    }
    Ok(())
}

fn view<'a>(answer: &'a NodeAnswer, bytes: &'a [u8], proof: &'a [u8]) -> Untrusted<'a> {
    Untrusted {
        entry: &answer.entry,
        index: answer.index,
        tx_count: answer.tx_count,
        tx_path: &answer.tx_path,
        bytes,
        proof,
    }
}

fn must_reject(trusted: Trusted<'_>, got: Untrusted<'_>, expect: Reject) {
    assert_eq!(reader(&trusted, &got), Err(expect));
}

fn ranges(per_chunk: u64) -> [(&'static str, u64, u64); 6] {
    [
        ("one segment", per_chunk, 1),
        ("several in one chunk", per_chunk, 3),
        ("across one boundary", per_chunk - 1, 2),
        ("across three chunks", per_chunk - 1, per_chunk + 2),
        ("last partial segment", per_chunk * 3, 1),
        ("whole transaction", 0, per_chunk * 3 + 1),
    ]
}

fn check(geometry: Geometry) {
    let bodies = bodies(&geometry);
    let produced = block_producer(geometry, &bodies);
    let id = tx_id(TARGET);
    let paths = chunk_paths(geometry, &bodies[TARGET]);
    let per_chunk = u64::from(geometry.segments_per_chunk());
    assert_eq!(
        produced.entries[TARGET].data_size % geometry.segment_size(),
        3
    );
    assert!(
        produced
            .entries
            .windows(2)
            .all(|pair| pair[0].data_size != pair[1].data_size)
    );

    for (name, first, count) in ranges(per_chunk) {
        let (start, last) = span(&geometry, first, count);
        let answer = node(&geometry, &produced.entries, &paths, &id, first, count);
        let bytes = segments(&geometry, &bodies[TARGET], first, count);
        let first_chunk = one_chunk(&geometry, &bodies[TARGET], start);
        let last_chunk = one_chunk(&geometry, &bodies[TARGET], last);
        if count == per_chunk + 2 {
            assert_eq!(last, start + 2);
            assert_eq!(
                holder(&geometry, &answer, first, count, first_chunk, first_chunk),
                Err(VerifyError::ChunkRootMismatch)
            );
        }
        let proof = holder(&geometry, &answer, first, count, first_chunk, last_chunk).expect(name);
        let trusted = Trusted {
            geometry: &geometry,
            tx_root: &produced.tx_root,
            block_total: produced.block_total,
            tx_id: &id,
            first,
            count,
        };
        reader(&trusted, &view(&answer, bytes, &proof)).expect(name);
        if geometry == Geometry::TESTING && first == 4 && count == 3 {
            let short = node(&geometry, &produced.entries, &paths, &id, 4, 1);
            let short_bytes = segments(&geometry, &bodies[TARGET], 4, 1);
            let (start, last) = span(&geometry, 4, 1);
            let short_proof = holder(
                &geometry,
                &short,
                4,
                1,
                one_chunk(&geometry, &bodies[TARGET], start),
                one_chunk(&geometry, &bodies[TARGET], last),
            )
            .expect("one segment");
            assert_eq!(
                reader(
                    &Trusted {
                        count: 3,
                        ..trusted
                    },
                    &view(&short, short_bytes, &short_proof)
                ),
                Err(Reject::SegmentCount),
                "a one-segment answer does not cover segments 4..7"
            );
        }
        if first == per_chunk && count == 1 {
            reject(
                &geometry, &produced, &bodies, &trusted, &answer, bytes, &proof,
            );
        }
    }
}

fn reject(
    geometry: &Geometry,
    produced: &Produced,
    bodies: &[Vec<u8>; 3],
    trusted: &Trusted<'_>,
    answer: &NodeAnswer,
    bytes: &[u8],
    proof: &DataPath,
) {
    let honest = view(answer, bytes, proof);
    let bad_bytes = flipped(bytes, 0);
    must_reject(*trusted, view(answer, &bad_bytes, proof), CHUNK_MISMATCH);
    let bad_proof = flipped(proof, 0);
    must_reject(*trusted, view(answer, bytes, &bad_proof), CHUNK_MISMATCH);
    let bad_path = flipped(&answer.tx_path, answer.tx_path.len() - 9);
    must_reject(
        *trusted,
        Untrusted {
            tx_path: &bad_path,
            ..honest
        },
        ROOT_MISMATCH,
    );
    must_reject(
        Trusted {
            first: trusted.first + 1,
            ..*trusted
        },
        honest,
        CHUNK_MISMATCH,
    );

    let mut entry = answer.entry;
    entry.data_size += 1;
    assert!(matches!(
        reader(
            trusted,
            &Untrusted {
                entry: &entry,
                ..honest
            },
        ),
        Err(Reject::TxPath(NotedVerifyError::EntryMismatch { .. }))
    ));
    entry = answer.entry;
    entry.data_root[0] ^= 1;
    assert!(matches!(
        reader(
            trusted,
            &Untrusted {
                entry: &entry,
                ..honest
            },
        ),
        Err(Reject::TxPath(NotedVerifyError::EntryMismatch { .. }))
    ));
    entry = answer.entry;
    entry.tx_id[0] ^= 1;
    must_reject(
        *trusted,
        Untrusted {
            entry: &entry,
            ..honest
        },
        Reject::TxId,
    );

    let (start, last) = span(geometry, trusted.first, trusted.count);
    let other_paths = chunk_paths(*geometry, &bodies[2]);
    let other = node(
        geometry,
        &produced.entries,
        &other_paths,
        &tx_id(2),
        trusted.first,
        trusted.count,
    );
    let other_proof = holder(
        geometry,
        &other,
        trusted.first,
        trusted.count,
        one_chunk(geometry, &bodies[2], start),
        one_chunk(geometry, &bodies[2], last),
    )
    .expect("other");
    must_reject(
        *trusted,
        view(answer, bytes, &other_proof),
        Reject::Segment(VerifyError::CommitmentMismatch),
    );

    let mut root = *produced.tx_root.as_bytes();
    root[0] ^= 1;
    let bad_root = NotedRoot::<TxRootDomain>::from_header(root);
    must_reject(
        Trusted {
            tx_root: &bad_root,
            ..*trusted
        },
        honest,
        ROOT_MISMATCH,
    );

    // Chunk size is not in the entry hash. The reader takes the width from the
    // trusted geometry. Testing data is 99 bytes (width 4 in testing, 1 in
    // mainnet); mainnet data is 786,435 bytes (width 4 in mainnet, 24,577 in
    // testing). The noted path opens [1, 5), so the other geometry fails the
    // range-width check.
    let (other_geometry, expected_width) = if *geometry == Geometry::TESTING {
        (Geometry::MAINNET, 1)
    } else {
        (Geometry::TESTING, 24_577)
    };
    assert_eq!(
        reader(
            &Trusted {
                geometry: &other_geometry,
                ..*trusted
            },
            &honest,
        ),
        Err(Reject::TxPath(NotedVerifyError::RangeWidthMismatch {
            expected: expected_width,
            actual: 4,
            actual_start: 1,
            actual_end: 5,
        }))
    );
}

#[test]
fn a_reader_checks_segment_ranges_from_the_transaction_root() {
    check(Geometry::TESTING);
    check(Geometry::MAINNET);
}
