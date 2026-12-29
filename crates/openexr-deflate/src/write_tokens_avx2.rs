// SPDX-License-Identifier: MIT
// Copyright 2026 Parker Loflin

//! The fast compressor's token output with AVX2: `deflate_write_tokens_avx2` of
//! `lib/x86/write_tokens.h` (lines 89-331) in libdeflate's pull request #501 (see
//! `deflate_fast.rs`), which writes the bits of the loop there, eight tokens at a time.
//!
//! Otherwise than #501's, it writes only whole groups of eight tokens, and stops when the
//! output buffer is nearly full: its caller's loop writes what is left. #501's second way to
//! look entries up (`vpgatherdd`, for the CPUs where that is faster) is not ported.
//!
//! This file is on `cargo xtask guards`' `unsafe` allowlist (PLAN.md D8): the AVX2 code runs
//! only after the CPU reported AVX2, and its loads and stores are of whole arrays.
#![allow(unsafe_code)]

use core::arch::x86_64::*;

use super::{TOK_B_SHIFT, TOK_TABLE_SIZE, TOK_X_SHIFT};

/// `TOK_AHEAD` (#501, line 162): a group's entries are looked up this many groups before it is
/// output, because a vector load of data from several stores waits until all of those stores
/// have left the store buffer.
const TOK_AHEAD: usize = 2;
/// `TOK_AREAS` (#501, line 163): the sets of entries, used in turn.
const TOK_AREAS: usize = 4;
/// The room a group may need: eight tokens of up to 47 bits, and the 16 bytes of its last
/// store.
const GROUP_ROOM: usize = 8 * 47 / 8 + 1 + 16;

/// Where the output is: the whole bytes before `pos >> 3` are written.
pub(super) struct Position {
    /// In bits.
    pub(super) pos: usize,
    /// The partial byte that the next bits start in.
    pub(super) tail: u8,
}

/// Outputs tokens from `tokens`' start, whose entries `table` holds, and returns how many: a
/// multiple of 8, or 0 when the CPU lacks AVX2.
pub(super) fn write_tokens(
    table: &[u32; TOK_TABLE_SIZE],
    tokens: &[u32],
    out: &mut [u8],
    at: &mut Position,
) -> usize {
    if !std::arch::is_x86_feature_detected!("avx2") {
        return 0;
    }
    // SAFETY: the CPU has AVX2.
    unsafe { write(table, tokens, out, at) }
}

#[inline]
#[target_feature(enable = "avx2")]
fn load8(a: &[u32; 8]) -> __m256i {
    // SAFETY: `a` is 32 bytes, and the load has no alignment.
    unsafe { _mm256_loadu_si256(a.as_ptr().cast()) }
}

/// Four words, each in the low half of a 64-bit lane.
#[inline]
#[target_feature(enable = "avx2")]
fn load4(a: &[u32; 4]) -> __m256i {
    // SAFETY: `a` is 16 bytes, and the load has no alignment.
    _mm256_cvtepu32_epi64(unsafe { _mm_loadu_si128(a.as_ptr().cast()) })
}

/// Stores the 16 bytes of `v` at `at`.
#[inline]
#[target_feature(enable = "avx2")]
fn store(out: &mut [u8], at: usize, v: __m128i) {
    let to: &mut [u8; 16] = (&mut out[at..at + 16]).try_into().expect("16 bytes");
    // SAFETY: `to` is 16 bytes, and the store has no alignment.
    unsafe { _mm_storeu_si128(to.as_mut_ptr().cast(), v) }
}

/// `v` with its byte `k` first and the rest zero: its bytes from `k` on, where at most one
/// holds bits.
#[inline]
#[target_feature(enable = "avx2")]
fn from_byte(v: __m128i, k: usize) -> __m128i {
    /// `deflate_tail_shuffle`: the mask at offset k moves bytes k and up to the start and
    /// zeroes the rest.
    #[repr(align(32))]
    struct Shuffle([u8; 32]);
    static SHUFFLE: Shuffle = Shuffle([
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80,
        0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80,
    ]);
    let m: &[u8; 16] = SHUFFLE.0[k & 15..][..16].try_into().expect("16 bytes");
    // SAFETY: `m` is 16 bytes, and the load has no alignment.
    _mm_shuffle_epi8(v, unsafe { _mm_loadu_si128(m.as_ptr().cast()) })
}

/// Outputs the eight tokens `t` with their entries `ea` and `eb`: each one's bits are assembled
/// in a 32-bit lane, pairs of lanes are merged into 64 bits, and pairs of those into each
/// 128-bit half. Each half is shifted to its bit position, ORed with the partial byte it
/// starts in, and stored. When that doesn't fit (a token of 32 or more bits, or a half's first
/// pair and shift over 64 bits), outputs nothing and returns false.
#[inline]
#[target_feature(enable = "avx2")]
fn put(
    t: __m256i,
    ea: __m256i,
    eb: __m256i,
    out: &mut [u8],
    pos: &mut usize,
    tail: &mut __m128i,
) -> bool {
    const B: i32 = TOK_B_SHIFT as i32;
    const X: i32 = TOK_X_SHIFT as i32;
    let zero = _mm256_setzero_si256();
    let c64 = _mm256_set1_epi64x(64);
    // The codeword part of an entry
    let m24 = _mm256_set1_epi32(0x00FF_FFFF);
    // The extra offset bits of each token
    let x = _mm256_srli_epi32::<{ 32 - (B - X) }>(_mm256_slli_epi32::<{ 32 - B }>(t));
    let na = _mm256_srli_epi32::<24>(ea);
    // The second item's codeword and extra bits
    let second = _mm256_or_si256(
        _mm256_blend_epi16::<0x55>(zero, eb),
        _mm256_sllv_epi32(x, _mm256_srli_epi32::<24>(_mm256_slli_epi32::<8>(eb))),
    );
    // The bits and the bit count of each token
    let bits = _mm256_or_si256(_mm256_and_si256(ea, m24), _mm256_sllv_epi32(second, na));
    let n = _mm256_add_epi32(na, _mm256_srli_epi32::<24>(eb));
    // The bit counts of each pair and each half
    let nq = _mm256_sad_epu8(n, zero);
    let nh = _mm256_add_epi64(nq, _mm256_srli_si256::<8>(nq));
    let pos2 = *pos + _mm_cvtsi128_si64(_mm256_castsi256_si128(nh)) as usize;
    // Each half's shift, given to its first pair
    let shift = _mm256_cvtepu8_epi64(_mm_cvtsi32_si128(((*pos & 7) | ((pos2 & 7) << 16)) as i32));
    // Two tokens in each 64-bit element
    let q = _mm256_sllv_epi64(
        _mm256_or_si256(
            _mm256_blend_epi32::<0x55>(zero, bits),
            _mm256_sllv_epi64(
                _mm256_srli_epi64::<32>(bits),
                _mm256_blend_epi32::<0x55>(zero, n),
            ),
        ),
        shift,
    );
    let nq = _mm256_add_epi64(nq, shift);
    // A count, always below 64, is 32 or more if its bit 5 is set; move that bit to the top
    // for vpmovmskb.
    let bad = _mm256_or_si256(
        _mm256_slli_epi32::<{ 31 - 5 }>(n),
        _mm256_cmpgt_epi64(nq, c64),
    );
    if _mm256_movemask_epi8(bad) != 0 {
        return false;
    }
    // Four tokens in each 128-bit half
    let q = _mm256_blend_epi32::<0xCC>(
        _mm256_or_si256(q, _mm256_sllv_epi64(_mm256_srli_si256::<8>(q), nq)),
        _mm256_srlv_epi64(q, _mm256_sub_epi64(c64, _mm256_slli_si256::<8>(nq))),
    );
    let (pa, pb) = (*pos >> 3, pos2 >> 3);
    let pos3 = pos2 + _mm_cvtsi128_si64(_mm256_extracti128_si256::<1>(nh)) as usize;
    let h = _mm_or_si128(_mm256_castsi256_si128(q), *tail);
    store(out, pa, h);
    // The next tail: h's last byte
    let h = _mm_or_si128(_mm256_extracti128_si256::<1>(q), from_byte(h, pb - pa));
    store(out, pb, h);
    *tail = from_byte(h, (pos3 >> 3) - pb);
    *pos = pos3;
    true
}

#[target_feature(enable = "avx2")]
fn write(
    table: &[u32; TOK_TABLE_SIZE],
    tokens: &[u32],
    out: &mut [u8],
    at: &mut Position,
) -> usize {
    let (tokens, _) = tokens.as_chunks::<8>();
    // The entries of each group's first items, and of its second ones
    let mut areas = [([0u32; 8], [0u32; 8]); TOK_AREAS];
    let mut tail = _mm_cvtsi32_si128(i32::from(at.tail));
    let mut pos = at.pos;
    let mut done = 0;

    for g in 0..tokens.len() + TOK_AHEAD {
        if let Some(group) = tokens.get(g) {
            let (a, b) = &mut areas[g % TOK_AREAS];
            for (i, &t) in group.iter().enumerate() {
                a[i] = table[(t & ((1 << TOK_X_SHIFT) - 1)) as usize];
                b[i] = table[(t >> TOK_B_SHIFT) as usize];
            }
        }
        if g < TOK_AHEAD {
            continue;
        }
        if (pos >> 3) + GROUP_ROOM > out.len() {
            break;
        }
        let group = &tokens[done];
        let (a, b) = &areas[done % TOK_AREAS];
        if !put(load8(group), load8(a), load8(b), out, &mut pos, &mut tail) {
            // The eight as two groups of four, one item per lane: these always fit
            let (t, a, b) = (group.as_chunks().0, a.as_chunks().0, b.as_chunks().0);
            for half in 0..2 {
                let fits = put(
                    _mm256_slli_epi64::<32>(load4(&t[half])),
                    load4(&a[half]),
                    _mm256_slli_epi64::<32>(load4(&b[half])),
                    out,
                    &mut pos,
                    &mut tail,
                );
                debug_assert!(fits);
            }
        }
        done += 1;
    }
    at.pos = pos;
    at.tail = _mm_cvtsi128_si32(tail) as u8;
    8 * done
}
