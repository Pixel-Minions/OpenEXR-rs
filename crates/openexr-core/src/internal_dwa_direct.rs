// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! DWA chunks decoded straight into the caller's buffers, only the channels asked for (no
//! upstream counterpart: speed only, docs/improvements.md, I-37, and docs/deviations.md, D-24).
//!
//! Upstream decodes a chunk in stages: all of the unknown, AC, DC and RLE data, then every
//! channel into the chunk's unpacked buffer, then the channels the caller wants from there to
//! its buffers. Here the same steps run together, a row of 8x8 blocks at a time: its AC
//! values, its inverse DCTs, its lines to the caller, each while the last one's results are
//! still in the CPU's cache; and what only unwanted channels need is not done.
//!
//! Two rules keep the results upstream's:
//!
//! - every sample goes through the same operations in the same order as in the port of
//!   upstream's stages (`internal_dwa_compressor.rs`, `internal_dwa_decoder.rs`, `unpack.rs`),
//!   which the tests compare it with;
//! - whatever is unusual (sampled channels, a layout that does not fit, stages of the
//!   caller's, damage of any kind) is left to those stages: [`decode_direct`] says it did not
//!   decode the chunk, the pipeline goes on as upstream's does, and the error is upstream's.

use crate::buffer_pool::Kept;
use crate::chunk_info::ChunkInfo;
use crate::coding::CodingChannelInfo;
use crate::compression::{uncompress_buffer, uncompress_chunk};
use crate::context::Context;
use crate::decoding::{
    Aliased, DecodeFn, DecodePipeline, EXR_DECODE_SAMPLE_DATA_ONLY, chunk_bound,
};
use crate::internal_coding::{float_to_half, half_to_float};
use crate::internal_dwa_compressor::{BufferSizes, DwaCompressor};
use crate::internal_dwa_decoder::zeroed_rows;
use crate::internal_dwa_helpers::{
    AC_COMPRESSED_SIZE, AC_COMPRESSION, AC_UNCOMPRESSED_COUNT, AcCompression, CompressorScheme,
    DC_COMPRESSED_SIZE, DC_UNCOMPRESSED_COUNT, NUM_SIZES_SINGLE, RLE_COMPRESSED_SIZE, RLE_RAW_SIZE,
    RLE_UNCOMPRESSED_SIZE, UNKNOWN_COMPRESSED_SIZE, UNKNOWN_UNCOMPRESSED_SIZE,
};
use crate::internal_dwa_simd::{
    Block, DwaFuncs, ZIG_ZAG, csc709_inverse, csc709_inverse64, dct_inverse_8x8_dc_only,
};
use crate::internal_dwa_table::exrcore_ensure_dwa_tables;
use crate::internal_huf::HufValues;
use crate::internal_rle::internal_rle_decompress;
use crate::internal_zip::internal_zip_reconstruct_bytes;
use crate::openexr_attr::{Compression, PixelType, Storage};
use openexr_deflate::{Decompressor, LibdeflateResult};

use crate::unpack::{
    half_to_float_buffer, is_default_unpack, is_planar_half_to_float, unpack_samples,
};

const HALF: u16 = PixelType::HALF.0 as u16;
const FLOAT: u16 = PixelType::FLOAT.0 as u16;
const UINT: u16 = PixelType::UINT.0 as u16;

/// Where each value of the zig-zag order belongs in the block.
const NATURAL: [u8; 64] = {
    let mut n = [0u8; 64];
    let mut i = 0;
    while i < 64 {
        n[ZIG_ZAG[i]] = i as u8;
        i += 1;
    }
    n
};

/// Where a wanted channel's samples go: line `y` of the chunk starts at byte `start + y * line`
/// of buffer `buffer`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Dest {
    pub(crate) buffer: usize,
    pub(crate) start: i64,
    pub(crate) step: i64,
    pub(crate) line: i64,
    pub(crate) user_type: u16,
    elem: i64,
}

impl Dest {
    pub(crate) fn at(&self, y: usize) -> i64 {
        self.start + y as i64 * self.line
    }

    /// The first byte and the byte after the last of `w` samples of lines `rows`.
    fn extent(&self, w: usize, rows: (usize, usize)) -> Option<(i64, i64)> {
        let x = (w as i64 - 1).checked_mul(self.step)?;
        let a = (rows.0 as i64).checked_mul(self.line)?;
        let b = (rows.1 as i64 - 1).checked_mul(self.line)?;
        let lo = self.start.checked_add(a.min(b))?.checked_add(x.min(0))?;
        let hi = self.start.checked_add(a.max(b))?.checked_add(x.max(0))?;
        Some((lo, hi.checked_add(self.elem)?))
    }

    /// Whether no byte of `self`'s samples can be one of `other`'s: apart, or side by side on
    /// one grid of pixels. (Upstream stores overlapping channels in an order of its own.)
    fn apart(&self, other: &Dest, w: usize, rows: (usize, usize)) -> bool {
        if self.buffer != other.buffer {
            return true;
        }
        let (Some(a), Some(b)) = (self.extent(w, rows), other.extent(w, rows)) else {
            return false;
        };
        if a.1 <= b.0 || b.1 <= a.0 {
            return true;
        }
        let (step, line) = (self.step.abs(), self.line.abs());
        if self.step != other.step || self.line != other.line || step == 0 {
            return false;
        }
        let gap = other.start - self.start;
        let side = |gap: i64| gap >= self.elem && gap + other.elem <= step;
        if line % step == 0 {
            return side(gap.rem_euclid(step));
        }
        // lines that do not share bytes, and the two channels within a pixel of each other
        let within = side(gap) || (-gap >= other.elem && -gap + self.elem <= step);
        within && line >= w as i64 * step
    }
}

/// The channels one run of the lossy decoder codes: a color set, or one channel.
#[derive(Debug, Clone, Copy)]
struct Unit {
    channels: [usize; 3],
    n: usize,
    /// Whether its values go through the table back to linear.
    to_linear: bool,
    blocks_x: usize,
    blocks_y: usize,
}

/// Decodes the pipeline's DWA chunk into `outs`: after reading what it needs of it (`read`),
/// or from the packed buffer. False when it did not: the pipeline's stages then run as
/// upstream's (and may find `outs` partly written, if the chunk is damaged).
pub(crate) fn decode_direct(
    decode: &mut DecodePipeline<'_>,
    outs: &mut [&mut [u8]],
    read: bool,
) -> bool {
    let done = run(decode, outs, read).is_some();
    if done {
        // the chunk was never whole in the unpacked buffer
        decode.unpacked_buffer = Aliased::None;
        decode.bytes_decompressed = decode.chunk.unpacked_size;
    }
    done
}

/// The wanted channels' places, by channel, when all of them can be decoded here.
fn dests(
    decode: &DecodePipeline<'_>,
    outs: &[&mut [u8]],
    w: usize,
    rows: (usize, usize),
) -> Option<Vec<Option<Dest>>> {
    let chunk = &decode.chunk;
    let mut dests: Vec<Option<Dest>> = Vec::with_capacity(decode.channels.len());
    for c in &decode.channels {
        let Some(r) = c.data else {
            dests.push(None);
            continue;
        };
        let elem = if c.user_data_type == HALF { 2 } else { 4 };
        if (c.x_samples, c.y_samples, c.width, c.height) != (1, 1, chunk.width, chunk.height)
            || ![HALF, FLOAT, UINT].contains(&c.user_data_type)
            || i64::from(c.user_bytes_per_element) != elem
        {
            return None;
        }
        let line = i64::from(c.user_line_stride);
        let d = Dest {
            buffer: r.buffer,
            // the caller's pointer is at the first line it keeps
            start: i64::try_from(r.offset)
                .ok()?
                .checked_sub(rows.0 as i64 * line)?,
            step: i64::from(c.user_pixel_stride),
            line,
            user_type: c.user_data_type,
            elem,
        };
        let (lo, hi) = d.extent(w, rows)?;
        let len = i64::try_from(outs.get(r.buffer)?.len()).ok()?;
        if lo < 0 || hi > len || !dests.iter().flatten().all(|o| o.apart(&d, w, rows)) {
            return None;
        }
        dests.push(Some(d));
    }
    Some(dests)
}

/// What a pipeline whose chunk can go straight to the caller's buffers says of them.
pub(crate) struct Places<'c> {
    pub(crate) ctxt: &'c Context,
    /// The chunk's width, and the lines kept: the first, and the one past the last.
    pub(crate) w: usize,
    pub(crate) rows: (usize, usize),
    /// The wanted channels' places, by channel.
    pub(crate) dests: Vec<Option<Dest>>,
}

/// The [`Places`] of a pipeline all of whose stages are Core's own, for a chunk of a flat part
/// of one of the compressions `of` that was compressed; `None` for any other.
pub(crate) fn places<'c>(
    decode: &DecodePipeline<'c>,
    outs: &[&mut [u8]],
    of: &[Compression],
) -> Option<Places<'c>> {
    let ctxt = decode.context?;
    let part = ctxt.parts.get(usize::try_from(decode.part_index).ok()?)?;
    let chunk = &decode.chunk;
    if !of.contains(&part.comp_type)
        || part.storage_mode == Storage::DEEP_SCANLINE
        || part.storage_mode == Storage::DEEP_TILED
        || !std::ptr::fn_addr_eq(decode.decompress_fn?, uncompress_chunk as DecodeFn)
        || !is_default_unpack(decode.unpack_and_convert_fn?)
        || decode.realloc_nonimage_data_fn.is_some()
        || decode.packed_sample_count_table.is_some()
        || decode.decode_flags & EXR_DECODE_SAMPLE_DATA_ONLY != 0
        || chunk.packed_size == 0
        || chunk.unpacked_size == 0
        || chunk.packed_size == chunk.unpacked_size
        || cfg!(target_endian = "big")
    {
        return None;
    }
    let w = usize::try_from(chunk.width).ok().filter(|&w| w > 0)?;
    let first = usize::try_from(decode.user_line_begin_skip).ok()?;
    let kept = chunk.height.checked_sub(decode.user_line_end_ignore)?;
    let rows = (first, usize::try_from(kept).ok()?);
    if rows.0 >= rows.1 || kept > chunk.height {
        return None;
    }
    let dests = dests(decode, outs, w, rows)?;
    if dests.iter().all(Option::is_none) {
        return None;
    }
    Some(Places {
        ctxt,
        w,
        rows,
        dests,
    })
}

/// [`decode_direct`]'s work: `None` as soon as anything is not as it expects.
fn run(decode: &DecodePipeline<'_>, outs: &mut [&mut [u8]], read: bool) -> Option<()> {
    let Places {
        ctxt,
        w,
        rows,
        dests,
    } = places(decode, outs, &[Compression::DWAA, Compression::DWAB])?;
    let chunk = &decode.chunk;

    // the counters, rules, classes and sizes, checked as upstream checks them
    let mut packed = if let Some(held) = decode.held {
        Packed::Whole(held)
    } else if read {
        // the front alone, if there may be data to leave unread
        let some = dests.iter().any(Option::is_none) && worth_parting(chunk);
        let n = usize::try_from(chunk.packed_size).ok()?;
        let mut front = match some {
            true => Kept::<u8>::reused(FRONT),
            false => Kept::<u8>::reused_of(n, chunk_bound(decode)),
        };
        ctxt.read_chunk_bytes(decode.part_index, chunk, 0, &mut front)
            .ok()?;
        Packed::Parts(vec![(0, front)])
    } else {
        let whole = decode.packed_buffer.as_deref()?;
        Packed::Whole(whole.get(..usize::try_from(chunk.packed_size).ok()?)?)
    };
    let wanted: Vec<bool> = dests.iter().map(Option::is_some).collect();
    let Plan {
        dwa,
        counters,
        room,
        units,
        last,
        parts: [unknown_part, ac_part, dc_part, rle_part],
        needed,
    } = plan(decode, packed.front(), &wanted)?;
    let parts = [unknown_part, ac_part, dc_part, rle_part];
    let read = parts.into_iter().zip(needed).filter(|n| n.1).map(|n| n.0);
    packed.read(read, |at, to| {
        ctxt.read_chunk_bytes(decode.part_index, chunk, at, to).ok()
    })?;
    let scheme = |c: usize| dwa.channel_data[c].compression;
    let wanted = |s: CompressorScheme| (0..dests.len()).any(|c| wanted[c] && scheme(c) == s);

    let mut out = Out::new(decode, outs, w, rows)?;

    let mut at = planes(&dwa);
    let planar = Planar {
        rle: match wanted(CompressorScheme::Rle) {
            true => Some(rle_planes(&counters, packed.get(rle_part)?, &room)?),
            false => None,
        },
        unknown: match wanted(CompressorScheme::Unknown) {
            true => {
                let size = counters[UNKNOWN_UNCOMPRESSED_SIZE];
                if size > room.planar_unc[CompressorScheme::Unknown as usize] {
                    return None;
                }
                let size = usize::try_from(size).ok()?;
                Some(unknown_data(
                    &dwa,
                    &dests,
                    packed.get(unknown_part)?,
                    size,
                    &mut at,
                )?)
            }
            false => None,
        },
        at,
        size: w * usize::try_from(chunk.height).ok()?,
        w,
    };

    // an alpha beside a color set is stored with it, pixel by pixel
    let mut with_colors = None;
    if let Some(last) = last {
        let dc = dc_values(&counters, packed.get(dc_part)?, room.dc_bytes)?;
        let mut ac = ac_values(&counters, packed.get(ac_part)?, room.ac_bytes)?;
        let mut colors = Colors {
            funcs: dwa.funcs,
            to_linear: exrcore_ensure_dwa_tables().to_linear[..].try_into().ok()?,
            ac_at: 0,
            dc_at: 0,
        };
        for u in &units[..=last] {
            let to = u.channels.map(|c| dests[c]);
            if to[..u.n].iter().all(Option::is_none) {
                colors.skip(u, &mut ac, &dc)?;
                continue;
            }
            let types = u.channels.map(|c| dwa.channel_data[c].chan.data_type);
            if (0..u.n).any(|i| to[i].is_some() && types[i] == UINT) {
                return None;
            }
            let alpha = side_by_side(u, &to).and_then(|step| {
                let red = to[0]?;
                (step == 8).then_some(())?;
                (0..dests.len()).find(|&c| {
                    dests[c].is_some_and(|d| {
                        (d.buffer, d.start, d.step, d.line, d.user_type)
                            == (red.buffer, red.start + 6, red.step, red.line, HALF)
                    }) && scheme(c) != CompressorScheme::LossyDct
                        && dwa.channel_data[c].chan.data_type == HALF
                })
            });
            with_colors = with_colors.or(alpha);
            let alpha = alpha.map(|c| (&planar, c, scheme(c)));
            colors.decode(u, &to, &types, alpha, &mut ac, &dc, &mut out)?;
        }
        if last + 1 == units.len() {
            // every value was asked for: the stream must end where they do
            ac.first(usize::MAX).ok()?;
        }
    } else if units.is_empty()
        && [
            AC_COMPRESSED_SIZE,
            DC_COMPRESSED_SIZE,
            DC_UNCOMPRESSED_COUNT,
        ]
        .iter()
        .any(|&i| counters[i] != 0)
    {
        return None;
    }

    // the channels stored as they are
    let mut bytes = Kept::<u8>::reused(4 * w);
    for (c, to) in dests.iter().enumerate() {
        let Some(to) = to.filter(|_| scheme(c) != CompressorScheme::LossyDct) else {
            continue;
        };
        if with_colors == Some(c) {
            continue;
        }
        let chan = &dwa.channel_data[c].chan;
        let size = w * usize::try_from(chan.bytes_per_element).ok()?;
        for y in rows.0..rows.1 {
            planar.line(c, scheme(c), y, &mut bytes[..size])?;
            out.store(&to, y, chan.data_type, &bytes[..size])?;
        }
    }
    Some(())
}

/// How much of a large chunk is read to find where its data is: the counters and the channel
/// rules (some 200 bytes as written by the library; with more rules than fit here, the chunk
/// is left to upstream's stages).
const FRONT: usize = 4096;

/// Whether a chunk some channels of which are not wanted is large enough to read in parts.
fn worth_parting(chunk: &ChunkInfo) -> bool {
    chunk.packed_size > 16 * FRONT as u64
}

/// What a chunk's front says of where its data is, and what of it the wanted channels need.
struct Plan {
    dwa: DwaCompressor,
    counters: [u64; NUM_SIZES_SINGLE],
    room: BufferSizes,
    /// The lossy channels, in the order their values are stored in, and the last wanted.
    units: Vec<Unit>,
    last: Option<usize>,
    /// Where the unknown, AC, DC and RLE data are in the chunk (start and length).
    parts: [(u64, u64); 4],
    /// Which of them the wanted channels need.
    needed: [bool; 4],
}

/// The [`Plan`] of the pipeline's chunk, `front` its first bytes.
fn plan(decode: &DecodePipeline<'_>, front: &[u8], wanted: &[bool]) -> Option<Plan> {
    let chunk = &decode.chunk;
    let mut dwa = DwaCompressor::construct_decode(AcCompression::StaticHuffman, decode);
    let (counters, data) = dwa
        .read_counters(front, chunk.packed_size, chunk.unpacked_size)
        .ok()?;
    let data_at = (front.len() - data.len()) as u64;
    let room = dwa.buffer_sizes();
    let at = dwa
        .chunk_sizes(counters, chunk.packed_size - data_at)
        .ok()?;
    let units = units(&dwa)?;
    let last = units
        .iter()
        .rposition(|u| u.channels[..u.n].iter().any(|&c| wanted[c]));
    let part_of = |at: u64, size: usize| (data_at + at, counters[size]);
    let parts = [
        part_of(0, UNKNOWN_COMPRESSED_SIZE),
        part_of(at.ac_at, AC_COMPRESSED_SIZE),
        part_of(at.dc_at, DC_COMPRESSED_SIZE),
        part_of(at.rle_at, RLE_COMPRESSED_SIZE),
    ];
    let of = |s| (0..wanted.len()).any(|c| wanted[c] && dwa.channel_data[c].compression == s);
    let needed = [
        of(CompressorScheme::Unknown),
        last.is_some(),
        last.is_some(),
        of(CompressorScheme::Rle),
    ];
    Some(Plan {
        dwa,
        counters,
        room,
        units,
        last,
        parts,
        needed,
    })
}

/// The bytes of the pipeline's DWA chunk, from its first, that [`decode_direct`] reads for the
/// `wanted` channels (start and end, in no order), when it reads the chunk in parts; `None`
/// when all of it is read. Reads the chunk's front to know.
pub(crate) fn parts_read(decode: &DecodePipeline<'_>, wanted: &[bool]) -> Option<Vec<(u64, u64)>> {
    let chunk = &decode.chunk;
    let sampled = |c: &CodingChannelInfo| {
        (c.x_samples, c.y_samples, c.width, c.height) != (1, 1, chunk.width, chunk.height)
    };
    if !worth_parting(chunk)
        || chunk.packed_size == chunk.unpacked_size
        || cfg!(target_endian = "big")
        || !wanted.contains(&true)
        || !wanted.contains(&false)
        || decode
            .channels
            .iter()
            .zip(wanted)
            .any(|(c, w)| *w && sampled(c))
    {
        return None;
    }
    let mut front = Kept::<u8>::reused(FRONT);
    decode
        .context?
        .read_chunk_bytes(decode.part_index, chunk, 0, &mut front)
        .ok()?;
    let plan = plan(decode, &front, wanted)?;
    // (no AC values: left to upstream's stages, with the whole chunk)
    if plan.last.is_some() && plan.parts[1].1 == 0 {
        return None;
    }
    let mut parts = vec![(0, FRONT as u64)];
    for ((at, len), needed) in plan.parts.into_iter().zip(plan.needed) {
        if needed && len > 0 {
            parts.push((at, at + len));
        }
    }
    Some(parts)
}

/// The packed chunk, or the parts of it read so far, each with where it starts.
enum Packed<'p> {
    Whole(&'p [u8]),
    Parts(Vec<(u64, Kept<u8>)>),
}

impl Packed<'_> {
    fn front(&self) -> &[u8] {
        match self {
            Packed::Whole(b) => b,
            Packed::Parts(p) => &p[0].1,
        }
    }

    /// Reads the `needed` parts (start and length, in the chunk's order) not there yet, those
    /// that touch in one read.
    fn read(
        &mut self,
        needed: impl Iterator<Item = (u64, u64)>,
        mut read: impl FnMut(u64, &mut [u8]) -> Option<()>,
    ) -> Option<()> {
        let mut spans: Vec<(u64, u64)> = Vec::new();
        for (at, len) in needed {
            if len == 0 || self.get((at, len)).is_some() {
                continue;
            }
            match spans.last_mut() {
                Some((_, end)) if *end == at => *end += len,
                _ => spans.push((at, at + len)),
            }
        }
        let Packed::Parts(parts) = self else {
            return spans.is_empty().then_some(());
        };
        for (at, end) in spans {
            let mut b = Kept::<u8>::reused(usize::try_from(end - at).ok()?);
            read(at, &mut b)?;
            parts.push((at, b));
        }
        Some(())
    }

    /// `len` bytes from `at`, if they are there.
    fn get(&self, (at, len): (u64, u64)) -> Option<&[u8]> {
        let of = |start: u64, b: &'_ [u8]| -> Option<(usize, usize)> {
            let from = usize::try_from(at.checked_sub(start)?).ok()?;
            let to = from.checked_add(usize::try_from(len).ok()?)?;
            (to <= b.len()).then_some((from, to))
        };
        match self {
            Packed::Whole(b) => of(0, b).map(|(from, to)| &b[from..to]),
            Packed::Parts(_) if len == 0 => Some(&[]),
            Packed::Parts(p) => p
                .iter()
                .find_map(|(start, b)| of(*start, b).map(|(from, to)| &b[from..to])),
        }
    }
}

/// The lossy decoder's runs, in upstream's order: the color sets, then the other channels.
fn units(dwa: &DwaCompressor) -> Option<Vec<Unit>> {
    let lossy = |c: usize| dwa.channel_data[c].compression == CompressorScheme::LossyDct;
    let unit = |channels: [usize; 3], n: usize| {
        let chan = &dwa.channel_data[channels[0]].chan;
        Unit {
            channels,
            n,
            to_linear: n == 3 || chan.p_linear == 0,
            blocks_x: chan.width.max(0) as usize / 8 + usize::from(chan.width.max(0) % 8 != 0),
            blocks_y: chan.height.max(0) as usize / 8 + usize::from(chan.height.max(0) % 8 != 0),
        }
    };
    let mut units = Vec::new();
    let mut coded = vec![false; dwa.channel_data.len()];
    for set in &dwa.csc_channel_sets {
        let set = set.map(|c| c as usize);
        if !set.iter().all(|&c| lossy(c)) {
            return None;
        }
        set.iter().for_each(|&c| coded[c] = true);
        units.push(unit(set, 3));
    }
    units.extend(
        (0..coded.len())
            .filter(|&c| !coded[c] && lossy(c))
            .map(|c| unit([c; 3], 1)),
    );
    Some(units)
}

/// Each channel's place in the planar buffer of its scheme (`DwaCompressor_setupChannelData`).
fn planes(dwa: &DwaCompressor) -> Vec<usize> {
    let mut next = [0usize; 3];
    dwa.channel_data
        .iter()
        .map(|cd| {
            let next = &mut next[cd.compression as usize];
            let at = *next;
            *next = next.wrapping_add(cd.planar_unc_size);
            at
        })
        .collect()
}

/// The bytes of the unknown data looked at together when only some of it is kept.
const PIECES: usize = 256 << 10;

/// The unknown data's bytes, `size` of them, `at` their channels' places; only the wanted
/// channels' where others are there too, `at` then moved to where theirs are. All of the
/// stream is inflated and its checksum compared either way, as upstream's stages do: the
/// channels share one stream, and damage anywhere in it may be in the ones wanted.
fn unknown_data(
    dwa: &DwaCompressor,
    dests: &[Option<Dest>],
    data: &[u8],
    size: usize,
    at: &mut [usize],
) -> Option<Kept<u8>> {
    // each wanted channel's bytes in the stream, in its order, and where they are kept
    let mut kept: Vec<(usize, usize, usize)> = Vec::new();
    let mut room = 0usize;
    for (c, cd) in dwa.channel_data.iter().enumerate() {
        if dests[c].is_none() || cd.compression != CompressorScheme::Unknown {
            continue;
        }
        let end = at[c].checked_add(cd.planar_unc_size)?;
        if end > size {
            return None;
        }
        kept.push((at[c], end, room));
        room = room.checked_add(cd.planar_unc_size)?;
    }
    if room == size {
        let mut b = Kept::<u8>::reused(size);
        return (uncompress_buffer(data, &mut b).ok()? == size).then_some(b);
    }

    let mut b = Kept::<u8>::reused(room);
    let mut window = Kept::<u8>::reused(PIECES);
    let (mut first, mut read) = (0, 0);
    let result = Decompressor::new().zlib_decompress_pieces(
        data,
        size,
        &mut window,
        &mut read,
        |from, piece| {
            let to = from + piece.len();
            while let Some(&(start, end, _)) = kept.get(first)
                && end <= from
                && start <= end
            {
                first += 1;
            }
            for &(start, end, place) in &kept[first..] {
                if start >= to {
                    break;
                }
                let (a, z) = (start.max(from), end.min(to));
                if a < z {
                    b[place + a - start..place + z - start]
                        .copy_from_slice(&piece[a - from..z - from]);
                }
            }
        },
    );
    if result != LibdeflateResult::Success || read != data.len() {
        return None;
    }
    let mut places = kept.iter().map(|k| k.2);
    for (c, cd) in dwa.channel_data.iter().enumerate() {
        if dests[c].is_some() && cd.compression == CompressorScheme::Unknown {
            at[c] = places.next()?;
        }
    }
    Some(b)
}

/// The RLE data's bytes, by planes.
fn rle_planes(counters: &[u64], data: &[u8], room: &BufferSizes) -> Option<Kept<u8>> {
    let (packed, raw) = (counters[RLE_UNCOMPRESSED_SIZE], counters[RLE_RAW_SIZE]);
    if packed > room.rle || raw > room.planar_unc[CompressorScheme::Rle as usize] {
        return None;
    }
    let bound = usize::try_from(room.rle).ok()?;
    let mut runs = Kept::<u8>::reused_of(usize::try_from(packed).ok()?, bound);
    if uncompress_buffer(data, &mut runs).ok()? as u64 != packed {
        return None;
    }
    let mut planes = Kept::<u8>::reused(usize::try_from(raw).ok()?);
    (internal_rle_decompress(&mut planes, &runs) == raw).then_some(planes)
}

/// The DC values, a plane of blocks a channel.
fn dc_values(counters: &[u64], data: &[u8], room: u64) -> Option<Kept<u16>> {
    let count = counters[DC_UNCOMPRESSED_COUNT];
    let bytes = count.checked_mul(2).filter(|&n| n <= room)?;
    let bytes = usize::try_from(bytes).ok()?;
    let mut dc = Kept::<u16>::reused(bytes / 2);
    if data.is_empty() {
        return (count == 0).then_some(dc);
    }
    let mut deltas = Kept::<u8>::reused(bytes);
    if uncompress_buffer(data, &mut deltas).ok()? != bytes {
        return None;
    }
    let mut stored = Kept::<u8>::reused(bytes);
    internal_zip_reconstruct_bytes(&mut stored, &mut deltas);
    for (v, b) in dc.iter_mut().zip(stored.as_chunks::<2>().0) {
        *v = u16::from_le_bytes(*b);
    }
    Some(dc)
}

/// The AC values, decoded as they are asked for when they are Huffman coded. (With none
/// stored, upstream reads the zeros its buffer starts with: left to its stages.)
fn ac_values<'a>(counters: &[u64], data: &'a [u8], room: u64) -> Option<HufValues<'a>> {
    let count = counters[AC_UNCOMPRESSED_COUNT];
    count.checked_mul(2).filter(|&n| n <= room)?;
    let n = usize::try_from(count).ok()?;
    let bound = usize::try_from(room).ok()?;
    match counters[AC_COMPRESSION] {
        _ if data.is_empty() => None,
        0 => HufValues::new(data, n, bound / 2).ok(),
        1 => {
            let mut bytes = Kept::<u8>::reused_of(2 * n, bound);
            if uncompress_buffer(data, &mut bytes).ok()? != 2 * n {
                return None;
            }
            let mut ac = Kept::<u16>::reused_of(n, bound / 2);
            for (v, b) in ac.iter_mut().zip(bytes.as_chunks::<2>().0) {
                *v = u16::from_le_bytes(*b);
            }
            Some(HufValues::of(ac))
        }
        _ => None,
    }
}

/// The pixel stride of a color set wanted whole, as halves side by side (red, green, blue): 6
/// or 8 bytes.
fn side_by_side(u: &Unit, to: &[Option<Dest>; 3]) -> Option<usize> {
    let [Some(r), Some(g), Some(b)] = to else {
        return None;
    };
    let beside = |d: &Dest, by: i64| {
        (d.buffer, d.start, d.step, d.line, d.user_type)
            == (r.buffer, r.start + by, r.step, r.line, HALF)
    };
    (u.n == 3 && (r.step == 6 || r.step == 8) && beside(r, 0) && beside(g, 2) && beside(b, 4))
        .then_some(r.step as usize)
}

/// The channels stored as they are: RLE data by byte planes, unknown data by lines.
struct Planar {
    rle: Option<Kept<u8>>,
    unknown: Option<Kept<u8>>,
    at: Vec<usize>,
    /// Samples a channel.
    size: usize,
    w: usize,
}

impl Planar {
    /// Line `y` of channel `c`, as an uncompressed file stores it.
    fn line(&self, c: usize, scheme: CompressorScheme, y: usize, to: &mut [u8]) -> Option<()> {
        let at = self.at[c];
        if scheme == CompressorScheme::Unknown {
            let from = at + y * to.len();
            to.copy_from_slice(self.unknown.as_ref()?.get(from..from + to.len())?);
            return Some(());
        }
        let planes = self.rle.as_ref()?;
        let plane = |b: usize| planes.get(at + b * self.size + y * self.w..)?.get(..self.w);
        if to.len() == 2 * self.w {
            for ((o, &a), &b) in to
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(plane(0)?)
                .zip(plane(1)?)
            {
                *o = [a, b];
            }
        } else {
            let (a, b, c, d) = (plane(0)?, plane(1)?, plane(2)?, plane(3)?);
            for (x, o) in to.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                *o = [a[x], b[x], c[x], d[x]];
            }
        }
        Some(())
    }
}

/// The caller's buffers.
pub(crate) struct Out<'o, 'b> {
    pub(crate) outs: &'o mut [&'b mut [u8]],
    w: usize,
    /// The lines kept, first and past the last.
    rows: (usize, usize),
    /// Whether the unpack routine chosen widens halves with `half_to_float_buffer`.
    planar_half_to_float: bool,
    line: Kept<u8>,
}

impl<'o, 'b> Out<'o, 'b> {
    pub(crate) fn new(
        decode: &DecodePipeline<'_>,
        outs: &'o mut [&'b mut [u8]],
        w: usize,
        rows: (usize, usize),
    ) -> Option<Out<'o, 'b>> {
        Some(Out {
            outs,
            w,
            rows,
            planar_half_to_float: is_planar_half_to_float(decode.unpack_and_convert_fn?),
            line: Kept::reused(4 * w),
        })
    }

    /// Stores line `y` of a channel, `bytes` as the unpacked buffer holds it, converted as the
    /// unpack routines convert it.
    pub(crate) fn store(
        &mut self,
        to: &Dest,
        y: usize,
        data_type: u16,
        bytes: &[u8],
    ) -> Option<()> {
        if self.planar_half_to_float && data_type == HALF && to.user_type == FLOAT {
            let at = usize::try_from(to.at(y)).ok()?;
            half_to_float_buffer(
                self.outs.get_mut(to.buffer)?.get_mut(at..at + 4 * self.w)?,
                bytes,
            );
            return Some(());
        }
        unpack_samples(
            self.outs,
            to.buffer,
            to.at(y),
            to.step,
            data_type,
            to.user_type,
            bytes,
            self.w,
        )
        .ok()
    }

    /// Stores line `y` of a lossy channel whose decoded halves are `halves`, through
    /// `to_linear`.
    fn store_halves(
        &mut self,
        to: &Dest,
        y: usize,
        data_type: u16,
        halves: &[u16],
        to_linear: Option<&[u16; 65536]>,
    ) -> Option<()> {
        let halves = &halves[..self.w];
        if to.user_type == HALF {
            // (a FLOAT channel's halves are widened and narrowed again: the same halves)
            let at = usize::try_from(to.at(y)).ok()?;
            if to.step == 2 {
                let out = self.outs.get_mut(to.buffer)?.get_mut(at..at + 2 * self.w)?;
                for (o, &h) in out.as_chunks_mut::<2>().0.iter_mut().zip(halves) {
                    *o = to_linear.map_or(h, |t| t[usize::from(h)]).to_ne_bytes();
                }
                return Some(());
            }
        }
        let mut line = std::mem::replace(&mut self.line, Kept::none());
        let linear = halves
            .iter()
            .map(|&h| to_linear.map_or(h, |t| t[usize::from(h)]));
        let done = if data_type == FLOAT && to.user_type != HALF {
            for (o, h) in line.as_chunks_mut::<4>().0.iter_mut().zip(linear) {
                *o = half_to_float(h).to_bits().to_le_bytes();
            }
            self.store(to, y, FLOAT, &line[..4 * self.w])
        } else {
            for (o, h) in line.as_chunks_mut::<2>().0.iter_mut().zip(linear) {
                *o = h.to_le_bytes();
            }
            self.store(to, y, HALF, &line[..2 * self.w])
        };
        self.line = line;
        done
    }
}

/// The lossy channels' decoder, run after run through the AC and DC values.
struct Colors<'t> {
    funcs: DwaFuncs,
    to_linear: &'t [u16; 65536],
    /// The values the runs before used.
    ac_at: usize,
    dc_at: usize,
}

/// An alpha stored with a color set: its data, channel and scheme.
type Alpha<'p> = Option<(&'p Planar, usize, CompressorScheme)>;

impl Colors<'_> {
    /// Passes over a run no channel of which is wanted: how many AC values it has is only
    /// known by reading them.
    fn skip(&mut self, u: &Unit, ac: &mut HufValues<'_>, dc: &[u16]) -> Option<()> {
        let row = u.n * u.blocks_x;
        self.dc_at = self.dc_at.checked_add(row.checked_mul(u.blocks_y)?)?;
        if self.dc_at > dc.len() {
            return None;
        }
        for _ in 0..u.blocks_y {
            self.skip_row(row, ac)?;
        }
        Some(())
    }

    /// Passes over the AC values of `blocks` blocks.
    fn skip_row(&mut self, blocks: usize, ac: &mut HufValues<'_>) -> Option<()> {
        let values = ac.first(self.ac_at + blocks * 63).ok()?;
        let mut at = self.ac_at;
        for _ in 0..blocks {
            let mut k = 1;
            while k < 64 {
                k += run_of(*values.get(at)?).unwrap_or(1);
                at += 1;
            }
        }
        self.ac_at = at;
        Some(())
    }

    /// Decodes a run into the caller's buffers.
    #[allow(clippy::too_many_arguments)]
    fn decode(
        &mut self,
        u: &Unit,
        to: &[Option<Dest>; 3],
        types: &[u16; 3],
        alpha: Alpha<'_>,
        ac: &mut HufValues<'_>,
        dc: &[u16],
        out: &mut Out<'_, '_>,
    ) -> Option<()> {
        if u.n == 3 {
            self.decode_n::<3>(u, to, types, alpha, ac, dc, out)
        } else {
            self.decode_n::<1>(u, to, types, alpha, ac, dc, out)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_n<const N: usize>(
        &mut self,
        u: &Unit,
        to: &[Option<Dest>; 3],
        types: &[u16; 3],
        alpha: Alpha<'_>,
        ac: &mut HufValues<'_>,
        dc: &[u16],
        out: &mut Out<'_, '_>,
    ) -> Option<()> {
        let (nbx, stride) = (u.blocks_x, u.blocks_x * 8);
        let plane = nbx * u.blocks_y;
        let dc = dc.get(self.dc_at..self.dc_at.checked_add(N.checked_mul(plane)?)?)?;
        self.dc_at += N * plane;
        // the row of blocks' lines, channel after channel
        let mut lines = Kept::<u16>::reused(N * stride * 8);
        let mut alphas = Kept::<u8>::reused(if alpha.is_some() { 2 * out.w } else { 0 });
        let to_linear = u.to_linear.then_some(self.to_linear);
        for by in 0..u.blocks_y {
            let (y0, y1) = ((8 * by).max(out.rows.0), (8 * by + 8).min(out.rows.1));
            if y0 >= y1 {
                self.skip_row(N * nbx, ac)?;
                continue;
            }
            let values = ac.first(self.ac_at + N * nbx * 63).ok()?;
            let dc: [&[u16]; N] = std::array::from_fn(|c| &dc[c * plane + by * nbx..][..nbx]);
            self.ac_at = self.blocks(values, dc, u.to_linear, &mut lines, stride)?;

            for y in y0..y1 {
                let w = out.w;
                let line = |c: usize| &lines[(c * 8 + y % 8) * stride..][..w];
                if N == 3
                    && let Some(step) = side_by_side(u, to)
                    && let Some(red) = to[0]
                {
                    let at = usize::try_from(red.at(y)).ok()?;
                    let len = (out.w - 1) * step + if alpha.is_some() { 8 } else { 6 };
                    let px = out.outs.get_mut(red.buffer)?.get_mut(at..at + len)?;
                    let rgb = [line(0), line(1), line(2)];
                    if let Some((planar, c, scheme)) = alpha {
                        planar.line(c, scheme, y, &mut alphas)?;
                        store_rgba(px, rgb, &alphas, self.to_linear);
                    } else if step == 8 {
                        store_rgb::<8>(px, rgb, self.to_linear);
                    } else {
                        store_rgb::<6>(px, rgb, self.to_linear);
                    }
                    continue;
                }
                for c in 0..N {
                    if let Some(to) = &to[c] {
                        out.store_halves(to, y, types[c], line(c), to_linear)?;
                    }
                }
            }
        }
        Some(())
    }

    /// Decodes a row of blocks (`LossyDctDecoder_execute`'s loop over `blockx`) to nonlinear
    /// halves: channel `c`'s line `y` at `lines[(c * 8 + y) * stride..]`. Returns where the AC
    /// values of the next row start.
    fn blocks<const N: usize>(
        &self,
        ac: &[u16],
        dc: [&[u16]; N],
        to_linear: bool,
        lines: &mut [u16],
        stride: usize,
    ) -> Option<usize> {
        let mut at = self.ac_at;
        // the CPU's own kernel, for values the table to linear follows: it takes any NaN to 0,
        // so that which of two NaNs an addition keeps does not matter
        #[cfg(target_arch = "x86_64")]
        let sse2 = self
            .funcs
            .sse2_inverse_dct()
            .filter(|_| to_linear && crate::internal_dwa_avx::has_blocks());
        #[cfg(not(target_arch = "x86_64"))]
        let _ = to_linear;
        for bx in 0..stride / 8 {
            let mut halves = [[0u16; 64]; N];
            let mut last = [0i32; N];
            for c in 0..N {
                halves[c][0] = dc[c][bx];
                last[c] = un_rle(ac, &mut at, &mut halves[c])?;
            }
            if last == [0; N] {
                self.constant(&halves, lines, stride, 8 * bx);
                continue;
            }
            #[cfg(target_arch = "x86_64")]
            if let Some(sse2) = sse2
                && crate::internal_dwa_avx::blocks(
                    &halves,
                    &last,
                    sse2,
                    lines,
                    8 * stride,
                    stride,
                    8 * bx,
                )
            {
                continue;
            }
            self.block(&halves, &last, lines, stride, 8 * bx);
        }
        Some(at)
    }

    /// Blocks whose AC values are all 0: one value each.
    fn constant<const N: usize>(
        &self,
        halves: &[[u16; 64]; N],
        lines: &mut [u16],
        stride: usize,
        x: usize,
    ) {
        let mut v = halves.map(|h| half_to_float(h[0]) * 3.535536e-01f32 * 3.535536e-01f32);
        if let [r, g, b] = &mut v[..] {
            csc709_inverse(r, g, b);
        }
        for (c, v) in v.into_iter().enumerate() {
            let h = float_to_half(v);
            for y in 0..8 {
                lines[(c * 8 + y) * stride + x..][..8].fill(h);
            }
        }
    }

    /// Any blocks, through the port's kernels.
    fn block<const N: usize>(
        &self,
        halves: &[[u16; 64]; N],
        last: &[i32; N],
        lines: &mut [u16],
        stride: usize,
        x: usize,
    ) {
        let mut data: [Block; N] = [[0.0; 64]; N];
        for c in 0..N {
            if last[c] == 0 {
                data[c][0] = half_to_float(halves[c][0]);
                dct_inverse_8x8_dc_only(&mut data[c]);
                continue;
            }
            let mut zig_zag = [0u16; 64];
            for (z, &n) in zig_zag.iter_mut().zip(&NATURAL) {
                *z = halves[c][usize::from(n)];
            }
            self.funcs.from_half_zig_zag(&zig_zag, &mut data[c]);
            self.funcs
                .dct_inverse_8x8(&mut data[c], zeroed_rows(last[c]));
        }
        if let [r, g, b] = &mut data[..] {
            csc709_inverse64(r, g, b);
        }
        for (c, data) in data.iter().enumerate() {
            let mut h = [0u16; 64];
            self.funcs.convert_float_to_half64(&mut h, data);
            for (y, row) in h.as_chunks::<8>().0.iter().enumerate() {
                lines[(c * 8 + y) * stride + x..][..8].copy_from_slice(row);
            }
        }
    }
}

/// How many zeros an AC value stands for, when it is a run: to the end of the block for 0.
#[inline]
fn run_of(v: u16) -> Option<usize> {
    (v & 0xff00 == 0xff00).then_some(match v & 0xff {
        0 => 64,
        n => n as usize,
    })
}

/// `LossyDctDecoder_unRleAc`, each value to its place in the block at once (`half` holds
/// zeros): the zig-zag index of the last one.
#[inline]
fn un_rle(ac: &[u16], at: &mut usize, half: &mut [u16; 64]) -> Option<i32> {
    let (mut k, mut last, mut i) = (1usize, 0, *at);
    while k < 64 {
        let v = *ac.get(i)?;
        i += 1;
        if let Some(n) = run_of(v) {
            k += n;
        } else {
            half[usize::from(NATURAL[k] & 63)] = v;
            last = k as i32;
            k += 1;
        }
    }
    *at = i;
    Some(last)
}

/// A line of halves side by side, through the table, with the alpha as stored.
fn store_rgba(px: &mut [u8], [r, g, b]: [&[u16]; 3], a: &[u8], t: &[u16; 65536]) {
    let px = px.as_chunks_mut::<8>().0.iter_mut();
    for ((((o, &r), &g), &b), a) in px.zip(r).zip(g).zip(b).zip(a.as_chunks::<2>().0) {
        *o = (u64::from(t[usize::from(r)])
            | u64::from(t[usize::from(g)]) << 16
            | u64::from(t[usize::from(b)]) << 32
            | u64::from(u16::from_le_bytes(*a)) << 48)
            .to_le_bytes();
    }
}

/// A line of halves, `S` bytes a pixel, through the table; the bytes past the blue one are the
/// caller's.
pub(crate) fn store_rgb<const S: usize>(px: &mut [u8], [r, g, b]: [&[u16]; 3], t: &[u16; 65536]) {
    for (((o, &r), &g), &b) in px.chunks_mut(S).zip(r).zip(g).zip(b) {
        let v = u64::from(t[usize::from(r)])
            | u64::from(t[usize::from(g)]) << 16
            | u64::from(t[usize::from(b)]) << 32;
        o[..6].copy_from_slice(&v.to_le_bytes()[..6]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A row of blocks through the CPU's own kernel and through the port's, for both of
    /// upstream's builds: the same halves (the table to linear follows, so any NaN is one).
    #[test]
    fn the_wide_kernel_gives_the_ports_halves() {
        let mut rng = openexr_testkit::probe::Rng::new(0x6477_6120_0003);
        let to_linear: &[u16; 65536] = exrcore_ensure_dwa_tables().to_linear[..]
            .try_into()
            .unwrap();
        const NBX: usize = 40;
        for round in 0..400 {
            // values of any size (round 0 mod 4: any bits), more and more of them zeros
            let mut value = |zeros: u64| {
                let v = rng.next_u64();
                match (v >> 32) % 100 < zeros {
                    true => 0,
                    false if round % 4 == 0 => v as u16,
                    false => float_to_half((v as u16 as f32 - 32768.0) / 9000.0),
                }
            };
            let zeros = [0, 50, 90, 99][round / 4 % 4];
            let mut ac = Vec::new();
            for _ in 0..3 * NBX {
                let mut k = 1;
                while k < 64 {
                    match value(zeros) {
                        0 if value(50) != 0 => {
                            ac.push(0xff00);
                            break;
                        }
                        0 => {
                            ac.push(0xff02);
                            k += 2;
                        }
                        v if v & 0xff00 == 0xff00 => {}
                        v => {
                            ac.push(v);
                            k += 1;
                        }
                    }
                }
            }
            let dc: Vec<u16> = (0..3 * NBX).map(|_| value(5)).collect();
            let dc: [&[u16]; 3] = std::array::from_fn(|c| &dc[c * NBX..][..NBX]);
            for gcc in [false, true] {
                let colors = Colors {
                    funcs: DwaFuncs::of_build(gcc),
                    to_linear,
                    ac_at: 0,
                    dc_at: 0,
                };
                // (values that do not go through the table take the port's kernels)
                let row = |wide: bool| {
                    let mut lines = vec![0u16; 3 * 64 * NBX];
                    let end = colors.blocks(&ac, dc, wide, &mut lines, 8 * NBX).unwrap();
                    assert_eq!(end, ac.len());
                    lines
                };
                let one = |h: u16| if h & 0x7fff > 0x7c00 { 0x7e00 } else { h };
                for (i, (a, b)) in row(true).into_iter().zip(row(false)).enumerate() {
                    assert_eq!(one(a), one(b), "round {round}, gcc {gcc}, sample {i}");
                }
            }
        }
    }
}
