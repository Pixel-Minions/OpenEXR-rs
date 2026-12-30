// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! What decoding a flat part's chunks holds in memory, from its header alone (no upstream
//! counterpart).
//!
//! Each codec's buffers are added up as the codec asks for them, at the most any chunk Core
//! accepts can make them, whatever its data say. What a thread's pool gives for a request, and
//! keeps after it, is bounded by the request's own size (`buffer_pool.rs`, `take`), so the sum
//! of the requests held at once is a bound for the thread. The sums saturate: a header whose
//! sizes overflow is said to need `u64::MAX` bytes.

use crate::buffer_pool::{SMALL_KEPT, held};
use crate::coding::{CodingChannelInfo, chlist_entries};
use crate::context::{Context, Error};
use crate::errors::ErrorCode;
use crate::internal_huf::internal_exr_huf_decompress_spare_bytes;
use crate::openexr_attr::{Compression, PixelType, Storage};

/// The most memory decoding a chunk of a part holds, on each thread that does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeMemory {
    /// The packed bytes of a chunk (a chunk packs to no more than it unpacks to).
    pub packed: u64,
    /// Everything else: the unpacked chunk, the codec's buffers and tables, and what the
    /// thread keeps of them for its next chunk.
    pub working: u64,
}

/// A channel's samples in a whole chunk.
struct Plane {
    w: u64,
    h: u64,
    size: u64,
}

impl Plane {
    fn bytes(&self) -> u64 {
        self.w.saturating_mul(self.h).saturating_mul(self.size)
    }
}

/// Adds up, or `u64::MAX`.
fn sum(of: impl IntoIterator<Item = u64>) -> u64 {
    of.into_iter().fold(0, u64::saturating_add)
}

/// `exr_compress_max_buffer_size` for sizes past `usize` too.
fn max_compressed(n: u64) -> u64 {
    usize::try_from(n).map_or(u64::MAX, |n| {
        crate::compression::compress_max_buffer_size(n) as u64
    })
}

/// What requests of the thread's pool for `sizes` bytes of one element type, held at once, hold:
/// each up to twice its size, but no more than the largest makes.
fn pooled(sizes: &[u64]) -> u64 {
    let most = held(sizes.iter().copied().max().unwrap_or(0));
    let each = |&n: &u64| n.saturating_mul(2).max(held(n)).min(most);
    sum(sizes.iter().map(each)).saturating_add(SMALL_KEPT)
}

impl Context {
    /// The most memory decoding any chunk of flat part `part_index` holds, by the header and
    /// the size of the file. (A HTJ2K or LJ2K chunk is taken to be coded as the library codes
    /// them: how a stream is divided is written in the stream.)
    pub fn decode_memory(&self, part_index: i32) -> Result<DecodeMemory, Error> {
        let part = self.part_read_only(part_index)?;
        let dw = part.data_window;
        let across = |lo: i32, hi: i32| (i64::from(hi) - i64::from(lo) + 1).max(0) as u64;
        let (mut w, mut h) = (across(dw.min.x, dw.max.x), across(dw.min.y, dw.max.y));
        match part.storage_mode {
            Storage::SCANLINE => h = h.min(self.get_scanlines_per_chunk(part_index)?.max(1) as u64),
            Storage::TILED => {
                let (tw, th, _, _) = self.get_tile_descriptor(part_index)?;
                (w, h) = (w.min(u64::from(tw)), h.min(u64::from(th)));
            }
            _ => {
                return Err(self.standard_error(ErrorCode::InvalidArgument));
            }
        }
        let planes: Vec<Plane> = chlist_entries(part)
            .iter()
            .map(|c| {
                // (one more, where the chunk's first sample is not its first pixel)
                let of = |n: u64, s: i32| if s > 1 { n / s as u64 + 1 } else { n };
                Plane {
                    w: of(w, c.x_sampling),
                    h: of(h, c.y_sampling),
                    size: if c.pixel_type == PixelType::HALF {
                        2
                    } else {
                        4
                    },
                }
            })
            .collect();
        let unpacked = sum(planes.iter().map(Plane::bytes));
        let packed = match u64::try_from(self.file_size) {
            Ok(n) if n > 0 => unpacked.min(n),
            _ => unpacked,
        };
        let names = chlist_entries(part)
            .iter()
            .map(|c| c.name.as_bytes().len() as u64);
        // the pipeline's description of the channels, and the codec's own copies of it
        let described = sum(names.map(|n| 4 * n + 4 * size_of::<CodingChannelInfo>() as u64));
        let working = codec(part.comp_type, &planes, w, packed, unpacked);
        // (Core's own file stream, read ahead)
        let ahead = if self.core.default_stream {
            crate::read_ahead::WINDOW
        } else {
            0
        };
        Ok(DecodeMemory {
            packed: held(packed),
            working: sum([working, described, 32 << 10, ahead]).saturating_sub(held(packed)),
        })
    }
}

/// The bytes a chunk's decoding holds, its packed bytes among them.
fn codec(c: Compression, planes: &[Plane], width: u64, packed: u64, unpacked: u64) -> u64 {
    let (p, u) = (packed, unpacked);
    let each = |f: &dyn Fn(&Plane) -> u64| sum(planes.iter().map(f));
    let lines = planes.iter().map(|c| c.h).max().unwrap_or(0);
    match c {
        Compression::NONE => pooled(&[p]),
        Compression::RLE | Compression::ZIPS | Compression::ZIP => pooled(&[p, u, u]),
        Compression::PXR24 => pooled(&[p, u, max_compressed(u)]),
        Compression::B44 | Compression::B44A => {
            // whole blocks of 4x4
            let blocks = |c: &Plane| {
                let up = |n: u64| n.saturating_add(3) / 4 * 4;
                up(c.w).saturating_mul(up(c.h)).saturating_mul(c.size)
            };
            pooled(&[p, u, each(&blocks).max(u)])
        }
        Compression::PIZ => {
            let words = u.saturating_add(internal_exr_huf_decompress_spare_bytes());
            sum([
                // the bitmap, and the Huffman decoder's code lengths
                pooled(&[p, u, 8 << 10, 4 << 10]),
                pooled(&[words, 128 << 10]),
                huffman_tables(),
            ])
        }
        Compression::DWAA | Compression::DWAB => {
            // a chunk says itself how each channel is coded: by blocks (values of 16 bits, the
            // 63 of each block and its mean), as it is, or by runs, which may double it
            let blocks = |c: &Plane| c.w.div_ceil(8).saturating_mul(c.h.div_ceil(8));
            let ac = each(&|c| blocks(c).saturating_mul(126));
            let dc = each(&|c| blocks(c).saturating_mul(2));
            let runs = u.saturating_mul(2);
            let plain = max_compressed(u).max(runs);
            let row = width.saturating_add(8).saturating_mul(3 * 8 * 2);
            // (one channel is of one kind: no more than the largest kind's buffers for all)
            let bytes = pooled(&[p, u, plain, runs])
                .max(pooled(&[p, u, ac, dc, dc]))
                .max(pooled(&[p, p, p, plain, runs]));
            let spare = internal_exr_huf_decompress_spare_bytes();
            sum([
                bytes,
                // what is kept of the bytes' buffers besides (`buffer_pool::allow`)
                u,
                pooled(&[ac, dc, row]),
                // the lines on their way out, and the decoders' rows of blocks
                pooled(&[spare, width.saturating_mul(4), width.saturating_mul(4)]),
                row.saturating_mul(2),
                // each channel's description, and where its lines are
                each(&|c| c.h.saturating_mul(16).saturating_add(2 << 10)),
                huffman_tables(),
                // the tables from and to linear, made once
                1 << 20,
            ])
        }
        Compression::HTJ2K256 | Compression::HTJ2K32 | Compression::LJ2K => {
            sum([pooled(&[p, u]), codestream(planes, p)])
        }
        // the inflated chunk is the thread's own, a quarter larger than the largest so far
        Compression::ZSTD => sum([
            pooled(&[p, u, u]),
            u.saturating_add(16).saturating_mul(5) / 4,
            lines.saturating_mul(16 * planes.len() as u64),
            256 << 10,
        ]),
        _ => u64::MAX,
    }
}

/// The Huffman decoder's tables.
fn huffman_tables() -> u64 {
    // (and the quick decoder's, with its scratch buffer)
    sum([
        pooled(&[4 * 65537, 4 * 65538]),
        pooled(&[4 << 12]),
        4 << 10,
        pooled(&crate::internal_huf_quick::MEMORY),
        32 << 10,
    ])
}

/// What OpenJPH's decoder holds for a stream of blocks of 128 by 32 samples, the wavelet's
/// levels halving each line: per component and level, three bands' rows of blocks and lines,
/// and the resolution's lines, each buffer rounded up to a power of two.
fn codestream(planes: &[Plane], packed: u64) -> u64 {
    let component = |c: &Plane| {
        let mut n = 0u64;
        // 32-bit values for halves, 64-bit ones for wider samples
        let value = 2 * c.size;
        // (levels past the fifth hold no more than the fifth)
        for level in 0..=6 {
            let w = (c.w >> level).saturating_add(2);
            let blocks = w / 128 + 2;
            let line = (w + 64).saturating_mul(value).saturating_mul(2);
            let bands = blocks.saturating_mul(128 * 32 * value + 512);
            let bands = if level == 0 {
                0
            } else {
                bands.saturating_mul(3)
            };
            n = sum([n, line.saturating_mul(12), bands]);
        }
        // the coded blocks' headers
        let blocks = (c.w / 64 + 8).saturating_mul(c.h / 16 + 8);
        n.saturating_add(blocks.saturating_mul(256))
    };
    sum([
        sum(planes.iter().map(component)),
        // the coded blocks, each in a buffer of its own
        packed.saturating_mul(2),
        // the precinct scratch
        6 << 20,
        256 << 10,
    ])
}
