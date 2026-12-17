//! Byte size of chunk-level and segment-level range proofs.
//!
//! Chunk `i` is `StdRng` bytes from a fixed seed and `be64(i)`. A reader rebuilds
//! that chunk from the index alone. Full-chunk roots are hashed once and pushed
//! into every tree. Each worker keeps one chunk buffer, so the upload is not stored.
//!
//! Optional argument: maximum transaction size in GiB. Omit it for 100 GiB.

use std::sync::atomic::{AtomicBool, Ordering};

use irys_data_tree::{
    DataCommitment, DataPath, DataTree, DataTreeBuilder, Geometry, HASH_SIZE, NodeHash, chunk_root,
    verify_chunk_root_range, verify_segment_range,
};
use rand::rngs::StdRng;
use rand::{RngCore as _, SeedableRng as _};

/// `RUN_SEED || be64(chunk_index)` is the 32-byte `StdRng` seed.
const RUN_SEED: [u8; 24] = [
    0x19, 0x27, 0x05, 0x11, 0x00, 0x52, 0x61, 0x6e, 0x67, 0x65, 0x50, 0x72, 0x6f, 0x6f, 0x66, 0x53,
    0x69, 0x7a, 0x65, 0x73, 0x00, 0x00, 0x00, 0x01,
];

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
const GIB: u64 = 1024 * MIB;
const TXS: &[(&str, u64)] = &[
    ("1 KiB", KIB),
    ("100 KiB", 100 * KIB),
    ("1 MiB", MIB),
    ("50 MiB", 50 * MIB),
    ("100 MiB", 100 * MIB),
    ("1 GiB", GIB),
    ("50 GiB", 50 * GIB),
    ("100 GiB", 100 * GIB),
];
const SEGMENT_RANGES: &[(&str, u64)] = &[
    ("4 KiB", 4 * KIB),
    ("64 KiB", 64 * KIB),
    ("256 KiB", 256 * KIB),
    ("1 MiB", MIB),
    ("10 MiB", 10 * MIB),
    ("100 MiB", 100 * MIB),
    ("1 GiB", GIB),
    ("10 GiB", 10 * GIB),
];
const CHUNK_RANGES: &[(&str, u64)] = &[
    ("256 KiB", 256 * KIB),
    ("1 MiB", MIB),
    ("10 MiB", 10 * MIB),
    ("100 MiB", 100 * MIB),
    ("1 GiB", GIB),
    ("10 GiB", 10 * GIB),
];

struct Counts {
    made: u64,
    verified: u64,
    rejected: u64,
}

struct Row {
    transaction: &'static str,
    range: &'static str,
    data_bytes: u64,
    smallest: usize,
    largest: usize,
    /// Above 1 GiB the segment check opens the chunk-range suffix only.
    marked: bool,
}

struct Ends {
    made: u64,
    small_at: u64,
    small: Vec<u8>,
    large_at: u64,
    large: Vec<u8>,
}

/// One transaction while its rows are measured.
struct Job<'a> {
    geometry: Geometry,
    tree: &'a DataTree,
    commitment: DataCommitment,
    tx: &'static str,
    data_size: u64,
    level: &'static str,
    range: &'static str,
    /// Start index of the proof under check. A panic names this position.
    pos: u64,
    data_bytes: u64,
    counts: &'a mut Counts,
}

fn main() {
    let geometry = Geometry::MAINNET;
    let plans = selected(gib_limit());
    let full = (plans.last().expect("one transaction").1 / geometry.chunk_size()) as u32;
    let roots = hash_full_chunk_roots(&geometry, full);
    let mut counts = Counts {
        made: 0,
        verified: 0,
        rejected: 0,
    };
    let mut segment_rows = Vec::new();
    let mut chunk_rows = Vec::new();
    for &(name, data_size) in &plans {
        let tree = build_tree(&geometry, &roots, data_size);
        let mut job = Job {
            geometry,
            commitment: tree.data_commitment(),
            tree: &tree,
            tx: name,
            data_size,
            level: "",
            range: "",
            pos: 0,
            data_bytes: 0,
            counts: &mut counts,
        };
        segment_rows.extend(job.rows(true));
        chunk_rows.extend(job.rows(false));
    }
    print_table("Segment level", &segment_rows);
    print_table("Chunk level", &chunk_rows);
    if segment_rows.iter().any(|row| row.marked) {
        println!(
            "Marked rows check the chunk-range suffix only. The in-chunk hashes are not checked."
        );
    }
    println!(
        "proofs made: {}, verified: {}, rejections checked: {}",
        counts.made, counts.verified, counts.rejected
    );
}

fn gib_limit() -> u64 {
    let mut args = std::env::args().skip(1);
    let Some(text) = args.next() else {
        return 100 * GIB;
    };
    if args.next().is_some() {
        panic!("usage: range_proof_sizes [max-gib]");
    }
    let gib: u64 = text
        .parse()
        .unwrap_or_else(|_| panic!("GiB limit must be an integer"));
    gib.saturating_mul(GIB)
}

fn selected(limit: u64) -> Vec<(&'static str, u64)> {
    let plans: Vec<_> = TXS
        .iter()
        .copied()
        .filter(|(_, size)| *size <= limit)
        .collect();
    if plans.is_empty() {
        panic!("GiB limit excludes every listed transaction");
    }
    plans
}

fn hash_full_chunk_roots(geometry: &Geometry, count: u32) -> Vec<NodeHash> {
    let n = count as usize;
    let mut roots = vec![NodeHash::from([0_u8; HASH_SIZE]); n];
    if n == 0 {
        return roots;
    }
    let chunk_size = geometry.chunk_size() as usize;
    let workers = worker_count(n);
    std::thread::scope(|scope| {
        let mut rest = &mut roots[..];
        let mut next = 0_u32;
        for worker in 0..workers {
            let take = rest.len().div_ceil(workers - worker);
            let (mine, tail) = rest.split_at_mut(take);
            rest = tail;
            let start = next;
            next += take as u32;
            let geometry = *geometry;
            // One buffer per worker. The chunks are not kept.
            scope.spawn(move || {
                let mut buf = vec![0_u8; chunk_size];
                for (offset, slot) in mine.iter_mut().enumerate() {
                    fill_chunk_prefix(start + offset as u32, &mut buf);
                    *slot = chunk_root(&geometry, &buf).expect("full chunk");
                }
            });
        }
    });
    roots
}

fn worker_count(jobs: usize) -> usize {
    std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .clamp(1, jobs.max(1))
}

fn fill_chunk_prefix(chunk_index: u32, dest: &mut [u8]) {
    let mut seed = [0_u8; 32];
    seed[..RUN_SEED.len()].copy_from_slice(&RUN_SEED);
    seed[RUN_SEED.len()..].copy_from_slice(&u64::from(chunk_index).to_be_bytes());
    StdRng::from_seed(seed).fill_bytes(dest);
}

fn build_tree(geometry: &Geometry, roots: &[NodeHash], data_size: u64) -> DataTree {
    let mut builder = DataTreeBuilder::with_capacity(*geometry, data_size).expect("listed size");
    let chunk_size = geometry.chunk_size();
    let full = data_size / chunk_size;
    for index in 0..full {
        builder
            .push_chunk_root(roots[index as usize], chunk_size)
            .expect("full chunk root");
    }
    let partial = data_size % chunk_size;
    if partial != 0 {
        // The short last chunk is the prefix of that chunk's byte stream.
        let mut buf = vec![0_u8; partial as usize];
        fill_chunk_prefix(full as u32, &mut buf);
        let root = chunk_root(geometry, &buf).expect("partial chunk");
        builder
            .push_chunk_root(root, partial)
            .expect("partial chunk root");
    }
    builder.finish().expect("the transaction has a chunk")
}

impl Job<'_> {
    fn rows(&mut self, segment: bool) -> Vec<Row> {
        let unit = if segment {
            self.geometry.segment_size()
        } else {
            self.geometry.chunk_size()
        };
        let total = self.data_size.div_ceil(unit);
        let listed = if segment {
            SEGMENT_RANGES
        } else {
            CHUNK_RANGES
        };
        let mut rows = Vec::new();
        for &(label, bytes) in listed {
            // A listed size that equals the transaction is the whole row.
            if bytes < self.data_size {
                rows.push(self.one_row(segment, label, bytes / unit, total, unit));
            }
        }
        rows.push(self.one_row(segment, "whole", total, total, unit));
        rows
    }

    fn one_row(
        &mut self,
        segment: bool,
        label: &'static str,
        take: u64,
        total: u64,
        unit: u64,
    ) -> Row {
        self.level = if segment { "segment" } else { "chunk" };
        self.range = label;
        let data_bytes = covered_bytes(0, take, unit, self.data_size);
        assert_eq!(
            data_bytes,
            covered_bytes(total - take, take, unit, self.data_size),
            "{} {label}: proved bytes change with the start",
            self.tx
        );
        self.data_bytes = data_bytes;
        let chunk_count = self
            .geometry
            .chunk_count(self.data_size)
            .expect("listed size");
        let anchors = anchor_indexes(
            chunk_count,
            if segment {
                self.geometry.segments_per_chunk() as u64
            } else {
                1
            },
        );
        let starts = if segment {
            let step = self.geometry.segments_per_chunk() as i64;
            start_positions(
                total,
                take,
                &anchors,
                &[-step, 0, step, -1, 1, -step / 2, step / 2],
                data_bytes,
            )
        } else {
            start_positions(total, take, &anchors, &[-1, 0, 1], data_bytes)
        };
        let mut first_buf = vec![0_u8; self.geometry.chunk_size() as usize];
        let mut last_buf = vec![0_u8; first_buf.len()];
        let tree = self.tree;
        let geometry = self.geometry;
        let data_size = self.data_size;
        let ends = watch(&starts, |start| {
            if segment {
                prove_segment(
                    tree,
                    &geometry,
                    data_size,
                    start,
                    take,
                    &mut first_buf,
                    &mut last_buf,
                )
            } else {
                tree.chunk_root_range_proof(start as u32, take as u32)
                    .expect("chunk range")
                    .into_bytes()
            }
        });
        self.counts.made += ends.made;
        let marked = segment && data_bytes > GIB;
        if segment {
            self.confirm_segment(take, &ends, marked);
        } else {
            self.confirm_chunks(take as u32, &ends);
        }
        Row {
            transaction: self.tx,
            range: label,
            data_bytes,
            smallest: ends.small.len(),
            largest: ends.large.len(),
            marked,
        }
    }

    fn confirm_chunks(&mut self, take: u32, ends: &Ends) {
        let roots = self.must_chunks(ends.large_at, ends.large_at as u32, take, &ends.large, true);
        if ends.small_at != ends.large_at {
            self.must_chunks(ends.small_at, ends.small_at as u32, take, &ends.small, true);
        }
        // Both ends passed. A shared start was hashed once.
        self.counts.verified += 2;
        self.reject_chunks(
            ends.large_at,
            ends.large_at as u32,
            take,
            &roots,
            &ends.large,
        );
    }

    fn confirm_segment(&mut self, take: u64, ends: &Ends, marked: bool) {
        let (first, count, suffix) = suffix_parts(&self.geometry, ends.large_at, take, &ends.large);
        let roots = self.must_chunks(ends.large_at, first, count, suffix, marked);
        if ends.small_at != ends.large_at {
            let (first, count, suffix) =
                suffix_parts(&self.geometry, ends.small_at, take, &ends.small);
            self.must_chunks(ends.small_at, first, count, suffix, marked);
        }
        if marked {
            // The contiguous segment verifier needs one slice. Do not allocate it.
            self.counts.verified += 2;
            self.reject_chunks(ends.large_at, first, count, &roots, suffix);
            return;
        }
        let bytes = self.must_segment_bytes(ends.large_at, take, &ends.large);
        if ends.small_at != ends.large_at {
            self.must_segment_bytes(ends.small_at, take, &ends.small);
        }
        self.counts.verified += 2;
        self.reject_segments(take, bytes, &ends.large);
    }

    fn must_chunks(
        &mut self,
        pos: u64,
        first: u32,
        count: u32,
        proof: &[u8],
        hash_chunks: bool,
    ) -> Vec<NodeHash> {
        self.pos = pos;
        let roots = verify_chunk_root_range(
            &self.geometry,
            &self.commitment,
            self.data_size,
            first,
            count,
            &DataPath::from_untrusted_bytes(proof.to_vec()),
        )
        .unwrap_or_else(|err| self.fail(&format!("valid proof was rejected: {err}")));
        if hash_chunks && !chunks_match(&self.geometry, self.data_size, first, &roots) {
            self.fail("rebuilt chunks do not match the proved roots");
        }
        roots
    }

    fn must_segment_bytes(&mut self, pos: u64, take: u64, proof: &[u8]) -> Vec<u8> {
        self.pos = pos;
        let bytes = segment_bytes(&self.geometry, self.data_size, pos, take);
        verify_segment_range(
            &self.geometry,
            &self.commitment,
            self.data_size,
            pos,
            &bytes,
            &DataPath::from_untrusted_bytes(proof.to_vec()),
        )
        .unwrap_or_else(|err| self.fail(&format!("valid segment proof was rejected: {err}")));
        bytes
    }

    fn reject_chunks(
        &mut self,
        pos: u64,
        first: u32,
        count: u32,
        roots: &[NodeHash],
        proof: &[u8],
    ) {
        self.pos = pos;
        let one = self.data_bytes >= 100 * MIB;
        for offset in pick_indexes(count as usize, one) {
            let index = first + offset as u32;
            let mut buf = vec![0_u8; chunk_len_at(&self.geometry, self.data_size, index)];
            fill_chunk_prefix(index, &mut buf);
            buf[0] ^= 1;
            if chunk_root(&self.geometry, &buf).expect("flipped chunk") == roots[offset] {
                self.fail(&format!("flipped chunk {index} was accepted"));
            }
            self.counts.rejected += 1;
        }
        self.reject_proof_bytes(first, count, proof, one);
        let span = self
            .geometry
            .chunk_count(self.data_size)
            .expect("listed size");
        if first + count < span {
            let path = DataPath::from_untrusted_bytes(proof.to_vec());
            if verify_chunk_root_range(
                &self.geometry,
                &self.commitment,
                self.data_size,
                first + 1,
                count,
                &path,
            )
            .is_ok()
            {
                self.fail("the same proof was accepted at the next start");
            }
            self.counts.rejected += 1;
        }
        if let Some(other) = other_start(u64::from(first), u64::from(count), u64::from(span)) {
            let other = other as u32;
            let mut buf = vec![0_u8; chunk_len_at(&self.geometry, self.data_size, other)];
            fill_chunk_prefix(other, &mut buf);
            if chunk_root(&self.geometry, &buf).expect("other chunk") == roots[0] {
                self.fail("data of another range was accepted");
            }
            self.counts.rejected += 1;
        }
    }

    fn reject_proof_bytes(&mut self, first: u32, count: u32, proof: &[u8], one: bool) {
        for index in pick_indexes(proof.len(), one) {
            let mut flipped = proof.to_vec();
            flipped[index] ^= 1;
            let path = DataPath::from_untrusted_bytes(flipped);
            if verify_chunk_root_range(
                &self.geometry,
                &self.commitment,
                self.data_size,
                first,
                count,
                &path,
            )
            .is_ok()
            {
                self.fail(&format!("flipped proof byte {index} was accepted"));
            }
            self.counts.rejected += 1;
        }
    }

    fn reject_segments(&mut self, take: u64, mut bytes: Vec<u8>, proof: &[u8]) {
        let one = self.data_bytes >= 100 * MIB;
        let path = DataPath::from_untrusted_bytes(proof.to_vec());
        for offset in pick_indexes(bytes.len(), one) {
            bytes[offset] ^= 1;
            let opened = verify_segment_range(
                &self.geometry,
                &self.commitment,
                self.data_size,
                self.pos,
                &bytes,
                &path,
            );
            bytes[offset] ^= 1;
            if opened.is_ok() {
                self.fail(&format!("flipped data byte {offset} was accepted"));
            }
            self.counts.rejected += 1;
        }
        for index in pick_indexes(proof.len(), one) {
            let mut flipped = proof.to_vec();
            flipped[index] ^= 1;
            let opened = verify_segment_range(
                &self.geometry,
                &self.commitment,
                self.data_size,
                self.pos,
                &bytes,
                &DataPath::from_untrusted_bytes(flipped),
            );
            if opened.is_ok() {
                self.fail(&format!("flipped proof byte {index} was accepted"));
            }
            self.counts.rejected += 1;
        }
        let total = self.data_size.div_ceil(self.geometry.segment_size());
        if self.pos + take < total {
            let opened = verify_segment_range(
                &self.geometry,
                &self.commitment,
                self.data_size,
                self.pos + 1,
                &bytes,
                &path,
            );
            if opened.is_ok() {
                self.fail("the same data and proof were accepted at the next start");
            }
            self.counts.rejected += 1;
        }
        if let Some(other) = other_start(self.pos, take, total) {
            let other_bytes = segment_bytes(&self.geometry, self.data_size, other, take);
            if other_bytes.len() == bytes.len() {
                let opened = verify_segment_range(
                    &self.geometry,
                    &self.commitment,
                    self.data_size,
                    self.pos,
                    &other_bytes,
                    &path,
                );
                if opened.is_ok() {
                    self.fail("data of another range was accepted");
                }
                self.counts.rejected += 1;
            }
        }
    }

    fn fail(&self, problem: &str) -> ! {
        panic!(
            "{} {} range {} at start {}: {problem}",
            self.level, self.tx, self.range, self.pos
        );
    }
}

fn prove_segment(
    tree: &DataTree,
    geometry: &Geometry,
    data_size: u64,
    first: u64,
    count: u64,
    first_buf: &mut [u8],
    last_buf: &mut [u8],
) -> Vec<u8> {
    let per_chunk = geometry.segments_per_chunk() as u64;
    let first_chunk = (first / per_chunk) as u32;
    let last_chunk = ((first + count - 1) / per_chunk) as u32;
    let first_len = chunk_len_at(geometry, data_size, first_chunk);
    fill_chunk_prefix(first_chunk, &mut first_buf[..first_len]);
    let proof = if first_chunk == last_chunk {
        tree.segment_range_proof(
            first,
            count,
            &first_buf[..first_len],
            &first_buf[..first_len],
        )
    } else {
        let last_len = chunk_len_at(geometry, data_size, last_chunk);
        fill_chunk_prefix(last_chunk, &mut last_buf[..last_len]);
        tree.segment_range_proof(first, count, &first_buf[..first_len], &last_buf[..last_len])
    };
    proof.expect("segment range").into_bytes()
}

fn segment_bytes(geometry: &Geometry, data_size: u64, first: u64, count: u64) -> Vec<u8> {
    let segment_size = geometry.segment_size();
    let chunk_size = geometry.chunk_size();
    let total = covered_bytes(first, count, segment_size, data_size);
    let mut out = vec![0_u8; total as usize];
    let mut buf = vec![0_u8; chunk_size as usize];
    let per_chunk = geometry.segments_per_chunk() as u64;
    let mut cursor = 0_usize;
    for chunk in first / per_chunk..=(first + count - 1) / per_chunk {
        let origin = chunk * chunk_size;
        let chunk_len = (data_size - origin).min(chunk_size);
        let from = (first * segment_size).max(origin);
        let to = (first * segment_size + total).min(origin + chunk_len);
        let offset = (from - origin) as usize;
        let len = (to - from) as usize;
        fill_chunk_prefix(chunk as u32, &mut buf[..offset + len]);
        out[cursor..cursor + len].copy_from_slice(&buf[offset..offset + len]);
        cursor += len;
    }
    out
}

fn chunks_match(geometry: &Geometry, data_size: u64, first: u32, roots: &[NodeHash]) -> bool {
    let bad = AtomicBool::new(false);
    let count = roots.len();
    if count == 0 {
        return true;
    }
    let workers = worker_count(count);
    let wide = geometry.chunk_size() as usize;
    std::thread::scope(|scope| {
        for worker in 0..workers {
            let bad = &bad;
            scope.spawn(move || {
                let mut buf = vec![0_u8; wide];
                let mut offset = worker;
                while offset < count && !bad.load(Ordering::Relaxed) {
                    let index = first + offset as u32;
                    let len = chunk_len_at(geometry, data_size, index);
                    fill_chunk_prefix(index, &mut buf[..len]);
                    if chunk_root(geometry, &buf[..len]).expect("chunk") != roots[offset] {
                        bad.store(true, Ordering::Relaxed);
                    }
                    offset += workers;
                }
            });
        }
    });
    !bad.load(Ordering::Relaxed)
}

fn chunk_len_at(geometry: &Geometry, data_size: u64, index: u32) -> usize {
    let chunk_size = geometry.chunk_size();
    ((data_size - u64::from(index) * chunk_size).min(chunk_size)) as usize
}

fn suffix_parts<'a>(
    geometry: &Geometry,
    first: u64,
    count: u64,
    proof: &'a [u8],
) -> (u32, u32, &'a [u8]) {
    let per_chunk = geometry.segments_per_chunk() as u64;
    let end = first + count;
    let first_chunk = (first / per_chunk) as u32;
    let last_chunk = ((end - 1) / per_chunk) as u32;
    let prefix = in_chunk_prefix(geometry, first, count);
    let suffix = proof
        .get(prefix..)
        .unwrap_or_else(|| panic!("segment proof is shorter than its in-chunk prefix"));
    (first_chunk, last_chunk - first_chunk + 1, suffix)
}

fn in_chunk_prefix(geometry: &Geometry, first: u64, count: u64) -> usize {
    let per_chunk = geometry.segments_per_chunk() as u64;
    let width = geometry.segments_per_chunk();
    let end = first + count;
    let local = |chunk: u64| {
        let origin = chunk * per_chunk;
        boundary_hashes(
            (first.max(origin) - origin) as u32,
            (end.min(origin + per_chunk) - origin) as u32,
            width,
        )
    };
    let first_chunk = first / per_chunk;
    let last_chunk = (end - 1) / per_chunk;
    let hashes = if first_chunk == last_chunk {
        local(first_chunk)
    } else {
        local(first_chunk) + local(last_chunk)
    };
    hashes * HASH_SIZE
}

/// Boundary nodes of `[start, end)` in a tree of `width` leaves.
fn boundary_hashes(mut start: u32, mut end: u32, mut width: u32) -> usize {
    let mut count = 0_usize;
    while width > 1 {
        count += usize::from(start & 1 == 1) + usize::from(end & 1 == 1 && end < width);
        start >>= 1;
        end = end.div_ceil(2);
        width = width.div_ceil(2);
    }
    count
}

fn watch(starts: &[u64], mut prove: impl FnMut(u64) -> Vec<u8>) -> Ends {
    let mut ends = Ends {
        made: 0,
        small_at: 0,
        small: Vec::new(),
        large_at: 0,
        large: Vec::new(),
    };
    for (nth, &start) in starts.iter().enumerate() {
        let proof = prove(start);
        ends.made += 1;
        if nth == 0 || proof.len() < ends.small.len() {
            ends.small_at = start;
            ends.small = proof.clone();
        }
        if nth == 0 || proof.len() > ends.large.len() {
            ends.large_at = start;
            ends.large = proof;
        }
    }
    ends
}

fn anchor_indexes(chunk_count: u32, scale: u64) -> Vec<u64> {
    let mut anchors = vec![u64::from(chunk_count / 2) * scale];
    if chunk_count > 1 {
        // Largest power-of-two chunk index strictly below the chunk count.
        let below = chunk_count - 1;
        anchors.push((1_u64 << (31 - below.leading_zeros())) * scale);
    }
    anchors
}

fn start_positions(
    span: u64,
    len: u64,
    anchors: &[u64],
    offsets: &[i64],
    range_bytes: u64,
) -> Vec<u64> {
    let last = span - len;
    let mut starts = Vec::new();
    push_start(&mut starts, last, 0);
    push_start(&mut starts, last, last as i64);
    for &anchor in anchors {
        for &offset in offsets {
            if let Some(start) = (anchor as i64).checked_add(offset) {
                push_start(&mut starts, last, start);
            }
        }
    }
    // 10 GiB proofs are large. Fewer starts keep the run inside the time budget.
    let sample = if range_bytes >= 10 * GIB { 8 } else { 64 };
    if last > 0 && sample > 1 {
        let n = sample.min(last as usize + 1);
        for step in 0..n {
            push_start(
                &mut starts,
                last,
                ((step as u128 * last as u128) / (n as u128 - 1)) as i64,
            );
        }
    }
    starts
}

fn push_start(starts: &mut Vec<u64>, last: u64, value: i64) {
    if value >= 0 && (value as u64) <= last && !starts.contains(&(value as u64)) {
        starts.push(value as u64);
    }
}

fn covered_bytes(start: u64, count: u64, unit: u64, data_size: u64) -> u64 {
    let origin = start * unit;
    ((start + count) * unit).min(data_size) - origin
}

fn other_start(start: u64, len: u64, span: u64) -> Option<u64> {
    if start + len < span {
        Some(start + 1)
    } else if start > 0 {
        Some(0)
    } else {
        None
    }
}

fn pick_indexes(len: usize, one: bool) -> Vec<usize> {
    if len == 0 {
        return Vec::new();
    }
    if one {
        return vec![0];
    }
    let mut picked = Vec::new();
    for index in [0, len / 2, len - 1] {
        if !picked.contains(&index) {
            picked.push(index);
        }
    }
    picked
}

fn print_table(title: &str, rows: &[Row]) {
    println!("### {title}\n");
    println!(
        "| transaction | range | data bytes | smallest seen | largest seen | largest proof bytes per data byte | as percent |"
    );
    println!("| --- | --- | --- | --- | --- | --- | --- |");
    for row in rows {
        let scaled = row.largest as u128 * 100_000_000 / row.data_bytes as u128;
        let mark = if row.marked { "*" } else { "" };
        println!(
            "| {} | {}{} | {} | {} | {} | {}.{:08} | {}.{:06}% |",
            row.transaction,
            row.range,
            mark,
            row.data_bytes,
            row.smallest,
            row.largest,
            scaled / 100_000_000,
            scaled % 100_000_000,
            scaled / 1_000_000,
            scaled % 1_000_000,
        );
    }
    println!();
}
