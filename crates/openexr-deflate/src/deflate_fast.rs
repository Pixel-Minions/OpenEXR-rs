// SPDX-License-Identifier: MIT
// Copyright 2016 Eric Biggers
// Copyright 2026 Parker Loflin

//! The fast compressor ([`Compressor::new_fast`]): level 1 of libdeflate as its pull request
//! #501 rewrites it (<https://github.com/ebiggers/libdeflate/pull/501>, by Parker Loflin, at
//! commit c1e6052572c0601e51510c8d6f24158055b84a0e: `lib/deflate_compress.c`, named "#501"
//! below). OpenEXR 3.5.5 has no such level, so nothing uses this unless asked to (D-34);
//! `Compressor::new` gives libdeflate 1.26's levels, byte for byte. The streams are ordinary
//! ones, which any inflater reads.
//!
//! The streams are the ones #501 writes. Three things are done otherwise, and change no byte:
//!
//! - A hash bucket holds the low 16 bits of a position in the input, where #501's holds those
//!   of its address: only differences of the two are used.
//! - Every input starts with its tables reset. #501 compresses inputs of up to 1024 bytes
//!   from copies laid one after another, to spare most resets, with the output of a reset.
//! - The runs of literals that are skipped are listed apart, not in the space of their
//!   tokens, and the tokens are 32-bit words.
//!
//! The tokens are written by `write_tokens_avx2.rs` where the CPU has AVX2; the loop here
//! writes the same bits.

use super::*;

#[cfg(target_arch = "x86_64")]
#[path = "write_tokens_avx2.rs"]
mod write_tokens_avx2;

/// `FAST_HASH_ORDER` (#501, line 105): log2 of the number of hash table buckets.
const FAST_HASH_ORDER: u32 = 14;
/// `FAST_SMALL_MAX` (#501, line 124): an input of at most this many bytes is compressed one
/// position at a time, also with 3-byte matches, and lazily.
const FAST_SMALL_MAX: usize = 128;
/// `FAST_HASH3_ORDER` (#501, line 125): log2 of the buckets of the 3-byte matches' table.
const FAST_HASH3_ORDER: u32 = 11;
/// `FAST_LAZY_LEN` (#501, line 126): a small input's match shorter than this is compared with
/// the next position's.
const FAST_LAZY_LEN: usize = 8;
/// `FAST_SKIP_AFTER` (#501, line 133): after this many bytes without a match, only 2 of every
/// `FAST_SKIP_LEN` + 2 positions are tried until the next match.
const FAST_SKIP_AFTER: isize = 2048;
/// `FAST_SKIP_LEN` (#501, line 134).
const FAST_SKIP_LEN: usize = 128;
/// `FAST_MIN_REMAINING` (#501, line 3054): the fewest bytes that must remain for an iteration
/// of the main loop.
const FAST_MIN_REMAINING: usize = 16;

// A block is recorded as 32-bit tokens (#501, lines 137-155). Each holds two indices into the
// block's codeword table, and the extra bits of a match's offset:
//   bits 0-9:   a literal, TOK_LEN_BASE + match length, or TOK_NONE
//   bits 10-22: the extra offset bits
//   bits 23-31: a literal, TOK_OFF_BASE + offset slot, or TOK_NONE
// So the same branch-free code outputs two literals, one literal, or a match.
const TOK_OFF_BASE: usize = DEFLATE_END_OF_BLOCK + 1;
const TOK_NONE: usize = TOK_OFF_BASE + DEFLATE_NUM_OFFSET_SYMS;
const TOK_LEN_BASE: usize = TOK_NONE + 1 - DEFLATE_MIN_MATCH_LEN;
const TOK_X_SHIFT: u32 = 10;
const TOK_B_SHIFT: u32 = 23;
/// The entries `TOK_X_SHIFT` bits index: #501's table has the `TOK_TABLE_SIZE` it uses.
const TOK_TABLE_SIZE: usize = 1 << TOK_X_SHIFT;
const _: () = assert!(TOK_LEN_BASE + DEFLATE_MAX_MATCH_LEN < TOK_TABLE_SIZE);

/// `FAST_TOKENS_MAX` (#501, line 168): the most tokens a block can need, one per 2 bytes, plus
/// slack.
const FAST_TOKENS_MAX: usize =
    (FAST_SOFT_MAX_BLOCK_LENGTH + MIN_BLOCK_LENGTH + DEFLATE_MAX_MATCH_LEN) / 2 + 512;

/// The fast parser's data (`c->p.f` of #501, lines 678-708).
pub(super) struct Fast {
    /// Hash table: the low 16 bits of positions.
    hash_tab: [u16; 1 << FAST_HASH_ORDER],
    /// The same for 3-byte sequences, for small inputs.
    hash3_tab: [u16; 1 << FAST_HASH3_ORDER],
    /// The main loop's counts of the current block's symbols, beside the other arrays it
    /// uses, so that one register reaches them all.
    litlen: [u32; DEFLATE_NUM_LITLEN_SYMS],
    offset: [u32; DEFLATE_NUM_OFFSET_SYMS],
    /// Matches and literals chosen for the current block.
    tokens: [u32; FAST_TOKENS_MAX],
    num_tokens: usize,
    /// The skipped runs of `FAST_SKIP_LEN` literals of the current block, whose tokens are
    /// not written yet: where those go, and where the literals are.
    runs: Vec<(u32, usize)>,
    /// Small inputs: the litlen symbols used, as bits.
    used_map: [u64; DEFLATE_NUM_LITLEN_SYMS.div_ceil(64)],
    /// Whether no dynamic codes were built for the block being flushed (`c->no_dynamic`).
    pub(super) no_dynamic: bool,
    /// The codeword table that tokens index (`c->o.tok`): an entry is a codeword (bits 0-23)
    /// and its bit count (bits 24-31). An offset slot's bit count includes the extra bits,
    /// whose shift is in bits 16-23.
    table: [u32; TOK_TABLE_SIZE],
}

/// `deflate_offset_slot_token` (#501, lines 2835-2856): what a match's token adds to its length
/// and its offset, by offset slot (32 entries, so that no index needs a check).
const OFFSET_SLOT_TOKEN: [u32; DEFLATE_NUM_OFFSET_SYMS] = {
    let mut t = [0; DEFLATE_NUM_OFFSET_SYMS];
    let mut slot = 0;
    while slot < DEFLATE_OFFSET_SLOT_BASE.len() {
        t[slot] = (((TOK_OFF_BASE + slot) as u32) << TOK_B_SHIFT) + TOK_LEN_BASE as u32
            - (DEFLATE_OFFSET_SLOT_BASE[slot] << TOK_X_SHIFT);
        slot += 1;
    }
    t
};

/// `deflate_tally_match_token` (#501, lines 2858-2870): the match's offset symbol counted (not
/// its length), and its token.
#[inline]
fn match_token(offsets: &mut [u32; DEFLATE_NUM_OFFSET_SYMS], length: usize, offset: u32) -> u32 {
    // `deflate_get_offset_slot`, with an index that is seen to fit its table
    let n = 256u32.wrapping_sub(offset) >> 29;
    let slot = u32::from(DEFLATE_OFFSET_SLOT[((offset - 1) >> n) as u8 as usize]) + (n << 1);
    let slot = slot as usize & (DEFLATE_NUM_OFFSET_SYMS - 1);
    offsets[slot] += 1;
    (length as u32)
        .wrapping_add(offset << TOK_X_SHIFT)
        .wrapping_add(OFFSET_SLOT_TOKEN[slot])
}

/// `TOK_ONE` (#501, line 155): the token of a single item.
#[inline]
const fn tok_one(item: usize) -> u32 {
    item as u32 | ((TOK_NONE as u32) << TOK_B_SHIFT)
}

/// `lz_hash`: the bucket, of 2^`order`, of a sequence.
#[inline]
const fn hash(seq: u32, order: u32) -> usize {
    (seq.wrapping_mul(0x1E35A7BD) >> (32 - order)) as usize
}

#[inline]
fn hash4(seq: u64) -> usize {
    hash(seq as u32, FAST_HASH_ORDER)
}

#[inline]
fn le32(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().expect("4 bytes"))
}

#[inline]
fn le64(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().expect("8 bytes"))
}

/// The match candidate a bucket gives for `pos`: the position 1 to 32768 before it with the
/// bucket's low 15 bits. A bucket holds an earlier position, or the input's first, so the
/// candidate never precedes the input. As #501 has it, minus the distance is
/// `(bucket - pos) | ~32767`: a few steps fewer than the distance, before a load that the
/// loop's hardest branch waits for.
#[inline]
fn candidate(pos: u32, bucket: u16) -> u32 {
    let neg = u32::from(bucket).wrapping_sub(pos) | !(DEFLATE_MAX_MATCH_OFFSET as u32 - 1);
    pos.wrapping_add(neg)
}

/// `deflate_flog2f` (#501, lines 3155-3161): f * log2(f) * 256, with log2 interpolated between
/// powers of 2 (f >= 1).
fn flog2f(f: u32) -> u32 {
    let b = f.ilog2();
    f.wrapping_mul(
        (b << 8)
            .wrapping_add(f.wrapping_shl(8) >> b)
            .wrapping_sub(256),
    )
}

/// `deflate_fastest_extend` (#501, lines 3240-3255): the length of the match at `m` for `p`,
/// of at least `len` bytes.
#[inline]
fn extend(data: &[u8], p: usize, m: usize, mut len: usize, max_len: usize) -> usize {
    while len + 8 <= max_len {
        let x = le64(data, m + len) ^ le64(data, p + len);
        if x != 0 {
            return len + (x.trailing_zeros() >> 3) as usize;
        }
        len += 8;
    }
    while len < max_len && data[m + len] == data[p + len] {
        len += 1;
    }
    len
}

/// The comparison of a match of 8 bytes or more (#501, lines 3553-3656): its length, and the
/// 8 bytes after it, or `None` when there aren't 8 left (the main loop is about to stop).
#[inline]
fn extend_long(data: &[u8], base: usize, m: usize) -> (usize, Option<u64>) {
    // Compare bytes 8-39, where most long matches end, 8 at a time without length checks if
    // the input is long enough; then 8 at a time while 8 fit, then 1 at a time.
    let mut len = 8;
    if let (Some(b), Some(c)) = (data.get(base..base + 55), data.get(m..m + 40)) {
        while len < 40 {
            let w0 = le64(b, len);
            let x = w0 ^ le64(c, len);
            if x != 0 {
                // The next bytes come from a word whose address doesn't depend on the length:
                // the word that differs, or the one 4 bytes later.
                let bit = x.trailing_zeros();
                let w4 = le64(b, len + 4);
                let w = w0 ^ ((w0 ^ w4) & 0u64.wrapping_sub(u64::from(bit >> 5)));
                return (len + (bit >> 3) as usize, Some(w >> (bit & 24)));
            }
            len += 8;
        }
    }
    let max_len = (data.len() - base).min(DEFLATE_MAX_MATCH_LEN);
    let len = extend(data, base, m, len, max_len);
    let end = base + len;
    (len, (end + 8 <= data.len()).then(|| le64(data, end)))
}

impl Fast {
    pub(super) fn new() -> Box<Fast> {
        Box::new(Fast {
            hash_tab: [0; 1 << FAST_HASH_ORDER],
            hash3_tab: [0; 1 << FAST_HASH3_ORDER],
            litlen: [0; DEFLATE_NUM_LITLEN_SYMS],
            offset: [0; DEFLATE_NUM_OFFSET_SYMS],
            tokens: [0; FAST_TOKENS_MAX],
            num_tokens: 0,
            runs: Vec::new(),
            used_map: [0; DEFLATE_NUM_LITLEN_SYMS.div_ceil(64)],
            no_dynamic: false,
            table: [0; TOK_TABLE_SIZE],
        })
    }

    #[inline]
    fn push(&mut self, token: u32) {
        self.tokens[self.num_tokens] = token;
        self.num_tokens += 1;
    }

    /// `FAST_LITERAL` (#501, lines 3146-3153).
    #[inline]
    fn literal(&mut self, freqs: &mut Freqs, lit: u8) {
        freqs.litlen[lit as usize] += 1;
        self.push(tok_one(lit as usize));
    }

    /// `FAST_NOTE` (#501, lines 3268-3269): the symbol is used.
    #[inline]
    fn note(&mut self, sym: usize) {
        self.used_map[sym / 64] |= 1 << (sym % 64);
    }

    /// `deflate_static_surely_best` (#501, lines 3163-3235), for a small block: whether, by an
    /// estimate from its symbol frequencies, outputting it with the static codes or
    /// uncompressed is sure to be cheaper than with codes of its own, so that those needn't
    /// be built. The estimate is the entropy plus a header cost, less a margin of 32 bits.
    fn static_surely_best(
        &mut self,
        freqs: &Freqs,
        static_codes: &Codes,
        first: u8,
        block_length: u32,
    ) -> bool {
        // Bits with the static codes; extra bits; symbol counts; gaps
        let (mut stat, mut extra, mut num_lit, mut num_off) = (3u32, 0u32, 0u32, 0u32);
        let (mut used_off, mut gaps) = (0u32, 0u32);
        // The sum of f * log2(f) * 256 over the used symbols
        let mut sum = 0u32;
        // The symbol that would follow the last one without a gap
        let mut next = 0;

        // The symbols that bounded() didn't note
        self.note(first as usize);
        self.note(DEFLATE_END_OF_BLOCK);
        for (i, &map) in self.used_map.iter().enumerate() {
            let mut bits = map;
            while bits != 0 {
                let sym = 64 * i + bits.trailing_zeros() as usize;
                let f = freqs.litlen[sym];
                num_lit += f;
                sum = sum.wrapping_add(flog2f(f));
                stat += f * u32::from(static_codes.lens[sym]);
                if sym >= DEFLATE_FIRST_LEN_SYM {
                    extra += f * u32::from(DEFLATE_EXTRA_LENGTH_BITS[sym - DEFLATE_FIRST_LEN_SYM]);
                }
                gaps += u32::from(sym != next);
                next = sym + 1;
                bits &= bits - 1;
            }
        }
        for (&f, &bits) in freqs.offset.iter().zip(&DEFLATE_EXTRA_OFFSET_BITS) {
            if f != 0 {
                num_off += f;
                used_off += 1;
                sum = sum.wrapping_add(flog2f(f));
                extra += f * u32::from(bits);
            }
        }
        stat += 5 * num_off;
        let own = flog2f(num_lit)
            .wrapping_add(if num_off != 0 { flog2f(num_off) } else { 0 })
            .wrapping_add(256 * (96 + 5 * gaps + used_off))
            .wrapping_add(192 * num_lit)
            .wrapping_add(896 * num_off);
        (256 * (stat + extra).min(8 * block_length + 42)).wrapping_add(sum) <= own
    }

    /// `deflate_fastest_bounded` (#501, lines 3257-3350): compresses the bytes from `in_next`
    /// one position at a time: the end of an input, where the main loop can't look, or all of
    /// a small input. A small input also gets 3-byte matches, lazy matching after a match
    /// shorter than `FAST_LAZY_LEN`, and all of a match's positions inserted.
    fn bounded(&mut self, freqs: &mut Freqs, data: &[u8], mut in_next: usize, small: bool) {
        let in_end = data.len();
        // A match deferred from the previous position, if its length is not 0
        let (mut prev_len, mut prev_dist) = (0usize, 0usize);

        while in_end - in_next >= 4 {
            let seq = le32(data, in_next);
            let max_len = (in_end - in_next).min(DEFLATE_MAX_MATCH_LEN);
            let b = &mut self.hash_tab[hash(seq, FAST_HASH_ORDER)];
            let mut dist = in_next - candidate(in_next as u32, *b) as usize;
            let mut len = 0;

            *b = in_next as u16;
            if le32(data, in_next - dist) == seq {
                len = extend(data, in_next, in_next - dist, 4, max_len);
            }
            if small {
                let b3 = &mut self.hash3_tab[hash(seq & 0xFFFFFF, FAST_HASH3_ORDER)];
                let dist3 = in_next - candidate(in_next as u32, *b3) as usize;
                *b3 = in_next as u16;
                // The longer match; the 4-byte table's on a tie
                if (le32(data, in_next - dist3) ^ seq) << 8 == 0 {
                    let n = extend(data, in_next, in_next - dist3, 3, max_len);
                    if n > len {
                        len = n;
                        dist = dist3;
                    }
                }
            }
            // The first of the match's positions that isn't inserted yet
            let mut n = 1;
            if prev_len != 0 {
                // Take the longer match, the previous one on a tie
                if len <= prev_len {
                    in_next -= 1;
                    len = prev_len;
                    dist = prev_dist;
                    n = 2;
                } else {
                    self.note(data[in_next - 1] as usize);
                    self.literal(freqs, data[in_next - 1]);
                }
                prev_len = 0;
            } else if len == 0 {
                self.note(data[in_next] as usize);
                self.literal(freqs, data[in_next]);
                in_next += 1;
                continue;
            } else if small && len < FAST_LAZY_LEN && in_end - in_next >= 5 {
                prev_len = len;
                prev_dist = dist;
                in_next += 1;
                continue;
            }

            let sym = DEFLATE_FIRST_LEN_SYM + DEFLATE_LENGTH_SLOT[len] as usize;
            freqs.litlen[sym] += 1;
            self.note(sym);
            let token = match_token(&mut freqs.offset, len, dist as u32);
            self.push(token);
            // For a small input, insert the rest of the match
            while small && n < len && in_end - (in_next + n) >= 4 {
                let s = le32(data, in_next + n);
                let v = (in_next + n) as u16;
                self.hash_tab[hash(s, FAST_HASH_ORDER)] = v;
                self.hash3_tab[hash(s & 0xFFFFFF, FAST_HASH3_ORDER)] = v;
                n += 1;
            }
            in_next += len;
        }
        for &lit in &data[in_next..] {
            self.note(lit as usize);
            self.literal(freqs, lit);
        }
    }

    /// The main loop of `deflate_compress_fastest` (#501, lines 3440-3697), from `in_next` to
    /// `in_limit` or a little past it; returns where it stopped, and where its last match ends
    /// if it found any. Each iteration hashes and compares two positions, 8 bytes at a time, so
    /// two literals cost one hard-to-predict branch. A match of 8 or more bytes at either
    /// position is preferred, and at most a match's first 4 positions are inserted.
    ///
    /// The positions here are 32-bit ones from `origin`, a multiple of the window size at least
    /// one window back (or the input's start): that changes no bucket's distance, and spares
    /// the bounds checks a test each.
    #[inline(never)] // (its loop needs every register)
    fn main_loop(
        &mut self,
        data: &[u8],
        in_next: usize,
        in_limit: usize,
    ) -> (usize, Option<usize>) {
        let origin =
            in_next.saturating_sub(DEFLATE_MAX_MATCH_OFFSET) & !(DEFLATE_MAX_MATCH_OFFSET - 1);
        let data = &data[origin..];
        let mut in_next = (in_next - origin) as u32;
        let in_limit = (in_limit - origin) as u32;
        let mut last_match = None;
        // The hashes of in_next and in_next + 1
        let seq = le64(data, in_next as usize);
        let mut h0 = hash4(seq);
        let mut h1 = hash4(seq >> 8);
        let mut tok = self.num_tokens;

        while in_next < in_limit {
            // What an iteration reads from in_next on: at least FAST_MIN_REMAINING bytes are
            // left.
            let w: &[u8; FAST_MIN_REMAINING] = data
                [in_next as usize..in_next as usize + FAST_MIN_REMAINING]
                .try_into()
                .expect("the bytes that remain");
            let at = |i: usize| u64::from_le_bytes(w[i..i + 8].try_into().expect("8 bytes"));
            // The hashes of the next two positions
            let seq0 = at(0);
            let seq1 = at(1);
            let h2 = hash4(at(2));
            let h3 = hash4(at(3));
            let m0 = candidate(in_next, self.hash_tab[h0]);
            self.hash_tab[h0] = in_next as u16;
            let m1 = candidate(in_next + 1, self.hash_tab[h1]);
            self.hash_tab[h1] = (in_next + 1) as u16;
            let cand0 = le64(data, m0 as usize);
            let cand1 = le64(data, m1 as usize);
            let lit0 = seq0 as u8 as usize;

            // Testing first for a long match at either position, then for a short one, makes
            // each outcome cost one hard-to-predict branch.
            let (base, dist, len, seq);
            if cand0 == seq0 || cand1 == seq1 {
                if cand0 == seq0 {
                    (base, dist) = (in_next, in_next - m0);
                } else {
                    // A literal, then a match of 8 bytes or more
                    self.litlen[lit0] += 1;
                    self.tokens[tok] = tok_one(lit0);
                    tok += 1;
                    (base, dist) = (in_next + 1, in_next + 1 - m1);
                }
                let next;
                (len, next) = extend_long(data, base as usize, (base - dist) as usize);
                self.litlen[DEFLATE_FIRST_LEN_SYM + DEFLATE_LENGTH_SLOT[len] as usize] += 1;
                seq = next.unwrap_or(0);
                if len == DEFLATE_MAX_MATCH_LEN && next.is_some() {
                    // A match of the maximum length usually continues, as in a run of one
                    // byte. So point the next position's bucket at its likely match: one byte
                    // back if the bytes there repeat, else at this match's distance. The
                    // match's two insertions are skipped, because they could overwrite that
                    // bucket.
                    let end = base + len as u32;
                    let back = if seq == le64(data, end as usize - 1) {
                        1
                    } else {
                        dist
                    };
                    self.hash_tab[hash4(seq)] = (end - back) as u16;
                } else {
                    self.hash_tab[h2] = (in_next + 2) as u16;
                    self.hash_tab[h3] = (in_next + 3) as u16;
                }
            } else {
                let bit;
                if cand0 as u32 == seq0 as u32 {
                    // A match of 4 to 7 bytes
                    (base, dist) = (in_next, in_next - m0);
                    bit = (cand0 ^ seq0).trailing_zeros();
                    seq = at(4) >> (bit & 24);
                } else {
                    self.litlen[lit0] += 1;
                    if cand1 as u32 != seq1 as u32 {
                        // Two literals
                        let lit1 = seq1 as u8 as usize;
                        self.litlen[lit1] += 1;
                        self.tokens[tok] = lit0 as u32 | ((lit1 as u32) << TOK_B_SHIFT);
                        tok += 1;
                        in_next += 2;
                        h0 = h2;
                        h1 = h3;
                        continue;
                    }
                    // A counted literal, then a match of 4 to 7 bytes
                    self.tokens[tok] = tok_one(lit0);
                    tok += 1;
                    (base, dist) = (in_next + 1, in_next + 1 - m1);
                    bit = (cand1 ^ seq1).trailing_zeros();
                    seq = at(5) >> (bit & 24);
                }
                // Lengths 3 to 10 have a symbol each
                len = (bit >> 3) as usize;
                self.litlen[DEFLATE_FIRST_LEN_SYM + (len & 7) - DEFLATE_MIN_MATCH_LEN] += 1;
                // A match also inserts in_next + 2 and in_next + 3
                self.hash_tab[h2] = (in_next + 2) as u16;
                self.hash_tab[h3] = (in_next + 3) as u16;
            }
            h0 = hash4(seq);
            h1 = hash4(seq >> 8);
            self.tokens[tok] = match_token(&mut self.offset, len, dist);
            tok += 1;
            in_next = base + len as u32;
            last_match = Some(in_next);
        }
        self.num_tokens = tok;
        (
            in_next as usize + origin,
            last_match.map(|m| m as usize + origin),
        )
    }

    /// `deflate_fill_runs` (#501, lines 2107-2123): the tokens of the runs of literals that
    /// were skipped and only counted. Only a Huffman-coded block needs them.
    fn fill_runs(&mut self, data: &[u8]) {
        for &(tok, at) in &self.runs {
            let tok = tok as usize;
            for (t, l) in self.tokens[tok..tok + FAST_SKIP_LEN / 2]
                .iter_mut()
                .zip(data[at..at + FAST_SKIP_LEN].as_chunks::<2>().0)
            {
                *t = u32::from(l[0]) | (u32::from(l[1]) << TOK_B_SHIFT);
            }
        }
    }

    /// The table that the block's tokens index, for `codes` (`deflate_compute_full_len_codewords`
    /// and the start of the token output in `deflate_flush_block`, #501, lines 1999-2038 and
    /// 2398-2420).
    fn fill_table(&mut self, codes: &Codes) {
        let entry =
            |codeword: u32, nbits: u32, xshift: u32| codeword | (xshift << 16) | (nbits << 24);
        for sym in 0..DEFLATE_NUM_LITERALS {
            self.table[sym] = entry(codes.codewords_litlen[sym], codes.lens[sym].into(), 0);
        }
        for len in DEFLATE_MIN_MATCH_LEN..=DEFLATE_MAX_MATCH_LEN {
            let slot = DEFLATE_LENGTH_SLOT[len] as usize;
            let n = u32::from(codes.lens[DEFLATE_FIRST_LEN_SYM + slot]);
            let extra = len as u32 - DEFLATE_LENGTH_SLOT_BASE[slot];
            self.table[TOK_LEN_BASE + len] = entry(
                codes.codewords_litlen[DEFLATE_FIRST_LEN_SYM + slot] | (extra << n),
                n + u32::from(DEFLATE_EXTRA_LENGTH_BITS[slot]),
                0,
            );
        }
        for (slot, &extra) in DEFLATE_EXTRA_OFFSET_BITS.iter().enumerate() {
            let n = u32::from(codes.lens[LENS_OFFSET + slot]);
            self.table[TOK_OFF_BASE + slot] =
                entry(codes.codewords_offset[slot], n + u32::from(extra), n);
        }
        self.table[TOK_NONE] = 0;
    }

    /// Outputs the block's literals and matches from its tokens (`deflate_flush_block`, #501,
    /// lines 2438-2482). That the block fits was checked.
    pub(super) fn write_tokens(
        &mut self,
        os: &mut OutputBitstream<'_>,
        out_fast_end: usize,
        data: &[u8],
        codes: &Codes,
    ) {
        const _: () = assert!(can_buffer(
            MAX_LITLEN_CODEWORD_LEN
                + DEFLATE_MAX_EXTRA_LENGTH_BITS
                + MAX_OFFSET_CODEWORD_LEN
                + DEFLATE_MAX_EXTRA_OFFSET_BITS,
        ));
        self.fill_runs(data);
        self.fill_table(codes);
        let table = &self.table;
        // A token's bits and how many they are
        let bits_of = |t: u32| {
            let a = table[(t & ((1 << TOK_X_SHIFT) - 1)) as usize];
            let b = table[(t >> TOK_B_SHIFT) as usize];
            let na = a >> 24;
            let x = (t >> TOK_X_SHIFT) & ((1 << (TOK_B_SHIFT - TOK_X_SHIFT)) - 1);
            let bits = u64::from(a & 0xFFFFFF)
                | (u64::from(b & 0xFFFF) << (na & 63))
                | (u64::from(x) << ((na + ((b >> 16) & 0xFF)) & 63));
            (bits, na + (b >> 24))
        };

        let mut tokens = &self.tokens[..self.num_tokens];
        #[cfg(target_arch = "x86_64")]
        {
            let mut at = write_tokens_avx2::Position {
                pos: os.bitcount as usize,
                tail: os.bitbuf as u8,
            };
            let out = &mut os.out[os.next..];
            let done = write_tokens_avx2::write_tokens(table, tokens, out, &mut at);
            tokens = &tokens[done..];
            os.next += at.pos >> 3;
            os.bitcount = at.pos as u32 & 7;
            os.bitbuf = u64::from(at.tail);
        }
        let (mut bitbuf, mut bitcount, mut next) = (os.bitbuf, os.bitcount, os.next);
        let mut done = 0;
        {
            let out = &mut *os.out;
            for &t in tokens {
                if next >= out_fast_end {
                    break;
                }
                let (bits, n) = bits_of(t);
                bitbuf |= bits << (bitcount & 63);
                bitcount += n;
                out[next..next + WORDBYTES].copy_from_slice(&bitbuf.to_le_bytes());
                bitbuf >>= bitcount & 0x38;
                next += (bitcount >> 3) as usize;
                bitcount &= 7;
                done += 1;
            }
        }
        (os.bitbuf, os.bitcount, os.next) = (bitbuf, bitcount, next);
        for &t in &tokens[done..] {
            let (bits, n) = bits_of(t);
            os.bitbuf |= bits << os.bitcount;
            os.bitcount += n;
            os.flush_bits(out_fast_end);
        }
    }
}

impl Compressor {
    /// `deflate_compress_fastest` of #501 (lines 3352-3752): blocks of a fixed length, on a
    /// hash table that is never rebased.
    pub(super) fn deflate_compress_fast(&mut self, data: &[u8], os: &mut OutputBitstream<'_>) {
        let mut f = self.fast.take().expect("the fast parser's data");
        let in_end = data.len();
        // Whether the input is compressed by bounded() alone
        let small = in_end <= FAST_SMALL_MAX;
        let mut in_next = 0usize;
        // Where the current stretch without a match began; skipping starts FAST_SKIP_AFTER
        // bytes later. It can be before the input.
        let mut skip_from = 0isize;

        // Point every bucket at the first byte (`deflate_fastest_begin`, #501, lines 3079-3144).
        f.hash_tab.fill(0);
        if small {
            f.hash3_tab.fill(0);
            f.used_map.fill(0);
        }
        loop {
            // Starting a new DEFLATE block
            let in_block_begin = in_next;
            // Where the main loop stops: block end, or near input end
            let mut in_stop = choose_max_block_end(in_next, in_end, FAST_SOFT_MAX_BLOCK_LENGTH);

            self.deflate_reset_symbol_frequencies();
            f.num_tokens = 0;
            f.runs.clear();
            f.litlen.fill(0);
            f.offset.fill(0);

            if in_next == 0 {
                f.literal(&mut self.freqs, data[0]);
                in_next = 1;
            }
            if in_stop == in_end {
                in_stop = if in_end - in_next >= FAST_MIN_REMAINING && !small {
                    in_end - (FAST_MIN_REMAINING - 1)
                } else {
                    in_next
                };
            }
            while in_next < in_stop {
                // Stopping where skipping starts, too, saves the loop a test
                let skip_start = |from: isize| (from + FAST_SKIP_AFTER).max(0) as usize;
                let in_limit = in_stop.min(skip_start(skip_from));
                if in_next < in_limit {
                    let last_match;
                    (in_next, last_match) = f.main_loop(data, in_next, in_limit);
                    skip_from = last_match.map_or(skip_from, |m| m as isize);
                }
                // Matches update only skip_from; the limit catches up here, at most once per
                // FAST_SKIP_AFTER bytes.
                if in_next < in_stop.min(skip_start(skip_from)) || in_next >= in_stop {
                    continue;
                }
                // The loop stopped where skipping starts: skip, then try two positions, unless
                // too little of the block is left.
                skip_from = in_stop as isize - FAST_SKIP_AFTER;
                if in_stop - in_next > FAST_SKIP_LEN {
                    // Only count these literals. fill_runs() writes their tokens if the block
                    // is Huffman coded, which incompressible data usually isn't.
                    f.runs.push((f.num_tokens as u32, in_next));
                    f.num_tokens += FAST_SKIP_LEN / 2;
                    for &lit in &data[in_next..in_next + FAST_SKIP_LEN] {
                        self.freqs.litlen[lit as usize] += 1;
                    }
                    in_next += FAST_SKIP_LEN;
                    skip_from = (in_next + 2) as isize - FAST_SKIP_AFTER;
                }
            }
            for (n, &m) in self.freqs.litlen.iter_mut().zip(&f.litlen) {
                *n += m;
            }
            for (n, &m) in self.freqs.offset.iter_mut().zip(&f.offset) {
                *n += m;
            }
            if in_end - in_next < FAST_MIN_REMAINING || small {
                f.bounded(&mut self.freqs, data, in_next, small);
                in_next = in_end;
            }

            // Like deflate_finish_block(), but may skip the codes
            let block_length = (in_next - in_block_begin) as u32;
            self.freqs.litlen[DEFLATE_END_OF_BLOCK] += 1;
            f.no_dynamic = small
                && f.static_surely_best(
                    &self.freqs,
                    &self.static_codes,
                    data[in_block_begin],
                    block_length,
                );
            if !f.no_dynamic {
                deflate_make_huffman_codes(&self.freqs, &mut self.codes);
            }
            self.deflate_flush_block(
                os,
                data,
                in_block_begin,
                block_length,
                Items::Tokens(&mut f),
                in_next == in_end,
            );
            if in_next == in_end || os.overflow {
                break;
            }
        }
        self.fast = Some(f);
    }
}
