// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! PIZ's wavelet sixteen values at a time, with AVX2 (no upstream counterpart: upstream's loops,
//! src/lib/OpenEXRCore/internal_piz.c:233-461 @ v3.5.5, take one block of four values at a
//! time; speed only, docs/improvements.md, I-43).
//!
//! A level of the transform takes blocks of 2 x 2 values, `p` apart in both directions, and no
//! block uses another's values. So two lines `p` apart are taken whole, all blocks at once: one
//! direction is arithmetic between the two lines, the other between a register and itself moved
//! by the distance of a block's values. The values between them, which other levels own, are
//! kept. Only the levels whose blocks lie within 128 bits are here (nearly all of the work: each
//! level has a quarter of the one before); the port does the rest, and the ends of the lines.
//!
//! This file is on `cargo xtask guards`' `unsafe` allowlist (PLAN.md D8): each load and store is
//! of the 16 values of a chunk of a slice, and each `target_feature` function is called only
//! after the CPU reported AVX2.
#![allow(unsafe_code)]

/// How many values a register holds.
#[cfg(target_arch = "x86_64")]
const LANES: usize = 16;

/// A level of the wavelet of a channel: `ny` lines of `nx` pixels, each of `ox` values (one a
/// component, transformed apart), in blocks of values `p` pixels and lines apart; `w14` for the
/// basis without modulo arithmetic.
#[derive(Clone, Copy)]
pub(crate) struct Level {
    pub(crate) nx: usize,
    pub(crate) ny: usize,
    pub(crate) ox: usize,
    pub(crate) p: usize,
    pub(crate) w14: bool,
}

impl Level {
    /// (sizes a chunk has, never negative)
    pub(crate) fn new(nx: i32, ny: i32, ox: i32, p: i32, w14: bool) -> Level {
        Level {
            nx: nx as usize,
            ny: ny as usize,
            ox: ox as usize,
            p: p as usize,
            w14,
        }
    }
}

/// Transforms the blocks at the front of the level's lines, of every component, and returns how
/// many a line and component that is: none when the CPU has no AVX2, or the level's blocks are
/// too wide.
pub(crate) fn encode(buf: &mut [u16], level: Level) -> usize {
    run::<true>(buf, level)
}

/// The inverse of [`encode`], as [`encode`].
pub(crate) fn decode(buf: &mut [u16], level: Level) -> usize {
    run::<false>(buf, level)
}

fn run<const ENCODE: bool>(buf: &mut [u16], level: Level) -> usize {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: the CPU has AVX2.
        return unsafe {
            match level.p * level.ox {
                1 => x86::level::<1, ENCODE>(buf, level),
                2 => x86::level::<2, ENCODE>(buf, level),
                4 => x86::level::<4, ENCODE>(buf, level),
                _ => 0,
            }
        };
    }
    let _ = (buf, level);
    0
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::{LANES, Level};
    use std::arch::x86_64::{
        __m256i, _mm256_add_epi16, _mm256_adds_epi16, _mm256_and_si256, _mm256_andnot_si256,
        _mm256_blendv_epi8, _mm256_cmpeq_epi16, _mm256_loadu_si256, _mm256_max_epu16,
        _mm256_or_si256, _mm256_set1_epi16, _mm256_slli_epi32, _mm256_slli_epi64,
        _mm256_slli_si256, _mm256_srai_epi16, _mm256_srli_epi16, _mm256_srli_epi32,
        _mm256_srli_epi64, _mm256_srli_si256, _mm256_storeu_si256, _mm256_sub_epi16,
        _mm256_subs_epi16, _mm256_testz_si256, _mm256_xor_si256,
    };

    type Lines<'a> = (&'a mut [u16; LANES], &'a mut [u16; LANES]);

    #[inline]
    #[target_feature(enable = "avx2")]
    fn load(a: &[u16; LANES]) -> __m256i {
        // SAFETY: 32 bytes of `a`.
        unsafe { _mm256_loadu_si256(a.as_ptr().cast()) }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn store(a: &mut [u16; LANES], v: __m256i) {
        // SAFETY: as the load.
        unsafe { _mm256_storeu_si256(a.as_mut_ptr().cast(), v) }
    }

    /// The second values of the blocks in the places of the first, `S` values before.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn down<const S: usize>(v: __m256i) -> __m256i {
        match S {
            1 => _mm256_srli_epi32::<16>(v),
            2 => _mm256_srli_epi64::<32>(v),
            _ => _mm256_srli_si256::<8>(v),
        }
    }

    /// The first values of the blocks in the places of the second, `S` values after.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn up<const S: usize>(v: __m256i) -> __m256i {
        match S {
            1 => _mm256_slli_epi32::<16>(v),
            2 => _mm256_slli_epi64::<32>(v),
            _ => _mm256_slli_si256::<8>(v),
        }
    }

    /// The masks of a level.
    #[derive(Clone, Copy)]
    struct Masks {
        /// The second values of the blocks.
        second: __m256i,
        /// The values that are of a block of this level.
        live: __m256i,
    }

    /// `wenc14` (src/lib/OpenEXRCore/internal_piz.c:126-137 @ v3.5.5): the average, rounded
    /// down, and the difference.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn enc14(a: __m256i, b: __m256i) -> (__m256i, __m256i) {
        let half = _mm256_srai_epi16::<1>(_mm256_xor_si256(a, b));
        (
            _mm256_add_epi16(_mm256_and_si256(a, b), half),
            _mm256_sub_epi16(a, b),
        )
    }

    /// `wenc16` (src/lib/OpenEXRCore/internal_piz.c:205-218 @ v3.5.5).
    #[inline]
    #[target_feature(enable = "avx2")]
    fn enc16(a: __m256i, b: __m256i) -> (__m256i, __m256i) {
        let top = _mm256_set1_epi16(i16::MIN);
        let ao = _mm256_xor_si256(a, top);
        let half = _mm256_srli_epi16::<1>(_mm256_xor_si256(ao, b));
        let m = _mm256_add_epi16(_mm256_and_si256(ao, b), half);
        // (the sum's 17th bit is in `m` already; the difference is negative when ao < b)
        let not_less = _mm256_cmpeq_epi16(_mm256_max_epu16(ao, b), ao);
        (
            _mm256_xor_si256(m, _mm256_andnot_si256(not_less, top)),
            _mm256_sub_epi16(ao, b),
        )
    }

    /// `wdec14` (src/lib/OpenEXRCore/internal_piz.c:177-192 @ v3.5.5), and what is not 0 where
    /// a result does not fit 16 bits.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn dec14(l: __m256i, h: __m256i) -> (__m256i, __m256i, __m256i) {
        // h's half rounded down, and rounded up: `(h & 1) + (h >> 1)`
        let less = _mm256_srai_epi16::<1>(h);
        let more = _mm256_sub_epi16(h, less);
        let a = _mm256_add_epi16(l, more);
        let b = _mm256_sub_epi16(l, less);
        let over = _mm256_or_si256(
            _mm256_xor_si256(a, _mm256_adds_epi16(l, more)),
            _mm256_xor_si256(b, _mm256_subs_epi16(l, less)),
        );
        (a, b, over)
    }

    /// `wdec16` (src/lib/OpenEXRCore/internal_piz.c:220-229 @ v3.5.5).
    #[inline]
    #[target_feature(enable = "avx2")]
    fn dec16(l: __m256i, h: __m256i) -> (__m256i, __m256i) {
        let b = _mm256_sub_epi16(l, _mm256_srli_epi16::<1>(h));
        let a = _mm256_xor_si256(_mm256_add_epi16(h, b), _mm256_set1_epi16(i16::MIN));
        (a, b)
    }

    /// Encodes the blocks of two registers' lines.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn encode<const S: usize, const W14: bool>(lines: Lines<'_>, m: Masks) {
        let (r0, r1) = (load(lines.0), load(lines.1));
        let enc = |a, b| if W14 { enc14(a, b) } else { enc16(a, b) };
        // along the lines
        let along = |v| {
            let (avg, diff) = enc(v, down::<S>(v));
            _mm256_blendv_epi8(avg, up::<S>(diff), m.second)
        };
        let (v0, v1) = enc(along(r0), along(r1));
        store(lines.0, _mm256_blendv_epi8(r0, v0, m.live));
        store(lines.1, _mm256_blendv_epi8(r1, v1, m.live));
    }

    /// Decodes the blocks of two registers' lines.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn decode<const S: usize, const W14: bool>(lines: Lines<'_>, m: Masks) {
        let (r0, r1) = (load(lines.0), load(lines.1));
        let (v0, v1);
        if W14 {
            let (i0, i1, over) = dec14(r0, r1);
            // upstream goes on with 32-bit numbers, which only damaged data needs
            if _mm256_testz_si256(over, m.live) == 0 {
                one_by_one::<S>(lines, m);
                return;
            }
            (v0, v1) = (i0, i1);
        } else {
            (v0, v1) = dec16(r0, r1);
        }
        let along = |v| {
            let (a, b);
            if W14 {
                (a, b, _) = dec14(v, down::<S>(v));
            } else {
                (a, b) = dec16(v, down::<S>(v));
            }
            _mm256_blendv_epi8(a, up::<S>(b), m.second)
        };
        store(lines.0, _mm256_blendv_epi8(r0, along(v0), m.live));
        store(lines.1, _mm256_blendv_epi8(r1, along(v1), m.live));
    }

    /// [`decode`] with the port's `wdec14_4`.
    #[cold]
    #[target_feature(enable = "avx2")]
    fn one_by_one<const S: usize>(lines: Lines<'_>, m: Masks) {
        let mut first = [0u16; LANES];
        store(&mut first, _mm256_andnot_si256(m.second, m.live));
        let mut both = [0u16; 2 * LANES];
        both[..LANES].copy_from_slice(lines.0);
        both[LANES..].copy_from_slice(lines.1);
        for i in (0..LANES).filter(|&i| first[i] != 0) {
            crate::internal_piz::wdec14_4(&mut both, i, i + S, i + LANES, i + LANES + S);
        }
        lines.0.copy_from_slice(&both[..LANES]);
        lines.1.copy_from_slice(&both[LANES..]);
    }

    /// The blocks of `level`, whose values are `S` apart in the lines, as far as they fill
    /// registers: how many that is a line and component.
    #[target_feature(enable = "avx2")]
    pub(super) fn level<const S: usize, const ENCODE: bool>(
        buf: &mut [u16],
        level: Level,
    ) -> usize {
        let Level { nx, ny, ox, p, w14 } = level;
        // (2 * S divides LANES)
        let chunks = nx / (2 * p) * 2 * S / LANES;
        if chunks == 0 {
            return 0;
        }
        let mask = |of: &dyn Fn(usize) -> bool| {
            load(&std::array::from_fn(
                |i| if of(i / ox) { 0xffff } else { 0 },
            ))
        };
        let m = Masks {
            second: mask(&|x| x % (2 * p) == p),
            live: mask(&|x| x % p == 0),
        };
        for y in 0..ny / (2 * p) {
            let (first, second) = (2 * p * y * nx * ox, (2 * p * y + p) * nx * ox);
            let (above, below) = buf.split_at_mut(second);
            let above = above[first..][..chunks * LANES].as_chunks_mut::<LANES>().0;
            let below = below[..chunks * LANES].as_chunks_mut::<LANES>().0;
            for lines in above.iter_mut().zip(below) {
                match (ENCODE, w14) {
                    (true, true) => encode::<S, true>(lines, m),
                    (true, false) => encode::<S, false>(lines, m),
                    (false, true) => decode::<S, true>(lines, m),
                    (false, false) => decode::<S, false>(lines, m),
                }
            }
        }
        chunks * LANES / (2 * S)
    }
}
