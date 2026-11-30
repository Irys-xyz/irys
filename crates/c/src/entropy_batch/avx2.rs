//! AVX2 implementation, for CPUs without SHA-NI: software SHA-256 on 8 chunks at once, one chunk
//! per u32 lane of a `__m256i`.
//!
//! AVX2 has no vector rotate or ternary logic, so a rotate costs shift + shift + or and every
//! boolean function is built from 2-input ops. The round below is arranged for the fewest ops:
//! `Ch = ((f ^ g) & e) ^ g` (3 ops) and `Maj = b ^ ((a ^ b) & (b ^ c))`, where `b ^ c` is the
//! previous round's `a ^ b`, so Maj costs 3 ops with one of them reused.
//!
//! `entropy_lanes::<G>` runs G groups of 8 chunks per call, with the same word-plane scratch
//! layout as the AVX-512 path. The scratch is converted to each chunk's reference byte order at
//! the end.

// Without x86_64 only the types and the dispatch stub remain.
#![cfg_attr(not(target_arch = "x86_64"), allow(dead_code, unused_imports))]

use super::{CHUNK_SIZE, ChunkId, SEGMENTS};

/// Chunks per group (u32 lanes in a 256-bit vector).
pub(super) const LANES: usize = 8;

/// One segment (32 bytes) of each of the 8 chunks of a group, as 64 native-endian state words in
/// word planes (`[w * 8 + l]`).
#[derive(Clone, Copy)]
#[repr(C, align(64))]
pub(super) struct Seg([u32; 8 * LANES]);

/// Reusable working memory: 2 MiB per group of 8 chunks, grown on first use.
#[derive(Default)]
pub(super) struct Scratch {
    segs: Vec<Seg>,
}

/// AVX2 (runtime detection).
pub(super) fn available() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Computes `8 * G` chunks: `out[k]` for `ids[k]`. The caller has checked [`available`] and
/// sized every `out[k]` to [`CHUNK_SIZE`].
pub(super) fn entropy_lanes<const G: usize>(
    ids: &[ChunkId],
    iterations: u32,
    out: &mut [Vec<u8>],
    scratch: &mut Scratch,
) {
    assert_eq!(ids.len(), LANES * G, "ids must hold 8 * G chunk ids");
    assert_eq!(out.len(), LANES * G, "out must hold 8 * G chunks");
    assert!(
        out.iter().all(|b| b.len() == CHUNK_SIZE),
        "chunk-sized buffers"
    );
    #[cfg(target_arch = "x86_64")]
    {
        assert!(available(), "AVX2 is not available");
        if scratch.segs.len() < G * SEGMENTS {
            scratch.segs = vec![Seg([0; 8 * LANES]); G * SEGMENTS];
        }
        let segs = &mut scratch.segs[..G * SEGMENTS];
        // SAFETY: AVX2 was detected above; `segs` holds exactly G * SEGMENTS segments.
        unsafe { imp::run::<G>(ids, iterations, segs) };
        deinterleave(segs, out);
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = (iterations, scratch);
        unreachable!("AVX2 is x86_64 only");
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

    type V = __m256i;
    /// A 32-byte value as 8 word vectors (also the a..h hash state).
    type Words = [V; 8];

    /// Working state: a..h plus `bc` = b ^ c, carried between rounds for Maj.
    #[derive(Clone, Copy)]
    struct State {
        s: Words,
        bc: V,
    }

    /// u32 offset between consecutive segments in the scratch buffer.
    const SEG_WORDS: usize = 8 * LANES;

    #[inline]
    #[target_feature(enable = "avx2")]
    fn add(a: V, b: V) -> V {
        _mm256_add_epi32(a, b)
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn xor(a: V, b: V) -> V {
        _mm256_xor_si256(a, b)
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn splat(x: u32) -> V {
        _mm256_set1_epi32(x as i32)
    }

    /// Rotate right by R; L must be 32 - R (const generic arithmetic is not stable).
    #[inline]
    #[target_feature(enable = "avx2")]
    fn ror<const R: i32, const L: i32>(x: V) -> V {
        const { assert!(R + L == 32) };
        _mm256_or_si256(_mm256_srli_epi32::<R>(x), _mm256_slli_epi32::<L>(x))
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn state(s: Words) -> State {
        State {
            s,
            bc: xor(s[1], s[2]),
        }
    }

    /// One SHA-256 round with `kw` = K[t] + W[t].
    #[inline]
    #[target_feature(enable = "avx2")]
    fn round(st: &mut State, kw: V) {
        let [a, b, c, d, e, f, g, h] = st.s;
        let s1 = xor(xor(ror::<6, 26>(e), ror::<11, 21>(e)), ror::<25, 7>(e));
        let ch = xor(_mm256_and_si256(xor(f, g), e), g);
        let t1 = add(add(h, s1), add(ch, kw));
        let s0 = xor(xor(ror::<2, 30>(a), ror::<13, 19>(a)), ror::<22, 10>(a));
        let ab = xor(a, b);
        let maj = xor(b, _mm256_and_si256(ab, st.bc));
        st.s = [add(t1, add(s0, maj)), a, b, c, add(d, t1), e, f, g];
        st.bc = ab;
    }

    /// Round T of a data block for all G groups; extends the schedule ring `w` when T >= 16.
    /// T is a const so every ring index is a constant and `w` stays in registers.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn data_round<const G: usize, const T: usize>(s: &mut [State; G], w: &mut [[V; 16]; G]) {
        for g in 0..G {
            let w = &mut w[g];
            if T >= 16 {
                let w15 = w[(T + 1) % 16];
                let w2 = w[(T + 14) % 16];
                let sigma0 = xor(
                    xor(ror::<7, 25>(w15), ror::<18, 14>(w15)),
                    _mm256_srli_epi32::<3>(w15),
                );
                let sigma1 = xor(
                    xor(ror::<17, 15>(w2), ror::<19, 13>(w2)),
                    _mm256_srli_epi32::<10>(w2),
                );
                w[T % 16] = add(add(w[T % 16], sigma0), add(w[(T + 9) % 16], sigma1));
            }
            round(&mut s[g], add(w[T % 16], splat(K[T])));
        }
    }

    /// Round T of the constant padding block of a 64-byte message (W + K is a constant).
    #[inline]
    #[target_feature(enable = "avx2")]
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
    #[target_feature(enable = "avx2")]
    fn compress<const G: usize>(s: &mut [Words; G], w: &mut [[V; 16]; G]) {
        let mut st = s.map(|s| state(s));
        rounds64!(data_round, G, &mut st, w);
        feed_forward(s, &st);
    }

    /// Davies-Meyer feed-forward: chaining value += compressed state.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn feed_forward<const G: usize>(s: &mut [Words; G], st: &[State; G]) {
        for (s, st) in s.iter_mut().zip(st) {
            for (x, &y) in s.iter_mut().zip(&st.s) {
                *x = add(*x, y);
            }
        }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn iv() -> Words {
        IV.map(|x| splat(x))
    }

    /// SHA-256 of the 64-byte messages `left || right`.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn sha64<const G: usize>(left: &[Words; G], right: &[Words; G]) -> [Words; G] {
        let mut s = [iv(); G];
        let mut w: [[V; 16]; G] = core::array::from_fn(|g| {
            core::array::from_fn(|k| if k < 8 { left[g][k] } else { right[g][k - 8] })
        });
        compress(&mut s, &mut w);
        let mut st = s.map(|s| state(s));
        rounds64!(pad_round, G, &mut st);
        feed_forward(&mut s, &st);
        s
    }

    /// SHA-256 of the 32-byte messages `msg` (one block; words 8..15 are constant padding).
    #[inline]
    #[target_feature(enable = "avx2")]
    fn sha32<const G: usize>(msg: &[Words; G]) -> [Words; G] {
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
    #[target_feature(enable = "avx2")]
    fn seeds(ids: &[ChunkId]) -> Words {
        // words[k][l] = big-endian word k of lane l's padded 128-byte message
        let mut words = [[0_u32; LANES]; 32];
        for (l, id) in ids.iter().enumerate() {
            let bytes = id.padded_seed_message();
            for (k, word) in words.iter_mut().enumerate() {
                word[l] = u32::from_be_bytes(bytes[k * 4..k * 4 + 4].try_into().unwrap());
            }
        }
        // SAFETY: each `words[k]` is 8 readable u32s; unaligned load.
        let vec = |k: usize| unsafe { _mm256_loadu_si256(words[k].as_ptr().cast()) };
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
    #[target_feature(enable = "avx2")]
    unsafe fn load_planes(base: *const u32, i: usize) -> Words {
        // SAFETY: segment i lies within the group (caller contract); each plane is 32 bytes at
        // a 32-byte aligned offset of the `align(64)` `Seg` array.
        core::array::from_fn(|w| unsafe {
            _mm256_load_si256(base.add(i * SEG_WORDS + w * LANES).cast())
        })
    }

    /// Writes segment i.
    ///
    /// # Safety
    /// As for `load_planes`, and the memory must be writable and not otherwise borrowed.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn store_planes(base: *mut u32, i: usize, v: &Words) {
        for (k, &x) in v.iter().enumerate() {
            // SAFETY: as in `load_planes`.
            unsafe { _mm256_store_si256(base.add(i * SEG_WORDS + k * LANES).cast(), x) };
        }
    }

    /// # Safety
    /// The CPU must support AVX2. `segs` must hold exactly G * SEGMENTS segments and `ids`
    /// 8 * G ids.
    #[target_feature(enable = "avx2")]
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
        let mut prev: [Words; G] = core::array::from_fn(|g| seeds(&ids[g * LANES..][..LANES]));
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
            let right: [Words; G] = core::array::from_fn(|g| {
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
