// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! ZIP's x86-64 kernels: upstream's SSE4.1 `reconstruct` and SSE2 `interleave`
//! (src/lib/OpenEXRCore/internal_zip.c:49-94, 161-190 @ v3.5.5), with the intrinsics.
//!
//! Upstream compiles them when `IMF_HAVE_SSE4_1` and `IMF_HAVE_SSE2` are defined: always under
//! MSVC on x86-64 (the Windows wheel), and under GCC only for `__SSE4_1__` and `__SSE2__`, so
//! the Linux wheel takes the SSE2 interleave and the scalar reconstruct. Both compute the
//! scalar versions' bytes (a prefix sum of bytes modulo 256, a byte interleave), so the port
//! takes them wherever the CPU has the instructions.
//!
//! With them, the same kind of prefix sum for PXR24's HALF lines, which upstream leaves scalar,
//! and both of ZIP's steps in one pass with AVX2 (docs/improvements.md, I-45).
//!
//! This file is on `cargo xtask guards`' `unsafe` allowlist (PLAN.md D8): each load and store
//! is of 16 bytes inside the slice it is given, and each `target_feature` function is called
//! only after the CPU reported the feature.
#![allow(unsafe_code)]

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::{
    __m128i, __m256i, _mm_add_epi8, _mm_add_epi16, _mm_extract_epi8, _mm_loadu_si128,
    _mm_set1_epi8, _mm_setzero_si128, _mm_shuffle_epi8, _mm_shuffle_epi32, _mm_shufflehi_epi16,
    _mm_slli_si128, _mm_storeu_si128, _mm_unpackhi_epi8, _mm_unpacklo_epi8, _mm256_add_epi8,
    _mm256_add_epi64, _mm256_loadu_si256, _mm256_permute2x128_si256, _mm256_sad_epu8,
    _mm256_set1_epi8, _mm256_setzero_si256, _mm256_shuffle_epi8, _mm256_slli_si256,
    _mm256_storeu_si256, _mm256_unpackhi_epi8, _mm256_unpacklo_epi8,
};

/// Port of the SSE4.1 `reconstruct` (src/lib/OpenEXRCore/internal_zip.c:49-94 @ v3.5.5), when
/// the CPU has SSSE3 and SSE4.1; returns false, having done nothing, otherwise.
pub(crate) fn reconstruct(buf: &mut [u8]) -> bool {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("ssse3") && std::arch::is_x86_feature_detected!("sse4.1")
    {
        // SAFETY: the CPU has the features the function is compiled for.
        unsafe { reconstruct_sse41(buf) };
        return true;
    }
    let _ = buf;
    false
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3,sse4.1")]
fn reconstruct_sse41(buf: &mut [u8]) {
    let out_size = buf.len();
    if out_size == 0 {
        // (upstream pre-flips buf[0] whatever the size; a zero-sized chunk has none)
        return;
    }
    let v_out_size = out_size / 16;
    let c = _mm_set1_epi8(-128);
    let shuffle_mask = _mm_set1_epi8(15);

    // The first element doesn't have its high bit flipped during compression, so it must not
    // be flipped here. To make the SIMD loop nice and uniform, we pre-flip the bit so that
    // the loop will unflip it again.
    buf[0] = buf[0].wrapping_add(128);
    let mut v_prev = _mm_setzero_si128();

    for i in 0..v_out_size {
        let p = buf[i * 16..i * 16 + 16].as_mut_ptr().cast::<__m128i>();
        // SAFETY: `p` points at 16 bytes of `buf`.
        let mut d = _mm_add_epi8(unsafe { _mm_loadu_si128(p) }, c);

        // Compute the prefix sum of elements.
        d = _mm_add_epi8(d, _mm_slli_si128::<1>(d));
        d = _mm_add_epi8(d, _mm_slli_si128::<2>(d));
        d = _mm_add_epi8(d, _mm_slli_si128::<4>(d));
        d = _mm_add_epi8(d, _mm_slli_si128::<8>(d));
        d = _mm_add_epi8(d, v_prev);

        // SAFETY: as the load.
        unsafe { _mm_storeu_si128(p, d) };

        // Broadcast the high byte in our result to all lanes of the prev value for the next
        // iteration.
        v_prev = _mm_shuffle_epi8(d, shuffle_mask);
    }

    let mut prev = _mm_extract_epi8::<15>(v_prev) as u8;
    for b in &mut buf[v_out_size * 16..] {
        let d = prev.wrapping_add(*b).wrapping_sub(128);
        *b = d;
        prev = d;
    }
}

/// `reconstruct` and `interleave` (src/lib/OpenEXRCore/internal_zip.c:49-94, 161-190 @ v3.5.5)
/// of `source` into `out`, as long, in one pass, when the CPU has AVX2; returns false, having
/// done nothing, otherwise.
///
/// Every byte is the sum of the differences up to it, 128 taken from each but the first. The
/// second half of `source`, whose bytes go between those of the first, goes on from the first
/// half's sum, so that is added up beforehand.
pub(crate) fn reconstruct_interleaved(out: &mut [u8], source: &[u8]) -> bool {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: the CPU has AVX2.
        unsafe { reconstruct_interleaved_avx2(out, source) };
        return true;
    }
    let _ = (out, source);
    false
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx2")]
fn load(b: &[u8; 32]) -> __m256i {
    // SAFETY: the 32 bytes of `b`.
    unsafe { _mm256_loadu_si256(b.as_ptr().cast()) }
}

/// The sum of all bytes, modulo 256.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn sum_avx2(bytes: &[u8]) -> u8 {
    let (chunks, rest) = bytes.as_chunks::<32>();
    let mut sums = _mm256_setzero_si256();
    for c in chunks {
        sums = _mm256_add_epi64(sums, _mm256_sad_epu8(load(c), _mm256_setzero_si256()));
    }
    let mut four = [0u64; 4];
    // SAFETY: 32 bytes of `four`.
    unsafe { _mm256_storeu_si256(four.as_mut_ptr().cast(), sums) };
    let sum = rest.iter().fold(0u8, |s, &b| s.wrapping_add(b));
    four.iter().fold(sum, |s, &n| s.wrapping_add(n as u8))
}

/// The sums of the differences in `d` (128 taken from each) up to each of its bytes, after
/// `prev`, the last byte before them in every place; and the last of them, in every place.
#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx2")]
fn sums_avx2(d: __m256i, prev: __m256i) -> (__m256i, __m256i) {
    let d = _mm256_add_epi8(d, _mm256_set1_epi8(-128));
    let d = _mm256_add_epi8(d, _mm256_slli_si256::<1>(d));
    let d = _mm256_add_epi8(d, _mm256_slli_si256::<2>(d));
    let d = _mm256_add_epi8(d, _mm256_slli_si256::<4>(d));
    let d = _mm256_add_epi8(d, _mm256_slli_si256::<8>(d));
    // each half's last sum, in all of its places
    let last = _mm256_shuffle_epi8(d, _mm256_set1_epi8(15));
    let d = _mm256_add_epi8(d, _mm256_permute2x128_si256::<0x08>(last, last));
    let both = _mm256_add_epi8(last, _mm256_permute2x128_si256::<0x01>(last, last));
    (_mm256_add_epi8(d, prev), _mm256_add_epi8(both, prev))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn reconstruct_interleaved_avx2(out: &mut [u8], source: &[u8]) {
    let (s1, s2) = source[..out.len()].split_at(out.len().div_ceil(2));
    // the last byte of each half so far: before the first, the 128 that it is not to lose
    let mut a = 128u8;
    let mut b = sum_avx2(s1).wrapping_add(if s1.len() % 2 == 0 { 128 } else { 0 });

    let whole = out.len() / 64;
    let (mut va, mut vb) = (_mm256_set1_epi8(a as i8), _mm256_set1_epi8(b as i8));
    let halves = s1.as_chunks::<32>().0.iter().zip(s2.as_chunks::<32>().0);
    for (o, (xs, ys)) in out.as_chunks_mut::<64>().0.iter_mut().zip(halves) {
        let (x, y);
        (x, va) = sums_avx2(load(xs), va);
        (y, vb) = sums_avx2(load(ys), vb);
        let (lo, hi) = (_mm256_unpacklo_epi8(x, y), _mm256_unpackhi_epi8(x, y));
        let at = o.as_mut_ptr().cast::<__m256i>();
        // SAFETY: `at` points at the 64 bytes of `o`.
        unsafe {
            _mm256_storeu_si256(at, _mm256_permute2x128_si256::<0x20>(lo, hi));
            _mm256_storeu_si256(at.add(1), _mm256_permute2x128_si256::<0x31>(lo, hi));
        }
    }
    if whole > 0 {
        (a, b) = (out[64 * whole - 2], out[64 * whole - 1]);
    }
    let rest = s1[32 * whole..]
        .iter()
        .zip(s2[32 * whole..].iter().map(Some).chain([None]));
    for (o, (x, y)) in out[64 * whole..].chunks_mut(2).zip(rest) {
        a = a.wrapping_add(*x).wrapping_sub(128);
        o[0] = a;
        if let (Some(o), Some(y)) = (o.get_mut(1), y) {
            b = b.wrapping_add(*y).wrapping_sub(128);
            *o = b;
        }
    }
}

/// The first pixels of `undo_pxr24_impl`'s HALF loop (src/lib/OpenEXRCore/internal_pxr24.c:353-361
/// @ v3.5.5), whole vectors of them: each is the sum, modulo 2^16, of the differences up to it,
/// whose bytes are in `hi` and `lo`. The sums wrap, so their order doesn't change them. Returns
/// how many it did.
pub(crate) fn undo_half_differences(dout: &mut [[u8; 2]], hi: &[u8], lo: &[u8]) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: SSE2 is part of x86-64.
        unsafe { undo_half_differences_sse2(dout, hi, lo) }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = (dout, hi, lo);
        0
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
fn undo_half_differences_sse2(dout: &mut [[u8; 2]], hi: &[u8], lo: &[u8]) -> usize {
    let dout = dout.as_chunks_mut::<16>().0;
    let (hi, lo) = (hi.as_chunks::<16>().0, lo.as_chunks::<16>().0);
    // the last pixel, in every lane
    let mut last = _mm_setzero_si128();
    let mut n = 0;
    for ((d, hi), lo) in dout.iter_mut().zip(hi).zip(lo) {
        // SAFETY: each pointer points at the 16 bytes of its array.
        let (hi, lo) = unsafe {
            (
                _mm_loadu_si128(hi.as_ptr().cast()),
                _mm_loadu_si128(lo.as_ptr().cast()),
            )
        };
        let (d0, d1) = d.split_at_mut(8);
        for (d, v) in [
            (d0, _mm_unpacklo_epi8(lo, hi)),
            (d1, _mm_unpackhi_epi8(lo, hi)),
        ] {
            let v = _mm_add_epi16(v, _mm_slli_si128::<2>(v));
            let v = _mm_add_epi16(v, _mm_slli_si128::<4>(v));
            let v = _mm_add_epi16(v, _mm_slli_si128::<8>(v));
            let v = _mm_add_epi16(v, last);
            last = _mm_shuffle_epi32::<0xFF>(_mm_shufflehi_epi16::<0xFF>(v));
            // SAFETY: `d` is eight pixels of two bytes.
            unsafe { _mm_storeu_si128(d.as_mut_ptr().cast(), v) };
        }
        n += 16;
    }
    n
}

/// Port of the SSE2 `interleave` (src/lib/OpenEXRCore/internal_zip.c:161-190 @ v3.5.5): the
/// first half of `source` into the even bytes of `out`, the second into the odd ones.
pub(crate) fn interleave(out: &mut [u8], source: &[u8]) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: SSE2 is part of x86-64.
        unsafe { interleave_sse2(out, source) };
        true
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = (out, source);
        false
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
fn interleave_sse2(out: &mut [u8], source: &[u8]) {
    let out_size = out.len();
    let half = out_size.div_ceil(2);
    let (s1, s2) = source[..out_size].split_at(half);
    let v_out_size = out_size / 32;

    for i in 0..v_out_size {
        let a_src = &s1[i * 16..i * 16 + 16];
        let b_src = &s2[i * 16..i * 16 + 16];
        let dst = &mut out[i * 32..i * 32 + 32];
        // SAFETY: each pointer points at 16 bytes of its slice (`dst` holds 32).
        unsafe {
            let a = _mm_loadu_si128(a_src.as_ptr().cast());
            let b = _mm_loadu_si128(b_src.as_ptr().cast());
            let lo = _mm_unpacklo_epi8(a, b);
            let hi = _mm_unpackhi_epi8(a, b);
            _mm_storeu_si128(dst.as_mut_ptr().cast(), lo);
            _mm_storeu_si128(dst[16..].as_mut_ptr().cast(), hi);
        }
    }

    let (mut t1, mut t2) = (v_out_size * 16, v_out_size * 16);
    for (i, o) in out.iter_mut().enumerate().skip(v_out_size * 32) {
        if i % 2 == 0 {
            *o = s1[t1];
            t1 += 1;
        } else {
            *o = s2[t2];
            t2 += 1;
        }
    }
}
