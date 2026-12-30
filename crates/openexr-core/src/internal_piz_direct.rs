// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! PIZ chunks decoded straight into the caller's buffers, only the channels asked for (no
//! upstream counterpart: speed only, docs/improvements.md, I-44, and docs/deviations.md, D-29).
//!
//! Upstream undoes a chunk's Huffman coding, the wavelets of every channel and the table of
//! values, rearranges the channels into the chunk's unpacked buffer line by line, and copies
//! those the caller wants from there to its buffers. Here the wavelets are of the wanted
//! channels alone, and their values go through the table on their way to the caller.
//!
//! All a chunk can have wrong shows before the wavelets, so nothing is written to the caller's
//! buffers before the chunk is known to be good. Whatever is unusual (sampled channels, a layout
//! that does not fit, stages of the caller's, damage of any kind) is left to the port of
//! upstream's stages, as for DWA (`internal_dwa_direct.rs`): the results and errors are theirs.

use crate::buffer_pool::Kept;
use crate::decoding::{Aliased, DecodePipeline, chunk_bound};
use crate::internal_dwa_direct::{Dest, Out, Places, places, store_rgb};
use crate::internal_piz::{Wavelet, read_values};
use crate::openexr_attr::{Compression, PixelType};

const HALF: u16 = PixelType::HALF.0 as u16;

/// Decodes the pipeline's PIZ chunk into `outs`: after reading it (`read`), or from the packed
/// buffer. False, with nothing written, when it did not: the pipeline's stages then run as
/// upstream's.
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

/// [`decode_direct`]'s work: `None` as soon as anything is not as it expects.
fn run(decode: &DecodePipeline<'_>, outs: &mut [&mut [u8]], read: bool) -> Option<()> {
    let Places {
        ctxt,
        w,
        rows,
        dests,
    } = places(decode, outs, &[Compression::PIZ])?;
    let chunk = &decode.chunk;
    let h = usize::try_from(chunk.height).ok()?;

    // where each channel's values are, and how many a sample
    let mut at = Vec::with_capacity(dests.len());
    let mut all = 0usize;
    for c in &decode.channels {
        let words = match c.bytes_per_element {
            2 => 1,
            4 => 2,
            _ => return None,
        };
        if (c.x_samples, c.y_samples, c.width, c.height) != (1, 1, chunk.width, chunk.height) {
            return None;
        }
        at.push((all, words));
        all = all.checked_add(w.checked_mul(h)?.checked_mul(words)?)?;
    }
    if all.checked_mul(2)? as u64 != chunk.unpacked_size {
        return None;
    }

    let size = usize::try_from(chunk.packed_size).ok()?;
    let mut own;
    let packed = if let Some(held) = decode.held {
        held.get(..size)?
    } else if read {
        own = Kept::<u8>::reused_of(size, chunk_bound(decode));
        ctxt.read_chunk_bytes(decode.part_index, chunk, 0, &mut own)
            .ok()?;
        &own[..]
    } else {
        decode.packed_buffer.as_deref()?.get(..size)?
    };
    // (a damaged chunk's error is the stages' to report)
    let wavelets: Vec<Wavelet> = (dests.iter().zip(&at))
        .filter(|(to, _)| to.is_some())
        .map(|(_, &(at, words))| Wavelet {
            at,
            nx: chunk.width,
            ny: chunk.height,
            words: words as i32,
        })
        .collect();
    let values = read_values(None, packed, chunk.unpacked_size, &wavelets).ok()?;

    let mut out = Out::new(decode, outs, w, rows)?;
    let table = values.table();
    let line = |c: usize, y: usize| {
        let (at, words) = at[c];
        let from = at + y * w * words;
        values.words.get(from..from + w * words)
    };
    let mut done = vec![false; dests.len()];
    // halves side by side, a pixel at a time
    for (r, to) in dests.iter().enumerate() {
        let Some(to) = to.filter(|to| to.step == 6 || to.step == 8) else {
            continue;
        };
        let beside = |by: i64| half_at(decode, &dests, &to, by);
        // (the first of them: from the second on, they are stored with it)
        if beside(-2).is_some() {
            continue;
        }
        let (Some(_), Some(g), Some(b)) = (beside(0), beside(2), beside(4)) else {
            continue;
        };
        let a = beside(6).filter(|_| to.step == 8);
        for y in rows.0..rows.1 {
            let from = usize::try_from(to.at(y)).ok()?;
            let size = w * to.step as usize - if a.is_none() { to.step as usize - 6 } else { 0 };
            let px = out.outs.get_mut(to.buffer)?.get_mut(from..from + size)?;
            let colors = [line(r, y)?, line(g, y)?, line(b, y)?];
            match a {
                Some(a) => store_four(px, colors, line(a, y)?, table),
                None if to.step == 8 => store_rgb::<8>(px, colors, table),
                None => store_rgb::<6>(px, colors, table),
            }
        }
        for c in [Some(r), Some(g), Some(b), a].into_iter().flatten() {
            done[c] = true;
        }
    }
    // each other channel by itself
    let mut bytes = Kept::<u8>::reused(4 * w);
    for (c, to) in dests.iter().enumerate() {
        let Some(to) = to.filter(|_| !done[c]) else {
            continue;
        };
        let data_type = decode.channels[c].data_type;
        for y in rows.0..rows.1 {
            let words = line(c, y)?;
            let size = 2 * words.len();
            if to.user_type == data_type && to.step == size as i64 / w as i64 {
                let from = usize::try_from(to.at(y)).ok()?;
                let to = out.outs.get_mut(to.buffer)?.get_mut(from..from + size)?;
                through(table, words, to);
            } else {
                through(table, words, &mut bytes[..size]);
                out.store(&to, y, data_type, &bytes[..size])?;
            }
        }
    }
    Some(())
}

/// The channel of halves wanted as halves `by` bytes after `to`'s, on the same grid of pixels.
fn half_at(
    decode: &DecodePipeline<'_>,
    dests: &[Option<Dest>],
    to: &Dest,
    by: i64,
) -> Option<usize> {
    dests.iter().zip(&decode.channels).position(|(d, c)| {
        c.data_type == HALF
            && d.is_some_and(|d| {
                (d.buffer, d.start, d.step, d.line, d.user_type)
                    == (to.buffer, to.start + by, to.step, to.line, HALF)
            })
    })
}

/// A line's values, through the table, as a file has them.
fn through(table: &[u16; 65536], words: &[u16], to: &mut [u8]) {
    for (o, &v) in to.as_chunks_mut::<2>().0.iter_mut().zip(words) {
        *o = table[usize::from(v)].to_le_bytes();
    }
}

/// A line of four channels' halves side by side, through the table.
fn store_four(px: &mut [u8], [r, g, b]: [&[u16]; 3], a: &[u16], t: &[u16; 65536]) {
    let px = px.as_chunks_mut::<8>().0.iter_mut();
    for ((((o, &r), &g), &b), &a) in px.zip(r).zip(g).zip(b).zip(a) {
        *o = (u64::from(t[usize::from(r)])
            | u64::from(t[usize::from(g)]) << 16
            | u64::from(t[usize::from(b)]) << 32
            | u64::from(t[usize::from(a)]) << 48)
            .to_le_bytes();
    }
}
