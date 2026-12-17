//! Byte size of chunk-level and segment-level range proofs.
//!
//! Chunk `i` is `StdRng` bytes from a fixed seed and `be64(i)`. A reader rebuilds
//! that chunk from the index alone. Tree construction hashes each full chunk once
//! and pushes that root into every tree. Each worker keeps one chunk buffer.
//!
//! Optional argument: maximum transaction size in GiB. Omit it for 100 GiB.

use irys_data_tree::{
    DataCommitment, DataPath, DataTree, DataTreeBuilder, Geometry, HASH_SIZE, NodeHash,
    VerifyError, chunk_root, verify_chunk_root_range, verify_segment_range,
};
use rand::rngs::StdRng;
use rand::{RngCore as _, SeedableRng as _};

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
/// Segment ranges. Chunk ranges skip the first two, both shorter than one chunk.
const RANGES: &[(&str, u64)] = &[
    ("4 KiB", 4 * KIB),
    ("64 KiB", 64 * KIB),
    ("256 KiB", 256 * KIB),
    ("1 MiB", MIB),
    ("10 MiB", 10 * MIB),
    ("100 MiB", 100 * MIB),
    ("1 GiB", GIB),
    ("10 GiB", 10 * GIB),
];

#[derive(Default)]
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

struct At {
    start: u64,
    bytes: Vec<u8>,
}

struct Ends {
    made: u64,
    small: At,
    large: At,
}

/// A proof that already verified, with the start it was built for.
struct Held {
    start: u64,
    path: DataPath,
    /// Segment bytes. Absent when the check is chunk-level.
    bytes: Option<Vec<u8>>,
    first: u32,
    count: u32,
    roots: Vec<NodeHash>,
}

struct Job<'a> {
    geometry: Geometry,
    tree: &'a DataTree,
    commitment: DataCommitment,
    tx: &'static str,
    data_size: u64,
    level: &'static str,
    range: &'static str,
    data_bytes: u64,
    counts: &'a mut Counts,
}

fn main() {
    let geometry = Geometry::MAINNET;
    let plans = selected(max_data_size());
    let largest = plans.last().expect("one transaction").1;
    let full = (largest / geometry.chunk_size()) as usize;
    let roots = hash_chunks(&geometry, largest, 0, full);
    let mut counts = Counts::default();
    let mut segment_rows = Vec::new();
    let mut chunk_rows = Vec::new();
    for &(name, data_size) in plans {
        let tree = build_tree(&geometry, &roots, data_size);
        let mut job = Job {
            geometry,
            commitment: tree.data_commitment(),
            tree: &tree,
            tx: name,
            data_size,
            level: "",
            range: "",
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

fn max_data_size() -> u64 {
    let mut args = std::env::args().skip(1);
    let Some(text) = args.next() else {
        return 100 * GIB;
    };
    if args.next().is_some() {
        panic!("usage: range_proof_sizes [max-gib]");
    }
    let gib: u64 = text
        .parse()
        .unwrap_or_else(|_| panic!("GiB limit must be a positive integer"));
    assert!(gib >= 1, "GiB limit must be a positive integer");
    // A positive GiB count includes the 1 GiB transaction, so a full chunk exists.
    gib.saturating_mul(GIB)
}

fn selected(limit: u64) -> &'static [(&'static str, u64)] {
    let end = TXS.partition_point(|&(_, size)| size <= limit);
    assert!(
        !TXS[..end].is_empty(),
        "GiB limit excludes every listed transaction"
    );
    &TXS[..end]
}

fn hash_chunks(geometry: &Geometry, data_size: u64, first: u32, count: usize) -> Vec<NodeHash> {
    assert!(count > 0, "a range covers a chunk");
    let mut roots = vec![NodeHash::from([0_u8; HASH_SIZE]); count];
    let workers = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .clamp(1, count);
    let wide = geometry.chunk_size() as usize;
    std::thread::scope(|scope| {
        let mut rest = &mut roots[..];
        let mut next = first;
        for worker in 0..workers {
            let take = rest.len().div_ceil(workers - worker);
            let (mine, tail) = rest.split_at_mut(take);
            rest = tail;
            let start = next;
            next += take as u32;
            let geometry = *geometry;
            scope.spawn(move || {
                let mut buf = vec![0_u8; wide];
                for (offset, slot) in mine.iter_mut().enumerate() {
                    let index = start + offset as u32;
                    let len = chunk_len(&geometry, data_size, index);
                    fill_chunk(index, &mut buf[..len]);
                    *slot = chunk_root(&geometry, &buf[..len]).expect("chunk length");
                }
            });
        }
    });
    roots
}

fn fill_chunk(chunk_index: u32, dest: &mut [u8]) {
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
        let mut buf = vec![0_u8; partial as usize];
        fill_chunk(full as u32, &mut buf);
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
        let listed = if segment { RANGES } else { &RANGES[2..] };
        let mut rows = Vec::new();
        for &(label, bytes) in listed {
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
        let per_chunk = u64::from(self.geometry.segments_per_chunk());
        let step = per_chunk as i64;
        let offsets = if segment {
            vec![-step, 0, step, -1, 1, -step / 2, step / 2]
        } else {
            vec![-1, 0, 1]
        };
        let chunks = self
            .geometry
            .chunk_count(self.data_size)
            .expect("listed size");
        let scale = if segment { per_chunk } else { 1 };
        let starts = start_positions(
            total,
            take,
            &anchor_indexes(chunks, scale),
            &offsets,
            data_bytes,
        );
        let mut head = vec![0_u8; self.geometry.chunk_size() as usize];
        let mut tail = vec![0_u8; head.len()];
        let tree = self.tree;
        let geometry = self.geometry;
        let data_size = self.data_size;
        let ends = watch(&starts, |start| {
            if segment {
                prove_segment(
                    tree, &geometry, data_size, start, take, &mut head, &mut tail,
                )
            } else {
                tree.chunk_root_range_proof(start as u32, take as u32)
                    .expect("chunk range")
                    .into_bytes()
            }
        });
        self.counts.made += ends.made;
        let marked = segment && data_bytes > GIB;
        self.check(segment, marked, take, &ends);
        Row {
            transaction: self.tx,
            range: label,
            data_bytes,
            smallest: ends.small.bytes.len(),
            largest: ends.large.bytes.len(),
            marked,
        }
    }

    fn check(&mut self, segment: bool, marked: bool, take: u64, ends: &Ends) {
        if ends.small.start != ends.large.start {
            self.hold(segment, marked, take, ends.small.start, &ends.small.bytes);
        }
        let held = self.hold(segment, marked, take, ends.large.start, &ends.large.bytes);
        // A tie keeps one start. Count that proof once.
        self.counts.verified += 1 + u64::from(ends.small.start != ends.large.start);
        self.reject(&held, take);
    }

    fn hold(&mut self, segment: bool, marked: bool, take: u64, start: u64, proof: &[u8]) -> Held {
        let (g, c, n) = (self.geometry, self.commitment, self.data_size);
        if segment && !marked {
            let bytes = segment_bytes(&g, n, start, take);
            let path = DataPath::from_untrusted_bytes(proof.to_vec());
            verify_segment_range(&g, &c, n, start, &bytes, &path).unwrap_or_else(|err| {
                self.fail(start, &format!("valid segment proof was rejected: {err}"))
            });
            return Held {
                start,
                path,
                bytes: Some(bytes),
                first: 0,
                count: 0,
                roots: Vec::new(),
            };
        }
        let (first, count, part) = if segment {
            let (first, count, suffix) = suffix_parts(&g, start, take, proof);
            (first, count, suffix.to_vec())
        } else {
            (start as u32, take as u32, proof.to_vec())
        };
        let path = DataPath::from_untrusted_bytes(part);
        let roots = verify_chunk_root_range(&g, &c, n, first, count, &path)
            .unwrap_or_else(|err| self.fail(start, &format!("valid proof was rejected: {err}")));
        assert_eq!(roots.len(), count as usize, "verifier root count");
        if hash_chunks(&g, n, first, count as usize) != roots {
            self.fail(start, "rebuilt chunks do not match the proved roots");
        }
        Held {
            start,
            path,
            bytes: None,
            first,
            count,
            roots,
        }
    }

    fn reject(&mut self, held: &Held, take: u64) {
        let one = self.data_bytes >= 100 * MIB;
        let chunk_level = held.bytes.is_none();
        let (at, len, span) = if chunk_level {
            let span = u64::from(
                self.geometry
                    .chunk_count(self.data_size)
                    .expect("listed size"),
            );
            (u64::from(held.first), u64::from(held.count), span)
        } else {
            (
                held.start,
                take,
                self.data_size.div_ceil(self.geometry.segment_size()),
            )
        };
        self.flip_data(held, one);
        self.flip_proof(held, one);
        if at + len < span {
            self.honest(held);
            self.want(at + 1, self.slide(held, at + 1), "next start", false);
        }
        if let Some(other) = other_start(at, len, span) {
            self.flip_other(held, other, take);
        }
    }

    /// Honest bytes pass, then each changed copy must miss the chunk root.
    fn flip_data(&mut self, held: &Held, one: bool) {
        self.honest(held);
        let (g, c, n) = (self.geometry, self.commitment, self.data_size);
        if let Some(bytes) = &held.bytes {
            for offset in pick_indexes(bytes.len(), one) {
                let mut flipped = bytes.clone();
                flipped[offset] ^= 1;
                let opened = verify_segment_range(&g, &c, n, held.start, &flipped, &held.path);
                self.want(held.start, opened, "data byte", true);
            }
            return;
        }
        for offset in pick_indexes(held.roots.len(), one) {
            let index = held.first + offset as u32;
            let opened = root_cmp(self.chunk_hash(index, true), held.roots[offset]);
            self.want(held.start, opened, "data byte", true);
        }
    }

    /// The same proof passes, then any verifier error rejects a flipped byte.
    fn flip_proof(&mut self, held: &Held, one: bool) {
        self.honest(held);
        let (g, c, n) = (self.geometry, self.commitment, self.data_size);
        for index in pick_indexes(held.path.as_bytes().len(), one) {
            let mut flipped = held.path.as_bytes().to_vec();
            flipped[index] ^= 1;
            let path = DataPath::from_untrusted_bytes(flipped);
            let opened = if let Some(bytes) = &held.bytes {
                verify_segment_range(&g, &c, n, held.start, bytes, &path)
            } else {
                verify_chunk_root_range(&g, &c, n, held.first, held.count, &path).map(|_| ())
            };
            self.want(held.start, opened, "proof byte", false);
        }
    }

    fn flip_other(&mut self, held: &Held, other: u64, take: u64) {
        let (g, c, n) = (self.geometry, self.commitment, self.data_size);
        if held.bytes.is_none() {
            self.honest(held);
            let opened = root_cmp(self.chunk_hash(other as u32, false), held.roots[0]);
            self.want(held.start, opened, "other range", true);
            return;
        }
        let bytes = held.bytes.as_deref().expect("segment bytes");
        let other_bytes = segment_bytes(&g, n, other, take);
        if other_bytes.len() != bytes.len() {
            return;
        }
        self.honest(held);
        let opened = verify_segment_range(&g, &c, n, held.start, &other_bytes, &held.path);
        self.want(held.start, opened, "other range", true);
    }

    /// The input this group mutates still verifies.
    fn honest(&self, held: &Held) {
        let (g, c, n) = (self.geometry, self.commitment, self.data_size);
        if let Some(bytes) = &held.bytes {
            verify_segment_range(&g, &c, n, held.start, bytes, &held.path).unwrap_or_else(|err| {
                self.fail(held.start, &format!("honest input was rejected: {err}"))
            });
            return;
        }
        let roots = verify_chunk_root_range(&g, &c, n, held.first, held.count, &held.path)
            .unwrap_or_else(|err| {
                self.fail(held.start, &format!("honest input was rejected: {err}"))
            });
        assert_eq!(roots.len(), held.count as usize, "verifier root count");
        assert_eq!(roots, held.roots, "honest roots changed");
    }

    fn slide(&self, held: &Held, start: u64) -> Result<(), VerifyError> {
        let (g, c, n) = (self.geometry, self.commitment, self.data_size);
        if let Some(bytes) = &held.bytes {
            return verify_segment_range(&g, &c, n, start, bytes, &held.path);
        }
        verify_chunk_root_range(&g, &c, n, start as u32, held.count, &held.path).map(|_| ())
    }

    fn chunk_hash(&self, index: u32, flip: bool) -> NodeHash {
        let len = chunk_len(&self.geometry, self.data_size, index);
        let mut buf = vec![0_u8; len];
        fill_chunk(index, &mut buf);
        if flip {
            buf[0] ^= 1;
        }
        chunk_root(&self.geometry, &buf).expect("chunk length")
    }

    /// Changed data must be `ChunkRootMismatch`. A changed proof may fail earlier.
    fn want(&mut self, start: u64, opened: Result<(), VerifyError>, what: &str, data: bool) {
        match (data, opened) {
            (_, Err(VerifyError::ChunkRootMismatch)) | (false, Err(_)) => {}
            (_, Ok(())) => self.fail(start, &format!("{what} was accepted")),
            (_, Err(err)) => self.fail(start, &format!("{what} failed as {err}")),
        }
        self.counts.rejected += 1;
    }

    fn fail(&self, start: u64, problem: &str) -> ! {
        panic!(
            "{} {} range {} at start {start}: {problem}",
            self.level, self.tx, self.range
        );
    }
}

fn root_cmp(got: NodeHash, expected: NodeHash) -> Result<(), VerifyError> {
    if got == expected {
        Ok(())
    } else {
        Err(VerifyError::ChunkRootMismatch)
    }
}

fn prove_segment(
    tree: &DataTree,
    geometry: &Geometry,
    data_size: u64,
    first: u64,
    count: u64,
    head: &mut [u8],
    tail: &mut [u8],
) -> Vec<u8> {
    let per_chunk = u64::from(geometry.segments_per_chunk());
    let first_chunk = (first / per_chunk) as u32;
    let last_chunk = ((first + count - 1) / per_chunk) as u32;
    let head_len = chunk_len(geometry, data_size, first_chunk);
    fill_chunk(first_chunk, &mut head[..head_len]);
    let proof = if first_chunk == last_chunk {
        tree.segment_range_proof(first, count, &head[..head_len], &head[..head_len])
    } else {
        let tail_len = chunk_len(geometry, data_size, last_chunk);
        fill_chunk(last_chunk, &mut tail[..tail_len]);
        tree.segment_range_proof(first, count, &head[..head_len], &tail[..tail_len])
    };
    proof.expect("segment range").into_bytes()
}

fn chunk_len(geometry: &Geometry, data_size: u64, index: u32) -> usize {
    geometry.chunk_len(data_size, index).expect("covered chunk") as usize
}

fn segment_bytes(geometry: &Geometry, data_size: u64, first: u64, count: u64) -> Vec<u8> {
    let segment_size = geometry.segment_size();
    let chunk_size = geometry.chunk_size();
    let total = covered_bytes(first, count, segment_size, data_size);
    let mut out = vec![0_u8; total as usize];
    let mut buf = vec![0_u8; chunk_size as usize];
    let per_chunk = u64::from(geometry.segments_per_chunk());
    let mut cursor = 0_usize;
    for chunk in first / per_chunk..=(first + count - 1) / per_chunk {
        let origin = chunk * chunk_size;
        let chunk_length = (data_size - origin).min(chunk_size);
        let from = (first * segment_size).max(origin);
        let to = (first * segment_size + total).min(origin + chunk_length);
        let offset = (from - origin) as usize;
        let len = (to - from) as usize;
        fill_chunk(chunk as u32, &mut buf[..offset + len]);
        out[cursor..cursor + len].copy_from_slice(&buf[offset..offset + len]);
        cursor += len;
    }
    out
}

fn suffix_parts<'a>(
    geometry: &Geometry,
    first: u64,
    count: u64,
    proof: &'a [u8],
) -> (u32, u32, &'a [u8]) {
    let per_chunk = u64::from(geometry.segments_per_chunk());
    let end = first + count;
    let prefix = in_chunk_prefix(geometry, first, count);
    let suffix = proof
        .get(prefix..)
        .unwrap_or_else(|| panic!("segment proof is shorter than its in-chunk prefix"));
    let first_chunk = (first / per_chunk) as u32;
    let last_chunk = ((end - 1) / per_chunk) as u32;
    (first_chunk, last_chunk - first_chunk + 1, suffix)
}

/// Hashes outside the covered segments. Each set bit is one missing subtree.
fn in_chunk_prefix(geometry: &Geometry, first: u64, count: u64) -> usize {
    let width = u64::from(geometry.segments_per_chunk());
    let end = first + count;
    let outside = (first % width).count_ones() + ((width - (end % width)) % width).count_ones();
    outside as usize * HASH_SIZE
}

fn watch(starts: &[u64], mut prove: impl FnMut(u64) -> Vec<u8>) -> Ends {
    let mut small = At {
        start: 0,
        bytes: Vec::new(),
    };
    let mut large = At {
        start: 0,
        bytes: Vec::new(),
    };
    let mut made = 0_u64;
    for (nth, &start) in starts.iter().enumerate() {
        let proof = prove(start);
        made += 1;
        if nth == 0 || proof.len() < small.bytes.len() {
            small = At {
                start,
                bytes: proof.clone(),
            };
        }
        if nth == 0 || proof.len() > large.bytes.len() {
            large = At {
                start,
                bytes: proof,
            };
        }
    }
    Ends { made, small, large }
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
    if last > 0 {
        let n = sample.min(last as usize + 1);
        for step in 0..n {
            let at = (step as u128 * u128::from(last)) / (n as u128 - 1);
            push_start(&mut starts, last, at as i64);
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
    ((start + count) * unit).min(data_size) - start * unit
}

fn other_start(start: u64, len: u64, span: u64) -> Option<u64> {
    if start + len < span {
        Some(start + 1)
    } else {
        (start > 0).then_some(0)
    }
}

fn pick_indexes(len: usize, one: bool) -> Vec<usize> {
    assert!(len > 0, "a proof and a range are nonempty");
    if one {
        return vec![0];
    }
    let mut picked = vec![0];
    for index in [len / 2, len - 1] {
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
