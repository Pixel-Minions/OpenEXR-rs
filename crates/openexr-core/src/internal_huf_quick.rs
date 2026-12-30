// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! `fasthuf_decode` (src/lib/OpenEXRCore/internal_huf.c:1597-1819 @ v3.5.5) at four places of
//! one stream at once (no upstream counterpart: speed only, docs/improvements.md, I-42 and
//! I-50).
//!
//! Where a code begins is known only once the code before it is read, so a decoder that goes
//! from code to code waits for each. Here the stream is cut into segments, and four lanes
//! ([`LANES`]) read a segment each, their lookups interleaved. A segment starts at a guessed
//! bit, most often in the middle of a code. Huffman codes put that right by themselves: after
//! some codes the wrong reading ends one where the right one does, and from there on both are
//! the same.
//!
//! So the lanes write to a scratch buffer, and [`Lanes::join`] then goes through the segments in
//! order from the start of the stream, always at a true code: it reads on into the next segment
//! until it is at a place that segment's lane has been too, and takes the lane's values from
//! there. A segment they never meet in is read from the true place instead. Nothing a lane read
//! is used before that place, and a run is never the first thing used, since it repeats the
//! value before it, which the lane may not have known.
//!
//! Anything wrong with the stream gives `None`, and the port of upstream's decoder starts again
//! from the first bit, with its values and its errors.

use crate::buffer_pool::Kept;
use crate::internal_huf::{FastHufDecoder, Ready};

/// The segments read at once.
const LANES: usize = 4;
/// The bits that index the table of code lengths.
const INDEX_BITS: usize = 12;
const INDEXES: usize = 1 << INDEX_BITS;
/// The longest code there may be: 8 bytes from any bit on hold this many.
const LONGEST: usize = 57;
/// The longest code the lanes read by themselves.
const LONGEST_QUICK: usize = 24;
/// In place of a length, for a prefix that does not tell it, or that is a run's: a lane that
/// shifts by it once and by anything else has no bits left, the sign that something was not read.
const SLOW: u16 = 63;
/// A round reads about this many values: few enough that the scratch buffer and what is read
/// stay in the processor's caches, where many threads share them.
const ROUND: usize = 1 << 16;
/// Fewer bits than this are not worth cutting.
const LEAST_BITS: u64 = 1 << 12;
/// A block of the scratch buffer with less room than this is full: a run and a batch fit.
const FULL: usize = 300;

/// The decoder of a stream, and how far it is in it.
pub(crate) struct QuickHuf {
    table: Table,
    /// The byte of the input the stream starts at, and its bits.
    start: usize,
    bits: u64,
    /// The next code, and how many values there are before it.
    next: Cursor,
}

impl QuickHuf {
    /// For the `bits` bits from byte `start` on, coded as `fhd` says; `None` when there is
    /// anything unusual about them.
    pub(crate) fn new(fhd: &FastHufDecoder, start: usize, bits: u64) -> Option<QuickHuf> {
        // (places are of 32 bits)
        (bits <= u64::from(u32::MAX)).then_some(())?;
        Some(QuickHuf {
            table: Table::new(fhd)?,
            start,
            bits,
            next: Cursor::default(),
        })
    }

    /// The values there are.
    pub(crate) fn have(&self) -> usize {
        self.next.have
    }

    /// Goes on until `dst`, always the same, holds at least `until` values, most often some more,
    /// telling `ready` now and then how many there are. `None` when there is anything wrong with
    /// the stream, up to there or a little further: `dst` then holds anything.
    pub(crate) fn decode_until(
        &mut self,
        fhd: &FastHufDecoder,
        input: &[u8],
        dst: &mut [u16],
        until: usize,
        ready: Ready<'_>,
    ) -> Option<()> {
        let bytes = self.bits.div_ceil(8) as usize;
        let lanes = Lanes {
            fhd,
            table: self.table.tables()?,
            input: input.get(self.start..)?.get(..bytes)?,
            bits: self.bits,
        };
        let next = &mut self.next;
        match self.table.batch {
            4 => lanes.rounds::<4>(next, dst, until, ready),
            _ => lanes.rounds::<3>(next, dst, until, ready),
        }
    }
}

/// The tables, one after another in one buffer, so that the loop needs one address for them:
/// each code's value; the length of the code at the front of each prefix of [`INDEX_BITS`] bits,
/// or [`SLOW`]; and for each length, what makes a code of it an index of the values.
struct Table {
    all: Kept<u16>,
    /// The codes of a batch ([`batch`]).
    batch: usize,
}

const VALUES: usize = 1 << 16;
const TABLE: usize = VALUES + INDEXES + 64;

/// A [`Table`] as the loops take it.
#[derive(Clone, Copy)]
struct Tables<'a> {
    values: &'a [u16; VALUES],
    lens: &'a [u16; INDEXES],
    firsts: &'a [u16; 64],
}

impl Table {
    /// `None` when there is anything unusual about the codes.
    fn new(fhd: &FastHufDecoder) -> Option<Table> {
        let longest = usize::from(fhd.max_code_length);
        let count = fhd.num_symbols as usize;
        if count == 0 || count > VALUES || longest > LONGEST {
            return None;
        }
        let run = fhd.rle_symbol as u32;
        // the value of the code of `len` bits at the front of `buffer`
        let value = |buffer: u64, len: usize| {
            let id = fhd.lj_offset[len].wrapping_add(buffer >> (64 - len));
            (id < count as u64).then(|| fhd.id_to_symbol[id as usize])
        };
        let shift = 64 - INDEX_BITS;
        // the first prefix whose codes are all at `base` or above
        let above = |base: u64| base.div_ceil(1 << shift) as usize;

        let mut all = Kept::<u16>::reused(TABLE);
        let (values, rest) = all.split_at_mut(VALUES);
        let (lens, firsts) = rest.split_at_mut(INDEXES);
        for (v, &s) in values.iter_mut().zip(&fhd.id_to_symbol[..count]) {
            *v = s as u16;
        }
        for (len, first) in firsts.iter_mut().enumerate() {
            *first = fhd.lj_offset.get(len).map_or(0, |&o| o as u16);
        }

        // codes of up to 12 bits: upstream's table has their lengths
        let symbols: &[i32; INDEXES] = fhd.table_symbol[..].try_into().ok()?;
        let lengths: &[u8; INDEXES] = fhd.table_code_len[..].try_into().ok()?;
        for ((to, &symbol), &len) in lens.iter_mut().zip(symbols).zip(lengths) {
            let slow = symbol as u32 == run || len == 0;
            *to = if slow { SLOW } else { u16::from(len) };
        }
        // (nothing it has below the least of those codes is meant)
        lens[..above(fhd.table_min)].fill(SLOW);
        // longer ones: `lj_base` tells them apart by their bits, longer codes being smaller, and
        // most prefixes have codes of one length only
        let has_run = |ids: &[u32]| ids.iter().fold(false, |any, &s| any | (s == run));
        let run_id = (fhd.id_to_symbol[..count].chunks(64).position(has_run)).and_then(|b| {
            let ids = &fhd.id_to_symbol[64 * b..count];
            Some(64 * b + ids.iter().position(|&s| s == run)?)
        });
        let mut bound = fhd.table_min;
        for len in INDEX_BITS + 1..=longest.min(LONGEST_QUICK) {
            let base = fhd.lj_base[len];
            if base >= bound {
                continue;
            }
            let (from, to) = (above(base), (bound >> shift) as usize);
            bound = base;
            if from >= to {
                continue;
            }
            // (their indices go up with their bits: the first and the last are the extremes)
            value((from as u64) << shift, len)?;
            value(((to as u64) << shift) - 1, len)?;
            lens[from..to].fill(len as u16);
            if let Some(id) = run_id {
                let code = (id as u64).wrapping_sub(fhd.lj_offset[len]);
                let i = (code >> (len - INDEX_BITS)) as usize;
                if code >> len == 0 && (from..to).contains(&i) {
                    lens[i] = SLOW;
                }
            }
        }
        let batch = batch(lens);
        Some(Table { all, batch })
    }

    #[inline(always)]
    fn tables(&self) -> Option<Tables<'_>> {
        let (values, rest) = self.all.split_first_chunk()?;
        let (lens, rest) = rest.split_first_chunk()?;
        Some(Tables {
            values,
            lens,
            firsts: rest.first_chunk()?,
        })
    }
}

/// How many codes to read between refills, 3 or 4: at most 56 bits are there to read, and a batch
/// that needs more, or has a [`SLOW`] code, is read again code by code. Four unless that comes up
/// too often, taking each prefix as likely as another (as the codes' lengths say they are).
fn batch(lens: &[u16]) -> usize {
    // (4096ths, then their products)
    let mut count = [0u64; LONGEST_QUICK + 1];
    for &len in lens {
        if let Some(c) = count.get_mut(usize::from(len)) {
            *c += 1;
        }
    }
    // the sums of the lengths of two codes, and from them those of three and of four
    let mut two = [0u64; 2 * LONGEST_QUICK + 1];
    for (a, &m) in count.iter().enumerate() {
        for (to, &n) in two[a..].iter_mut().zip(&count) {
            *to += m * n;
        }
    }
    let up_to = |bits: usize, counts: &[u64]| -> f64 {
        let fits = |a: usize| -> u64 { counts.iter().take((bits + 1).saturating_sub(a)).sum() };
        two.iter()
            .enumerate()
            .map(|(a, &m)| m as f64 * fits(a) as f64)
            .sum()
    };
    let one = INDEXES as f64;
    let three = 1.0 - up_to(56, &count) / one.powi(3);
    let four = 1.0 - up_to(56, &two) / one.powi(4);
    // (measured: what a batch costs besides its codes, and what reading one again does)
    let cost = |over: f64, codes: f64| (26.0 + over * 1000.0) / codes;
    if cost(four, 4.0) <= cost(three, 3.0) {
        4
    } else {
        3
    }
}

impl Tables<'_> {
    /// The value of the code at the front of `buf`, which is shifted out.
    #[inline(always)]
    fn next(self, buf: &mut u64) -> u16 {
        let len = self.lens[(*buf >> (64 - INDEX_BITS)) as usize];
        let len = u32::from(len) & 63;
        let code = *buf >> (len.wrapping_neg() & 63);
        *buf <<= len;
        let id = self.firsts[len as usize].wrapping_add(code as u16);
        self.values[usize::from(id)]
    }
}

/// A place in the stream, and how many values there are before it.
#[derive(Clone, Copy, Debug, Default)]
struct Cursor {
    at: u64,
    have: usize,
}

/// The bits from `at` on, at least [`LONGEST`] of them; zeros after the end.
#[inline(always)]
fn peek(input: &[u8], at: u64) -> u64 {
    let from = (at >> 3) as usize;
    let word = match input.get(from..from + 8) {
        Some(b) => u64::from_be_bytes(b.try_into().expect("8 bytes")),
        None => {
            let mut b = [0u8; 8];
            let left = input.get(from..).unwrap_or(&[]);
            b[..left.len()].copy_from_slice(left);
            u64::from_be_bytes(b)
        }
    };
    word << (at & 7)
}

/// Where a lane is: the bits not read yet, of the 8 bytes at `pos`, with a 1 after the last.
/// The zeros after that 1 tell how many are read, and `buf` is 0 when it was shifted out, so
/// when more were read than there were.
#[derive(Clone, Copy)]
struct Bits {
    buf: u64,
    pos: u32,
}

impl Bits {
    #[inline(always)]
    fn at(input: &[u8], at: u64) -> Bits {
        Bits {
            buf: (peek(input, at & !7) | 1) << (at & 7),
            pos: (at >> 3) as u32,
        }
    }

    #[inline(always)]
    fn place(self) -> u64 {
        u64::from(self.pos) * 8 + u64::from(self.buf.trailing_zeros())
    }

    /// The same place with at least 56 bits to read; `None` near the end of `input`.
    #[inline(always)]
    fn refilled(self, input: &[u8]) -> Option<Bits> {
        let read = self.buf.trailing_zeros();
        let pos = self.pos + (read >> 3);
        let bytes = input.get(pos as usize..pos as usize + 8)?;
        let word = u64::from_be_bytes(bytes.try_into().expect("8 bytes"));
        Some(Bits {
            buf: (word | 1) << (read & 7),
            pos,
        })
    }
}

/// A part of the stream that starts at a guessed bit.
struct Segment {
    guess: u64,
    /// Where its lane stopped.
    end: u64,
    /// Its values: the first and the last of their [`Part`]s.
    parts: Option<(usize, usize)>,
}

/// Values of a segment, in one block of the scratch buffer, and the part after them.
struct Part {
    from: usize,
    count: usize,
    next: Option<usize>,
}

/// What a lane writes to, and what it is at.
struct Lane<'s> {
    /// The lane has a segment, not at its end.
    live: bool,
    segment: usize,
    /// Its input ends here, a little after the segment.
    stop: usize,
    /// The block of the scratch buffer, its index, and where this segment's values start in it.
    out: &'s mut [u16],
    block: usize,
    from: usize,
    /// The end of the values.
    have: usize,
}

/// What the lanes read, and where it is.
struct Ahead {
    segments: Vec<Segment>,
    parts: Vec<Part>,
}

/// The size of the blocks of the scratch buffer, and their number, for a stream of `values`: room
/// for a round's and a quarter more, with a block for each lane to be at.
const fn blocks(values: usize) -> (usize, usize) {
    let most = ROUND + ROUND / 4;
    let values = if values < most { values } else { most };
    let size = values / 16;
    let size = if size < 2048 { 2048 } else { size };
    (size, values / (size - FULL) + LANES + 1)
}

/// The buffers of a stream of any length, in bytes: the scratch buffer's, and the tables'.
pub(crate) const MEMORY: [u64; 2] = {
    let (size, count) = blocks(usize::MAX);
    [2 * (size * count) as u64, 2 * TABLE as u64]
};

struct Lanes<'a> {
    fhd: &'a FastHufDecoder,
    table: Tables<'a>,
    input: &'a [u8],
    /// The bits of the stream.
    bits: u64,
}

/// `$body` for each lane, with `$j` a constant.
macro_rules! each {
    ($j:ident, $body:block) => {{
        const $j: usize = 0;
        $body
    }
    {
        const $j: usize = 1;
        $body
    }
    {
        const $j: usize = 2;
        $body
    }
    {
        const $j: usize = 3;
        $body
    }};
}

impl Lanes<'_> {
    /// Batches of `N` codes of every lane, until one has a batch it cannot read, is at its end or
    /// out of room: which one. The batch at hand is then not read, for any of them.
    #[inline(always)]
    fn together<const N: usize>(
        &self,
        bits: &mut [Bits; LANES],
        lanes: &mut [Lane; LANES],
    ) -> usize {
        let input: [&[u8]; LANES] = std::array::from_fn(|j| &self.input[..lanes[j].stop]);
        // (one count for all lanes)
        let outs = lanes
            .each_mut()
            .map(|l| l.out[l.have..].as_chunks_mut::<N>().0);
        let mut odd = 0;
        for j in 1..LANES {
            if outs[j].len() < outs[odd].len() {
                odd = j;
            }
        }
        let batches = outs[odd].len();
        let [o0, o1, o2, o3] = outs.map(|o| &mut o[..batches]);
        let table = self.table;
        let mut now = *bits;
        let mut done = 0;
        'batches: while done < batches {
            let mut next = now;
            each!(J, {
                match now[J].refilled(input[J]) {
                    Some(b) => next[J] = b,
                    None => {
                        odd = J;
                        break 'batches;
                    }
                }
            });
            for i in 0..N {
                o0[done][i] = table.next(&mut next[0].buf);
                o1[done][i] = table.next(&mut next[1].buf);
                o2[done][i] = table.next(&mut next[2].buf);
                o3[done][i] = table.next(&mut next[3].buf);
            }
            each!(J, {
                if next[J].buf == 0 {
                    odd = J;
                    break 'batches;
                }
            });
            now = next;
            done += 1;
        }
        *bits = now;
        for l in lanes {
            l.have += done * N;
        }
        odd
    }

    /// Codes from `c` on up to a little after byte `stop`, one batch at a time, while there is
    /// room in `out` for a batch.
    #[inline(always)]
    fn alone<const N: usize>(&self, c: &mut Cursor, stop: usize, out: &mut [u16]) -> Option<()> {
        let input = &self.input[..stop.min(self.input.len())];
        loop {
            let mut now = Bits::at(input, c.at);
            let mut have = c.have;
            let again = loop {
                let Some(mut next) = now.refilled(input) else {
                    break false;
                };
                let Some(to) = out.get_mut(have..).and_then(|o| o.first_chunk_mut::<N>()) else {
                    break false;
                };
                for to in to {
                    *to = self.table.next(&mut next.buf);
                }
                if next.buf == 0 {
                    break true;
                }
                now = next;
                have += N;
            };
            *c = Cursor {
                at: now.place(),
                have,
            };
            if !again {
                return Some(());
            }
            self.few::<N>(c, out)?;
        }
    }

    /// The codes of a batch one by one, up to a [`SLOW`] one: `None` when there is something wrong.
    #[inline(always)]
    fn few<const N: usize>(&self, c: &mut Cursor, out: &mut [u16]) -> Option<()> {
        for _ in 0..N {
            if self.code(c, out)? {
                break;
            }
        }
        Some(())
    }

    /// One code: whether it was a [`SLOW`] one.
    #[inline(always)]
    fn code(&self, c: &mut Cursor, out: &mut [u16]) -> Option<bool> {
        let mut buf = peek(self.input, c.at);
        let len = self.table.lens[(buf >> (64 - INDEX_BITS)) as usize];
        if len == SLOW {
            self.slow_code(c, out)?;
            return Some(true);
        }
        *out.get_mut(c.have)? = self.table.next(&mut buf);
        c.at += u64::from(len);
        c.have += 1;
        Some(false)
    }

    /// One code of any kind, as the port of upstream's decoder reads it.
    #[inline(never)]
    fn slow_code(&self, c: &mut Cursor, out: &mut [u16]) -> Option<()> {
        let (symbol, len) = self.fhd.code_at(peek(self.input, c.at))?;
        let at = c.at + len as u64;
        if symbol != self.fhd.rle_symbol as u32 {
            *out.get_mut(c.have)? = symbol as u16;
            *c = Cursor {
                at,
                have: c.have + 1,
            };
            return Some(());
        }
        let count = (peek(self.input, at) >> 56) as usize;
        let value = *out.get(c.have.checked_sub(1)?)?;
        if count == 0 {
            return None;
        }
        out.get_mut(c.have..c.have + count)?.fill(value);
        *c = Cursor {
            at: at + 8,
            have: c.have + count,
        };
        Some(())
    }

    fn value_at(&self, at: u64) -> bool {
        let code = self.fhd.code_at(peek(self.input, at));
        code.is_some_and(|(symbol, _)| symbol != self.fhd.rle_symbol as u32)
    }

    /// [`QuickHuf::decode_until`], from `a` on, in rounds of about [`ROUND`] values.
    #[inline(always)]
    fn rounds<const N: usize>(
        &self,
        a: &mut Cursor,
        dst: &mut [u16],
        until: usize,
        ready: Ready<'_>,
    ) -> Option<()> {
        let until = until.min(dst.len());
        let (size, count) = blocks(dst.len());
        let mut scratch = Kept::<u16>::none();
        // (as if every value took as many bits)
        let step = self.bits * ROUND as u64 / (dst.len() as u64).max(1);
        let step = step.max(LEAST_BITS);
        while a.have < until {
            let left = self.bits.checked_sub(a.at)?;
            if left <= LEAST_BITS {
                self.alone::<N>(a, self.input.len(), dst)?;
                while a.have < dst.len() {
                    self.code(a, dst)?;
                }
                break;
            }
            let to = if left < step + step / 2 {
                self.bits
            } else {
                a.at + step
            };
            if scratch.is_empty() {
                scratch = Kept::reused(size * count);
            }
            let ahead = self.ahead::<N>(a.at, to, &mut scratch, size);
            self.join::<N>(&ahead, a, &mut scratch, dst)?;
            ready(dst, a.have);
        }
        // (every bit read, once every value is)
        (a.have < dst.len() || a.at == self.bits).then_some(())
    }

    /// The bits from `from`, a true code's place, to `to`, cut into segments, each read from its
    /// guessed start to a little after its end, into blocks of `size` values.
    #[inline(always)]
    fn ahead<const N: usize>(&self, from: u64, to: u64, scratch: &mut [u16], size: usize) -> Ahead {
        let mut free = scratch.chunks_exact_mut(size).enumerate();
        let mut segments: Vec<Segment> = Vec::with_capacity(64);
        let mut parts: Vec<Part> = Vec::with_capacity(128);
        let mut bits = [Bits { buf: 1, pos: 0 }; LANES];
        let mut lanes: [Lane; LANES] = std::array::from_fn(|_| {
            let (block, out) = free.next().unwrap_or_default();
            Lane {
                live: false,
                segment: 0,
                stop: 0,
                out,
                block,
                from: 1,
                have: 1,
            }
        });

        // The next segment, for a lane at the end of one. They get shorter, so that the lanes
        // come to an end at about the same time.
        let least = ((to - from) / 32).max(2048);
        let mut next = from;
        let mut start = |l: &mut Lane, segments: &mut Vec<Segment>| -> Option<Bits> {
            // (the value before the first is not known: a run there gives zeros nothing uses)
            let left = to - next;
            l.live = left > 0 && l.have < l.out.len();
            if !l.live {
                return None;
            }
            *l.out.get_mut(l.have - 1)? = 0;
            let guess = next;
            let most = (left / 8).max(least);
            next = if left < most + most / 2 {
                to
            } else {
                guess + most
            };
            // (no batch goes past the last bit)
            l.stop = ((next >> 3) as usize + 8).min(self.input.len() - 1);
            l.from = l.have;
            l.segment = segments.len();
            segments.push(Segment {
                guess,
                end: guess,
                parts: None,
            });
            Some(Bits::at(self.input, guess))
        };
        // The lane's values since `from` are a part of its segment.
        let mut keep = |l: &Lane, segments: &mut [Segment]| {
            let i = parts.len();
            parts.push(Part {
                from: l.block * size + l.from,
                count: l.have - l.from,
                next: None,
            });
            let s = &mut segments[l.segment];
            let first = match s.parts {
                Some((first, last)) => {
                    parts[last].next = Some(i);
                    first
                }
                None => i,
            };
            s.parts = Some((first, i));
        };

        for (l, b) in lanes.iter_mut().zip(&mut bits) {
            *b = start(l, &mut segments).unwrap_or(*b);
        }
        let mut j = 0;
        while let Some(live) = (j..j + LANES).map(|j| j % LANES).find(|&j| lanes[j].live) {
            // once a lane has nothing left to read, the others are finished one after another
            let all = lanes.iter().all(|l| l.live);
            j = if all {
                self.together::<N>(&mut bits, &mut lanes)
            } else {
                live
            };
            let l = &mut lanes[j];
            let mut c = Cursor {
                at: bits[j].place(),
                have: l.have,
            };
            let mut more = all || self.alone::<N>(&mut c, l.stop, l.out).is_some();
            l.have = c.have;
            more &= (c.at >> 3) as usize + 8 <= l.stop;
            if l.out.len() - l.have < FULL {
                keep(l, &mut segments);
                l.from = l.have;
                if let Some((block, out)) = free.next() {
                    out[0] = l.out[l.have - 1];
                    (l.out, l.block, l.from, l.have) = (out, block, 1, 1);
                    c.have = 1;
                } else {
                    more = false;
                }
            }
            if more {
                let mut after = c;
                more = self.few::<N>(&mut after, l.out).is_some() && after.at <= self.bits;
                if more {
                    c = after;
                }
            }
            l.have = c.have;
            bits[j] = Bits::at(self.input, c.at);
            if !more {
                segments[l.segment].end = c.at;
                keep(l, &mut segments);
                // (room for the value before the next segment's)
                l.have += 1;
                bits[j] = start(l, &mut segments).unwrap_or(bits[j]);
            }
        }
        Ahead { segments, parts }
    }

    /// The values from `a` on: the lanes' from where each is right.
    #[inline(always)]
    fn join<const N: usize>(
        &self,
        ahead: &Ahead,
        a: &mut Cursor,
        scratch: &mut [u16],
        dst: &mut [u16],
    ) -> Option<()> {
        for s in &ahead.segments {
            if a.at < s.guess {
                // (the segment before was not read to its end)
                self.alone::<N>(a, (s.guess >> 3) as usize + 8, dst)?;
            }
            let Some((first, _)) = s.parts else { continue };
            let mut part = &ahead.parts[first];
            // both readings, the one behind first, until they are at one place, before a value
            let values = &mut scratch[part.from - 1..][..part.count + 1];
            let mut b = Cursor {
                at: s.guess,
                have: 1,
            };
            let met = loop {
                if b.at >= s.end {
                    break false;
                }
                if a.at == b.at && self.value_at(a.at) {
                    break true;
                }
                let both = a.at == b.at;
                if a.at <= b.at {
                    self.code(a, dst)?;
                }
                if (both || a.at > b.at) && self.code(&mut b, values).is_none() {
                    break false;
                }
            };
            if !met {
                continue;
            }
            let mut skip = b.have - 1;
            loop {
                let values = &scratch[part.from + skip..part.from + part.count];
                dst.get_mut(a.have..)?
                    .get_mut(..values.len())?
                    .copy_from_slice(values);
                a.have += values.len();
                skip = 0;
                match part.next {
                    Some(next) => part = &ahead.parts[next],
                    None => break,
                }
            }
            a.at = s.end;
        }
        Some(())
    }
}
