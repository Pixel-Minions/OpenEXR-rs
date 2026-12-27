// SPDX-License-Identifier: MIT
// Copyright 2016 Eric Biggers

//! Port of `zlib_decompress.c` (external/deflate/lib/zlib_decompress.c:1-104 @ libdeflate v1.26):
//! the zlib wrapper around a DEFLATE stream.

use crate::deflate_decompress::{Decompressor, Window};
use crate::{LibdeflateResult, adler32};

use crate::zlib_constants::{
    ZLIB_CINFO_32K_WINDOW, ZLIB_CM_DEFLATE, ZLIB_FOOTER_SIZE, ZLIB_MIN_OVERHEAD,
};

/// `DEFLATE_MAX_MATCH_OFFSET` (external/deflate/lib/deflate_constants.h:18 @ libdeflate v1.26).
const DEFLATE_MAX_MATCH_OFFSET: usize = 32768;

/// The checks of `libdeflate_zlib_decompress_ex` before the compressed data
/// (external/deflate/lib/zlib_decompress.c:44-66 @ libdeflate v1.26).
fn header_is_good(input: &[u8]) -> bool {
    if input.len() < ZLIB_MIN_OVERHEAD {
        return false;
    }
    // 2 byte header: CMF and FLG
    let hdr = u16::from_be_bytes([input[0], input[1]]);
    // FCHECK, CM, CINFO, FDICT
    hdr % 31 == 0
        && (hdr >> 8) & 0xF == ZLIB_CM_DEFLATE
        && (hdr >> 12) <= ZLIB_CINFO_32K_WINDOW
        && (hdr >> 5) & 1 == 0
}

/// The window of [`Decompressor::zlib_decompress_pieces`]: its bytes given out and summed.
struct Pieces<'f, F> {
    /// The bytes the stream should have.
    size: usize,
    /// The bytes at the window's front that were given out already.
    kept: usize,
    /// The bytes given out.
    at: usize,
    adler: u32,
    piece: &'f mut F,
}

impl<F: FnMut(usize, &[u8])> Pieces<'_, F> {
    /// Gives out the window's bytes up to `next`.
    fn take(&mut self, out: &[u8], next: usize) -> Option<()> {
        let new = &out[self.kept..next];
        if new.len() > self.size - self.at {
            return None;
        }
        self.adler = adler32(self.adler, Some(new));
        (self.piece)(self.at, new);
        self.at += new.len();
        self.kept = next;
        Some(())
    }
}

impl<F: FnMut(usize, &[u8])> Window for Pieces<'_, F> {
    const SLIDES: bool = true;
    fn slide(&mut self, out: &mut [u8], next: usize) -> Option<usize> {
        self.take(out, next)?;
        let from = next.saturating_sub(DEFLATE_MAX_MATCH_OFFSET);
        out.copy_within(from..next, 0);
        self.kept = next - from;
        Some(self.kept)
    }
}

impl Decompressor {
    /// Port of `libdeflate_zlib_decompress_ex` (external/deflate/lib/zlib_decompress.c:31-93
    /// @ libdeflate v1.26): decompresses the zlib stream `input` into `out`, checking its
    /// header and its Adler-32.
    pub fn zlib_decompress_ex(
        &mut self,
        input: &[u8],
        out: &mut [u8],
        actual_in_nbytes_ret: Option<&mut usize>,
        actual_out_nbytes_ret: Option<&mut usize>,
    ) -> LibdeflateResult {
        if !header_is_good(input) {
            return LibdeflateResult::BadData;
        }
        let mut in_next = 2usize;

        // Compressed data
        let mut actual_in_nbytes = 0usize;
        let mut actual_out = 0usize;
        let want_out = actual_out_nbytes_ret.is_some();
        let result = self.deflate_decompress_ex(
            &input[in_next..input.len() - ZLIB_FOOTER_SIZE],
            out,
            Some(&mut actual_in_nbytes),
            if want_out {
                Some(&mut actual_out)
            } else {
                None
            },
        );
        if result != LibdeflateResult::Success {
            return result;
        }

        let actual_out_nbytes = if want_out { actual_out } else { out.len() };
        if let Some(r) = actual_out_nbytes_ret {
            *r = actual_out;
        }

        in_next += actual_in_nbytes;

        // ADLER32
        let stored = u32::from_be_bytes([
            input[in_next],
            input[in_next + 1],
            input[in_next + 2],
            input[in_next + 3],
        ]);
        if adler32(1, Some(&out[..actual_out_nbytes])) != stored {
            return LibdeflateResult::BadData;
        }
        in_next += 4;

        if let Some(r) = actual_in_nbytes_ret {
            *r = in_next;
        }
        LibdeflateResult::Success
    }

    /// The zlib stream `input`, which should hold `size` bytes, through `window` (no upstream
    /// counterpart): `piece` gets every byte of it in order, a piece at a time, with where each
    /// starts in the stream. `Success` when the stream ended after `size` bytes with their
    /// Adler-32, as [`Self::zlib_decompress_ex`] checks them; before that, the pieces are not
    /// known to be good. `in_nbytes` gets the bytes of `input` read, on success. The window holds
    /// at least 64 KiB: what matches reach back, and as much again.
    pub fn zlib_decompress_pieces(
        &mut self,
        input: &[u8],
        size: usize,
        window: &mut [u8],
        in_nbytes: &mut usize,
        mut piece: impl FnMut(usize, &[u8]),
    ) -> LibdeflateResult {
        if window.len() < 2 * DEFLATE_MAX_MATCH_OFFSET {
            return LibdeflateResult::InsufficientSpace;
        }
        if !header_is_good(input) {
            return LibdeflateResult::BadData;
        }
        let mut pieces = Pieces {
            size,
            kept: 0,
            at: 0,
            adler: 1,
            piece: &mut piece,
        };
        let (mut in_next, mut out_next) = (0, 0);
        let result = self.deflate_decompress_through(
            &input[2..input.len() - ZLIB_FOOTER_SIZE],
            window,
            &mut in_next,
            &mut out_next,
            &mut pieces,
        );
        if result != LibdeflateResult::Success {
            return result;
        }
        if pieces.take(window, out_next).is_none() {
            return LibdeflateResult::InsufficientSpace;
        }
        if pieces.at != size {
            return LibdeflateResult::ShortOutput;
        }
        // ADLER32
        let at = 2 + in_next;
        let stored = u32::from_be_bytes([input[at], input[at + 1], input[at + 2], input[at + 3]]);
        if pieces.adler != stored {
            return LibdeflateResult::BadData;
        }
        *in_nbytes = at + ZLIB_FOOTER_SIZE;
        LibdeflateResult::Success
    }

    /// Port of `libdeflate_zlib_decompress` (external/deflate/lib/zlib_decompress.c:95-104
    /// @ libdeflate v1.26).
    pub fn zlib_decompress(
        &mut self,
        input: &[u8],
        out: &mut [u8],
        actual_out_nbytes_ret: Option<&mut usize>,
    ) -> LibdeflateResult {
        self.zlib_decompress_ex(input, out, None, actual_out_nbytes_ret)
    }
}
