//! Edge-biased proptest inputs for the whole geometry and integer space.
//!
//! `ProptestConfig::with_cases` writes `cases` after `ProptestConfig::default`
//! has already applied `PROPTEST_CASES` (proptest reads that variable only
//! while building the process-wide default). [`case_config`] keeps the variable
//! when it is set, so a soak raises every property test together:
//!
//! ```text
//! cat > /tmp/data-tree-soak-nextest.toml <<'EOF'
//! [profile.default]
//! slow-timeout = { period = "20m", terminate-after = 2 }
//! EOF
//! PROPTEST_CASES=330000 XTASK_NO_PRUNE=1 cargo nextest run -p irys-data-tree \
//!   --config-file /tmp/data-tree-soak-nextest.toml \
//!   -E 'test(/::panic_freedom::/) | test(/::differential::/) | test(/::builder_props::/) | test(/::geometry_props::/) | test(/::empty_siblings::/) | test(/::props::/)'
//! ```
//!
//! That filter is every property module: `panic_freedom`, `differential`,
//! `builder_props`, `geometry_props`, `empty_siblings`, and `props`. `props`
//! uses bare `proptest!`, so `PROPTEST_CASES` still scales it through the
//! process default. A new property module has to be added to the filter.
//!
//! The repo's default nextest profile kills a test after two 30 s periods.
//! The temporary config raises that for the soak only. Nextest runs those
//! tests in parallel, so the wall clock is the slowest one. The honest-tree
//! test in `differential` is about 4 seconds at 2000 cases on an opt-level 3
//! dev build, so 330000 cases is about ten minutes. An unset variable uses the
//! per-test count passed to [`case_config`]. A value proptest cannot parse as
//! `u32` leaves the built-in default of 256.
//!
//! Failure persistence stays on. Both branches start from `ProptestConfig::default`,
//! which records failures under `crates/data-tree/proptest-regressions/`
//! (proptest's `SourceParallel("proptest-regressions")`, next to this crate's
//! `src/lib.rs`). Check in a file a real failure produces.
//!
//! The harness functions in the other test modules take plain values and
//! `assert`. A later coverage-guided fuzzer can call them without proptest.

use proptest::prelude::*;

use crate::geometry::{Geometry, MAX_CHUNK_COUNT, MAX_SEGMENTS_PER_CHUNK};
use crate::shape::depth;
use crate::types::{CHUNK_ROOT_ITEM_SIZE, DataCommitment, DataRoot, HASH_SIZE, SEGMENT_INDEX_LEN};

/// How often to draw `0`, `1`, `2`, `MAX - 1`, or `MAX` against the other arms.
const EXTREME_VALUE_WEIGHT: u32 = 4;

/// How often to draw `2^k - 1`, `2^k`, and `2^k + 1`.
const POWER_OF_TWO_WEIGHT: u32 = 8;

/// How often to draw a uniform value of the whole integer type.
const UNIFORM_VALUE_WEIGHT: u32 = 4;

/// How often to draw [`Geometry::TESTING`] or [`Geometry::MAINNET`].
const PRESET_GEOMETRY_WEIGHT: u32 = 4;

/// How often to draw one edge geometry (one segment, max segments, one-byte
/// segments, one chunk, or the largest product that fits `u64`).
const EDGE_GEOMETRY_WEIGHT: u32 = 3;

/// How often to draw a geometry whose parameters are uniform inside the rules.
const UNIFORM_GEOMETRY_WEIGHT: u32 = 4;

/// How often a length is one of the listed edges rather than uniform in range.
const BIASED_LENGTH_WEIGHT: u32 = 5;

/// Longest `bytes` or `proof` slice the untrusted-input properties allocate.
///
/// Verifiers compare the length before they hash (spec §5, §9). A length above
/// this cap is omitted from the edge list, and the case still passes a short
/// slice, so the length check runs. When the interesting length fits, it is a
/// candidate and the hasher runs.
const UNTRUSTED_INPUT_BYTE_CAP: usize = 4 * 1024;

/// Chunk cap for one honest upload. Past this, the sum check samples instead
/// of walking every chunk.
pub(super) const HONEST_TREE_MAX_CHUNKS: u32 = 64;

/// Byte cap for one honest upload. Hashing stays on a few kilobytes per case
/// (spec §8: the bytes dominate the time).
pub(super) const HONEST_TREE_MAX_BYTES: u64 = 16 * 1024;

/// Case count for one property.
///
/// See the module comment for the soak command. `PROPTEST_CASES` wins when set.
pub(super) fn case_config(default_cases: u32) -> ProptestConfig {
    if std::env::var_os("PROPTEST_CASES").is_some() {
        ProptestConfig::default()
    } else {
        ProptestConfig::with_cases(default_cases)
    }
}

/// `0`, `1`, `2`, `u64::MAX - 1`, `u64::MAX`, every power of two and the values
/// one away from it, plus a uniform `u64`.
pub(super) fn edge_biased_u64() -> impl Strategy<Value = u64> {
    prop_oneof![
        EXTREME_VALUE_WEIGHT => Just(0_u64),
        EXTREME_VALUE_WEIGHT => Just(1_u64),
        EXTREME_VALUE_WEIGHT => Just(2_u64),
        EXTREME_VALUE_WEIGHT => Just(u64::MAX - 1),
        EXTREME_VALUE_WEIGHT => Just(u64::MAX),
        POWER_OF_TWO_WEIGHT => power_of_two_neighborhood_u64(),
        UNIFORM_VALUE_WEIGHT => any::<u64>(),
    ]
}

/// `0`, `1`, `2`, `u32::MAX - 1`, `u32::MAX`, every power of two and the values
/// one away from it, plus a uniform `u32`.
pub(super) fn edge_biased_u32() -> impl Strategy<Value = u32> {
    prop_oneof![
        EXTREME_VALUE_WEIGHT => Just(0_u32),
        EXTREME_VALUE_WEIGHT => Just(1_u32),
        EXTREME_VALUE_WEIGHT => Just(2_u32),
        EXTREME_VALUE_WEIGHT => Just(u32::MAX - 1),
        EXTREME_VALUE_WEIGHT => Just(u32::MAX),
        POWER_OF_TWO_WEIGHT => power_of_two_neighborhood_u32(),
        UNIFORM_VALUE_WEIGHT => any::<u32>(),
    ]
}

fn power_of_two_neighborhood_u64() -> impl Strategy<Value = u64> {
    // Shifts `0..64`. `2^63 + 1` still fits in `u64`.
    (0..u64::BITS).prop_flat_map(|shift| {
        let power = 1_u64 << shift;
        let below = power - 1;
        let above = power + 1;
        prop_oneof![Just(below), Just(power), Just(above)]
    })
}

fn power_of_two_neighborhood_u32() -> impl Strategy<Value = u32> {
    // Shifts `0..32`. `2^31 + 1` still fits in `u32`.
    (0..u32::BITS).prop_flat_map(|shift| {
        let power = 1_u32 << shift;
        let below = power - 1;
        let above = power + 1;
        prop_oneof![Just(below), Just(power), Just(above)]
    })
}

/// Any geometry [`Geometry::new`] accepts, weighted toward the spec edges.
pub(super) fn any_geometry() -> impl Strategy<Value = Geometry> {
    prop_oneof![
        PRESET_GEOMETRY_WEIGHT => Just(Geometry::TESTING),
        PRESET_GEOMETRY_WEIGHT => Just(Geometry::MAINNET),
        EDGE_GEOMETRY_WEIGHT => one_segment_geometry(),
        EDGE_GEOMETRY_WEIGHT => max_segments_geometry(),
        EDGE_GEOMETRY_WEIGHT => one_byte_segment_geometry(),
        EDGE_GEOMETRY_WEIGHT => one_chunk_geometry(),
        EDGE_GEOMETRY_WEIGHT => largest_product_geometry(),
        UNIFORM_GEOMETRY_WEIGHT => uniform_geometry(),
    ]
}

/// Parameters [`Geometry::new`] must reject (spec §2). Each arm breaks one rule.
#[derive(Debug, Clone)]
pub(super) struct RejectedGeometry {
    /// Candidate `chunk_size`. May be 0 or not a multiple of `segment_size`.
    pub chunk_size: u64,
    /// Candidate `segment_size`. May be 0, not divide `chunk_size`, or yield invalid `segments_per_chunk`.
    pub segment_size: u64,
}

pub(super) fn rejected_geometry() -> impl Strategy<Value = RejectedGeometry> {
    prop_oneof![
        3 => bad_segments_per_chunk(),
        2 => zero_chunk_size(),
        2 => zero_segment_size(),
        3 => chunk_size_not_multiple(),
        3 => product_overflows(),
    ]
}

/// `data_size` weighted toward 0, the type extremes, and this geometry's
/// chunk-count boundaries (spec §2).
pub(super) fn edge_biased_data_size(geometry: Geometry) -> impl Strategy<Value = u64> {
    let boundaries = data_size_boundaries(geometry);
    let boundary_count = boundaries.len();
    prop_oneof![
        POWER_OF_TWO_WEIGHT => (0..boundary_count).prop_map(move |index| boundaries[index]),
        UNIFORM_VALUE_WEIGHT => edge_biased_u64(),
    ]
}

/// Chunk index weighted toward 0 and the chunk-count boundary when `data_size`
/// is in range, otherwise the plain `u32` edges.
pub(super) fn edge_biased_chunk_index(geometry: Geometry, data_size: u64) -> BoxedStrategy<u32> {
    match geometry.chunk_count(data_size) {
        Ok(chunk_count) => edge_biased_around(chunk_count).boxed(),
        Err(_) => edge_biased_u32().boxed(),
    }
}

/// Segment index weighted toward 0 and `segments_per_chunk` (the first index
/// the geometry rejects, spec §2).
pub(super) fn edge_biased_segment_index(segments_per_chunk: u32) -> impl Strategy<Value = u32> {
    edge_biased_around(segments_per_chunk)
}

/// `(leaf_index, leaf_count)` for the `TxRootTree` verifier.
///
/// Counts include 0, small values, `u32::MAX`, `u32::MAX + 1`, and `usize::MAX`.
/// One arm draws an index below the count. Other arms draw the same edges, so
/// an index at or above the count still appears.
pub(super) fn tx_root_leaf_index_and_count() -> impl Strategy<Value = (usize, usize)> {
    tx_root_count_edge().prop_flat_map(|leaf_count| {
        let index = if leaf_count == 0 {
            prop_oneof![
                EXTREME_VALUE_WEIGHT => Just(0_usize),
                UNIFORM_VALUE_WEIGHT => tx_root_count_edge(),
            ]
            .boxed()
        } else {
            prop_oneof![
                EXTREME_VALUE_WEIGHT => Just(0_usize),
                EXTREME_VALUE_WEIGHT => Just(leaf_count - 1),
                UNIFORM_VALUE_WEIGHT => 0..leaf_count,
                UNIFORM_VALUE_WEIGHT => tx_root_count_edge(),
            ]
            .boxed()
        };
        index.prop_map(move |leaf_index| (leaf_index, leaf_count))
    })
}

/// `0`, small counts, `u32::MAX`, `u32::MAX + 1`, `usize::MAX`, and a uniform `usize`.
fn tx_root_count_edge() -> impl Strategy<Value = usize> {
    let max_u32 = usize::try_from(u32::MAX).unwrap_or(usize::MAX);
    let above_u32 = max_u32.saturating_add(1);
    prop_oneof![
        EXTREME_VALUE_WEIGHT => Just(0_usize),
        EXTREME_VALUE_WEIGHT => Just(1_usize),
        EXTREME_VALUE_WEIGHT => Just(2_usize),
        EXTREME_VALUE_WEIGHT => Just(3_usize),
        EXTREME_VALUE_WEIGHT => Just(8_usize),
        EXTREME_VALUE_WEIGHT => Just(max_u32),
        EXTREME_VALUE_WEIGHT => Just(above_u32),
        EXTREME_VALUE_WEIGHT => Just(usize::MAX),
        UNIFORM_VALUE_WEIGHT => any::<usize>(),
    ]
}

/// `(chunk_index, chunk_count)` with `chunk_count >= 1` and
/// `chunk_index < chunk_count`. That is `depth`'s precondition (spec §5).
pub(super) fn chunk_index_below_count() -> impl Strategy<Value = (u32, u32)> {
    // `edge_biased_u32` draws 0 often. Map it to 1 so `C = 1` (a proof that is
    // only the index and the chunk root, spec §5) stays an edge instead of being dropped.
    edge_biased_u32()
        .prop_map(|chunk_count| if chunk_count == 0 { 1 } else { chunk_count })
        .prop_flat_map(|chunk_count| {
            let last = chunk_count - 1;
            prop_oneof![
                EXTREME_VALUE_WEIGHT => Just(0_u32),
                EXTREME_VALUE_WEIGHT => Just(last),
                UNIFORM_VALUE_WEIGHT => 0..chunk_count,
            ]
            .prop_map(move |chunk_index| (chunk_index, chunk_count))
        })
}

/// Untrusted verifier input. Lengths prefer the spec boundaries that fit
/// [`UNTRUSTED_INPUT_BYTE_CAP`].
#[derive(Debug, Clone)]
pub(super) struct UntrustedVerifierInput {
    /// Geometry under test.
    pub geometry: Geometry,
    /// Not derived from a tree. `Ok` from a verifier would be a preimage.
    pub commitment: DataCommitment,
    /// Root passed to `verify_size`. Independent of `commitment`.
    pub data_root: DataRoot,
    /// `n` in spec §2.
    pub data_size: u64,
    /// `c` in spec §2.
    pub chunk_index: u32,
    /// `j` in spec §2.
    pub segment_index: u32,
    /// Candidate chunk or segment bytes.
    pub bytes: Vec<u8>,
    /// Candidate proof bytes.
    pub proof: Vec<u8>,
}

pub(super) fn untrusted_verifier_input() -> impl Strategy<Value = UntrustedVerifierInput> {
    any_geometry().prop_flat_map(|geometry| {
        edge_biased_data_size(geometry)
            .prop_flat_map(move |data_size| {
                (
                    edge_biased_chunk_index(geometry, data_size),
                    edge_biased_segment_index(geometry.segments_per_chunk()),
                    any::<[u8; HASH_SIZE]>(),
                    any::<[u8; HASH_SIZE]>(),
                )
                    .prop_flat_map(
                        move |(chunk_index, segment_index, commitment, root)| {
                            let byte_lengths = byte_length_choices(
                                geometry,
                                data_size,
                                chunk_index,
                                segment_index,
                            );
                            let proof_lengths =
                                proof_length_choices(geometry, data_size, chunk_index);
                            (biased_length(byte_lengths), biased_length(proof_lengths))
                                .prop_flat_map(|(byte_length, proof_length)| {
                                    (
                                        prop::collection::vec(any::<u8>(), byte_length),
                                        prop::collection::vec(any::<u8>(), proof_length),
                                    )
                                })
                                .prop_map(move |(bytes, mut proof)| {
                                    // A random index stops almost every path at the index
                                    // check. Half of the paths name the asked chunk/segment.
                                    if commitment[0] & 1 == 0 {
                                        write_proof_indexes(
                                            geometry,
                                            &mut proof,
                                            chunk_index,
                                            segment_index,
                                        );
                                    }
                                    UntrustedVerifierInput {
                                        geometry,
                                        commitment: DataCommitment::from(commitment),
                                        data_root: DataRoot::from(root),
                                        data_size,
                                        chunk_index,
                                        segment_index,
                                        bytes,
                                        proof,
                                    }
                                })
                        },
                    )
            })
            .boxed()
    })
}

/// Write `be16(s)` / `be32(c)` where a chunk path or segment proof carries them (spec §5).
///
/// A chunk path has length `4 mod 32` and starts with `be32(c)` at byte 0. A
/// single-segment proof has length `6 mod 32` and starts with `be16(s)`, then
/// the in-chunk siblings, then `be32(c)`.
fn write_proof_indexes(geometry: Geometry, proof: &mut [u8], chunk_index: u32, segment_index: u32) {
    let in_chunk_bytes = usize::try_from(geometry.height()).expect("height fits usize") * HASH_SIZE;
    if proof.len() % HASH_SIZE == SEGMENT_INDEX_LEN + size_of::<u32>() {
        if let (Ok(seg), Some(prefix)) = (
            u16::try_from(segment_index),
            proof.first_chunk_mut::<SEGMENT_INDEX_LEN>(),
        ) {
            *prefix = seg.to_be_bytes();
        }
        if let Some(index) = proof
            .get_mut(SEGMENT_INDEX_LEN + in_chunk_bytes..)
            .and_then(|path| path.first_chunk_mut::<{ size_of::<u32>() }>())
        {
            *index = chunk_index.to_be_bytes();
        }
    } else if let Some(index) = proof.first_chunk_mut::<{ size_of::<u32>() }>() {
        *index = chunk_index.to_be_bytes();
    }
}

/// Small geometry and a non-empty upload of at most [`HONEST_TREE_MAX_BYTES`].
#[derive(Debug, Clone)]
pub(super) struct HonestUpload {
    /// Geometry used by the upload.
    pub geometry: Geometry,
    /// Upload bytes. Length is at least 1 and at most the byte cap.
    pub bytes: Vec<u8>,
    /// Picks indexes inside the finished tree.
    pub probe: u64,
}

pub(super) fn honest_upload() -> impl Strategy<Value = HonestUpload> {
    small_geometry().prop_flat_map(|geometry| {
        let max_bytes = honest_byte_limit(geometry);
        let chunk_size =
            usize::try_from(geometry.chunk_size()).expect("small chunk size fits usize");
        (honest_bytes(max_bytes, chunk_size), any::<u64>()).prop_map(move |(bytes, probe)| {
            HonestUpload {
                geometry,
                bytes,
                probe,
            }
        })
    })
}

/// Push length for a builder: `0`, `1`, `chunk_size - 1`, `chunk_size`,
/// `chunk_size + 1`, plus two chunks. Two chunks is where a parallel batch
/// splits (spec §4). `chunk_size` fits `usize` for builder geometries.
pub(super) fn edge_biased_push_length(chunk_size: u64) -> impl Strategy<Value = usize> {
    let chunk_size = usize::try_from(chunk_size).expect("builder chunk_size fits usize");
    let two_chunks = chunk_size.saturating_mul(2);
    let mut edges = vec![
        0,
        1,
        chunk_size.saturating_sub(1),
        chunk_size,
        chunk_size.saturating_add(1),
        two_chunks,
        two_chunks.saturating_add(1),
    ];
    edges.retain(|length| *length <= two_chunks.saturating_add(1));
    let longest = two_chunks.saturating_add(1);
    biased_length_up_to(edges, longest)
}

fn edge_biased_around(boundary: u32) -> impl Strategy<Value = u32> {
    let below = boundary.saturating_sub(1);
    let above = boundary.saturating_add(1);
    prop_oneof![
        EXTREME_VALUE_WEIGHT => Just(0_u32),
        EXTREME_VALUE_WEIGHT => Just(below),
        EXTREME_VALUE_WEIGHT => Just(boundary),
        EXTREME_VALUE_WEIGHT => Just(above),
        POWER_OF_TWO_WEIGHT => edge_biased_u32(),
    ]
}

fn any_segments_per_chunk() -> impl Strategy<Value = u32> {
    let powers: Vec<u32> = (0..=MAX_SEGMENTS_PER_CHUNK.trailing_zeros())
        .map(|shift| 1_u32 << shift)
        .collect();
    let power_count = powers.len();
    prop_oneof![
        EDGE_GEOMETRY_WEIGHT => Just(1_u32),
        PRESET_GEOMETRY_WEIGHT => Just(Geometry::TESTING.segments_per_chunk()),
        PRESET_GEOMETRY_WEIGHT => Just(Geometry::MAINNET.segments_per_chunk()),
        EDGE_GEOMETRY_WEIGHT => Just(MAX_SEGMENTS_PER_CHUNK),
        UNIFORM_GEOMETRY_WEIGHT => (0..power_count).prop_map(move |index| powers[index]),
    ]
}

fn one_segment_geometry() -> impl Strategy<Value = Geometry> {
    // `segments_per_chunk = 1` (`segment_size == chunk_size`). Height is `log2(1) = 0` (spec §2).
    const ONE_SEGMENT: u32 = 1;
    chunk_size_choices(ONE_SEGMENT).prop_map(move |chunk_size| {
        Geometry::new(chunk_size, chunk_size).expect("one segment and a fitting chunk size")
    })
}

fn max_segments_geometry() -> impl Strategy<Value = Geometry> {
    chunk_size_choices(MAX_SEGMENTS_PER_CHUNK).prop_map(|chunk_size| {
        Geometry::new(chunk_size, chunk_size / u64::from(MAX_SEGMENTS_PER_CHUNK))
            .expect("max segments and a fitting chunk size")
    })
}

fn one_byte_segment_geometry() -> impl Strategy<Value = Geometry> {
    // `segment_size == 1`, so `chunk_size == segments_per_chunk` (spec §2).
    any_segments_per_chunk().prop_map(|segments_per_chunk| {
        let chunk_size = u64::from(segments_per_chunk);
        Geometry::new(chunk_size, 1).expect("one-byte segments fit: segments_per_chunk <= 256")
    })
}

fn one_chunk_geometry() -> impl Strategy<Value = Geometry> {
    any_segments_per_chunk().prop_flat_map(|segments_per_chunk| {
        chunk_size_choices(segments_per_chunk).prop_map(move |chunk_size| {
            Geometry::new(chunk_size, chunk_size / u64::from(segments_per_chunk))
                .expect("a multiple of segments_per_chunk within the tree bound")
        })
    })
}

fn largest_product_geometry() -> impl Strategy<Value = Geometry> {
    // `chunk_size` is the greatest multiple of `segments_per_chunk` whose
    // product with `MAX_CHUNK_COUNT` still fits `u64` (spec §2).
    any_segments_per_chunk().prop_map(|segments_per_chunk| {
        let chunk_size = largest_chunk_size(segments_per_chunk);
        Geometry::new(chunk_size, chunk_size / u64::from(segments_per_chunk))
            .expect("largest fitting chunk size is accepted")
    })
}

fn uniform_geometry() -> impl Strategy<Value = Geometry> {
    any_segments_per_chunk().prop_flat_map(|segments_per_chunk| {
        let segment_count = u64::from(segments_per_chunk);
        let largest = largest_chunk_size(segments_per_chunk);
        let max_factor = largest / segment_count;
        (1_u64..=max_factor).prop_map(move |segment_size| {
            Geometry::new(segment_size * segment_count, segment_size)
                .expect("factor is at most the largest that fits")
        })
    })
}

fn chunk_size_choices(segments_per_chunk: u32) -> impl Strategy<Value = u64> {
    let segment_count = u64::from(segments_per_chunk);
    let largest = largest_chunk_size(segments_per_chunk);
    let max_factor = largest / segment_count;
    prop_oneof![
        EDGE_GEOMETRY_WEIGHT => Just(segment_count),
        EDGE_GEOMETRY_WEIGHT => Just(largest),
        UNIFORM_GEOMETRY_WEIGHT => {
            (1_u64..=max_factor).prop_map(move |factor| factor * segment_count)
        },
    ]
}

/// Greatest `chunk_size` that is a multiple of `segments_per_chunk` and whose
/// product with `MAX_CHUNK_COUNT` fits `u64`.
///
/// Every power-of-two segment count in `1..=MAX_SEGMENTS_PER_CHUNK` has one:
/// `u64::MAX / u32::MAX` is greater than 256.
fn largest_chunk_size(segments_per_chunk: u32) -> u64 {
    let segment_count = u64::from(segments_per_chunk);
    let max_chunks = u64::from(MAX_CHUNK_COUNT);
    let largest_that_fits = u64::MAX / max_chunks;
    let chunk_size = largest_that_fits - (largest_that_fits % segment_count);
    debug_assert!(chunk_size >= segment_count);
    debug_assert!(chunk_size.checked_mul(max_chunks).is_some());
    chunk_size
}

fn bad_segments_per_chunk() -> impl Strategy<Value = RejectedGeometry> {
    (rejected_segments_per_chunk(), 1_u64..=1024).prop_map(|(segments_per_chunk, segment_size)| {
        let spc = u64::from(segments_per_chunk);
        let chunk_size = spc.saturating_mul(segment_size);
        let actual_seg = if chunk_size == u64::MAX {
            1
        } else {
            segment_size
        };
        RejectedGeometry {
            chunk_size: spc.checked_mul(actual_seg).unwrap_or(spc),
            segment_size: actual_seg,
        }
    })
}

fn rejected_segments_per_chunk() -> impl Strategy<Value = u32> {
    // Inside `1..=MAX`, the values that are not powers of two. The range is
    // 256 wide, so the filter rejects only the nine legal powers.
    let in_range_not_power = (1_u32..=MAX_SEGMENTS_PER_CHUNK)
        .prop_filter("power of two", |value| !value.is_power_of_two());
    prop_oneof![
        EXTREME_VALUE_WEIGHT => Just(MAX_SEGMENTS_PER_CHUNK + 1),
        EXTREME_VALUE_WEIGHT => Just(u32::MAX),
        POWER_OF_TWO_WEIGHT => in_range_not_power,
        UNIFORM_VALUE_WEIGHT => (MAX_SEGMENTS_PER_CHUNK + 1)..=u32::MAX,
    ]
}

fn zero_chunk_size() -> impl Strategy<Value = RejectedGeometry> {
    edge_biased_u64().prop_map(|segment_size| RejectedGeometry {
        chunk_size: 0,
        segment_size,
    })
}

fn zero_segment_size() -> impl Strategy<Value = RejectedGeometry> {
    edge_biased_u64().prop_map(|chunk_size| RejectedGeometry {
        chunk_size,
        segment_size: 0,
    })
}

fn chunk_size_not_multiple() -> impl Strategy<Value = RejectedGeometry> {
    (2_u64..=4096, edge_biased_u64()).prop_map(|(segment_size, quotient)| {
        // Remainder is in `1..segment_size`, so `chunk_size` is not a multiple.
        let remainder = 1 + (quotient % (segment_size - 1));
        let chunk_size = match quotient.checked_mul(segment_size) {
            Some(base) => base.checked_add(remainder).unwrap_or(remainder),
            None => remainder,
        };
        debug_assert_ne!(chunk_size % segment_size, 0);
        debug_assert_ne!(chunk_size, 0);
        RejectedGeometry {
            chunk_size,
            segment_size,
        }
    })
}

fn product_overflows() -> impl Strategy<Value = RejectedGeometry> {
    (any_segments_per_chunk(), edge_biased_u64()).prop_map(|(segments_per_chunk, seed)| {
        let chunk_size = overflowing_chunk_size(segments_per_chunk, seed);
        let segment_size = chunk_size / u64::from(segments_per_chunk);
        RejectedGeometry {
            chunk_size,
            segment_size,
        }
    })
}

/// A positive multiple of `segments_per_chunk` whose product with
/// `MAX_CHUNK_COUNT` does not fit `u64`.
fn overflowing_chunk_size(segments_per_chunk: u32, seed: u64) -> u64 {
    let segment_count = u64::from(segments_per_chunk);
    let max_chunks = u64::from(MAX_CHUNK_COUNT);
    let largest_that_fits = u64::MAX / max_chunks;
    // Smallest factor whose multiple is strictly above `largest_that_fits`.
    let first_factor = largest_that_fits / segment_count + 1;
    let max_factor = u64::MAX / segment_count;
    debug_assert!(first_factor <= max_factor);
    let span = max_factor - first_factor;
    let factor = first_factor + if span == 0 { 0 } else { seed % (span + 1) };
    let chunk_size = factor * segment_count;
    debug_assert!(chunk_size > largest_that_fits);
    debug_assert!(chunk_size.checked_mul(max_chunks).is_none());
    chunk_size
}

fn data_size_boundaries(geometry: Geometry) -> Vec<u64> {
    let chunk_size = geometry.chunk_size();
    let max_data_size = geometry.max_data_size();
    let mut boundaries = vec![0, 1, chunk_size, max_data_size];
    if chunk_size > 1 {
        boundaries.push(chunk_size - 1);
    }
    if let Some(above_chunk) = chunk_size.checked_add(1) {
        boundaries.push(above_chunk);
    }
    if max_data_size > 1 {
        boundaries.push(max_data_size - 1);
    }
    if let Some(above_max) = max_data_size.checked_add(1) {
        boundaries.push(above_max);
    }
    if let Some(two_chunks) = chunk_size.checked_mul(2) {
        boundaries.push(two_chunks.saturating_sub(1));
        boundaries.push(two_chunks);
    }
    boundaries
}

fn byte_length_choices(
    geometry: Geometry,
    data_size: u64,
    chunk_index: u32,
    segment_index: u32,
) -> Vec<usize> {
    let mut lengths = vec![0, 1];
    push_length_near(&mut lengths, geometry.chunk_size());
    if let Ok(chunk_length) = geometry.chunk_len(data_size, chunk_index) {
        push_length_near(&mut lengths, chunk_length);
    }
    if let Ok(segment_length) = geometry.segment_len(data_size, chunk_index, segment_index) {
        push_length_near(&mut lengths, segment_length);
    }
    lengths.retain(|length| *length <= UNTRUSTED_INPUT_BYTE_CAP);
    if lengths.is_empty() {
        lengths.push(0);
    }
    lengths
}

fn proof_length_choices(geometry: Geometry, data_size: u64, chunk_index: u32) -> Vec<usize> {
    // One byte off a single hash, and the hash width itself. An obsolete path is
    // `32 × k` bytes. A chunk path is `36 + 32 × k` bytes (spec §5).
    let mut lengths = vec![0, HASH_SIZE - 1, HASH_SIZE, HASH_SIZE + 1];
    // `depth` is `None` when `chunk_index >= chunk_count` (spec §5).
    if let Ok(chunk_count) = geometry.chunk_count(data_size)
        && chunk_index < chunk_count
    {
        let chunk_depth =
            usize::try_from(depth(chunk_index, chunk_count).expect("chunk_index < chunk_count"))
                .expect("depth fits usize");
        push_path_length_near(&mut lengths, chunk_depth);
        let segment_hashes =
            usize::try_from(geometry.height()).expect("height fits usize") + chunk_depth;
        // The old layout, kept as a near miss, and the single-segment proof
        // `2 + 32 × h + 36 + 32 × depth`.
        push_path_length_near(&mut lengths, segment_hashes);
        if let Some(segment_proof_len) = segment_hashes
            .checked_mul(HASH_SIZE)
            .and_then(|siblings| siblings.checked_add(CHUNK_ROOT_ITEM_SIZE))
            .and_then(|path| path.checked_add(SEGMENT_INDEX_LEN))
        {
            push_length_near(
                &mut lengths,
                u64::try_from(segment_proof_len).expect("proof length fits u64"),
            );
        }
    }
    lengths.retain(|length| *length <= UNTRUSTED_INPUT_BYTE_CAP);
    lengths
}

fn push_length_near(lengths: &mut Vec<usize>, length: u64) {
    for candidate in [length.saturating_sub(1), length, length.saturating_add(1)] {
        if let Ok(candidate) = usize::try_from(candidate) {
            lengths.push(candidate);
        }
    }
}

/// `36 + HASH_SIZE × k` for `k` one below, at, and one above `hash_count`.
fn push_path_length_near(lengths: &mut Vec<usize>, hash_count: usize) {
    for count in [
        hash_count.saturating_sub(1),
        hash_count,
        hash_count.saturating_add(1),
    ] {
        if let Some(length) = count
            .checked_mul(HASH_SIZE)
            .and_then(|siblings| siblings.checked_add(CHUNK_ROOT_ITEM_SIZE))
        {
            lengths.push(length);
        }
    }
}

fn biased_length(lengths: Vec<usize>) -> impl Strategy<Value = usize> {
    biased_length_up_to(lengths, UNTRUSTED_INPUT_BYTE_CAP)
}

fn biased_length_up_to(lengths: Vec<usize>, uniform_max: usize) -> impl Strategy<Value = usize> {
    let lengths = if lengths.is_empty() { vec![0] } else { lengths };
    let last = lengths.len() - 1;
    prop_oneof![
        BIASED_LENGTH_WEIGHT => (0..=last).prop_map(move |index| lengths[index]),
        UNIFORM_VALUE_WEIGHT => 0..=uniform_max,
    ]
}

fn small_geometry() -> impl Strategy<Value = Geometry> {
    let testing_shape = Geometry::new(
        Geometry::TESTING.chunk_size(),
        Geometry::TESTING.segment_size(),
    )
    .expect("testing chunk size with the honest chunk cap");
    prop_oneof![
        PRESET_GEOMETRY_WEIGHT => Just(testing_shape),
        UNIFORM_GEOMETRY_WEIGHT => varied_small_geometry(),
    ]
}

fn varied_small_geometry() -> impl Strategy<Value = Geometry> {
    any_segments_per_chunk().prop_flat_map(|segments_per_chunk| {
        let segment_count = u64::from(segments_per_chunk);
        let max_segment_size = HONEST_TREE_MAX_BYTES / segment_count;
        debug_assert!(max_segment_size >= 1);
        prop_oneof![
            EDGE_GEOMETRY_WEIGHT => Just(1_u64),
            EDGE_GEOMETRY_WEIGHT => Just(max_segment_size),
            UNIFORM_GEOMETRY_WEIGHT => 1_u64..=max_segment_size,
        ]
        .prop_map(move |segment_size| {
            Geometry::new(segment_count * segment_size, segment_size)
                .expect("small geometry fits the byte cap and u64")
        })
    })
}

fn honest_byte_limit(geometry: Geometry) -> usize {
    let by_chunks = geometry
        .chunk_size()
        .saturating_mul(u64::from(HONEST_TREE_MAX_CHUNKS));
    let capped = by_chunks
        .min(HONEST_TREE_MAX_BYTES)
        .min(geometry.max_data_size());
    usize::try_from(capped.max(1)).expect("honest uploads fit usize")
}

fn honest_bytes(max_bytes: usize, chunk_size: usize) -> BoxedStrategy<Vec<u8>> {
    let lengths = honest_lengths(max_bytes, chunk_size);
    prop_oneof![
        4 => owned_bytes(lengths.clone(), max_bytes, None),
        2 => any::<u8>()
            .prop_flat_map(move |byte| owned_bytes(lengths.clone(), max_bytes, Some(byte))),
        2 => repeated_full_chunks(max_bytes, chunk_size),
    ]
    .boxed()
}

fn honest_lengths(max_bytes: usize, chunk_size: usize) -> Vec<usize> {
    let mut lengths = vec![1];
    for candidate in [
        chunk_size.saturating_sub(1),
        chunk_size,
        chunk_size.saturating_add(1),
        chunk_size.saturating_mul(2),
        chunk_size.saturating_mul(2).saturating_add(1),
        max_bytes,
    ] {
        if (1..=max_bytes).contains(&candidate) {
            lengths.push(candidate);
        }
    }
    lengths
}

/// `fixed` sets every byte. `None` draws each byte independently.
/// Empty uploads are rejected by the builder (spec §4), so the length is at least 1.
fn owned_bytes(
    lengths: Vec<usize>,
    max_bytes: usize,
    fixed: Option<u8>,
) -> impl Strategy<Value = Vec<u8>> {
    biased_length_up_to(lengths, max_bytes).prop_flat_map(move |length| {
        let length = length.clamp(1, max_bytes.max(1));
        match fixed {
            Some(byte) => prop::collection::vec(Just(byte), length).boxed(),
            None => prop::collection::vec(any::<u8>(), length).boxed(),
        }
    })
}

fn repeated_full_chunks(max_bytes: usize, chunk_size: usize) -> BoxedStrategy<Vec<u8>> {
    // Two copies of one full chunk, when they fit. Equal bytes at two indexes
    // are the case spec §9 allows: the claim at the other index is true.
    let pair = chunk_size.saturating_mul(2);
    if chunk_size == 0 || pair > max_bytes {
        let length = chunk_size.clamp(1, max_bytes.max(1));
        return prop::collection::vec(any::<u8>(), length).boxed();
    }
    prop::collection::vec(any::<u8>(), chunk_size)
        .prop_map(move |chunk| {
            let mut bytes = Vec::with_capacity(pair);
            bytes.extend_from_slice(&chunk);
            bytes.extend_from_slice(&chunk);
            bytes
        })
        .boxed()
}
