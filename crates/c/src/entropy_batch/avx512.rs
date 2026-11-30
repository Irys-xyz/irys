//! AVX-512 implementation: software SHA-256 on 16 chunks at once, one chunk per u32 lane of a
//! `__m512i`.
//!
//! SHA-NI is limited by one SHA unit per core. The scalar SHA-256 round maps onto plain 512-bit
//! ALU ops (`vprord`, `vpternlogd`, `vpaddd`), which e.g. Zen 5 issues on several pipes, so 16
//! independent chains per vector can give more hashes per core.
//!
//! `entropy_lanes::<G>` runs G groups of 16 chunks per call. While running, segment s of all 16
//! chunks of a group is one 512-byte block of a scratch buffer in word planes (`[w * 16 + l]` is
//! word w of lane l), so segment i is read and written with aligned vector loads and stores.
//! The scratch is converted to each chunk's reference byte order at the end.

// Without x86_64 only the types and the dispatch stub remain.
#![cfg_attr(not(target_arch = "x86_64"), allow(dead_code, unused_imports))]

use super::{CHUNK_SIZE, ChunkId, SEGMENTS};

/// Chunks per group (u32 lanes in a 512-bit vector).
pub(super) const LANES: usize = 16;

/// One segment (32 bytes) of each of the 16 chunks of a group, as 128 native-endian state words
/// in word planes.
#[derive(Clone, Copy)]
#[repr(C, align(64))]
pub(super) struct Seg([u32; 8 * LANES]);

/// Reusable working memory: 4 MiB per group of 16 chunks, grown on first use.
#[derive(Default)]
pub(super) struct Scratch {
    segs: Vec<Seg>,
}

/// AVX-512F (runtime detection).
pub(super) fn available() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx512f")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Computes `16 * G` chunks: `out[k]` for `ids[k]`. The caller has checked [`available`] and
/// sized every `out[k]` to [`CHUNK_SIZE`].
pub(super) fn entropy_lanes<const G: usize>(
    ids: &[ChunkId],
    iterations: u32,
    out: &mut [Vec<u8>],
    scratch: &mut Scratch,
) {
    assert_eq!(ids.len(), LANES * G, "ids must hold 16 * G chunk ids");
    assert_eq!(out.len(), LANES * G, "out must hold 16 * G chunks");
    assert!(
        out.iter().all(|b| b.len() == CHUNK_SIZE),
        "chunk-sized buffers"
    );
    #[cfg(target_arch = "x86_64")]
    {
        assert!(available(), "AVX-512F is not available");
        if scratch.segs.len() < G * SEGMENTS {
            scratch.segs = vec![Seg([0; 8 * LANES]); G * SEGMENTS];
        }
        let segs = &mut scratch.segs[..G * SEGMENTS];
        // SAFETY: AVX-512F was detected above; `segs` holds exactly G * SEGMENTS segments.
        unsafe { imp::run::<G>(ids, iterations, segs) };
        deinterleave(segs, out);
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = (iterations, scratch);
        unreachable!("AVX-512 is x86_64 only");
    }
}

/// Word planes (native-endian words) -> per-chunk reference (big-endian) bytes.
#[cfg(target_arch = "x86_64")]
fn deinterleave(segs: &[Seg], out: &mut [Vec<u8>]) {
    for (g, group) in out.chunks_mut(LANES).enumerate() {
        let group_segs = &segs[g * SEGMENTS..(g + 1) * SEGMENTS];
        for (l, buf) in group.iter_mut().enumerate() {
            for (seg, bytes) in group_segs.iter().zip(buf.chunks_exact_mut(32)) {
                for (w, word_bytes) in bytes.chunks_exact_mut(4).enumerate() {
                    word_bytes.copy_from_slice(&seg.0[l + w * LANES].to_be_bytes());
                }
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod imp {
    use super::super::{ChunkId, IV, K, PAD64_WK, SEGMENTS};
    use super::{LANES, Seg};
    use core::arch::x86_64::*;

    type V = __m512i;
    /// SHA-256 working state a..h, or a 32-byte value as 8 word vectors.
    type State = [V; 8];

    /// u32 offset between consecutive segments in the scratch buffer.
    const SEG_WORDS: usize = 8 * LANES;

    #[inline]
    #[target_feature(enable = "avx512f")]
    fn add(a: V, b: V) -> V {
        _mm512_add_epi32(a, b)
    }

    #[inline]
    #[target_feature(enable = "avx512f")]
    fn splat(x: u32) -> V {
        _mm512_set1_epi32(x as i32)
    }

    // vpternlogd truth tables (bit index = a << 2 | b << 1 | c): 0x96 = a ^ b ^ c,
    // 0xCA = a ? b : c (Ch), 0xE8 = majority(a, b, c) (Maj).
    #[inline]
    #[target_feature(enable = "avx512f")]
    fn xor3(a: V, b: V, c: V) -> V {
        _mm512_ternarylogic_epi32::<0x96>(a, b, c)
    }

    /// One SHA-256 round with `kw` = K[t] + W[t].
    #[inline]
    #[target_feature(enable = "avx512f")]
    fn round(s: &mut State, kw: V) {
        let [a, b, c, d, e, f, g, h] = *s;
        let s1 = xor3(
            _mm512_ror_epi32::<6>(e),
            _mm512_ror_epi32::<11>(e),
            _mm512_ror_epi32::<25>(e),
        );
        let ch = _mm512_ternarylogic_epi32::<0xCA>(e, f, g);
        let t1 = add(add(h, s1), add(ch, kw));
        let s0 = xor3(
            _mm512_ror_epi32::<2>(a),
            _mm512_ror_epi32::<13>(a),
            _mm512_ror_epi32::<22>(a),
        );
        let maj = _mm512_ternarylogic_epi32::<0xE8>(a, b, c);
        *s = [add(t1, add(s0, maj)), a, b, c, add(d, t1), e, f, g];
    }

    /// Round T of a data block for all G groups; extends the schedule ring `w` when T >= 16.
    /// T is a const so every ring index is a constant and `w` stays in registers.
    #[inline]
    #[target_feature(enable = "avx512f")]
    fn data_round<const G: usize, const T: usize>(s: &mut [State; G], w: &mut [[V; 16]; G]) {
        for g in 0..G {
            let w = &mut w[g];
            if T >= 16 {
                let w15 = w[(T + 1) % 16];
                let w2 = w[(T + 14) % 16];
                let sigma0 = xor3(
                    _mm512_ror_epi32::<7>(w15),
                    _mm512_ror_epi32::<18>(w15),
                    _mm512_srli_epi32::<3>(w15),
                );
                let sigma1 = xor3(
                    _mm512_ror_epi32::<17>(w2),
                    _mm512_ror_epi32::<19>(w2),
                    _mm512_srli_epi32::<10>(w2),
                );
                w[T % 16] = add(add(w[T % 16], sigma0), add(w[(T + 9) % 16], sigma1));
            }
            round(&mut s[g], add(w[T % 16], splat(K[T])));
        }
    }

    /// Round T of the constant padding block of a 64-byte message (W + K is a constant).
    #[inline]
    #[target_feature(enable = "avx512f")]
    fn pad_round<const G: usize, const T: usize>(s: &mut [State; G]) {
        let kw = splat(PAD64_WK.0[T]);
        for s in s.iter_mut() {
            round(s, kw);
        }
    }

    /// Expands `$f::<G, T>(args)` for T in 0..64, so every round has a const index.
    macro_rules! rounds64 {
        ($f:ident, $g:tt, $($arg:expr),*) => {
            rounds64!(@ $f, $g, ($($arg),*),
                0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15
                16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31
                32 33 34 35 36 37 38 39 40 41 42 43 44 45 46 47
                48 49 50 51 52 53 54 55 56 57 58 59 60 61 62 63)
        };
        (@ $f:ident, $g:tt, $args:tt, $($t:literal)*) => {
            $( rounds64!(@call $f, $g, $t, $args); )*
        };
        (@call $f:ident, $g:tt, $t:literal, ($($arg:expr),*)) => {
            $f::<$g, $t>($($arg),*)
        };
    }

    /// Compresses one data block (message words `w`) into `s` for all G groups.
    #[inline]
    #[target_feature(enable = "avx512f")]
    fn compress<const G: usize>(s: &mut [State; G], w: &mut [[V; 16]; G]) {
        let start = *s;
        rounds64!(data_round, G, s, w);
        for g in 0..G {
            for k in 0..8 {
                s[g][k] = add(s[g][k], start[g][k]);
            }
        }
    }

    #[inline]
    #[target_feature(enable = "avx512f")]
    fn iv() -> State {
        IV.map(|x| splat(x))
    }

    /// SHA-256 of the 64-byte messages `left || right`.
    #[inline]
    #[target_feature(enable = "avx512f")]
    fn sha64<const G: usize>(left: &[State; G], right: &[State; G]) -> [State; G] {
        let mut s = [iv(); G];
        let mut w: [[V; 16]; G] = core::array::from_fn(|g| {
            core::array::from_fn(|k| if k < 8 { left[g][k] } else { right[g][k - 8] })
        });
        compress(&mut s, &mut w);
        let mid = s;
        rounds64!(pad_round, G, &mut s);
        for g in 0..G {
            for k in 0..8 {
                s[g][k] = add(s[g][k], mid[g][k]);
            }
        }
        s
    }

    /// SHA-256 of the 32-byte messages `msg` (one block; words 8..15 are constant padding).
    #[inline]
    #[target_feature(enable = "avx512f")]
    fn sha32<const G: usize>(msg: &[State; G]) -> [State; G] {
        let mut s = [iv(); G];
        let mut w: [[V; 16]; G] = core::array::from_fn(|g| {
            core::array::from_fn(|k| match k {
                0..8 => msg[g][k],
                8 => splat(0x8000_0000),
                15 => splat(256),
                _ => splat(0),
            })
        });
        compress(&mut s, &mut w);
        s
    }

    /// Seeds of one group: SHA-256 of the 68-byte (two-block) seed message of each lane.
    #[target_feature(enable = "avx512f")]
    fn seeds(ids: &[ChunkId]) -> State {
        // words[k][l] = big-endian word k of lane l's padded 128-byte message
        let mut words = [[0_u32; LANES]; 32];
        for (l, id) in ids.iter().enumerate() {
            let bytes = id.padded_seed_message();
            for (k, word) in words.iter_mut().enumerate() {
                word[l] = u32::from_be_bytes(bytes[k * 4..k * 4 + 4].try_into().unwrap());
            }
        }
        // SAFETY: each `words[k]` is 16 readable u32s; unaligned load.
        let vec = |k: usize| unsafe { _mm512_loadu_si512(words[k].as_ptr().cast()) };
        let mut s = [iv()];
        compress(&mut s, &mut [core::array::from_fn(vec)]);
        compress(&mut s, &mut [core::array::from_fn(|k| vec(16 + k))]);
        s[0]
    }

    /// Reads segment i.
    ///
    /// # Safety
    /// `base` must point to the start of a group's SEGMENTS segments; `i < SEGMENTS`.
    #[inline]
    #[target_feature(enable = "avx512f")]
    unsafe fn load_planes(base: *const u32, i: usize) -> State {
        // SAFETY: segment i lies within the group (caller contract); each plane is 64 bytes at
        // a 64-byte aligned offset of the `align(64)` `Seg` array.
        core::array::from_fn(|w| unsafe {
            _mm512_load_si512(base.add(i * SEG_WORDS + w * LANES).cast())
        })
    }

    /// Writes segment i.
    ///
    /// # Safety
    /// As for `load_planes`, and the memory must be writable and not otherwise borrowed.
    #[inline]
    #[target_feature(enable = "avx512f")]
    unsafe fn store_planes(base: *mut u32, i: usize, s: &State) {
        for (w, &v) in s.iter().enumerate() {
            // SAFETY: as in `load_planes`.
            unsafe { _mm512_store_si512(base.add(i * SEG_WORDS + w * LANES).cast(), v) };
        }
    }

    /// # Safety
    /// The CPU must support AVX-512F. `segs` must hold exactly G * SEGMENTS segments and
    /// `ids` 16 * G ids.
    #[target_feature(enable = "avx512f")]
    pub(super) unsafe fn run<const G: usize>(ids: &[ChunkId], iterations: u32, segs: &mut [Seg]) {
        assert_eq!(segs.len(), G * SEGMENTS);
        assert_eq!(ids.len(), G * LANES);
        // All accesses below go through this one pointer; group g starts at g * SEGMENTS
        // segments.
        let base = segs.as_mut_ptr().cast::<u32>();
        let group = |g: usize| {
            // SAFETY: g < G, so the offset stays within `segs`.
            unsafe { base.add(g * SEGMENTS * SEG_WORDS) }
        };

        // Phase 1: prev = seed; buf[i] = prev = SHA(prev)
        let mut prev: [State; G] = core::array::from_fn(|g| seeds(&ids[g * LANES..][..LANES]));
        for i in 0..SEGMENTS {
            prev = sha32(&prev);
            for (g, p) in prev.iter().enumerate() {
                // SAFETY: i < SEGMENTS; group(g) is this group's exclusively borrowed memory.
                unsafe { store_planes(group(g), i, p) };
            }
        }

        // Phase 2: buf[i] = SHA(buf[i - 1] || buf[i]); `prev` is buf[i - 1].
        let iterations = iterations as usize;
        let mut hash_count = SEGMENTS;
        while hash_count < iterations {
            let i = hash_count % SEGMENTS;
            let right: [State; G] = core::array::from_fn(|g| {
                // SAFETY: reads this group's memory at segment i < SEGMENTS.
                unsafe { load_planes(group(g), i) }
            });
            prev = sha64(&prev, &right);
            for (g, p) in prev.iter().enumerate() {
                // SAFETY: as above.
                unsafe { store_planes(group(g), i, p) };
            }
            hash_count += 1;
        }
    }
}
