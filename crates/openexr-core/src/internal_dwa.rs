// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! Port of `internal_dwa.c` (src/lib/OpenEXRCore/internal_dwa.c:1-218 @ v3.5.5): the DWAA and
//! DWAB codecs' entry points. Their code is in `internal_dwa_*.rs`, as upstream's is in the
//! `internal_dwa_*.h` headers.

use crate::context::{Context, Error};
use crate::decoding::DecodePipeline;
use crate::encoding::EncodePipeline;
use crate::internal_dwa_compressor::DwaCompressor;
use crate::internal_dwa_helpers::AcCompression;
use crate::openexr_attr::Storage;

/// Port of `internal_exr_undo_dwaa` and `internal_exr_undo_dwab`
/// (src/lib/OpenEXRCore/internal_dwa.c:163-218 @ v3.5.5), which are the same: "decompression
/// doesn't pay attention to the acCompression flag".
pub(crate) fn internal_exr_undo_dwa(
    decode: &mut DecodePipeline<'_>,
    compressed: &[u8],
    uncompressed: &mut [u8],
) -> Result<(), Error> {
    let mut dwa = DwaCompressor::construct_decode(AcCompression::StaticHuffman, decode);
    let rv = dwa.uncompress(decode, compressed, uncompressed);
    decode.bytes_decompressed = if rv.is_ok() {
        uncompressed.len() as u64
    } else {
        0
    };
    rv
}

/// The body of `internal_exr_apply_dwaa` and `internal_exr_apply_dwab`.
fn apply_dwa(
    encode: &mut EncodePipeline,
    ctxt: &Context,
    accomp: AcCompression,
) -> Result<(), Error> {
    let mut dwa = DwaCompressor::construct_encode(accomp, encode, ctxt)?;
    dwa.compress(encode, ctxt)
}

/// Port of `internal_exr_apply_dwaa` (src/lib/OpenEXRCore/internal_dwa.c:125-144 @ v3.5.5):
/// "C++ had this discrepancy between encoders for tiled vs scanline": tiles deflate their AC
/// values, scanlines Huffman code them.
pub(crate) fn internal_exr_apply_dwaa(
    encode: &mut EncodePipeline,
    ctxt: &Context,
) -> Result<(), Error> {
    let st = Storage(encode.chunk.type_.into());
    let accomp = if st == Storage::TILED || st == Storage::DEEP_TILED {
        AcCompression::Deflate
    } else {
        AcCompression::StaticHuffman
    };
    apply_dwa(encode, ctxt, accomp)
}

/// Port of `internal_exr_apply_dwab` (src/lib/OpenEXRCore/internal_dwa.c:148-161 @ v3.5.5).
pub(crate) fn internal_exr_apply_dwab(
    encode: &mut EncodePipeline,
    ctxt: &Context,
) -> Result<(), Error> {
    apply_dwa(encode, ctxt, AcCompression::StaticHuffman)
}
