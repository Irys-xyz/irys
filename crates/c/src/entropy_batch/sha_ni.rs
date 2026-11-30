//! x86_64 SHA-NI implementation, N chunks interleaved on one thread.
//!
//! One chain is bound by `sha256rnds2` latency. `entropy_multi::<N>` issues each step of N
//! independent chains in one loop body, so the out-of-order core overlaps their rounds.
//!
//! While running, each 32-byte segment is held as eight native-endian `u32` words (the SHA-256
//! state words H0..H7) instead of big-endian bytes: a hash output is fed straight back in as
//! message words without byte swapping. One byte-swap pass at the end converts every chunk to
//! the reference byte order.

use super::{CHUNK_SIZE, ChunkId};

/// SHA-NI plus the SSE4.1 / SSSE3 shuffles this module uses (runtime detection).
pub(super) fn available() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("sha")
            && std::arch::is_x86_feature_detected!("sse4.1")
            && std::arch::is_x86_feature_detected!("ssse3")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Computes `out[n]` for `ids[n]`, n < N. The caller has checked [`available`] and sized every
/// `out[n]` to [`CHUNK_SIZE`].
pub(super) fn entropy_multi<const N: usize>(ids: &[ChunkId], iterations: u32, out: &mut [Vec<u8>]) {
    let ids: &[ChunkId; N] = ids.try_into().expect("N chunk ids");
    assert_eq!(out.len(), N, "N output buffers");
    assert!(
        out.iter().all(|b| b.len() == CHUNK_SIZE),
        "chunk-sized buffers"
    );
    #[cfg(target_arch = "x86_64")]
    {
        assert!(available(), "SHA-NI is not available");
        let mut bufs = out.iter_mut();
        let mut ptrs: [*mut u8; N] =
            core::array::from_fn(|_| bufs.next().expect("N output buffers").as_mut_ptr());
        // SAFETY: SHA-NI/SSE4.1/SSSE3 were detected above. The pointers come from N distinct
        // `&mut Vec<u8>` of CHUNK_SIZE bytes each, exclusively borrowed for the whole call.
        unsafe { ni::entropy_multi::<N>(ids, iterations, &mut ptrs) };
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = (ids, iterations);
        unreachable!("SHA-NI is x86_64 only");
    }
}

#[cfg(target_arch = "x86_64")]
mod ni {
    use super::super::{Aligned64, ChunkId, IV, K, PAD64_WK, SEGMENT_SIZE, SEGMENTS};
    use core::arch::x86_64::*;

    static K_ALIGNED: Aligned64 = Aligned64(K);

    /// SHA-256 state in the register layout `sha256rnds2` operates on.
    #[derive(Clone, Copy)]
    struct State {
        abef: __m128i,
        cdgh: __m128i,
    }

    /// A 32-byte value as message words: lanes (W0..W3), (W4..W7) == state words (a..d), (e..h).
    type Words = [__m128i; 2];

    #[inline]
    #[target_feature(enable = "sha,sse4.1,ssse3")]
    fn words_to_state(w: Words) -> State {
        let dcba = _mm_shuffle_epi32::<0xB1>(w[0]);
        let hgfe = _mm_shuffle_epi32::<0x1B>(w[1]);
        State {
            abef: _mm_alignr_epi8::<8>(dcba, hgfe),
            cdgh: _mm_blend_epi16::<0xF0>(hgfe, dcba),
        }
    }

    #[inline]
    #[target_feature(enable = "sha,sse4.1,ssse3")]
    fn state_to_words(s: State) -> Words {
        let feba = _mm_shuffle_epi32::<0x1B>(s.abef);
        let dchg = _mm_shuffle_epi32::<0xB1>(s.cdgh);
        [
            _mm_blend_epi16::<0xF0>(feba, dchg),
            _mm_alignr_epi8::<8>(dchg, feba),
        ]
    }

    #[inline]
    #[target_feature(enable = "sha,sse4.1,ssse3")]
    fn add_state(s: State, t: State) -> State {
        State {
            abef: _mm_add_epi32(s.abef, t.abef),
            cdgh: _mm_add_epi32(s.cdgh, t.cdgh),
        }
    }

    #[inline]
    #[target_feature(enable = "sha,sse4.1,ssse3")]
    fn load_wk(table: &Aligned64, quad: usize) -> __m128i {
        let q: &[u32; 4] = table.0[quad * 4..quad * 4 + 4].try_into().unwrap();
        // SAFETY: `q` is 16 readable bytes, 16-byte aligned because the table is
        // `repr(align(16))` and `quad * 16` is a multiple of 16.
        unsafe { _mm_load_si128(q.as_ptr().cast()) }
    }

    /// Four rounds using the precomputed (W + K) quad `wk`.
    #[inline]
    #[target_feature(enable = "sha,sse4.1,ssse3")]
    fn quad_round(s: &mut State, wk: __m128i) {
        s.cdgh = _mm_sha256rnds2_epu32(s.cdgh, s.abef, wk);
        s.abef = _mm_sha256rnds2_epu32(s.abef, s.cdgh, _mm_shuffle_epi32::<0x0E>(wk));
    }

    /// Compresses one data block per chain (message words `m: [[__m128i; 4]; N]`, lanes
    /// W0..W15) into `st: [State; N]`. The N chains are issued round-quad by round-quad so
    /// their latencies overlap.
    ///
    /// A macro rather than a function: `#[inline(always)]` is not allowed with
    /// `#[target_feature]`, and as a plain function LLVM outlines it for N >= 2 (it has several
    /// callers), passing the state through memory on every hash.
    ///
    /// The quads are spelled out with a const index: a runtime `for` loop is only partially
    /// unrolled by LLVM, which then indexes `m` dynamically and keeps the message schedule on
    /// the stack (a store/reload on every quad).
    macro_rules! compress {
        ($n:tt, $st:expr, $m:expr) => {{
            let st: &mut [State; $n] = $st;
            let m: &mut [[__m128i; 4]; $n] = $m;
            let start = *st;
            sched_quad::<$n, 0>(st, m);
            sched_quad::<$n, 1>(st, m);
            sched_quad::<$n, 2>(st, m);
            sched_quad::<$n, 3>(st, m);
            sched_quad::<$n, 4>(st, m);
            sched_quad::<$n, 5>(st, m);
            sched_quad::<$n, 6>(st, m);
            sched_quad::<$n, 7>(st, m);
            sched_quad::<$n, 8>(st, m);
            sched_quad::<$n, 9>(st, m);
            sched_quad::<$n, 10>(st, m);
            sched_quad::<$n, 11>(st, m);
            sched_quad::<$n, 12>(st, m);
            sched_quad::<$n, 13>(st, m);
            sched_quad::<$n, 14>(st, m);
            sched_quad::<$n, 15>(st, m);
            for n in 0..$n {
                st[n] = add_state(st[n], start[n]);
            }
        }};
    }

    /// Rounds 4Q..4Q+4 of all N chains, extending the message schedule first when Q >= 4.
    #[inline]
    #[target_feature(enable = "sha,sse4.1,ssse3")]
    fn sched_quad<const N: usize, const Q: usize>(st: &mut [State; N], m: &mut [[__m128i; 4]; N]) {
        let k = load_wk(&K_ALIGNED, Q);
        for n in 0..N {
            let m = &mut m[n];
            if Q >= 4 {
                // W[t..t+4] from W[t-16..], W[t-12], W[t-7..t-4] and W[t-4..]
                let w_7 = _mm_alignr_epi8::<4>(m[(Q + 3) % 4], m[(Q + 2) % 4]);
                let x = _mm_add_epi32(_mm_sha256msg1_epu32(m[Q % 4], m[(Q + 1) % 4]), w_7);
                m[Q % 4] = _mm_sha256msg2_epu32(x, m[(Q + 3) % 4]);
            }
            quad_round(&mut st[n], _mm_add_epi32(m[Q % 4], k));
        }
    }

    /// Compresses the constant padding block of a 64-byte message.
    #[inline]
    #[target_feature(enable = "sha,sse4.1,ssse3")]
    fn compress_pad64<const N: usize>(st: &mut [State; N]) {
        let start = *st;
        for quad in 0..16 {
            let wk = load_wk(&PAD64_WK, quad);
            for s in st.iter_mut() {
                quad_round(s, wk);
            }
        }
        for n in 0..N {
            st[n] = add_state(st[n], start[n]);
        }
    }

    #[inline]
    #[target_feature(enable = "sha,sse4.1,ssse3")]
    fn iv_state() -> State {
        // SAFETY: IV is 8 readable u32s; unaligned loads.
        let w = unsafe {
            [
                _mm_loadu_si128(IV.as_ptr().cast()),
                _mm_loadu_si128(IV.as_ptr().add(4).cast()),
            ]
        };
        words_to_state(w)
    }

    /// SHA-256 of a 64-byte message `left || right`, N chains at once.
    #[inline]
    #[target_feature(enable = "sha,sse4.1,ssse3")]
    fn sha64<const N: usize>(iv: State, left: &[Words; N], right: &[Words; N]) -> [Words; N] {
        let mut st = [iv; N];
        let mut m: [[__m128i; 4]; N] =
            core::array::from_fn(|n| [left[n][0], left[n][1], right[n][0], right[n][1]]);
        compress!(N, &mut st, &mut m);
        compress_pad64(&mut st);
        st.map(|s| state_to_words(s))
    }

    /// SHA-256 of a 32-byte message, N chains at once (one block, constant padding words).
    #[inline]
    #[target_feature(enable = "sha,sse4.1,ssse3")]
    fn sha32<const N: usize>(iv: State, msg: &[Words; N]) -> [Words; N] {
        let pad_lo = _mm_set_epi32(0, 0, 0, 0x8000_0000_u32 as i32);
        let pad_hi = _mm_set_epi32(256, 0, 0, 0);
        let mut st = [iv; N];
        let mut m: [[__m128i; 4]; N] =
            core::array::from_fn(|n| [msg[n][0], msg[n][1], pad_lo, pad_hi]);
        compress!(N, &mut st, &mut m);
        st.map(|s| state_to_words(s))
    }

    /// The seed: SHA-256 of the 68-byte (two-block) seed message. Runs once per chunk, so it is
    /// not interleaved.
    #[target_feature(enable = "sha,sse4.1,ssse3")]
    fn seed_words(iv: State, id: &ChunkId) -> Words {
        let bytes = id.padded_seed_message();
        let quad = |q: usize| {
            let w = |k: usize| {
                let o = q * 16 + k * 4;
                u32::from_be_bytes(bytes[o..o + 4].try_into().unwrap()) as i32
            };
            _mm_set_epi32(w(3), w(2), w(1), w(0))
        };
        let mut st = [iv];
        compress!(1, &mut st, &mut [[quad(0), quad(1), quad(2), quad(3)]]);
        compress!(1, &mut st, &mut [[quad(4), quad(5), quad(6), quad(7)]]);
        state_to_words(st[0])
    }

    /// Reads segment `i` (in native-endian word form) of the chunk at `p`.
    ///
    /// # Safety
    /// `p` must point to CHUNK_SIZE readable bytes.
    #[inline]
    #[target_feature(enable = "sha,sse4.1,ssse3")]
    unsafe fn load_seg(p: *const u8, i: usize) -> Words {
        debug_assert!(i < SEGMENTS);
        // SAFETY: i < SEGMENTS, so bytes [32 i, 32 i + 32) lie within the chunk.
        unsafe {
            let q = p.add(i * SEGMENT_SIZE);
            [_mm_loadu_si128(q.cast()), _mm_loadu_si128(q.add(16).cast())]
        }
    }

    /// # Safety
    /// `p` must point to CHUNK_SIZE writable bytes.
    #[inline]
    #[target_feature(enable = "sha,sse4.1,ssse3")]
    unsafe fn store_seg(p: *mut u8, i: usize, w: Words) {
        debug_assert!(i < SEGMENTS);
        // SAFETY: i < SEGMENTS, so bytes [32 i, 32 i + 32) lie within the chunk.
        unsafe {
            let q = p.add(i * SEGMENT_SIZE);
            _mm_storeu_si128(q.cast(), w[0]);
            _mm_storeu_si128(q.add(16).cast(), w[1]);
        }
    }

    /// # Safety
    /// Each `bufs[n]` must point to CHUNK_SIZE writable bytes, not aliased by any other pointer
    /// in `bufs` nor accessed elsewhere during the call. The CPU must support SHA, SSE4.1, SSSE3.
    #[target_feature(enable = "sha,sse4.1,ssse3")]
    pub(super) unsafe fn entropy_multi<const N: usize>(
        ids: &[ChunkId; N],
        iterations: u32,
        bufs: &mut [*mut u8; N],
    ) {
        let iv = iv_state();

        // Phase 1: prev = seed; buf[i] = prev = SHA(prev)
        let mut prev: [Words; N] = core::array::from_fn(|n| seed_words(iv, &ids[n]));
        for i in 0..SEGMENTS {
            prev = sha32(iv, &prev);
            for n in 0..N {
                // SAFETY: bufs[n] is a valid exclusive chunk (caller contract).
                unsafe { store_seg(bufs[n], i, prev[n]) };
            }
        }

        // Phase 2: buf[i] = SHA(buf[i - 1] || buf[i]). buf[i - 1] (buf[8191] at i == 0) is the
        // previous step's output, carried in registers, so only buf[i] is read from memory.
        let mut hash_count = SEGMENTS;
        let iterations = iterations as usize;
        while hash_count < iterations {
            let i = hash_count % SEGMENTS;
            let right: [Words; N] = core::array::from_fn(|n| {
                // SAFETY: i < SEGMENTS; bufs[n] is a valid chunk (caller contract).
                unsafe { load_seg(bufs[n], i) }
            });
            prev = sha64(iv, &prev, &right);
            for n in 0..N {
                // SAFETY: i < SEGMENTS; bufs[n] is a valid exclusive chunk (caller contract).
                unsafe { store_seg(bufs[n], i, prev[n]) };
            }
            hash_count += 1;
        }

        // Convert native-endian state words to the reference big-endian byte order.
        let bswap = _mm_set_epi8(12, 13, 14, 15, 8, 9, 10, 11, 4, 5, 6, 7, 0, 1, 2, 3);
        for &p in bufs.iter() {
            for off in (0..super::CHUNK_SIZE).step_by(16) {
                // SAFETY: off + 16 <= CHUNK_SIZE; p is a valid exclusive chunk.
                unsafe {
                    let q = p.add(off).cast::<__m128i>();
                    _mm_storeu_si128(q, _mm_shuffle_epi8(_mm_loadu_si128(q), bswap));
                }
            }
        }
    }
}
