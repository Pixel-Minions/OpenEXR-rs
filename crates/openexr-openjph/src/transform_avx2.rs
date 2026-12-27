// SPDX-License-Identifier: BSD-2-Clause
// Copyright (c) 2019, Aous Naman

//! The reversible wavelet kernels upstream chooses at `X86_CPU_EXT_LEVEL_AVX2`
//! (`avx2_rev_vert_step`, `avx2_rev_horz_ana`, `avx2_rev_horz_syn`,
//! external/OpenJPH/src/core/transform/ojph_transform_avx2.cpp:146-1083 @ OpenJPH 0.33.0;
//! `init_wavelet_transform_functions`, ojph_transform.cpp:155-160): the generic kernels'
//! lifting, which upstream's AVX2 loops compute lane by lane (one loop per lifting case, eight
//! 32-bit or four 64-bit samples a step, integer adds, multiplies and arithmetic shifts),
//! compiled for AVX2, with the shifts of AVX2's loops by an ATK-Eatk at or past a sample's
//! width (`RevKernel::Avx2`, I-33). The samples inside each line are the same integers;
//! upstream's lanes past a line's width only write padding, which nothing inside the width
//! reads.

#![allow(unsafe_code)]

use core::arch::x86_64::*;

use crate::mem::{LFT_32BIT, LineBuf, whole};
use crate::params::{LiftingStep, ParamAtk};
use crate::transform::{
    IrvSimd, RevKernel, fused_irv_lifting, irv_horz_ana_gen, irv_horz_syn_gen, irv_simd,
    irv_vert_step_gen, irv_vert_times_k_gen, rev_horz_ana_gen, rev_horz_syn_gen, rev_vert_step_gen,
};

/// The CPU has AVX2 (upstream's level check implies it).
fn avx2() -> bool {
    std::arch::is_x86_feature_detected!("avx2")
}

/// # Safety
/// The CPU supports AVX2.
#[target_feature(enable = "avx2")]
unsafe fn rev_vert_step_avx2(
    s: &LiftingStep,
    sig: &LineBuf,
    other: &LineBuf,
    aug: &mut LineBuf,
    repeat: u32,
    synthesis: bool,
) {
    if vert_step53(s, sig, other, aug, repeat, synthesis) {
        return;
    }
    rev_vert_step_gen(s, sig, other, aug, repeat, synthesis, RevKernel::Avx2);
}

/// `avx2_rev_vert_step` (lines 387-407): false where the CPU lacks AVX2.
pub(crate) fn rev_vert_step(
    s: &LiftingStep,
    sig: &LineBuf,
    other: &LineBuf,
    aug: &mut LineBuf,
    repeat: u32,
    synthesis: bool,
) -> bool {
    if !avx2() {
        return false;
    }
    // SAFETY: the CPU has AVX2
    unsafe { rev_vert_step_avx2(s, sig, other, aug, repeat, synthesis) };
    true
}

/// # Safety
/// The CPU supports AVX2.
#[target_feature(enable = "avx2")]
unsafe fn rev_horz_ana_avx2(
    atk: &ParamAtk,
    ldst: &mut LineBuf,
    hdst: &mut LineBuf,
    src: &LineBuf,
    width: u32,
    even: bool,
) {
    if even
        && width >= 18
        && (src.flags & LFT_32BIT) != 0
        && let Some((b, e)) = lifting53(atk)
    {
        let (l, h) = (ldst.i32_mut(), hdst.i32_mut());
        return ana53(l, h, &src.i32()[..width as usize], b, e);
    }
    rev_horz_ana_gen(atk, ldst, hdst, src, width, even, RevKernel::Avx2);
}

/// `avx2_rev_horz_ana` (lines 727-745): false where the CPU lacks AVX2.
pub(crate) fn rev_horz_ana(
    atk: &ParamAtk,
    ldst: &mut LineBuf,
    hdst: &mut LineBuf,
    src: &LineBuf,
    width: u32,
    even: bool,
) -> bool {
    if !avx2() {
        return false;
    }
    // SAFETY: the CPU has AVX2
    unsafe { rev_horz_ana_avx2(atk, ldst, hdst, src, width, even) };
    true
}

/// # Safety
/// The CPU supports AVX2.
#[target_feature(enable = "avx2")]
unsafe fn rev_horz_syn_avx2(
    atk: &ParamAtk,
    dst: &mut LineBuf,
    lsrc: &mut LineBuf,
    hsrc: &mut LineBuf,
    width: u32,
    even: bool,
) {
    if even
        && width >= 18
        && (dst.flags & LFT_32BIT) != 0
        && let Some((b, e)) = lifting53(atk)
    {
        let dst = &mut dst.i32_mut()[..width as usize];
        return syn53(dst, lsrc.i32(), hsrc.i32(), b, e);
    }
    rev_horz_syn_gen(atk, dst, lsrc, hsrc, width, even, RevKernel::Avx2);
}

/// `avx2_rev_horz_syn` (lines 1064-1082): false where the CPU lacks AVX2.
pub(crate) fn rev_horz_syn(
    atk: &ParamAtk,
    dst: &mut LineBuf,
    lsrc: &mut LineBuf,
    hsrc: &mut LineBuf,
    width: u32,
    even: bool,
) -> bool {
    if !avx2() {
        return false;
    }
    // SAFETY: the CPU has AVX2
    unsafe { rev_horz_syn_avx2(atk, dst, lsrc, hsrc, width, even) };
    true
}

// The 5/3 wavelet of 32-bit lines, whose two lifting steps (`a == 1`, then `a == -1` with
// `b == 1` and `e == 1`) upstream's loops above run one after the other over the lines in
// memory, each reloading, one sample aside, what was just stored. The kernels below compute the
// same integers in one pass, the samples between the steps kept in registers.

/// The 5/3 kernel's update step as `atk` gives it, its `b` and `e`; `None` for any other kernel.
fn lifting53(atk: &ParamAtk) -> Option<(i32, i32)> {
    if atk.get_num_steps() != 2 {
        return None;
    }
    let (update, predict) = (atk.get_step(0), atk.get_step(1));
    let is_53 = update.rev_aatk() == 1
        && predict.rev_aatk() == -1
        && predict.rev_batk() == 1
        && predict.rev_eatk() == 1;
    is_53.then(|| (i32::from(update.rev_batk()), i32::from(update.rev_eatk())))
}

/// `v >> e` as `psrad` shifts: by 31 for any `e` past it.
#[inline(always)]
fn sra(v: i32, e: i32) -> i32 {
    v >> e.min(31)
}

/// The eight samples from `s[at]` on.
#[target_feature(enable = "avx2")]
#[inline]
fn load8(s: &[i32], at: usize) -> __m256i {
    let s: &[i32; 8] = s[at..].first_chunk().expect("eight samples");
    // SAFETY: s is eight samples
    unsafe { _mm256_loadu_si256(s.as_ptr().cast()) }
}

/// The eight samples of `v`, to `d[at]` on.
#[target_feature(enable = "avx2")]
#[inline]
fn store8(d: &mut [i32], at: usize, v: __m256i) {
    let d: &mut [i32; 8] = d[at..].first_chunk_mut().expect("eight samples");
    // SAFETY: d is eight samples
    unsafe { _mm256_storeu_si256(d.as_mut_ptr().cast(), v) }
}

/// The samples of `v` one place up, the last of `before` in the first.
#[target_feature(enable = "avx2")]
#[inline]
fn shift_in(before: __m256i, v: __m256i) -> __m256i {
    _mm256_alignr_epi8::<12>(v, _mm256_permute2x128_si256::<0x21>(before, v))
}

/// The analysis of `avx2_rev_horz_ana32` (lines 409-565) for the 5/3 kernel and a line from an
/// even position: `src` split into its low samples `l` and its high samples `h`, both lifted.
/// (Upstream's extension, a sample past each end of the lines, is left unwritten: nothing
/// reads it after the transform.)
///
/// `src` has 18 samples or more.
#[target_feature(enable = "avx2")]
fn ana53(l: &mut [i32], h: &mut [i32], src: &[i32], b: i32, e: i32) {
    let width = src.len();
    let (lw, hw) = (width.div_ceil(2), width / 2);
    let (l, h) = (&mut l[..lw], &mut h[..hw]);
    let (vb, ve) = (_mm256_set1_epi32(b), _mm_cvtsi32_si128(e));
    let up = _mm256_setr_epi32(1, 2, 3, 4, 5, 6, 7, 0);

    // the block of samples 2n to 2n + 15 takes the low sample after them too
    let last = (width - 17) / 2;
    let first = src[1].wrapping_sub(src[0].wrapping_add(src[2]) >> 1);
    let mut before = _mm256_set1_epi32(first);
    let mut n = 0;
    loop {
        let (s0, s1) = (load8(src, 2 * n), load8(src, 2 * n + 8));
        let (s0, s1) = (_mm256_castsi256_ps(s0), _mm256_castsi256_ps(s1));
        let lo = _mm256_castps_si256(_mm256_shuffle_ps::<0x88>(s0, s1));
        let hi = _mm256_castps_si256(_mm256_shuffle_ps::<0xDD>(s0, s1));
        let lo = _mm256_permute4x64_epi64::<0xD8>(lo);
        let hi = _mm256_permute4x64_epi64::<0xD8>(hi);
        let after = _mm256_set1_epi32(src[2 * n + 16]);
        let lo1 = _mm256_blend_epi32::<0x80>(_mm256_permutevar8x32_epi32(lo, up), after);

        // 5/3 predict, then 5/3 update
        let hi = _mm256_sub_epi32(hi, _mm256_srai_epi32::<1>(_mm256_add_epi32(lo, lo1)));
        let t = _mm256_add_epi32(vb, _mm256_add_epi32(shift_in(before, hi), hi));
        let lo = _mm256_add_epi32(lo, _mm256_sra_epi32(t, ve));
        store8(h, n, hi);
        store8(l, n, lo);

        // (the last block overlaps the one before it)
        if n == last {
            break;
        }
        if n + 8 <= last {
            n += 8;
            before = hi;
        } else {
            n = last;
            before = _mm256_set1_epi32(h[n - 1]);
        }
    }

    for n in last + 8..lw {
        if n < hw {
            let lo1 = src[2 * (n + 1).min(lw - 1)];
            h[n] = src[2 * n + 1].wrapping_sub(src[2 * n].wrapping_add(lo1) >> 1);
        }
        let t = b.wrapping_add(h[n - 1].wrapping_add(h[n.min(hw - 1)]));
        l[n] = src[2 * n].wrapping_add(sra(t, e));
    }
}

/// The synthesis of `avx2_rev_horz_syn32` (lines 747-905) for the 5/3 kernel and a line from an
/// even position: the low samples `l` and the high samples `h` lifted back and interleaved into
/// `dst`. (Upstream lifts them in place; nothing reads them after the transform.)
///
/// `dst` has 18 samples or more.
#[target_feature(enable = "avx2")]
fn syn53(dst: &mut [i32], l: &[i32], h: &[i32], b: i32, e: i32) {
    let width = dst.len();
    let (lw, hw) = (width.div_ceil(2), width / 2);
    let (l, h) = (&l[..lw], &h[..hw]);
    let (vb, ve) = (_mm256_set1_epi32(b), _mm_cvtsi32_si128(e));
    let down = _mm256_setr_epi32(0, 0, 1, 2, 3, 4, 5, 6);

    // the block of low and high samples n to n + 7 takes the ones after them too
    let last = hw - 9;
    let mut n = 0;
    loop {
        let (hi, hi1) = (load8(h, n), load8(h, n + 1));
        let before = if n == 0 {
            _mm256_permutevar8x32_epi32(hi, down)
        } else {
            load8(h, n - 1)
        };
        // 5/3 update, of the block and of the one a sample after it
        let t = _mm256_add_epi32(vb, _mm256_add_epi32(before, hi));
        let lo = _mm256_sub_epi32(load8(l, n), _mm256_sra_epi32(t, ve));
        let t = _mm256_add_epi32(vb, _mm256_add_epi32(hi, hi1));
        let lo1 = _mm256_sub_epi32(load8(l, n + 1), _mm256_sra_epi32(t, ve));
        // 5/3 predict
        let hi = _mm256_add_epi32(hi, _mm256_srai_epi32::<1>(_mm256_add_epi32(lo, lo1)));

        let (a, b) = (_mm256_unpacklo_epi32(lo, hi), _mm256_unpackhi_epi32(lo, hi));
        store8(dst, 2 * n, _mm256_permute2x128_si256::<0x20>(a, b));
        store8(dst, 2 * n + 8, _mm256_permute2x128_si256::<0x31>(a, b));

        // (the last block overlaps the one before it)
        if n == last {
            break;
        }
        n = if n + 8 <= last { n + 8 } else { last };
    }

    let low = |n: usize| {
        let t = b.wrapping_add(h[n - 1].wrapping_add(h[n.min(hw - 1)]));
        l[n].wrapping_sub(sra(t, e))
    };
    for n in last + 8..lw {
        let lo = low(n);
        dst[2 * n] = lo;
        if n < hw {
            let lo1 = low((n + 1).min(lw - 1));
            dst[2 * n + 1] = h[n].wrapping_add(lo.wrapping_add(lo1) >> 1);
        }
    }
}

/// `avx2_rev_vert_step32` (lines 146-275) for the 5/3 kernel's steps, the update
/// (`PREDICT` false) and the predict: `d` lifted by `s1` and `s2`, all of one length.
#[target_feature(enable = "avx2")]
fn vert53<const PREDICT: bool, const SYNTHESIS: bool>(
    s1: &[i32],
    s2: &[i32],
    d: &mut [i32],
    b: i32,
    e: i32,
) {
    let (vb, ve) = (_mm256_set1_epi32(b), _mm_cvtsi32_si128(e));
    let (d, rest) = d.as_chunks_mut::<8>();
    let (x, x_rest) = s1.as_chunks::<8>();
    let (y, y_rest) = s2.as_chunks::<8>();
    for ((d, x), y) in d.iter_mut().zip(x).zip(y) {
        let t = _mm256_add_epi32(load8(x, 0), load8(y, 0));
        let v = if PREDICT {
            _mm256_srai_epi32::<1>(t)
        } else {
            _mm256_sra_epi32(_mm256_add_epi32(vb, t), ve)
        };
        let s = load8(d, 0);
        let r = if PREDICT == SYNTHESIS {
            _mm256_add_epi32(s, v)
        } else {
            _mm256_sub_epi32(s, v)
        };
        store8(d, 0, r);
    }
    for ((d, x), y) in rest.iter_mut().zip(x_rest).zip(y_rest) {
        let t = x.wrapping_add(*y);
        let v = if PREDICT {
            t >> 1
        } else {
            sra(b.wrapping_add(t), e)
        };
        *d = if PREDICT == SYNTHESIS {
            d.wrapping_add(v)
        } else {
            d.wrapping_sub(v)
        };
    }
}

/// [`rev_vert_step_avx2`]'s step `s` through [`vert53`]; false when it is not one of the 5/3
/// kernel's on 32-bit lines.
#[target_feature(enable = "avx2")]
fn vert_step53(
    s: &LiftingStep,
    sig: &LineBuf,
    other: &LineBuf,
    aug: &mut LineBuf,
    repeat: u32,
    synthesis: bool,
) -> bool {
    if ((sig.flags | aug.flags | other.flags) & LFT_32BIT) == 0 {
        return false;
    }
    let (b, e) = (i32::from(s.rev_batk()), i32::from(s.rev_eatk()));
    let predict = match s.rev_aatk() {
        1 => false,
        -1 if b == 1 && e == 1 => true,
        _ => return false,
    };
    let (s1, s2, d) = (sig.i32(), other.i32(), aug.i32_mut());
    let n = whole(repeat, 8, &[s1.len(), s2.len(), d.len()]) as usize;
    let (s1, s2, d) = (&s1[..n], &s2[..n], &mut d[..n]);
    match (predict, synthesis) {
        (false, false) => vert53::<false, false>(s1, s2, d, b, e),
        (false, true) => vert53::<false, true>(s1, s2, d, b, e),
        (true, false) => vert53::<true, false>(s1, s2, d, b, e),
        (true, true) => vert53::<true, true>(s1, s2, d, b, e),
    }
    true
}

// The irreversible kernels upstream chooses from `X86_CPU_EXT_LEVEL_AVX` (`avx_irv_*`,
// ojph_transform_avx.cpp) and `X86_CPU_EXT_LEVEL_AVX512` (`avx512_irv_*`,
// ojph_transform_avx512.cpp): the generic kernels' lifting, which their lanes compute (fused
// where GCC builds AVX-512's, `fused_irv_lifting`), compiled for AVX or for AVX-512 (whose
// FMA computes the fused steps in line).

/// The SIMD build to run, where the CPU has its features.
fn irv_build() -> IrvSimd {
    match irv_simd() {
        IrvSimd::Avx512
            if std::arch::is_x86_feature_detected!("avx512f")
                && std::arch::is_x86_feature_detected!("fma") =>
        {
            IrvSimd::Avx512
        }
        IrvSimd::Avx | IrvSimd::Avx512 if std::arch::is_x86_feature_detected!("avx") => {
            IrvSimd::Avx
        }
        _ => IrvSimd::None,
    }
}

// AVX-512's kernels (`avx512_irv_vert_step`, `avx512_irv_vert_times_K`, `avx512_irv_horz_ana`,
// `avx512_irv_horz_syn`, ojph_transform_avx512.cpp:200-400), loop by loop, on lines with room
// for whole vectors; the samples one aside of each vector's are taken from it and the one
// before or after it, where upstream loads them again, across what it just stored.

/// `n` samples in whole vectors of 16.
fn vectors(n: u32) -> usize {
    n.next_multiple_of(16) as usize
}

/// The sixteen samples from `s[at]` on.
#[target_feature(enable = "avx512f")]
#[inline]
fn load16(s: &[f32], at: usize) -> __m512 {
    let s: &[f32; 16] = s[at..].first_chunk().expect("sixteen samples");
    // SAFETY: s is sixteen samples
    unsafe { _mm512_loadu_ps(s.as_ptr()) }
}

/// The sixteen samples of `v`, to `d[at]` on.
#[target_feature(enable = "avx512f")]
#[inline]
fn store16(d: &mut [f32], at: usize, v: __m512) {
    let d: &mut [f32; 16] = d[at..].first_chunk_mut().expect("sixteen samples");
    // SAFETY: d is sixteen samples
    unsafe { _mm512_storeu_ps(d.as_mut_ptr(), v) }
}

/// `d + f * s`, or with `SUB` `d - f * s`, rounded once with `FUSED` (`fused_irv_lifting`).
#[target_feature(enable = "avx512f")]
#[inline]
fn lifted<const FUSED: bool, const SUB: bool>(d: __m512, f: __m512, s: __m512) -> __m512 {
    match (FUSED, SUB) {
        (true, false) => _mm512_fmadd_ps(f, s, d),
        (true, true) => _mm512_fnmadd_ps(f, s, d),
        (false, false) => _mm512_add_ps(d, _mm512_mul_ps(f, s)),
        (false, true) => _mm512_sub_ps(d, _mm512_mul_ps(f, s)),
    }
}

/// `avx512_multiply_const` (lines 203-217): the first `n` samples of `d` times `k`.
#[target_feature(enable = "avx512f")]
#[inline]
fn multiply16(k: f32, d: &mut [f32], n: u32) {
    let k = _mm512_set1_ps(k);
    for d in d[..vectors(n)].as_chunks_mut::<16>().0 {
        let v = _mm512_mul_ps(load16(d, 0), k);
        store16(d, 0, v);
    }
}

/// The loop of `avx512_irv_vert_step` (lines 220-241).
#[target_feature(enable = "avx512f")]
#[inline]
fn vert16<const FUSED: bool>(a: f32, s1: &[f32], s2: &[f32], d: &mut [f32], n: usize) {
    let f = _mm512_set1_ps(a);
    let s1 = s1[..n].as_chunks::<16>().0;
    let s2 = s2[..n].as_chunks::<16>().0;
    for ((d, x), y) in d[..n].as_chunks_mut::<16>().0.iter_mut().zip(s1).zip(s2) {
        let s = _mm512_add_ps(load16(x, 0), load16(y, 0));
        let v = lifted::<FUSED, false>(load16(d, 0), f, s);
        store16(d, 0, v);
    }
}

/// A lifting step of the horizontal transforms: `n` samples of `d` lifted by the pairs of `s`
/// around them, each sample and the one before it (`before`) or after it. `s`, of `sn`
/// samples, is extended by a sample past each end, as upstream extends it.
#[target_feature(enable = "avx512f")]
#[inline]
fn horz16<const FUSED: bool, const SUB: bool>(
    a: f32,
    s: &mut [f32],
    sn: u32,
    d: &mut [f32],
    n: u32,
    before: bool,
) {
    s[sn as usize] = s[sn as usize - 1];
    let f = _mm512_set1_ps(a);
    let n = vectors(n);
    if before {
        let mut last = _mm512_castps_si512(_mm512_set1_ps(s[0]));
        for at in (0..n).step_by(16) {
            let v = load16(s, at);
            let i = _mm512_castps_si512(v);
            let w = _mm512_castsi512_ps(_mm512_alignr_epi32::<15>(i, last));
            last = i;
            let sum = _mm512_add_ps(w, v);
            let p = lifted::<FUSED, SUB>(load16(d, at), f, sum);
            store16(d, at, p);
        }
    } else {
        let mut v = load16(s, 0);
        for at in (0..n).step_by(16) {
            let next = load16(s, at + 16);
            let (i, j) = (_mm512_castps_si512(v), _mm512_castps_si512(next));
            let w = _mm512_castsi512_ps(_mm512_alignr_epi32::<1>(j, i));
            let sum = _mm512_add_ps(v, w);
            let p = lifted::<FUSED, SUB>(load16(d, at), f, sum);
            store16(d, at, p);
            v = next;
        }
    }
}

/// [`irv_vert_step_avx512`]'s loop where the lines have room for whole vectors; false elsewhere.
#[target_feature(enable = "avx512f,fma")]
fn irv_vert_step16(
    s: &LiftingStep,
    sig: &LineBuf,
    other: &LineBuf,
    aug: &mut LineBuf,
    repeat: u32,
    synthesis: bool,
) -> bool {
    let (s1, s2, d) = (sig.f32(), other.f32(), aug.f32_mut());
    let n = vectors(repeat);
    if n > s1.len().min(s2.len()).min(d.len()) {
        return false;
    }
    let mut a = s.irv_aatk();
    if synthesis {
        a = -a;
    }
    if fused_irv_lifting() {
        vert16::<true>(a, s1, s2, d, n);
    } else {
        vert16::<false>(a, s1, s2, d, n);
    }
    true
}

/// [`irv_horz_ana_avx512`]'s loops where the lines have room for whole vectors.
#[target_feature(enable = "avx512f,fma")]
fn irv_horz_ana16<const FUSED: bool>(
    atk: &ParamAtk,
    l: &mut [f32],
    h: &mut [f32],
    src: &[f32],
    width: u32,
    mut even: bool,
) {
    // split src into ldst and hdst
    {
        let (first, second) = if even {
            (&mut *l, &mut *h)
        } else {
            (&mut *h, &mut *l)
        };
        let evens = _mm512_setr_epi32(0, 2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 22, 24, 26, 28, 30);
        let odds = _mm512_add_epi32(evens, _mm512_set1_epi32(1));
        for at in (0..vectors(width.div_ceil(2))).step_by(16) {
            let (a, b) = (load16(src, 2 * at), load16(src, 2 * at + 16));
            store16(first, at, _mm512_permutex2var_ps(a, evens, b));
            store16(second, at, _mm512_permutex2var_ps(a, odds, b));
        }
    }

    let (mut lp, mut hp) = (l, h);
    let mut l_width = (width + u32::from(even)) >> 1; // low pass
    let mut h_width = (width + u32::from(!even)) >> 1; // high pass
    for j in (1..=atk.get_num_steps()).rev() {
        let a = atk.get_step(j - 1).irv_aatk();
        horz16::<FUSED, false>(a, lp, l_width, hp, h_width, !even);
        // swap buffers
        std::mem::swap(&mut lp, &mut hp);
        even = !even;
        std::mem::swap(&mut l_width, &mut h_width);
    }

    let k = atk.get_k();
    multiply16(1.0f32 / k, lp, l_width);
    multiply16(k, hp, h_width);
}

/// [`irv_horz_syn_avx512`]'s loops where the lines have room for whole vectors.
#[target_feature(enable = "avx512f,fma")]
fn irv_horz_syn16<const FUSED: bool>(
    atk: &ParamAtk,
    dst: &mut [f32],
    l: &mut [f32],
    h: &mut [f32],
    width: u32,
    even: bool,
) {
    {
        let mut ev = even;
        let (mut oth, mut aug) = (&mut *h, &mut *l);
        let mut aug_width = (width + u32::from(even)) >> 1; // low pass
        let mut oth_width = (width + u32::from(!even)) >> 1; // high pass

        let k = atk.get_k();
        multiply16(k, aug, aug_width);
        multiply16(1.0f32 / k, oth, oth_width);

        for j in 0..atk.get_num_steps() {
            let a = atk.get_step(j).irv_aatk();
            horz16::<FUSED, true>(a, oth, oth_width, aug, aug_width, ev);
            // swap buffers
            std::mem::swap(&mut aug, &mut oth);
            ev = !ev;
            std::mem::swap(&mut aug_width, &mut oth_width);
        }
    }

    // combine both lsrc and hsrc into dst
    let (first, second) = if even { (l, h) } else { (h, l) };
    let low = _mm512_setr_epi32(0, 16, 1, 17, 2, 18, 3, 19, 4, 20, 5, 21, 6, 22, 7, 23);
    let high = _mm512_add_epi32(low, _mm512_set1_epi32(8));
    for at in (0..vectors(width.div_ceil(2))).step_by(16) {
        let (a, b) = (load16(first, at), load16(second, at));
        store16(dst, 2 * at, _mm512_permutex2var_ps(a, low, b));
        store16(dst, 2 * at + 16, _mm512_permutex2var_ps(a, high, b));
    }
}

/// Whether the horizontal transforms' lines have room for whole vectors, and one more of the low
/// and high lines, which their steps load.
fn horz_room(line: &LineBuf, l: &LineBuf, h: &LineBuf, width: u32) -> bool {
    let half = vectors(width.div_ceil(2));
    width > 1 && line.room(0) >= 2 * half && l.room(0).min(h.room(0)) >= half + 16
}

macro_rules! irv_builds {
    ($wrapper:ident, $k:ident, $k512:ident, $kavx:ident, ($($p:ident: $t:ty),*), $loops:expr) => {
        /// # Safety
        /// The CPU supports AVX-512F and FMA.
        #[target_feature(enable = "avx512f,fma")]
        unsafe fn $k512($($p: $t),*) {
            if $loops {
                return;
            }
            $k($($p),*);
        }

        /// # Safety
        /// The CPU supports AVX.
        #[target_feature(enable = "avx")]
        unsafe fn $kavx($($p: $t),*) {
            $k($($p),*);
        }

        /// The kernel's SIMD build upstream's level chooses; false where there is none.
        pub(crate) fn $wrapper($($p: $t),*) -> bool {
            match irv_build() {
                // SAFETY: the CPU has the build's features
                IrvSimd::Avx512 => unsafe { $k512($($p),*) },
                // SAFETY: as above
                IrvSimd::Avx => unsafe { $kavx($($p),*) },
                IrvSimd::None => return false,
            }
            true
        }
    };
}

irv_builds!(
    irv_vert_step,
    irv_vert_step_gen,
    irv_vert_step_avx512,
    irv_vert_step_avx,
    (s: &LiftingStep, sig: &LineBuf, other: &LineBuf, aug: &mut LineBuf, repeat: u32, synthesis: bool),
    irv_vert_step16(s, sig, other, aug, repeat, synthesis)
);
irv_builds!(
    irv_vert_times_k,
    irv_vert_times_k_gen,
    irv_vert_times_k_avx512,
    irv_vert_times_k_avx,
    (k: f32, aug: &mut LineBuf, repeat: u32),
    {
        let room = aug.room(0) >= vectors(repeat);
        if room {
            multiply16(k, aug.f32_mut(), repeat);
        }
        room
    }
);
irv_builds!(
    irv_horz_ana,
    irv_horz_ana_gen,
    irv_horz_ana_avx512,
    irv_horz_ana_avx,
    (atk: &ParamAtk, ldst: &mut LineBuf, hdst: &mut LineBuf, src: &LineBuf, width: u32, even: bool),
    {
        let room = horz_room(src, ldst, hdst, width);
        if room {
            let (l, h, src) = (ldst.f32_mut(), hdst.f32_mut(), src.f32());
            if fused_irv_lifting() {
                irv_horz_ana16::<true>(atk, l, h, src, width, even);
            } else {
                irv_horz_ana16::<false>(atk, l, h, src, width, even);
            }
        }
        room
    }
);
irv_builds!(
    irv_horz_syn,
    irv_horz_syn_gen,
    irv_horz_syn_avx512,
    irv_horz_syn_avx,
    (atk: &ParamAtk, dst: &mut LineBuf, lsrc: &mut LineBuf, hsrc: &mut LineBuf, width: u32, even: bool),
    {
        let room = horz_room(dst, lsrc, hsrc, width);
        if room {
            let (dst, l, h) = (dst.f32_mut(), lsrc.f32_mut(), hsrc.f32_mut());
            if fused_irv_lifting() {
                irv_horz_syn16::<true>(atk, dst, l, h, width, even);
            } else {
                irv_horz_syn16::<false>(atk, dst, l, h, width, even);
            }
        }
        room
    }
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::params::AtkSet;

    fn random(x: &mut u64) -> u64 {
        *x ^= *x << 13;
        *x ^= *x >> 7;
        *x ^= *x << 17;
        *x
    }

    /// The one-pass 5/3 kernels give the generic kernel's integers, lines of every width up to
    /// 100 and of any 32-bit samples (the sums wrap).
    #[test]
    fn the_53_kernels_lift_as_the_generic_ones() {
        if !avx2() {
            return;
        }
        let mut atks = AtkSet::new();
        let i = atks.get_atk(1).expect("the 5/3 kernel");
        let atk = &atks.atks[i];
        assert_eq!(lifting53(atk), Some((2, 2)));
        let mut x = 88172645463325252u64;
        for width in 1..=100u32 {
            let w = width as usize;
            for (even, small) in [(true, false), (true, true), (false, true)] {
                let mut line = || {
                    let mut l = LineBuf::new_i32(w, 1);
                    for v in l.i32_mut() {
                        *v = random(&mut x) as i32 >> if small { 16 } else { 0 };
                    }
                    l
                };
                let (src, other) = (line(), line());
                let (lw, hw) = (
                    (width + u32::from(even)) as usize >> 1,
                    (width + u32::from(!even)) as usize >> 1,
                );

                let (mut l, mut h) = (LineBuf::new_i32(w, 1), LineBuf::new_i32(w, 1));
                let (mut gl, mut gh) = (LineBuf::new_i32(w, 1), LineBuf::new_i32(w, 1));
                assert!(rev_horz_ana(atk, &mut l, &mut h, &src, width, even));
                rev_horz_ana_gen(atk, &mut gl, &mut gh, &src, width, even, RevKernel::Avx2);
                assert_eq!(l.i32()[..lw], gl.i32()[..lw], "low {width} {even}");
                assert_eq!(h.i32()[..hw], gh.i32()[..hw], "high {width} {even}");

                let (mut l, mut h) = (line(), line());
                let (mut gl, mut gh) = (l.clone(), h.clone());
                let (mut d, mut gd) = (LineBuf::new_i32(w, 1), LineBuf::new_i32(w, 1));
                assert!(rev_horz_syn(atk, &mut d, &mut l, &mut h, width, even));
                rev_horz_syn_gen(atk, &mut gd, &mut gl, &mut gh, width, even, RevKernel::Avx2);
                assert_eq!(d.i32()[..w], gd.i32()[..w], "synthesis {width} {even}");

                for (step, synthesis) in [(0, false), (0, true), (1, false), (1, true)] {
                    let s = atk.get_step(step);
                    let mut d = line();
                    let mut gd = d.clone();
                    assert!(vert_step(s, &src, &other, &mut d, width, synthesis));
                    rev_vert_step_gen(s, &src, &other, &mut gd, width, synthesis, RevKernel::Avx2);
                    assert_eq!(d.i32()[..w], gd.i32()[..w], "vertical {width} {step}");
                }
            }
        }
    }

    /// [`vert_step53`], which takes every step of the 5/3 kernel.
    fn vert_step(
        s: &LiftingStep,
        sig: &LineBuf,
        other: &LineBuf,
        aug: &mut LineBuf,
        repeat: u32,
        synthesis: bool,
    ) -> bool {
        // SAFETY: the CPU has AVX2 (the test's check)
        unsafe { vert_step53(s, sig, other, aug, repeat, synthesis) }
    }

    /// AVX-512's irreversible kernels give the generic ones' floats, bit for bit, lines of every
    /// width up to 100, on whole vectors.
    #[test]
    fn the_irreversible_kernels_lift_as_the_generic_ones() {
        if irv_build() != IrvSimd::Avx512 {
            return;
        }
        let mut atks = AtkSet::new();
        let i = atks.get_atk(0).expect("the 9/7 kernel");
        let atk = &atks.atks[i];
        assert_eq!(atk.get_num_steps(), 4);
        let mut x = 88172645463325252u64;
        let bits = |l: &LineBuf, n: usize| -> Vec<u32> {
            l.f32()[..n].iter().map(|v| v.to_bits()).collect()
        };
        for width in 2..=100u32 {
            let w = width as usize;
            for even in [true, false] {
                let mut line = || {
                    let mut l = LineBuf::new_f32(w, 1);
                    for v in l.f32_mut() {
                        let r = random(&mut x);
                        *v = (r as i32) as f32 * f32::from_bits(((r >> 40) as u32 % 90 + 60) << 23);
                    }
                    l
                };
                let (src, other) = (line(), line());
                assert!(horz_room(&src, &other, &other, width));
                let (lw, hw) = (
                    (width + u32::from(even)) as usize >> 1,
                    (width + u32::from(!even)) as usize >> 1,
                );

                let (mut l, mut h) = (LineBuf::new_f32(w, 1), LineBuf::new_f32(w, 1));
                let (mut gl, mut gh) = (LineBuf::new_f32(w, 1), LineBuf::new_f32(w, 1));
                assert!(irv_horz_ana(atk, &mut l, &mut h, &src, width, even));
                irv_horz_ana_gen(atk, &mut gl, &mut gh, &src, width, even);
                assert_eq!(bits(&l, lw), bits(&gl, lw), "low {width} {even}");
                assert_eq!(bits(&h, hw), bits(&gh, hw), "high {width} {even}");

                let (mut l, mut h) = (line(), line());
                let (mut gl, mut gh) = (l.clone(), h.clone());
                let (mut d, mut gd) = (LineBuf::new_f32(w, 1), LineBuf::new_f32(w, 1));
                assert!(irv_horz_syn(atk, &mut d, &mut l, &mut h, width, even));
                irv_horz_syn_gen(atk, &mut gd, &mut gl, &mut gh, width, even);
                assert_eq!(bits(&d, w), bits(&gd, w), "synthesis {width} {even}");

                for synthesis in [false, true] {
                    let mut d = line();
                    let mut gd = d.clone();
                    let s = atk.get_step(1);
                    assert!(irv_vert_step(s, &src, &other, &mut d, width, synthesis));
                    irv_vert_step_gen(s, &src, &other, &mut gd, width, synthesis);
                    assert!(irv_vert_times_k(atk.get_k(), &mut d, width));
                    irv_vert_times_k_gen(atk.get_k(), &mut gd, width);
                    assert_eq!(bits(&d, w), bits(&gd, w), "vertical {width} {synthesis}");
                }
            }
        }
    }
}
