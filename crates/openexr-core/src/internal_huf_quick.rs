// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! `fasthuf_decode` (src/lib/OpenEXRCore/internal_huf.c:1597-1819 @ v3.5.5) for streams with
//! nothing wrong with them (no upstream counterpart: speed only, docs/improvements.md, I-42):
//! up to two values a table lookup, and no branch on what a code is.
//!
//! A stream says what its values are; how far a decoder has read ahead matters only for the
//! error of one that is damaged. So this decoder keeps its own place in the bits, and as soon as
//! anything is not as it should be, a bit left at the end included, it gives up: the port of
//! upstream's decoder then starts the stream again and finds upstream's error.

use crate::internal_huf::{FastHufDecoder, MAX_CODE_LEN};

/// The bits of the first table's index, upstream's `TABLE_LOOKUP_BITS`.
const FIRST_BITS: usize = 12;
/// The bits of the second table's index: longer codes are searched for.
const SECOND_BITS: usize = 16;
/// The bits [`peek`] always has.
const PEEK_BITS: usize = 57;

/// What a table knows of the codes at the front of the bits: the bits they take (the low 6 bits)
/// and how many values they are (the high 2), or 0 when it can't tell or when it is a run.
fn step(len: usize, values: usize) -> u8 {
    (len | values << 6) as u8
}

/// The tables, and the place in the stream.
pub(crate) struct QuickHuf {
    /// The [`step`]s of the codes the first table knows, by the first [`FIRST_BITS`] bits, then
    /// those of longer codes, by the first [`SECOND_BITS`]. (Longer codes are smaller numbers,
    /// so the second part ends where the first one's codes begin.)
    steps: Vec<u8>,
    /// The two values of a step of the first part; empty when all steps are of one value.
    pairs: Vec<u32>,
    /// The first bit of the stream in the input, its length in bits, and the bits read.
    start: usize,
    bits: u64,
    at: u64,
    /// The values decoded.
    pub(crate) have: usize,
}

/// 64 bits of `input` from bit `at`, at least the first [`PEEK_BITS`] of them the input's (0
/// past its end).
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

/// 128 bits of `input` from byte `from`, as two words; `None` near its end.
#[inline(always)]
fn two_words(input: &[u8], from: usize) -> Option<(u64, u64)> {
    let b = u128::from_be_bytes(*input.get(from..)?.first_chunk()?);
    Some(((b >> 64) as u64, b as u64))
}

/// The 64 bits from bit `at` (less than 64) of `words`.
#[inline(always)]
fn from_bit(words: (u64, u64), at: u64) -> u64 {
    words.0 << at | words.1 >> 1 >> (63 - at)
}

impl QuickHuf {
    /// The tables of `fhd`, for the `bits` bits of the input from byte `start`; `None` when
    /// its codes are not ones a file has.
    pub(crate) fn new(fhd: &FastHufDecoder, start: usize, bits: u64) -> Option<QuickHuf> {
        let longest = usize::from(fhd.max_code_length);
        let count = fhd.num_symbols as usize;
        if count == 0 || count > 1 << 16 || longest > PEEK_BITS {
            return None;
        }
        // the symbol of a code of `len` bits at the front of `buffer`
        let symbol = |buffer: u64, len: usize| {
            let id = fhd.lj_offset[len].wrapping_add(buffer >> (64 - len));
            (id < count as u64).then(|| fhd.id_to_symbol[id as usize])
        };
        let run = fhd.rle_symbol as u32;
        let table: &[i32; 1 << FIRST_BITS] = fhd.table_symbol[..].try_into().ok()?;
        let lens: &[u8; 1 << FIRST_BITS] = fhd.table_code_len[..].try_into().ok()?;
        // the first index whose bits are `base` or more
        let above = |base: u64, bits: usize| {
            let low = 64 - bits;
            (base >> low) as usize + usize::from(base & ((1 << low) - 1) != 0)
        };
        let longer = above(fhd.table_min, FIRST_BITS);

        let mut steps = vec![0; (1 << FIRST_BITS) + (longer << (SECOND_BITS - FIRST_BITS))];
        let (short, long) = steps.split_at_mut(1 << FIRST_BITS);
        let mut two = 0;
        for i in longer..1 << FIRST_BITS {
            let (a, la) = (table[i] as u32, usize::from(lens[i]));
            if la == 0 || a == run {
                continue;
            }
            if symbol((i as u64) << (64 - FIRST_BITS), la) != Some(a) {
                return None;
            }
            // the next code, when all of it is in the index too
            let next = (i << la) % (1 << FIRST_BITS);
            let (b, lb) = (table[next] as u32, usize::from(lens[next]));
            let both = next >= longer && lb > 0 && la + lb <= FIRST_BITS && b != run;
            two += usize::from(both);
            short[i] = if both { step(la + lb, 2) } else { step(la, 1) };
        }
        // (a code of `n` bits is about one in 2^n: this is how often two are found)
        let mut pairs = Vec::new();
        if two >= 1 << (FIRST_BITS - 4) {
            pairs.reserve_exact(1 << FIRST_BITS);
            pairs.extend((0..1 << FIRST_BITS).map(|i| {
                let next = (i << lens[i]) % (1 << FIRST_BITS);
                table[i] as u32 & 0xffff | (table[next] as u32) << 16
            }));
        } else {
            for (s, &len) in short.iter_mut().zip(lens) {
                *s = if *s == 0 {
                    0
                } else {
                    step(usize::from(len), 1)
                };
            }
        }

        // the place of the run symbol among the symbols
        let has_run = |c: &[u32]| c.iter().fold(false, |any, &s| any | (s == run));
        let mut blocks = fhd.id_to_symbol[..count].chunks(64);
        let run_id = blocks.position(has_run).map(|b| {
            let from = &fhd.id_to_symbol[64 * b..count];
            64 * b + from.iter().position(|&s| s == run).unwrap_or(0)
        });

        // a longer code has the first length whose codes begin at or below it
        let mut end = long.len();
        for len in FIRST_BITS + 1..=longest.min(SECOND_BITS) {
            let from = above(fhd.lj_base[len], SECOND_BITS);
            if from >= end {
                continue;
            }
            let buffer = |i: usize| (i as u64) << (64 - SECOND_BITS);
            symbol(buffer(end - 1), len)?;
            symbol(buffer(from), len)?;
            long[from..end].fill(step(len, 1));
            if let Some(id) = run_id {
                let code = (id as u64).wrapping_sub(fhd.lj_offset[len]);
                let same = SECOND_BITS - len;
                if (from as u64 >> same..=(end as u64 - 1) >> same).contains(&code) {
                    let at = (code as usize) << same;
                    long[at.max(from)..(at + (1 << same)).min(end)].fill(0);
                }
            }
            end = from;
        }
        Some(QuickHuf {
            steps,
            pairs,
            start,
            bits,
            at: 0,
            have: 0,
        })
    }

    /// Decodes until `dst` holds at least `until` values, the ones before `have` there already.
    /// `None` when there is anything wrong; with every value decoded, that is also any bit of
    /// the stream left or missing.
    pub(crate) fn decode_until(
        &mut self,
        fhd: &FastHufDecoder,
        input: &[u8],
        dst: &mut [u16],
        until: usize,
    ) -> Option<()> {
        let input = input.get(self.start..)?;
        let until = until.min(dst.len());
        let run = fhd.rle_symbol as u32;
        while self.have < until {
            if self.pairs.is_empty() {
                self.lookups::<false>(fhd, input, dst, until)?;
            } else {
                self.lookups::<true>(fhd, input, dst, until)?;
            }
            // one value, of any code; or the last ones
            if self.have >= until {
                break;
            }
            let (symbol, len) = fhd.code_at(peek(input, self.at))?;
            self.at += len as u64;
            if symbol != run {
                dst[self.have] = symbol as u16;
                self.have += 1;
                continue;
            }
            // the last value again, as many times as the next 8 bits say
            let more = (peek(input, self.at) >> 56) as usize;
            self.at += 8;
            let prev = *dst.get(self.have.checked_sub(1)?)?;
            if more == 0 {
                return None;
            }
            dst.get_mut(self.have..self.have + more)?.fill(prev);
            self.have += more;
        }
        (self.at <= self.bits && (self.have < dst.len() || self.at == self.bits)).then_some(())
    }

    /// The values up to one the tables don't know, or the last ones of `dst` or of the input;
    /// `PAIRS` when some steps are of two values.
    ///
    /// Where the next code begins depends on this one's length alone, so the loop waits for
    /// nothing else; which part of the table that is from is no branch, as nothing foretells it.
    #[inline(never)]
    fn lookups<const PAIRS: bool>(
        &mut self,
        fhd: &FastHufDecoder,
        input: &[u8],
        dst: &mut [u16],
        until: usize,
    ) -> Option<()> {
        let steps = &self.steps[..];
        let no_pairs = [0u32; 1 << FIRST_BITS];
        let pairs: &[u32; 1 << FIRST_BITS] = if PAIRS {
            self.pairs[..].try_into().ok()?
        } else {
            &no_pairs
        };
        let symbols: &[u32; 1 << 16] = fhd.id_to_symbol.first_chunk()?;
        let table_min = fhd.table_min;
        let mut offsets = [0u64; 64];
        offsets[..=MAX_CODE_LEN].copy_from_slice(&fhd.lj_offset);
        let (mut at, mut have) = (self.at, self.have);
        let mut words = two_words(input, (at >> 3) as usize);
        let mut words_at = at & !7;
        while have < until
            && let Some(to) = dst.get_mut(have..have + 8)
            && let Some(now) = words
        {
            let to: &mut [u16; 8] = to.try_into().expect("8 values");
            let mut bits = from_bit(now, at - words_at);
            let mut n = 0usize;
            let mut last = 0;
            // (four codes of 16 bits at most)
            for i in 0..4 {
                if i == 3 {
                    // the next words, from before this code: the last one's length is then all
                    // that the next bits wait for
                    words_at = at & !7;
                    words = two_words(input, (at >> 3) as usize);
                }
                let long = bits < table_min;
                let short = (bits >> (64 - FIRST_BITS)) as usize;
                let index = std::hint::select_unpredictable(
                    long,
                    (1 << FIRST_BITS) + (bits >> (64 - SECOND_BITS)) as usize,
                    short,
                );
                last = *steps.get(index)?;
                let len = u32::from(last % 64);
                // (for one code; `& 63` when there is none)
                let id = offsets[len as usize].wrapping_add(bits >> 1 >> (63 - len));
                let one = symbols[usize::from(id as u16)];
                // (n is 6 at most)
                if PAIRS {
                    let two = std::hint::select_unpredictable(long, one, pairs[short]);
                    to[n & 7] = two as u16;
                    to[(n + 1) & 7] = (two >> 16) as u16;
                } else {
                    to[n & 7] = one as u16;
                }
                n += usize::from(last >> 6);
                bits <<= len;
                at += u64::from(len);
            }
            have += n;
            if last == 0 {
                break;
            }
        }
        (self.at, self.have) = (at, have);
        Some(())
    }
}
