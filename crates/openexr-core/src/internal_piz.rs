// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! Port of `internal_piz.c` (src/lib/OpenEXRCore/internal_piz.c:1-786 @ v3.5.5): the PIZ codec.
//! The chunk's 16-bit words are mapped through a table of the values used (the bitmap is
//! stored in the chunk), transformed by a 2D Haar wavelet per channel, and Huffman coded
//! (`internal_huf.rs`).
//!
//! Upstream works in the pipeline's scratch buffers, cast to `uint16_t`; the port uses arrays
//! of its own (an allocation detail), as large as upstream's. Pointers into them are indices.

use crate::buffer_pool::Kept;
use crate::context::{Context, Error};
use crate::decoding::DecodePipeline;
use crate::encoding::{
    EXR_TRANSCODE_BUFFER_SCRATCH1, EncodePipeline, internal_encode_alloc_buffer,
};
use crate::errors::ErrorCode;
use crate::internal_huf::{
    internal_exr_huf_compress_spare_bytes, internal_exr_huf_decompress_spare_bytes,
    internal_huf_compress, internal_huf_decompress_with,
};
use crate::internal_piz_simd::{self, Level};

/// Port of `USHORT_RANGE` (src/lib/OpenEXRCore/internal_piz.c:18 @ v3.5.5).
const USHORT_RANGE: usize = 1 << 16;
/// Port of `BITMAP_SIZE` (src/lib/OpenEXRCore/internal_piz.c:19 @ v3.5.5).
const BITMAP_SIZE: usize = USHORT_RANGE >> 3;

/// Port of `bitmapFromData` (src/lib/OpenEXRCore/internal_piz.c:21-52 @ v3.5.5): which values
/// the data uses (zero is assumed), and the first and last non-zero bytes of the bitmap.
/// (Marked a byte a value first: upstream sets bits, each waiting for the one before when they
/// are neighbours; docs/improvements.md, I-43.)
fn bitmap_from_data(
    data: &[u16],
    bitmap: &mut [u8],
    min_non_zero: &mut u16,
    max_non_zero: &mut u16,
) {
    let mut mnnz = (BITMAP_SIZE - 1) as u16;
    let mut mxnz = 0u16;

    let mut used = Kept::<u8>::zeroed(USHORT_RANGE);
    let marks: &mut [u8; USHORT_RANGE] = (&mut used[..]).try_into().expect("a byte a value");
    for &d in data {
        marks[usize::from(d)] = 1;
    }

    // zero is not explicitly stored in the bitmap; we assume that the data always contain
    // zeroes
    marks[0] = 0;

    for (i, (byte, of)) in bitmap.iter_mut().zip(marks.as_chunks::<8>().0).enumerate() {
        // (the low bits of the eight bytes, gathered in the top one)
        *byte = (u64::from_le_bytes(*of).wrapping_mul(0x0102_0408_1020_4080) >> 56) as u8;
        if *byte != 0 {
            mnnz = mnnz.min(i as u16);
            mxnz = i as u16;
        }
    }
    *min_non_zero = mnnz;
    *max_non_zero = mxnz;
}

/// The bits set in a bitmap of values, in order, without zero's.
fn values_of(bitmap: &[u8]) -> impl Iterator<Item = u16> + '_ {
    let words = bitmap[..BITMAP_SIZE].as_chunks::<8>().0;
    words.iter().enumerate().flat_map(|(i, b)| {
        let mut bits = u64::from_le_bytes(*b);
        if i == 0 {
            bits &= !1;
        }
        std::iter::from_fn(move || {
            let bit = bits.trailing_zeros();
            bits &= bits.wrapping_sub(1);
            (bit < 64).then_some((64 * i as u32 + bit) as u16)
        })
    })
}

/// Port of `forwardLutFromBitmap` (src/lib/OpenEXRCore/internal_piz.c:54-68 @ v3.5.5): each
/// used value's rank; returns the largest. (Zero's is 0, and the values not used have none.)
fn forward_lut_from_bitmap(bitmap: &[u8], lut: &mut [u16]) -> u16 {
    lut[..USHORT_RANGE].fill(0);
    let mut k: u16 = 0;
    for v in values_of(bitmap) {
        k += 1;
        lut[usize::from(v)] = k;
    }
    k
}

/// Port of `reverseLutFromBitmap` (src/lib/OpenEXRCore/internal_piz.c:80-97 @ v3.5.5): the
/// used values in order, zero always the first; returns the largest rank.
fn reverse_lut_from_bitmap(bitmap: &[u8], lut: &mut [u16]) -> u16 {
    lut[0] = 0;
    let mut k: u16 = 0;
    for v in values_of(bitmap) {
        k += 1;
        lut[usize::from(k)] = v;
    }
    lut[usize::from(k) + 1..USHORT_RANGE].fill(0);
    k
}

/// Port of `applyLut` (src/lib/OpenEXRCore/internal_piz.c:99-116 @ v3.5.5).
fn apply_lut(lut: &[u16; USHORT_RANGE], data: &mut [u16]) {
    for d in data {
        *d = lut[usize::from(*d)];
    }
}

/// Port of `wenc14` (src/lib/OpenEXRCore/internal_piz.c:126-137 @ v3.5.5): the wavelet basis
/// without modulo arithmetic, for 14-bit data.
#[inline]
fn wenc14(a: u16, b: u16) -> (u16, u16) {
    let as_ = i32::from(a as i16);
    let bs = i32::from(b as i16);
    let ms = ((as_ + bs) >> 1) as i16;
    let ds = (as_ - bs) as i16;
    (ms as u16, ds as u16)
}

/// Port of `wdec14_4` (src/lib/OpenEXRCore/internal_piz.c:139-175 @ v3.5.5): the 2D decoding of
/// one block, the four values at `px`, `p01`, `p10` and `p11` of `buf`.
#[inline]
pub(crate) fn wdec14_4(buf: &mut [u16], px: usize, p01: usize, p10: usize, p11: usize) {
    let ai = i32::from(buf[px] as i16);
    let bi = i32::from(buf[p10] as i16);
    let ci = i32::from(buf[p01] as i16);
    let di = i32::from(buf[p11] as i16);

    let i00 = ai + (bi & 1) + (bi >> 1);
    let i10 = i00 - bi;
    let i01 = ci + (di & 1) + (di >> 1);
    let i11 = i01 - di;

    let ai = i00 + (i01 & 1) + (i01 >> 1);
    let bi = ai - i01;
    let ci = i10 + (i11 & 1) + (i11 >> 1);
    let di = ci - i11;

    // different output order: px, p01, p10, p11
    buf[px] = ai as u16;
    buf[p01] = bi as u16;
    buf[p10] = ci as u16;
    buf[p11] = di as u16;
}

/// Port of `wdec14` (src/lib/OpenEXRCore/internal_piz.c:177-192 @ v3.5.5).
#[inline]
fn wdec14(l: u16, h: u16) -> (u16, u16) {
    let hi = i32::from(h as i16);
    let li = i32::from(l as i16);
    let ai = li + (hi & 1) + (hi >> 1);
    let as_ = ai as i16;
    let bs = (ai - hi) as i16;
    (as_ as u16, bs as u16)
}

// The wavelet basis with modulo arithmetic (src/lib/OpenEXRCore/internal_piz.c:200-203
// @ v3.5.5), for full 16-bit data.
const NBITS: i32 = 16;
const A_OFFSET: i32 = 1 << (NBITS - 1);
const M_OFFSET: i32 = 1 << (NBITS - 1);
const MOD_MASK: i32 = (1 << NBITS) - 1;

/// Port of `wenc16` (src/lib/OpenEXRCore/internal_piz.c:205-218 @ v3.5.5).
#[inline]
fn wenc16(a: u16, b: u16) -> (u16, u16) {
    let ao = (i32::from(a) + A_OFFSET) & MOD_MASK;
    let mut m = (ao + i32::from(b)) >> 1;
    let mut d = ao - i32::from(b);
    if d < 0 {
        m = (m + M_OFFSET) & MOD_MASK;
    }
    d &= MOD_MASK;
    (m as u16, d as u16)
}

/// Port of `wdec16` (src/lib/OpenEXRCore/internal_piz.c:220-229 @ v3.5.5).
#[inline]
fn wdec16(l: u16, h: u16) -> (u16, u16) {
    let m = i32::from(l);
    let d = i32::from(h);
    let bb = (m - (d >> 1)) & MOD_MASK;
    let aa = (d + bb - A_OFFSET) & MOD_MASK;
    (aa as u16, bb as u16)
}

/// `wenc14` or `wenc16` of the values at `x` and `y` of `buf`, stored back there.
#[inline]
fn enc_pair(buf: &mut [u16], w14: bool, x: usize, y: usize) {
    let (l, h) = if w14 {
        wenc14(buf[x], buf[y])
    } else {
        wenc16(buf[x], buf[y])
    };
    buf[x] = l;
    buf[y] = h;
}

/// Port of `wav_2D_encode` (src/lib/OpenEXRCore/internal_piz.c:233-337 @ v3.5.5): the wavelet
/// transform in place of the `nx` x `ny` values of `buf` from `base`, `ox` apart in x and `oy`
/// in y; `mx` is the largest value (14-bit data takes the basis without modulo arithmetic).
#[cfg(test)]
fn wav_2d_encode(buf: &mut [u16], base: usize, nx: i32, ox: i32, ny: i32, oy: i32, mx: u16) {
    let w14 = mx < (1 << 14);
    let n = if nx > ny { ny } else { nx };
    let mut p: i32 = 1; // == 1 <<  level

    // Hierarchical loop on smaller dimension n
    while 2 * p <= n {
        encode_level(buf, base, nx, ox, ny, oy, w14, p, 0);
        // Next level
        p <<= 1;
    }
}

/// [`wav_2d_encode`] of every component of a channel, `ox` of them a pixel, at the front of
/// `buf`; a level at a time, most of its blocks at once where the CPU can
/// (docs/improvements.md, I-43).
fn encode_channel(buf: &mut [u16], nx: i32, ny: i32, ox: i32, mx: u16) {
    let w14 = mx < (1 << 14);
    let mut p = 1;
    while 2 * p <= nx.min(ny) {
        let done = internal_piz_simd::encode(buf, Level::new(nx, ny, ox, p, w14));
        for j in 0..ox as usize {
            encode_level(buf, j, nx, ox, ny, ox * nx, w14, p, done);
        }
        p <<= 1;
    }
}

/// The body of `wav_2D_encode`'s hierarchical loop, for the level of blocks of values `p`
/// apart, without the first `done` blocks of each pair of lines.
#[allow(clippy::too_many_arguments)]
fn encode_level(
    buf: &mut [u16],
    base: usize,
    nx: i32,
    ox: i32,
    ny: i32,
    oy: i32,
    w14: bool,
    p: i32,
    done: usize,
) {
    let p2 = 2 * p;
    let oy64 = i64::from(oy);
    let base = base as i64;

    let mut py = base;
    let ey = base + oy64 * i64::from(ny - p2);
    let oy1 = oy64 * i64::from(p);
    let oy2 = oy64 * i64::from(p2);
    let ox1 = i64::from(ox * p);
    let ox2 = i64::from(ox * p2);

    // Y loop
    while py <= ey {
        let mut px = py + ox2 * done as i64;
        let ex = py + i64::from(ox * (nx - p2));

        // X loop
        while px <= ex {
            let p01 = px + ox1;
            let p10 = px + oy1;
            let p11 = p10 + ox1;
            let (pxu, p01u, p10u, p11u) = (px as usize, p01 as usize, p10 as usize, p11 as usize);

            // 2D wavelet encoding
            let (i00, i01, i10, i11);
            if w14 {
                (i00, i01) = wenc14(buf[pxu], buf[p01u]);
                (i10, i11) = wenc14(buf[p10u], buf[p11u]);
                (buf[pxu], buf[p10u]) = wenc14(i00, i10);
                (buf[p01u], buf[p11u]) = wenc14(i01, i11);
            } else {
                (i00, i01) = wenc16(buf[pxu], buf[p01u]);
                (i10, i11) = wenc16(buf[p10u], buf[p11u]);
                (buf[pxu], buf[p10u]) = wenc16(i00, i10);
                (buf[p01u], buf[p11u]) = wenc16(i01, i11);
            }
            px += ox2;
        }

        // Encode (1D) odd column (still in Y loop)
        if nx & p != 0 {
            let p10 = px + oy1;
            enc_pair(buf, w14, px as usize, p10 as usize);
        }
        py += oy2;
    }

    // Encode (1D) odd line (must loop in X)
    if ny & p != 0 {
        let mut px = py;
        let ex = py + i64::from(ox * (nx - p2));
        while px <= ex {
            let p01 = px + ox1;
            enc_pair(buf, w14, px as usize, p01 as usize);
            px += ox2;
        }
    }
}

/// Port of `wav_2D_decode` (src/lib/OpenEXRCore/internal_piz.c:341-461 @ v3.5.5): the inverse
/// of `wav_2d_encode`, in place.
#[cfg(test)]
fn wav_2d_decode(buf: &mut [u16], base: usize, nx: i32, ox: i32, ny: i32, oy: i32, mx: u16) {
    let w14 = mx < (1 << 14);
    let mut p = first_level(nx, ny);

    // Hierarchical loop on smaller dimension n
    while p >= 1 {
        decode_level(buf, base, nx, ox, ny, oy, w14, p, 0);
        // Next level
        p >>= 1;
    }
}

/// `wav_2d_decode` of every component of a channel, as [`encode_channel`].
fn decode_channel(buf: &mut [u16], nx: i32, ny: i32, ox: i32, mx: u16) {
    let w14 = mx < (1 << 14);
    let mut p = first_level(nx, ny);
    while p >= 1 {
        let done = internal_piz_simd::decode(buf, Level::new(nx, ny, ox, p, w14));
        for j in 0..ox as usize {
            decode_level(buf, j, nx, ox, ny, ox * nx, w14, p, done);
        }
        p >>= 1;
    }
}

/// The distance of a block's values in the level `wav_2D_decode` begins with, 0 for none.
fn first_level(nx: i32, ny: i32) -> i32 {
    let n = if nx > ny { ny } else { nx };
    let mut p: i32 = 1;

    // Search max level
    while p <= n {
        p <<= 1;
    }
    p >> 2
}

/// The body of `wav_2D_decode`'s hierarchical loop, as [`encode_level`].
#[allow(clippy::too_many_arguments)]
fn decode_level(
    buf: &mut [u16],
    base: usize,
    nx: i32,
    ox: i32,
    ny: i32,
    oy: i32,
    w14: bool,
    p: i32,
    done: usize,
) {
    let p2 = 2 * p;
    let oy64 = i64::from(oy);
    let base = base as i64;

    let mut py = base;
    let ey = base + oy64 * i64::from(ny - p2);
    let oy1 = oy64 * i64::from(p);
    let oy2 = oy64 * i64::from(p2);
    let ox1 = i64::from(ox * p);
    let ox2 = i64::from(ox * p2);

    // Y loop
    while py <= ey {
        let mut px = py + ox2 * done as i64;
        let ex = py + i64::from(ox * (nx - p2));

        // X loop
        while px <= ex {
            let p01 = px + ox1;
            let p10 = px + oy1;
            let p11 = p10 + ox1;
            let (pxu, p01u, p10u, p11u) = (px as usize, p01 as usize, p10 as usize, p11 as usize);

            // 2D wavelet decoding
            if w14 {
                wdec14_4(buf, pxu, p01u, p10u, p11u);
            } else {
                let (i00, i10) = wdec16(buf[pxu], buf[p10u]);
                let (i01, i11) = wdec16(buf[p01u], buf[p11u]);
                (buf[pxu], buf[p01u]) = wdec16(i00, i01);
                (buf[p10u], buf[p11u]) = wdec16(i10, i11);
            }
            px += ox2;
        }

        // Decode (1D) odd column (still in Y loop)
        if nx & p != 0 {
            let (pxu, p10u) = (px as usize, (px + oy1) as usize);
            let (i00, h) = if w14 {
                wdec14(buf[pxu], buf[p10u])
            } else {
                wdec16(buf[pxu], buf[p10u])
            };
            buf[p10u] = h;
            buf[pxu] = i00;
        }
        py += oy2;
    }

    // Decode (1D) odd line (must loop in X)
    if ny & p != 0 {
        let mut px = py;
        let ex = py + i64::from(ox * (nx - p2));
        while px <= ex {
            let (pxu, p01u) = (px as usize, (px + ox1) as usize);
            let (i00, h) = if w14 {
                wdec14(buf[pxu], buf[p01u])
            } else {
                wdec16(buf[pxu], buf[p01u])
            };
            buf[p01u] = h;
            buf[pxu] = i00;
            px += ox2;
        }
    }
}

/// The 16-bit words of `b`, native order (`priv_to_native16` of little-endian file data).
fn words(b: &[u8]) -> impl Iterator<Item = u16> + '_ {
    b.as_chunks::<2>().0.iter().map(|w| u16::from_le_bytes(*w))
}

/// Port of `internal_exr_apply_piz` (src/lib/OpenEXRCore/internal_piz.c:463-621 @ v3.5.5): the
/// PIZ compressor of the encode pipeline; data PIZ would not shrink, or that does not fit, is
/// stored as it is.
pub(crate) fn internal_exr_apply_piz(
    encode: &mut EncodePipeline,
    ctxt: &Context,
) -> Result<(), Error> {
    let huf_spare_bytes = internal_exr_huf_compress_spare_bytes();
    let packedbytes = encode.packed_bytes;
    let ndata = (packedbytes / 2) as usize;

    // the scratch buffer upstream holds the rearranged words: the chunk's unpacked size
    internal_encode_alloc_buffer(
        ctxt,
        encode.part_index,
        EXR_TRANSCODE_BUFFER_SCRATCH1,
        &mut encode.scratch_buffer_1,
        encode.chunk.unpacked_size as usize,
    )?;
    let unpacked = encode.chunk.unpacked_size as usize;
    // zeroed, as new ones, from the thread's pool (speed only: docs/baseline.md)
    let mut scratch1 = Kept::<u16>::zeroed(unpacked / 2);
    let mut bitmap = Kept::<u8>::zeroed(BITMAP_SIZE);
    let mut lut = Kept::<u16>::reused(USHORT_RANGE);

    let bad = || Error::bare(ErrorCode::InvalidArgument);
    let packed = encode
        .packed_buffer
        .as_deref()
        .and_then(|b| b.get(..packedbytes as usize))
        .ok_or_else(bad)?;
    let mut packed_at = 0usize;
    for y in 0..encode.chunk.height {
        let cury = y.wrapping_add(encode.chunk.start_y);

        let mut scratch = 0usize; // in bytes
        for curc in &encode.channels {
            let nx = curc.width;
            let ny = curc.height;
            let bpl = (nx as u64).wrapping_mul(curc.bytes_per_element as u64);
            let n_bytes = (ny as u64).wrapping_mul(bpl);

            if n_bytes == 0 {
                continue;
            }

            let mut tmp = scratch;
            scratch += n_bytes as usize;
            if curc.y_samples > 1 {
                if cury % curc.y_samples != 0 {
                    continue;
                }
                tmp += (y / curc.y_samples) as usize * bpl as usize;
            } else {
                tmp += y as usize * bpl as usize;
            }

            // (a chunk whose channels do not fit its sizes would be read or written past
            // upstream; docs/improvements.md, U-12)
            let src = packed
                .get(packed_at..packed_at + bpl as usize)
                .ok_or_else(bad)?;
            let dst = scratch1
                .get_mut(tmp / 2..(tmp + bpl as usize) / 2)
                .ok_or_else(bad)?;
            for (d, w) in dst.iter_mut().zip(words(src)) {
                *d = w;
            }
            packed_at += bpl as usize;
        }
    }

    let (mut min_non_zero, mut max_non_zero) = (0u16, 0u16);
    let data = scratch1.get_mut(..ndata).ok_or_else(bad)?;
    bitmap_from_data(data, &mut bitmap, &mut min_non_zero, &mut max_non_zero);

    let max_value = forward_lut_from_bitmap(&bitmap, &mut lut);

    apply_lut((&lut[..]).try_into().map_err(|_| bad())?, data);

    let crate::decoding::Aliased::Own(out) = &mut encode.compressed_buffer else {
        return Err(bad());
    };
    let alloc = out.len() as u64;
    if 4 > alloc {
        return Err(Error::bare(ErrorCode::OutOfMemory));
    }

    let mut n_out: u64 = 0;
    out[0..2].copy_from_slice(&min_non_zero.to_le_bytes());
    out[2..4].copy_from_slice(&max_non_zero.to_le_bytes());
    n_out += 4;
    if min_non_zero <= max_non_zero {
        let bpl = u64::from(max_non_zero - min_non_zero + 1);
        if (n_out + bpl) > alloc {
            return Err(Error::bare(ErrorCode::OutOfMemory));
        }
        let m = usize::from(min_non_zero);
        out[n_out as usize..(n_out + bpl) as usize].copy_from_slice(&bitmap[m..m + bpl as usize]);
        n_out += bpl;
    }

    let mut wavbuf = 0usize;
    for curc in &encode.channels {
        let nx = curc.width;
        let ny = curc.height;
        let wcount = i32::from(curc.bytes_per_element / 2);
        if wcount > 0 && nx > i32::MAX / wcount {
            return Err(Error::bare(ErrorCode::CorruptChunk));
        }
        encode_channel(&mut scratch1[wavbuf..], nx, ny, wcount, max_value);
        wavbuf += (nx as u64 * ny as u64 * wcount as u64) as usize;
    }

    let lengthptr = n_out as usize;
    n_out += 4;
    if n_out > alloc {
        return Err(Error::bare(ErrorCode::OutOfMemory));
    }

    match internal_huf_compress(
        &mut out[n_out as usize..],
        &scratch1[..ndata],
        huf_spare_bytes,
    ) {
        Err(e) => {
            if e.code == ErrorCode::ArgumentOutOfRange {
                out[..packedbytes as usize].copy_from_slice(packed);
                n_out = packedbytes;
            }
            // (any other error leaves the header bytes as the chunk, and success, as
            // upstream does; the coder gives no other error for the buffers PIZ passes it)
        }
        Ok(n_bytes) => {
            n_out += n_bytes;
            if n_out < packedbytes {
                out[lengthptr..lengthptr + 4].copy_from_slice(&(n_bytes as u32).to_le_bytes());
            } else {
                out[..packedbytes as usize].copy_from_slice(packed);
                n_out = packedbytes;
            }
        }
    }
    encode.compressed_bytes = n_out as usize;
    Ok(())
}

/// A PIZ chunk's values as the Huffman decoder gives them: each channel's, one after another,
/// before the wavelet and the table.
pub(crate) struct Values {
    pub(crate) words: Kept<u16>,
    pub(crate) lut: Kept<u16>,
    /// The largest rank in the table.
    max_value: u16,
}

/// A channel's values: where they start, their lines and columns, and how many a pixel has.
pub(crate) struct Wavelet {
    pub(crate) at: usize,
    pub(crate) nx: i32,
    pub(crate) ny: i32,
    pub(crate) words: i32,
}

impl Wavelet {
    fn len(&self) -> usize {
        self.nx.max(0) as usize * self.ny.max(0) as usize * self.words as usize
    }
}

/// The first half of `internal_exr_undo_piz` (src/lib/OpenEXRCore/internal_piz.c:625-731
/// @ v3.5.5): the `outsz / 2` values of `src`.
///
/// The channels of `wavelets` (where each starts, its size and its values a pixel, in their
/// order) are as they were before the wavelet: each as soon as it is decoded, while it is still
/// in the processor's caches.
pub(crate) fn read_values(
    ctxt: Option<&Context>,
    src: &[u8],
    outsz: u64,
    wavelets: &[Wavelet],
) -> Result<Values, Error> {
    let packsz = src.len() as u64;
    let huf_spare_bytes = internal_exr_huf_decompress_spare_bytes();
    let corrupt = || Error::bare(ErrorCode::CorruptChunk);

    // (upstream's scratch buffer 1 holds the Huffman decoder's spare bytes as well; what is read
    // of these is written first)
    let mut words = Kept::<u16>::reused((outsz / 2) as usize);
    let mut bitmap = Kept::<u8>::zeroed(BITMAP_SIZE);
    let mut lut = Kept::<u16>::reused(USHORT_RANGE);

    // Read range compression data
    let mut n_bytes: u64 = 0;
    if 2 * 2 > packsz {
        return Err(corrupt());
    }

    let min_non_zero = u16::from_le_bytes([src[0], src[1]]);
    let max_non_zero = u16::from_le_bytes([src[2], src[3]]);
    n_bytes += 4;

    if usize::from(max_non_zero) >= BITMAP_SIZE {
        return Err(corrupt());
    }

    if min_non_zero <= max_non_zero {
        let bytes_to_read = u64::from(max_non_zero - min_non_zero + 1);
        if n_bytes + bytes_to_read > packsz {
            return Err(corrupt());
        }
        let m = usize::from(min_non_zero);
        bitmap[m..m + bytes_to_read as usize]
            .copy_from_slice(&src[n_bytes as usize..(n_bytes + bytes_to_read) as usize]);
        n_bytes += bytes_to_read;
    }

    let max_value = reverse_lut_from_bitmap(&bitmap, &mut lut);

    // Huffman decoding
    if n_bytes + 4 > packsz {
        return Err(corrupt());
    }

    let nb = n_bytes as usize;
    let hufbytes = u32::from_le_bytes([src[nb], src[nb + 1], src[nb + 2], src[nb + 3]]);
    n_bytes += 4;

    if n_bytes + u64::from(hufbytes) > packsz {
        return Err(corrupt());
    }

    let mut next = 0;
    let mut undo = |words: &mut [u16], have: usize| {
        if have == 0 {
            next = 0;
        }
        while let Some(w) = wavelets.get(next).filter(|w| w.at + w.len() < have) {
            decode_channel(&mut words[w.at..], w.nx, w.ny, w.words, max_value);
            next += 1;
        }
    };
    internal_huf_decompress_with(
        ctxt,
        &src[n_bytes as usize..(n_bytes + u64::from(hufbytes)) as usize],
        &mut words,
        huf_spare_bytes,
        &mut undo,
    )?;
    // (the last ones)
    for w in &wavelets[next..] {
        let words = words.get_mut(w.at..).filter(|b| b.len() >= w.len());
        decode_channel(words.ok_or_else(corrupt)?, w.nx, w.ny, w.words, max_value);
    }

    Ok(Values {
        words,
        lut,
        max_value,
    })
}

impl Values {
    /// The values of the channel at `at`, `ny` lines of `nx` pixels of `wcount` values, as they
    /// were before the wavelet; `None` when there are not as many.
    pub(crate) fn undo_wavelet(&mut self, at: usize, nx: i32, ny: i32, wcount: i32) -> Option<()> {
        decode_channel(self.words.get_mut(at..)?, nx, ny, wcount, self.max_value);
        Some(())
    }

    /// The table, by rank.
    pub(crate) fn table(&self) -> &[u16; USHORT_RANGE] {
        self.lut[..].try_into().expect("a value a rank")
    }
}

/// Port of `internal_exr_undo_piz` (src/lib/OpenEXRCore/internal_piz.c:625-786 @ v3.5.5): the
/// PIZ decompressor of the decode pipeline, `src` into all of `out`.
pub(crate) fn internal_exr_undo_piz(
    decode: &mut DecodePipeline<'_>,
    src: &[u8],
    out: &mut [u8],
) -> Result<(), Error> {
    let outsz = out.len() as u64;
    let corrupt = || Error::bare(ErrorCode::CorruptChunk);
    let mut values = read_values(decode.context, src, outsz, &[])?;

    // Wavelet decoding
    let mut wavbuf = 0usize;
    for curc in &decode.channels {
        let nx = curc.width;
        let ny = curc.height;
        let wcount = i32::from(curc.bytes_per_element / 2);
        if wcount > 0 && nx > i32::MAX / wcount {
            return Err(corrupt());
        }
        values
            .undo_wavelet(wavbuf, nx, ny, wcount)
            .ok_or_else(corrupt)?;
        wavbuf += (nx as u64 * ny as u64 * wcount as u64) as usize;
    }

    // Expand the pixel data to their original range, and rearrange it into the format expected
    // by the caller. (upstream does the first for all of the data, then the second)
    let lut = values.table();
    let mut n_out: u64 = 0;
    for y in 0..decode.chunk.height {
        let cury = y.wrapping_add(decode.chunk.start_y);

        let mut scratch = 0usize; // in bytes
        for curc in &decode.channels {
            let ny = curc.height;
            let nb = (curc.width as u64).wrapping_mul(curc.bytes_per_element as u64);

            if nb == 0 {
                continue;
            }

            let mut tmp = scratch;
            scratch += (ny as u64 * nb) as usize;

            if curc.y_samples > 1 {
                if cury % curc.y_samples != 0 {
                    continue;
                }
                tmp += (y / curc.y_samples) as usize * nb as usize;
            } else {
                tmp += y as usize * nb as usize;
            }

            // (a chunk whose channels do not fit its sizes would be written past upstream;
            // docs/improvements.md, U-9)
            let dst = out
                .get_mut(n_out as usize..(n_out + nb) as usize)
                .ok_or_else(corrupt)?;
            let words = values
                .words
                .get(tmp / 2..(tmp + nb as usize) / 2)
                .ok_or_else(corrupt)?;
            for (d, w) in dst.as_chunks_mut::<2>().0.iter_mut().zip(words) {
                *d = lut[usize::from(*w)].to_le_bytes();
            }
            n_out += nb;
        }
    }

    decode.bytes_decompressed = n_out;
    if n_out == outsz {
        Ok(())
    } else {
        Err(corrupt())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whole levels at once give upstream's values: channels of every small size and some wide
    /// ones, one and two components a pixel, both bases, and values no encoder writes.
    #[test]
    fn levels_at_once_give_upstreams_values() {
        let mut rng = openexr_testkit::probe::Rng::new(21);
        let mut sizes: Vec<(i32, i32)> =
            (0..40).flat_map(|x| (0..9).map(move |y| (x, y))).collect();
        sizes.extend([
            (129, 32),
            (200, 31),
            (64, 64),
            (33, 256),
            (1000, 17),
            (75, 75),
        ]);
        for (nx, ny) in sizes {
            for ox in [1, 2] {
                for (mx, most) in [(100, 100), (16383, 16383), (16383, 65535), (16384, 65535)] {
                    for small in [false, true] {
                        let n = (nx * ny * ox) as usize;
                        // (values with a few large ones among them, or any)
                        let from: Vec<u16> = (0..n + 5)
                            .map(|_| {
                                let r = rng.next_u64();
                                let few = small && r >> 58 != 0;
                                let v = (r as u32 % (most + 1)) as u16;
                                if few { v % 50 } else { v }
                            })
                            .collect();
                        let what = format!("{nx} x {ny} x {ox}, {mx} {most} {small}");
                        let (mut want, mut got) = (from.clone(), from.clone());
                        for j in 0..ox {
                            wav_2d_encode(&mut want, j as usize, nx, ox, ny, ox * nx, mx);
                        }
                        encode_channel(&mut got, nx, ny, ox, mx);
                        assert!(got == want, "encoding {what}");
                        // (encoded values, then those that are not)
                        for mut from in [got, from] {
                            let mut want = from.clone();
                            for j in 0..ox {
                                wav_2d_decode(&mut want, j as usize, nx, ox, ny, ox * nx, mx);
                            }
                            decode_channel(&mut from, nx, ny, ox, mx);
                            assert!(from == want, "decoding {what}");
                        }
                    }
                }
            }
        }
    }
}
