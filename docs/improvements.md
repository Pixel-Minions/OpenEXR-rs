# Improvement candidates

Upstream bugs and limitations that the port copies, so that its results match OpenEXR 3.5.5
byte for byte, but that could be fixed. The owner decides on each one: keep it, or fix it as a
deviation (`docs/deviations.md`, with its waiver in `docs/waivers.md`), which changes the
port's results for the inputs the entry names. The rules are OpenColorIO-rs's (`CLAUDE.md`,
rule 1). Entries the owner has decided to fix say **fixed** and name their deviation.

**Adding an entry.** A chunk that ports an upstream bug or limitation, or a platform
difference that exists only because of how the wheels were built, adds an entry here in the
same chunk. Numbers are never changed or reused: take the next free one in the series (`I-`
for behaviour copied, `U-` for undefined behaviour the port refuses instead), whatever the
section. An entry says:
- **Upstream:** what OpenEXR does, with its source (`file:line @ v3.5.5`) or the oracle probe
  that showed it;
- **Who notices:** the inputs or calls affected, in plain words;
- **A fix:** what the port would do instead, and what that changes;
- **Status:** matched (with the chunk), to be matched (with the phase), open, or fixed (a
  deviation the owner approved); and how it is verified.

## Base

### I-1. Two error codes have no name

- **Upstream:** `the_error_code_names` lists 34 names for the 36 codes of `exr_error_code_t`:
  `EXR_ERR_COMPRESSION_FAILED` (33) and `EXR_ERR_DECOMPRESSION_FAILED` (34) are missing
  (`src/lib/OpenEXRCore/base.c:29-63`, `openexr_errors.h:30-69` @ v3.5.5). Index 33 is
  `"EXR_ERR_UNKNOWN"`, and every index from 34 on falls back to the last entry, so
  `exr_get_error_code_as_string` returns `"EXR_ERR_UNKNOWN"` for both codes.
  `exr_get_default_error_message` is not affected: its table has all 36 messages.
- **Who notices:** callers that print the name of a failed compression or decompression.
- **A fix:** add the two names before `"EXR_ERR_UNKNOWN"`.
- **Status:** matched (`crates/openexr-core/src/base.rs`). Not verified against a running
  library: the wheel can't call Core's C API, so this waits for the source-built harness
  (PLAN.md O1, heavy tier).

## Pixel conversions

### I-2. The float 2^32 converts to the integer 0

- **Upstream:** `float_to_uint` returns `UINT32_MAX` for values above `(float) UINT32_MAX`,
  which is 2^32, so exactly 2^32 reaches `(uint32_t) fv`, undefined in C
  (`src/lib/OpenEXRCore/internal_coding.h:260-266` @ v3.5.5). MSVC 19.44 (`/O2`) and GCC 11.5
  (`-O2`, `-O3`, a loop as well as a single call) both convert through a 64-bit integer and keep
  the low 32 bits: 0 (a standalone probe of the same function, 2026-11-07).
- **Who notices:** a float channel read into a uint channel, at the one float value 2^32
  (`4294967296.0f`); every larger float already gives `UINT32_MAX`.
- **A fix:** compare with `>=`, so 2^32 gives `UINT32_MAX` like its neighbours.
- **Status:** matched (`crates/openexr-core/src/internal_coding.rs`). The probe compiled the
  function on its own; Core's unpackers inline it, so the heavy tier checks it again at their
  call sites when unpacking lands (Phase 4).

## Attributes

### I-3. The computed size of an attribute list is not its size in a file

- **Upstream:** `exr_attr_list_compute_size` counts a `bytes` attribute as
  `sizeof (exr_attr_bytes_t)` (32 on x86-64) plus its data, where a file holds a 4-byte hint
  length, the hint and the data; it counts no terminating NUL for a channel list and no width
  and height for a preview (`src/lib/OpenEXRCore/attributes.c:317-425` @ v3.5.5). Nothing in
  the library calls it (the header writer measures as it writes).
- **Who notices:** callers of the function itself (it is internal; upstream's tests call it).
- **A fix:** count what `write_header.c` writes.
- **Status:** matched (`crates/openexr-core/src/attributes.rs`).

## Header parsing

### I-4. A scanline part's chunk count is computed in int

- **Upstream:** `internal_exr_compute_chunk_offset_size` converts the data window height to
  `int` and computes `(h + linePerChunk - 1) / linePerChunk` in `int`
  (`src/lib/OpenEXRCore/parse_header.c:2618-2620` @ v3.5.5). Validation allows heights up to
  about 2^31 - 3, so with 256 lines per chunk (DWAB, HTJ2K256, LJ2K) the sum can pass
  `INT_MAX`, which is undefined in C; x86-64 wraps, giving a negative count, and the part is
  refused as "Invalid chunk count".
- **Who notices:** crafted files with data windows near 2^31 rows.
- **A fix:** compute in 64 bits.
- **Status:** matched (wrapping arithmetic, `crates/openexr-core/src/parse_header.rs`); the
  oracle check of such a file belongs to the heavy tier.

### I-5. A negative enum value passes the enum setters on Windows

- **Upstream:** `exr_set_lineorder` refuses `lo >= EXR_LINEORDER_LAST_TYPE`
  (`src/lib/OpenEXRCore/part_attr.c:813-821` @ v3.5.5), and `exr_attr_set_compression`,
  `exr_attr_set_envmap` and `exr_attr_set_lineorder` refuse `>= EXR_COMPRESSION_LAST_TYPE`,
  `EXR_ENVMAP_LAST_TYPE` and `EXR_LINEORDER_LAST_TYPE` (lines 1508-1516, 1560-1568 and
  1764-1772). An enum's underlying type is implementation-defined: `int` under MSVC,
  `unsigned int` under GCC (an enum with no negative enumerators). So a negative value passed
  in is refused on Linux and stored on Windows, as `(uint8_t) value`.
- **Who notices:** callers passing an invalid line order, compression or envmap through a cast.
- **A fix:** check `value < 0` too.
- **Status:** **fixed**, deviation D-1 (owner, 2026-11-07): a negative value is refused on every platform
  (`crates/openexr-core/src/part_attr.rs`, `enum_out_of_range`); checked by
  `part_attr_set::tests::negative_enum_values_are_refused`.

### I-6. The debug dump computes a box's size in int

- **Upstream:** `print_attr` prints a `box2i` as `max.x - min.x + 1` by `max.y - min.y + 1` in
  `int` (`src/lib/OpenEXRCore/debug.c:27-36` @ v3.5.5), which overflows (undefined) for boxes
  wider than `INT_MAX`; a data window set through `exr_set_data_window` is not checked first.
  The wheels' code wraps.
- **Who notices:** callers printing a context whose window spans more than 2^31 pixels.
- **A fix:** compute in 64 bits.
- **Status:** **fixed**, deviation D-2 (owner, 2026-11-07): computed and printed in 64 bits
  (`crates/openexr-core/src/debug.rs`); checked by `debug::tests::dump_prints_every_type`.

### I-9. exr_copy_unset_attributes fails on a deepImageState attribute

- **Upstream:** `copy_attr` copies each attribute's value by type, but its `switch` has no case
  for `EXR_ATTR_DEEP_IMAGE_STATE`, which falls to the default: `EXR_ERR_INVALID_ATTR`, the new
  attribute removed again (`src/lib/OpenEXRCore/part_attr.c:497` @ v3.5.5). The copy stops
  there, leaving the attributes copied before it.
- **Who notices:** callers copying the header of a deep part that has the standard
  `deepImageState` attribute.
- **A fix:** copy its byte, as for the other one-byte types.
- **Status:** **fixed**, deviation D-5 (owner, 2026-11-07) (`crates/openexr-core/src/part_attr_copy.rs`);
  checked by `part_attr_copy::tests::copies_deep_image_state`.

### I-11. exr_set_version refuses without a message

- **Upstream:** a version other than 1 returns `EXR_ERR_ARGUMENT_OUT_OF_RANGE` without calling
  the error handler (`src/lib/OpenEXRCore/part_attr.c:1114` @ v3.5.5), where every other
  refusal of the setters reports why.
- **Who notices:** callers setting a deep part's version through `exr_set_version` or
  `exr_attr_set_int (f, p, "version", v)`.
- **A fix:** report "Invalid version %d for deep data: only version 1 is supported".
- **Status:** **fixed**, deviation D-7 (owner, 2026-11-07) (`crates/openexr-core/src/part_attr_set.rs`);
  checked by `part_attr_set::tests::refusals_carry_messages`.

### I-12. exr_copy_unset_attributes counts a failed lookup as found

- **Upstream:** for each source attribute, a lookup in the destination that fails with
  anything but `EXR_ERR_NO_ATTR_BY_NAME` is taken as success, and the attribute is skipped
  (`src/lib/OpenEXRCore/part_attr.c:573` @ v3.5.5).
- **Who notices:** no caller today: the source's names are valid, so the lookup can only find
  the name or not.
- **A fix:** return the lookup's error.
- **Status:** **fixed**, deviation D-8 (owner, 2026-11-07) (`crates/openexr-core/src/part_attr_copy.rs`).

## Header writing

### I-14. Core writes a bytes attribute without its type hint

- **Upstream:** `save_bytes` writes a `bytes` attribute as its size and data
  (`src/lib/OpenEXRCore/write_header.c:139-167` @ v3.5.5), where the format, and both
  readers, hold the type hint's length, the hint and the data (`parse_header.c`'s
  `extract_attr_bytes`, `ImfBytesAttribute.cpp:101-113`): a file Core writes with a `bytes`
  attribute does not read back. It also refuses an empty attribute, whose data is NULL.
- **Who notices:** writers of `bytes` attributes through Core.
- **A fix:** write the hint length, the hint and the data, as the C++ library does; write an
  empty attribute.
- **Status:** **fixed**, deviation D-10 (owner, 2026-11-07) (`crates/openexr-core/src/write_header.rs`);
  checked by `write_header::tests::bytes_attributes_read_back` and, against the C++
  library's bytes, the heavy `headers_rewrite_as_the_wheel_wrote_them` (an attribute of
  every type the binding writes, `bytes` with and without a hint and empty).

### I-15. exr_write_header writes multipart files no reader opens

- **Upstream:** `exr_write_header` validates each part on its own but not the attributes the
  parts must share (displayWindow, pixelAspectRatio, timecode, chromaticities), which every
  reader checks; upstream's own TODO says so (`src/lib/OpenEXRCore/context.c:711-721`
  @ v3.5.5).
- **Who notices:** writers of multipart files whose parts disagree on one of them.
- **A fix:** refuse them as the reader does, before writing anything.
- **Status:** **fixed**, deviation D-11 (owner, 2026-11-07) (`crates/openexr-core/src/write_header.rs`, with the
  reader's message); checked by `write_header::tests::shared_attributes_are_checked_on_write`.

### I-16. Core cannot write a deepImageState attribute

- **Upstream:** `save_attr` has no case for `EXR_ATTR_DEEP_IMAGE_STATE`, which falls to the
  default, `EXR_ERR_INVALID_ATTR` (`src/lib/OpenEXRCore/write_header.c:571-626` @ v3.5.5), so a
  header holding the standard `deepImageState` attribute cannot be written.
- **Who notices:** writers of deep parts with that attribute.
- **A fix:** write its byte, as `DeepImageStateAttribute::writeValueTo` does
  (`ImfDeepImageStateAttribute.cpp:35-40`).
- **Status:** **fixed**, deviation D-12 (owner, 2026-11-07) (`crates/openexr-core/src/write_header.rs`); checked
  by `write_header::tests::deep_image_state_reads_back`.

### I-17. exr_write_scanline_chunk_info sizes a chunk from the line it was given

- **Upstream:** `exr_write_scanline_chunk_info` computes the chunk's unpacked size from `y`,
  the line it was asked about, rather than the chunk's first line, and tests the end of the
  data window with `miny + lpc` in `int` (`src/lib/OpenEXRCore/chunk.c:1873-1961` @ v3.5.5);
  the read side (`exr_read_scanline_chunk_info`) uses the first line and 64 bits.
- **Who notices:** writers asking about a line in the middle of a chunk of a part with
  y-subsampled channels (a wrong size); windows ending near `INT_MAX` (an overflow).
- **A fix:** compute as the read side does.
- **Status:** **fixed**, deviation D-13 (owner, 2026-11-07) (`crates/openexr-core/src/chunk_write.rs`).

### I-18. Core writes a decreasing-Y scanline file's chunks top down

- **Upstream:** the chunk writes accept only the next chunk index up, whatever the line
  order (`src/lib/OpenEXRCore/chunk.c:1782-1786`, `2414-2423` @ v3.5.5; the reversal is
  commented out), so a `DECREASING_Y` file stores its chunks from the top, against its line
  order, where the C++ library stores them from the bottom (`ImfOutputFile.cpp`).
- **Who notices:** readers that rely on the line order to read a file in storage order, and
  anyone comparing Core's files with the C++ library's.
- **A fix:** ask for the chunks in the C++ library's order: for scanline parts, from the last
  one down; for tiled parts, the levels in chunk order, each from its top row of tiles down,
  each row left to right (`TiledOutputFile::Data::nextTileCoord`,
  `src/lib/OpenEXR/ImfTiledOutputFile.cpp:281-386`, `995-997` @ v3.5.5).
- **Status:** **fixed**, deviation D-14 (owner, 2026-11-07) (`crates/openexr-core/src/
  chunk_write.rs`); checked by `chunk_write::tests::files_rewrite_as_the_cpp_library_wrote_them`
  on lineOrder_decreasing.exr, by the heavy tier on the wheel's decreasing scanline and
  (one-level) tiled files, and, for the order across levels, which the wheel cannot write, by
  `chunk_write::tests::decreasing_mipmapped_tiles_go_in_the_cpp_librarys_order`.
### I-20. An encode pipeline without a pack stage writes an empty chunk

- **Upstream:** `exr_encoding_run` zeroes `packed_bytes` before packing; with no
  `convert_and_pack_fn` it checks the caller's packed buffer but never sets `packed_bytes`
  again, so the compress stage is skipped and the chunk is written with 0 bytes of data
  (`src/lib/OpenEXRCore/encoding.c:293-315`, `331-361` @ v3.5.5).
- **Who notices:** callers who pack the chunk themselves and leave the pack stage unset; the
  file they write has an empty chunk in its place.
- **A fix:** after the check passes, take the channels' packed size as the chunk's, so the
  chunk is compressed and written from the caller's packed buffer. The check itself (which
  compares the size with `compressed_bytes`) is kept as upstream has it.
- **Status:** **fixed**, deviation D-16 (owner, 2026-11-07) (`crates/openexr-core/src/encoding.rs`);
  checked by `encoding::tests::caller_packed_chunks_are_written`.

### I-21. The write side's tile chunk info ignores the level's size

- **Upstream:** `exr_write_tile_chunk_info` clips the last tiles of a row or column against
  the data window, which is the size of level 0, so a tile at the edge of a smaller mipmap or
  ripmap level keeps the whole tile size (`src/lib/OpenEXRCore/chunk.c:2005-2027` @ v3.5.3);
  `exr_read_tile_chunk_info` clips against the level's own size (`chunk.c:1178-1196`).
- **Who notices:** writers of mipmapped or ripmapped tiled parts through Core: the chunk info
  of such tiles is too large, the encode pipeline packs a whole tile, and the file written
  does not read back (the reader refuses the chunk's sizes).
- **A fix:** clip as the read side does. Level 0 gives the same sizes both ways.
- **Status:** **closed**: 3.5.4 clips against the level too (#2758, `chunk.c:2014-2026`
  @ v3.5.5), and the port has upstream's code (`crates/openexr-core/src/chunk_write.rs`). It
  was deviation D-17 until then. Checked by upstream's `testWriteTileChunkInfo`, by
  `heavy_harness::files_written_by_core_alone_as_core_writes_them`, which no longer leaves
  such tiles out, and by
  `chunk_write::tests::decreasing_mipmapped_tiles_go_in_the_cpp_librarys_order`, whose
  mipmapped file reads back tile by tile.

### I-22. DWA's quantizer counts bits differently on Windows

- **Upstream:** `countSetBits` is `__builtin_popcount` where `__has_builtin` reports it, and
  otherwise a multiply trick (`src/lib/OpenEXRCore/internal_dwa_encoder.h:266-288` @ v3.5.5).
  MSVC has no `__has_builtin` (checked with MSVC 19.44, the Windows wheel's compiler), so the
  Windows wheel takes the trick, which loses bit 15 of its argument. The quantizer's rounded
  candidate `(abssrc + npow2) & mask` can reach 0x8000 or more (a negative half) for a
  coefficient of 32768 or more; as a negative value it always passes the tolerance test, and
  it wins whenever it has fewer bits set than the source, its sign bit uncounted on Windows.
  The coefficient then becomes a negative zero or a tiny negative value, more often on
  Windows, so the two wheels can write different DWA bytes for very bright pixels. The test
  copy of the quantizer (`compressionTables.cpp`) counts the same way; its table form then
  counts a negative source's sign bit as unset, which is why its comparison reports
  mismatches on Windows (it reports them and does not fail).
- **Who notices:** writers of DWAA/DWAB files who compare Windows and Linux output.
- **The port:** follows each wheel: the multiply trick with an MSVC target, the population
  count elsewhere (`internal_dwa_encoder.rs`, and the test's copy in
  `upstream_tests/compression_tables.rs`).
- **A fix:** keep the rounded candidate below 0x8000, and count all 16 bits on every
  platform. It would change both wheels' bytes for such pixels, so it waits for the owner.
- **Status:** matched; listed for the owner's review.

### I-23. PXR24 (and B44, until 3.5.4) keeps a result exactly the packed size

- **Upstream:** the PXR24 compressor falls back to the packed bytes only when its result is
  larger (`nOut > encode->packed_bytes`, `src/lib/OpenEXRCore/internal_pxr24.c:230-238`
  @ v3.5.5), and so did B44's in 3.5.3; 3.5.4 fixed B44 (#2734, `internal_b44.c:496-504`
  @ v3.5.5). RLE,
  ZIP, PIZ and DWA fall back when it is not smaller, as the C++ library does. A chunk whose
  size is its unpacked size is read as raw data (`compression.c:676-692`), so a B44 or B44A
  chunk without half channels (whose "compressed" data is its channels' bytes, reordered by
  channel) is written at exactly that size and reads back scrambled, by Core and by the C++
  library; so would a PXR24 stream of exactly the packed size.
- **Who notices:** writers of B44, B44A or PXR24 files through Core: a part without half
  channels written with B44 (found by the heavy check of the lossy encoders: 814 of the 851
  values of each channel of a float-only image differ when read back).
- **A fix:** fall back when the result is not smaller, as the other codecs and the C++
  library do. The files written then read back, and equal the wheel's.
- **Status:** **closed** for B44 and B44A, whose code is upstream's again; **fixed** for
  PXR24, deviation D-18 (owner, 2026-11-07, "anything that is a bug we can fix")
  (`crates/openexr-core/src/internal_pxr24.rs`); checked by upstream's `testB44UintRoundTrip` and
  `heavy_decode::images_encode_from_their_pixels_as_the_wheel_wrote_them`.

### I-24. OpenJPH gives a component's quantization step to the default when it has no QCC

- **Upstream:** `param_qcd::set_delta (comp_idx, delta)` looks for the component's QCC with
  `get_qcc`, which answers the QCD itself when there is none, never NULL, so the step goes to
  the QCD (`external/OpenJPH/src/core/codestream/ojph_params.cpp:2029-2036` @ OpenJPH 0.32.0).
  OpenEXRCore's LJ2K encoder sets the Y step on the QCD, then the Cb and the Cr steps on
  components 1 and 2 (`src/lib/OpenEXRCore/internal_ht.cpp:811-833` @ v3.5.5), so every
  component is quantized with the Cr step, and the Y and Cb steps are never used.
- **Who notices:** writers of LJ2K files: the luminance is quantized more coarsely than
  intended (the Cr step is the Y step divided by `sqrt (2.4756 / 3)`, about 1.1).
- **A fix:** add the component's QCC when it has none, as `set_qfactor (comp_idx, ...)` does.
  It changes the LJ2K files both wheels write, so it waits for the owner.
- **Status:** **closed**: OpenJPH 0.33.0 adds the QCC (`ojph_params.cpp:2075-2082`
  @ OpenJPH 0.33.0), and the port has upstream's code (`crates/openexr-openjph/src/params.rs`).
  Matched as it was until then.

### I-25. OpenJPH's 64-bit block decoder shifts its SigProp value in 32 bits

- **Upstream:** the significance propagation pass of `ojph_decode_codeblock64` sets a new
  sample to `ui64 val = 3u << (p - 2)`, whose shift is of a 32-bit `unsigned`; with `p` up to
  62 the count is often 32 or more, which C leaves undefined and x86-64's `shl` takes modulo
  32 (`external/OpenJPH/src/core/coding/ojph_block_decoder64.cpp:1549` @ OpenJPH 0.33.0).
- **Who notices:** readers of HTJ2K codeblocks of more than 30 bit planes that carry a SigProp
  pass; OpenJPH's encoder, and so OpenEXR, writes the cleanup pass only.
- **A fix:** `3ULL << (p - 2)`. It changes no file OpenEXR writes; it waits for the owner.
- **Status:** matched, as x86-64 computes it (`crates/openexr-openjph/src/block_decoder64.rs`);
  listed for the owner's review.

### I-26. OpenJPH shifts by 31 - K_max in 32 bits

- **Upstream:** an irreversible subband's step is divided by `(float)(1u << (31 - K_max))`
  (`external/OpenJPH/src/core/codestream/ojph_subband.cpp:117-221` @ OpenJPH 0.33.0); a
  `K_max` over 31 shifts by 32 or more, which C leaves undefined and x86-64's `shl` takes
  modulo 32.
- **Who notices:** readers of crafted irreversible HTJ2K codestreams; OpenEXR's `K_max` is at
  most 31 for its floats' 32-bit samples.
- **Status:** matched, as x86-64 computes it (`crates/openexr-openjph/src/subband.rs`).

### I-27. Core's planar HTJ2K encoder skips a component by the wrong channel's height

- **Upstream:** the planar loop of `ht_apply_impl` skips codestream component `c` when
  `encode->channels[c].height` is 0, a file channel's index used for a codestream component's
  (`src/lib/OpenEXRCore/internal_ht.cpp:948-950` @ v3.5.5); with R, G and B reordered first,
  the two differ, and a component could be skipped, or not, by another channel's height.
- **Who notices:** writers of subsampled HTJ2K parts with RGB channels and a channel of no rows
  in a chunk; the decoder checks the file channel.
- **Status:** matched (`crates/openexr-core/src/internal_ht.rs`); listed for the owner's review.

### I-28. OpenJPH checks a comment's previous length

- **Upstream:** `comment_exchange::set_string` refuses a string longer than 65531 bytes by
  testing `len`, the object's previous length, instead of the new string's
  (`external/OpenJPH/src/core/codestream/ojph_params.cpp:497-506` @ OpenJPH 0.33.0), so a
  longer string is taken and its length truncated to 16 bits.
- **Who notices:** no one through OpenEXR, whose comment is short.
- **Status:** matched (`crates/openexr-openjph/src/codestream.rs`); listed for the owner's
  review.

### I-29. Core compresses an unfilled buffer as a deep chunk's sample count table

- **Upstream:** when `exr_compress_chunk` is given a deep chunk's sample count table to
  compress (`skip_sample_count_table_compression` unset), it points the packed buffer at the
  freshly allocated `packed_sample_count_table`, compresses that uninitialized buffer into the
  compressed buffer (which the data's compression then overwrites), and leaves
  `packed_sample_count_bytes` as it was (`src/lib/OpenEXRCore/compression.c:558-622` @ v3.5.5);
  the chunk is written with no table. "This is never called in regular c++ usage": the C++
  library compresses the table itself and skips this.
- **Who notices:** writers of compressed deep files through Core alone, whose files do not read
  back.
- **A fix:** compress the table as the C++ library's deep writers do through Core
  (`ImfDeepScanLineOutputFile.cpp:690-760`, `ImfDeepTiledOutputFile.cpp:940-1030`): as a plain
  buffer, kept raw when it does not shrink.
- **Status:** **fixed**, deviation D-19 (owner, 2026-11-07: "anything that is a bug we can
  fix") (`crates/openexr-core/src/compression.rs`); Core alone now writes the chunks the wheel
  writes, byte for byte (`tests/heavy_deep.rs`).

### I-30. A write through a temporary file never finishes on Windows

- **Upstream:** `exr_finish` renames the temporary file of `EXR_INTERMEDIATE_TEMP_FILE`
  (`finalize_write`) before `default_shutdown` closes its handle. On Windows it does so with
  `ReplaceFileW (filename, tmpname, ...)`, which fails both ways: with a sharing violation (32)
  when the file name exists, since the temporary file is still open, and with "file not found"
  (2) when it does not, since `ReplaceFileW` replaces only an existing file. `exr_finish` then
  returns `EXR_ERR_FILE_ACCESS` ("Unable to rename temporary file to final destination") and
  leaves the temporary file behind (`src/lib/OpenEXRCore/internal_win32_file_impl.h:117-153`
  @ v3.5.5; both cases checked on Windows 11 by calling `ReplaceFileW` with upstream's handle
  and share mode). On Linux `rename` succeeds, but a failure is reported with
  `strerror (rv)`, `rv` being 0 ("Success": `internal_posix_file_impl.h:79-105`).
- **Who notices:** writers of Core's files on Windows who ask for a temporary file; the C++
  library writes through its own streams and does not.
- **A fix:** close the file, then rename it over the file name, and report the rename's own
  error.
- **Status:** **fixed**, deviation D-20 (owner, 2026-11-07: "anything that is a bug we can
  fix") (`crates/openexr-core/src/file_impl.rs`), checked by
  `file_impl::tests::temporary_file_is_renamed`.

## Messages and debug output

### I-7. A deep tile's unpacked size error prints the packed size

- **Upstream:** `exr_read_tile_chunk_info` refuses a deep tile's unpacked size with
  "invalid unpacked size %" PRId64 but passes `ddata[1]`, the packed size, for it
  (`src/lib/OpenEXRCore/chunk.c:1415-1428` @ v3.5.5).
- **Who notices:** readers of corrupt deep tiled files, in the error text.
- **A fix:** print `ddata[2]`.
- **Status:** **fixed**, deviation D-3 (owner, 2026-11-07) (`crates/openexr-core/src/chunk_info.rs`),
  checked by `chunk_info::tests::deep_tile_unpacked_size_message`.

### I-8. The debug dump prints bytes and deepImageState attributes as unknown types

- **Upstream:** `print_attr` has no case for `EXR_ATTR_BYTES` or `EXR_ATTR_DEEP_IMAGE_STATE`,
  so valid attributes of both types print as `<ERROR Unknown type 'bytes'>`
  (`src/lib/OpenEXRCore/debug.c:258-260` @ v3.5.5).
- **Who notices:** readers of `exr_print_context_info (f, 1)` for parts with such attributes.
- **A fix:** print a bytes attribute as `%zu bytes`, with ` hint '%s'` when it has a type
  hint, and a deep image state as `%d (%s)` with the names of `Imf::DeepImageState` (messy,
  sorted, non-overlapping, tidy).
- **Status:** **fixed**, deviation D-4 (owner, 2026-11-07) (`crates/openexr-core/src/debug.rs`); checked by
  `debug::tests::dump_prints_every_type`.

### I-10. Three error messages are garbled

- **Upstream:** `exr_read_scanline_chunk_info` reports "Preparing read scanline ..." and,
  twice, "Preparing to scanline ..." (`src/lib/OpenEXRCore/chunk.c:977`, `1037`, `1072`), and
  `exr_attr_set_string` reports "Part type attribute must be implicitly only when adding a
  part" (`part_attr.c:2056`) @ v3.5.5.
- **Who notices:** readers of the error text.
- **A fix:** "Preparing to read scanline ..." and "Part type attribute must be set
  implicitly, only when adding a part".
- **Status:** **fixed**, deviation D-6 (owner, 2026-11-07) (`crates/openexr-core/src/chunk_info.rs`,
  `part_attr_set.rs`); the part type message is checked by
  `part_attr_set::tests::refusals_carry_messages`, the two deep scanline ones by
  `chunk_info::tests::deep_scanline_leader_messages`.

### I-13. Two decode errors print the channel index as a character

- **Upstream:** `exr_decoding_choose_default_routines` reports an unsupported output size or
  type "for channel %c (%s)", passing the channel's index `c` as an `int`: `%c` prints the byte
  of that value, a control character for the first channels
  (`src/lib/OpenEXRCore/decoding.c:403`, `414` @ v3.5.5).
- **Who notices:** readers of the error text for a channel set up with a bad
  `user_bytes_per_element` or `user_data_type`.
- **A fix:** print the index with `%d`.
- **Status:** **fixed**, deviation D-9 (owner, 2026-11-07): printed with `%d`
  (`crates/openexr-core/src/decoding.rs`); checked by
  `decoding::tests::bad_output_size_names_the_channel`.
### I-19. Two encode errors print the channel index as a character

- **Upstream:** `exr_encoding_run` reports an unsupported input size or type "for channel %c
  (%s)", passing the channel's index `c` as an `int`, as I-13 does on the decode side
  (`src/lib/OpenEXRCore/encoding.c:268-287` @ v3.5.5).
- **Who notices:** readers of the error text for a channel set up with a bad
  `user_bytes_per_element` or `user_data_type`.
- **A fix:** print the index with `%d`.
- **Status:** **fixed**, deviation D-15 (owner, 2026-11-07, as for I-13)
  (`crates/openexr-core/src/encoding.rs`); checked by
  `encoding::tests::bad_input_size_names_the_channel`.

### I-31. zstd's long distance matcher does not reset its rolling hash

- **Upstream:** `ZSTD_ldm_gear_reset` (external/zstd/lib/compress/zstd_ldm.c:65-85 @ zstd
  v1.5.7) hashes into a local copy of the rolling state and never stores it back, so it does
  not reset the hash where `ZSTD_ldm_generateSequences_internal` asks it to (at a block's start
  and after a match running past the hashed data).
- **Who notices:** ZSTD chunks compressed with long distance matching, which zstd turns on for
  btopt and up with a 2^27 window (`ZSTD_resolveEnableLdm`): level 22 on chunks over 64 MiB.
  The matcher finds other split points than a reset hash would, so other bytes (still valid
  zstd frames).
- **A fix:** store the reset state back; the frames would differ from Core's.
- **Status:** matched (`crates/openexr-zstd/src/zstd_ldm.rs`, `gear_reset`); checked by
  `crates/openexr-core/tests/heavy_zstd_big.rs` against Core (`core_harness zstd-big`).

### I-32. Each build leaves out a SIMD kernel the other takes

- **Upstream:** ZIP's SSE4.1 `reconstruct` is built only with `__SSE4_1__` or MSVC
  (src/lib/OpenEXRCore/internal_zip.c:23-26, 49-94 @ v3.5.5), so GCC's x86-64 build, the
  Linux wheel's, runs the scalar loop; the ZSTD codec's AVX2 unshuffle and delta decode are
  built only by GCC (src/lib/OpenEXRCore/internal_zstd_shuffle.c:75-300,
  internal_zstd_delta.c:63-276 @ v3.5.5), so MSVC's build, the Windows wheel's, runs them
  scalar on every CPU.
- **Who notices:** no one in the results: the kernels compute the scalar loops' bytes
  (integer prefix sums, byte shuffles and deltas). Only the time differs.
- **A fix:** take each kernel wherever the CPU has its instructions.
- **Status:** **fixed**, deviation D-21; checked against the wheels and Core on Windows and
  Rocky Linux 9 (heavy tier).

### I-33. OpenJPH's reversible lifting with an ATK-Eatk past the samples' width

- **Upstream:** the reversible lifting shifts by ATK-Eatk, a byte read from the codestream's
  ATK segment (`param_atk::read`, `external/OpenJPH/src/core/codestream/ojph_params.cpp`
  @ OpenJPH 0.33.0), and nothing bounds it. At or past a sample's width, SSE2's and AVX2's
  kernels (`ojph_transform_sse2.cpp`, `ojph_transform_avx2.cpp`) shift the special cases
  (`a == 1`, `a == -1`) with intrinsics: `_mm_srai_epi32` and `_mm256_srai_epi32` fill with the
  sign past 31, and the 64-bit `sse2_mm_srai_epi64` and `avx2_mm256_srai_epi64` give 0 past 63.
  The general case is AVX2's `_mm256_srai_epi32` for 32-bit lines in AVX2's kernel, and C's
  `>> e` (undefined behaviour) elsewhere.
- **What the wheels do:** MSVC (Windows) keeps every such C loop scalar, and x86's `sar` takes
  the count modulo the width. GCC 14.2.1 (Linux, `-O3`, baseline x86-64) vectorizes them:
  SSE2's 32-bit loops four samples at a time from 4, its 64-bit loops two at a time from 8,
  AVX2's 64-bit loops four at a time from 4; the vector body uses `psrad` (sign fill) or
  `(v >>> e) | (sign << (64 - e))` (sign fill at 64, 0 above), and the scalar tail `sar`. The
  two wheels therefore decode such a codestream differently.
- **Who notices:** only a crafted or corrupt HTJ2K codestream with a reversible ATK kernel; no
  encoder in OpenEXR writes one.
- **The port:** shifts each loop as the wheel of its platform does (`RevKernel`,
  `crates/openexr-openjph/src/transform.rs`).
- **Status:** matched; checked against this CPU's instructions for every Eatk, and against both
  wheels with crafted kernels (`oracle/craft_atk.py`, `tests/heavy_decode.rs`), natively and
  under SDE (nhm).

### I-34. An uncompressed chunk read straight to the caller ignores the line skips

- **Upstream:** when a chunk is uncompressed and every channel goes to the caller in the
  file's type, `exr_decoding_choose_default_routines` reads it straight into the caller's
  buffers (`read_uncompressed_direct`, src/lib/OpenEXRCore/decoding.c:92-150, chosen at
  485-495 @ v3.5.5), every line of the chunk: `user_line_begin_skip` and
  `user_line_end_ignore`, which every unpacker honours, are not looked at.
- **Who notices:** a Core caller who sets the skips on a chunk of more than one line with no
  compression: an uncompressed tile (scanline chunks of `NO_COMPRESSION` hold one line). The
  C++ library never does: it sets the skips only on scanline chunks and reads part of a tiled
  part through a buffered row of tiles (`InputFile::Data::bufferedReadPixels`,
  src/lib/OpenEXR/ImfInputFile.cpp:537-618 @ v3.5.5). The lines outside the skips are written
  too.
- **A fix:** start at `user_line_begin_skip` and stop `user_line_end_ignore` lines early, as
  the unpackers do.
- **Status:** matched (`crates/openexr-core/src/decoding.rs`, `read_uncompressed_direct`);
  the safe API (`crates/openexr`) reads tiles as the C++ library does and never sets the
  skips on them.

### I-35. Core cannot write a deep tile without samples

- **Upstream:** `exr_write_tile_chunk` and `exr_write_deep_tile_chunk` refuse a chunk without
  packed data (`if (!packed_data || packed_size == 0)`, src/lib/OpenEXRCore/chunk.c:2160-2166
  @ v3.5.5), where the scanline writer refuses only a size without data (lines 1710-1716). A
  deep tile whose pixels all hold no samples has no packed data.
- **Who notices:** writers of deep tiled files through Core: such a tile cannot be written, so
  neither can the file, though the C++ library writes it (with its own writer) and Core reads
  it back.
- **A fix:** take a deep tile without packed data, as the scanline writer takes a scanline
  chunk without it.
- **Status:** **fixed**, deviation D-22 (owner, 2026-11-07: "anything that is a bug we can
  fix") (`crates/openexr-core/src/chunk_write.rs`); checked by
  `crates/openexr/tests/heavy_write.rs`, whose deep MIP- and RIP-mapped files, tiles without
  samples among them, read back through Core 3.5.5 as written.
### I-36. B44 decodes every chunk through a buffer of whole channels and a second pass

- **Upstream:** `uncompress_b44_impl` decodes each channel's 4-by-4 blocks into a scratch
  buffer of whole channels, then copies each line of each channel from it to the chunk's
  lines (src/lib/OpenEXRCore/internal_b44.c:522-657 @ v3.5.5).
- **Who notices:** no one in the results; it costs a second pass over every chunk, and the
  scratch buffer's memory traffic, which grows with the threads decoding at once.
- **A fix:** for a chunk whose channels are all unsampled (each of the chunk's lines), walk
  the block headers first, with upstream's checks in its order, then decode four lines at a
  time across the channels straight into the chunk's lines; chunks with sampled channels keep
  upstream's path. The same bytes, the same errors, and nothing written on an error, as
  upstream writes the lines only after decoding every block.
- **Status:** **fixed**, deviation D-23 (owner, 2026-11-09: the PIZ and B44 proposal)
  (`crates/openexr-core/src/internal_b44.rs`); checked against the wheel's pixels and refusals,
  damaged files among them (`crates/openexr-core/tests/heavy_decode.rs`), on Windows and Rocky
  Linux 9. B44 decodes 22 to 35% faster on one thread (`docs/baseline.md`).

### I-37. DWA decodes every channel of a chunk, a stage at a time, to read any of them

- **Upstream:** `DwaCompressor_uncompress` inflates all of a chunk's unknown, AC, DC and RLE
  data, decodes every channel into its planar buffers and copies them to the chunk's lines
  (src/lib/OpenEXRCore/internal_dwa_compressor.h @ v3.5.5), then the unpack stage copies the
  channels the caller gave a buffer for. The whole chunk is read from the file first.
- **Who notices:** whoever reads a few channels of many: reading RGBA from a 64-channel frame
  costs as much as reading all of it, and a chunk's intermediate buffers (megabytes) are
  written and read back through memory, which many readers at once then share.
- **A fix:** a decoder beside the ported stages, taken by `exr_decoding_run`'s port when the
  chunk's channels are unsampled, the unpack stage is one of Core's own and the caller's layout
  fits (`crates/openexr-core/src/internal_dwa_direct.rs`):
  - only the wanted channels (and the others of their colour set) are decoded, a row of 8x8
    blocks at a time from AC values to the caller's lines, within the CPU's cache;
  - Huffman-coded AC values are decoded only as far as the last wanted channel's; the unknown
    data, the DC values, the RLE data and AC values stored with deflate are inflated whole, and
    their checksums compared, when a wanted channel needs them, and not at all otherwise (of
    the unknown data only the wanted channels' bytes are kept: `zlib_decompress_pieces`).
    Until 2026-12-27 the unknown data was inflated only as far as the last wanted channel's,
    its checksum not compared: damaged pixels could pass for good ones;
  - where that leaves out some channels of a large chunk, only the front of it (its counters and
    rules) and the sections needed are read from the file;
  - on CPUs with AVX2 and F16C, one kernel does the inverse DCT of up to three channels'
    blocks, the inverse colour transform and the conversion to half
    (`internal_dwa_avx.rs`, `blocks`): the operations of the SSE2 and AVX kernels the port of
    each wheel's build takes, in their order, without fused multiply-adds.

  Anything unusual, damage included, is left to the ported stages, which start the chunk again
  and give upstream's result or error.
- **Status:** **fixed**, deviation D-24 (owner, 2026-12-25). `tests/dwa_direct.rs` compares it
  with the ported stages on random files, layouts and damage, and asserts which chunks take it;
  the kernel is compared with the ported kernels of both builds in
  `internal_dwa_direct.rs`' unit test; `tests/heavy_decode.rs` and `openexr-rs`' `heavy_read.rs`
  and `heavy_fuzz.rs` compare the pixels and refusals with the wheel's, on Windows and on Rocky
  Linux 9 (`dwa_direct.rs` and `heavy_decode.rs` on emulated CPUs too). Results and speed:
  `docs/baseline.md`, "DWA for a viewer".

### I-38. OpenJPH reads a component with an NLT segment of type 0 as zeros

- **Upstream:** an NLT segment of type 0 says a component has no nonlinearity (JPEG 2000 Part
  2, A.3.10), as no segment does; but `tile::pull` converts a component's samples only for
  types 2, 3 and 4 or with no segment at all, so the line it returns is never written
  (`external/OpenJPH/src/core/codestream/ojph_tile.cpp:455-575` @ OpenJPH 0.33.0). The same
  goes for type 3 on an unsigned component. Reported to OpenEXR (#2931, open on 2026-12-26);
  OpenJPH has fixed it since 0.33.0 (its #421), in no release yet.
- **Who notices:** readers of HTJ2K and LJ2K chunks that another encoder wrote with such a
  segment: the channel reads as zeros, without an error (the line's memory is `malloc`ed and
  never set, and the wheels give zeros). OpenEXR writes no NLT segment for a UINT channel.
- **A fix:** treat type 0 as no segment, as OpenJPH's #421 does; it comes with the OpenEXR that
  bundles it.
- **Status:** matched: the lines a codestream returns start as zeros
  (`crates/openexr-openjph/src/codestream.rs`). Checked against the wheel by
  `heavy_decode::images_decode_as_the_wheel_does` on images crafted so
  (`oracle/craft_atk.py`, `nlt0`).

### I-39. What becomes of a damaged chunk depends on the chunks decoded before it

- **Upstream:** a decode pipeline moved to its next chunk (`exr_decoding_update`,
  src/lib/OpenEXRCore/decoding.c:527-559 @ v3.5.5) keeps what the last one left. The HTJ2K codec
  reads a chunk's header, its magic number and channel map, only when the pipeline's map is not
  the part's size yet (`ht_undo_impl`, src/lib/OpenEXRCore/internal_ht.cpp), so a pipeline that has
  decoded a chunk takes the next one's header for good without looking; one that has not refuses a
  damaged one. The buffers stay as large as the largest chunk needed, and a ZIP chunk that inflates
  past its size is `EXR_ERR_OUT_OF_MEMORY` in its own buffer, `EXR_ERR_CORRUPT_CHUNK` in a larger
  one. The C++ library keeps a pipeline per task, so which pipeline a chunk falls to depends on the
  threads.
- **Who notices:** readers of damaged files: a chunk refused in one run is decoded in another.
- **A fix:** start each chunk as a new pipeline would.
- **Status:** matched where the wheel's behaviour is given (`read_pixels`, `read_tiles`, Core's own
  functions). The reads that report each chunk decode each as if alone
  (`Context::decoding_restart`), so their report and pixels are the same on any threads. Checked
  against Core reading each chunk in a pipeline of its own by `heavy_chunks`.

### I-40. OpenJPH's kernels go sample by sample, or byte by byte, where whole vectors would do

- **Upstream:** (external/OpenJPH/src/core @ OpenJPH 0.33.0) the AVX-512 block encoder writes
  its MagSgn and VLC streams a byte at a time (`ms_encode`, `vlc_encode`,
  `coding/ojph_block_encoder_avx512.cpp:336-371, 442-462`), where its AVX2 encoder already
  writes whole words between stuffed bits (`ms_drain`); the AVX2 block decoder, taken on
  AVX-512 CPUs too, reads the 32-bit MagSgn stream two quads at a time
  (`decode_two_quad32_avx2`, `coding/ojph_block_decoder_avx2.cpp`); the 5/3 wavelet's two
  lifting steps go over a line one after the other, each loading, a sample aside, what the one
  before stored (`transform/ojph_transform_avx2.cpp`), as the 9/7's do in AVX-512; and the LUT
  conversions gather an entry and the one after it separately
  (`transform/ojph_colour_avx2.cpp`).
- **Who notices:** no output differs; HTJ2K and LJ2K are slower than they need be.
- **The port:** writes the encoder's streams in whole words where no bit is stuffed; reads
  four quads at a time on CPUs with AVX-512 VBMI2 (F, BW, VL, CD and VBMI2: Ice Lake, Zen 4 and
  later); lifts a 32-bit 5/3 line in one pass, and a 9/7 line with each vector's neighbours
  taken from registers; gathers neighbouring entries together. Elsewhere, upstream's loops.
- **How it is checked:** each kernel against the port of upstream's, bit for bit
  (`block_encoder_avx512.rs`, `block_decoder_avx2.rs`, `transform_avx2.rs`), and the files and
  pixels against Core's and the wheel's (`heavy_harness`, `heavy_decode`).
- **Status:** fixed in the port as deviation D-25 (speed only).

### I-41. PXR24 sums the differences of a HALF line a pixel at a time

- **Upstream:** `undo_pxr24_impl` joins each pixel's two bytes and adds them to the pixel
  before, one at a time (src/lib/OpenEXRCore/internal_pxr24.c:353-361 @ v3.5.5), where ZIP's
  `reconstruct` does the same kind of sum in whole vectors.
- **Who notices:** no output differs; PXR24 reads are slower than they need be. The port's loop
  also ran 8% slower or faster by where the linker put it.
- **The port:** sums eight pixels at a time with SSE2 (`internal_zip_simd.rs`).
- **How it is checked:** against upstream's loop at every width up to 130
  (`internal_pxr24.rs`), and the pixels against the wheel's (`heavy_decode`).
- **Status:** fixed in the port as deviation D-26 (speed only).

### I-42. PIZ's Huffman coder takes a value, a bit or a byte at a time

- **Upstream:** `hufBuildEncTable` finds the code lengths with a heap and linked lists walked
  once a merge; `hufEncode` puts each code out byte by byte; `fasthuf_decode` looks up one value
  at a time, branching on whether its code is longer than 12 bits, which nothing foretells; and
  `fasthuf_initialize` reads the code lengths a byte at a time and searches for the length of
  each of 4096 table entries (src/lib/OpenEXRCore/internal_huf.c:295-459, 776-851, 1132-1551,
  1597-1819 @ v3.5.5).
- **Who notices:** no output differs; PIZ takes up to twice the time it need, and DWA with it
  for its AC values.
- **The port:**
  - the code lengths come from two sorted queues (`build_enc_table`, which says why they are
    the heap's), and the codes go out in 64-bit words;
  - a stream is read by `internal_huf_quick.rs`, with no branch on a code's length, as the next
    code's place follows from lengths in one small table (until 0.1.1 up to two values a table
    lookup; since then at four places of the stream at once: I-50). As soon as anything is not as
    it should be (a bit left at the end included), the port of upstream's decoder starts the
    stream again, so what is refused, and the error, are upstream's;
  - the tables are filled by ranges, and the code lengths read four bytes at a time.
- **How it is checked:** the codes against the ported heap, the bits against the ported loop, and
  the values and refusals against the ported decoder, whole and in parts, for good and damaged
  streams (`internal_huf.rs`' unit tests); the files against the wheel's, and damaged ones, in the
  heavy tier.
- **Status:** fixed in the port as deviation D-27 (speed only).

### I-43. PIZ's wavelet takes one block of four values at a time

- **Upstream:** `wav_2D_encode` and `wav_2D_decode` transform a block of 2 x 2 values at a time, one
  component of a pixel after another, at every level (src/lib/OpenEXRCore/internal_piz.c:233-461
  @ v3.5.5); `bitmapFromData` sets a bit for each value, waiting for the bit before when it is in
  the same byte, and the tables test each of the 65,536 bits.
- **Who notices:** no output differs; the wavelet is a third of the time PIZ takes.
- **The port:** the levels whose blocks lie within 128 bits, all but a sixteenth of the work, go
  two lines at a time with AVX2, both components together (`internal_piz_simd.rs`); the port of
  upstream's loop does the rest, and everything on a CPU without AVX2. Upstream's decoder for
  14-bit data keeps 32-bit intermediates: where one would not fit 16 bits (damaged data only) the
  block goes through the ported arithmetic. The values used are marked a byte each, and the
  tables visit the bits that are set.
- **How it is checked:** against the ported loops, for channels of every size up to 39 by 8 and some
  large ones, both bases, one and two components, and any values (`internal_piz.rs`' unit test);
  the files and pixels against the wheel's in the heavy tier.
- **Status:** fixed in the port as deviation D-28 (speed only).

### I-44. PIZ decodes every channel of a chunk to read any of them

- **Upstream:** `internal_exr_undo_piz` undoes the wavelets of all channels, puts all values through
  the table, and copies them to the chunk's unpacked buffer (src/lib/OpenEXRCore/internal_piz.c:625-786
  @ v3.5.5); then the unpack stage copies the channels the caller gave a buffer for.
- **Who notices:** whoever reads some of the channels, or into pixels side by side.
- **The port:** the wanted channels' wavelets alone, their values through the table on their way
  to the caller's buffers (`internal_piz_direct.rs`), when the chunk's channels are unsampled, the
  stages are Core's own and the caller's layout fits. The Huffman data is one stream for the
  chunk, decoded whole, and all a chunk can have wrong shows there or before: nothing is written
  to the caller's buffers for a damaged chunk, whichever channels are wanted, and the ported
  stages give upstream's error.
- **How it is checked:** `tests/dwa_direct.rs` compares it with the ported stages on random files,
  layouts and damage (the same bytes, the same refusals, none unseen, the buffers as the stages
  leave them); the pixels against the wheel's in the heavy tier.
- **Since 0.1.1:** each channel's wavelet is undone as soon as its values are decoded (I-50), and
  halves asked for as R, G, B and A side by side are stored once; 0.1.1 stored them twice.
- **Status:** in the port as deviation D-29.

### I-45. ZIP undoes its predictor and its reordering one after the other

- **Upstream:** `internal_zip_reconstruct_bytes` sums a chunk's differences in place, 16 bytes at a
  time or (GCC's builds) one, then goes over it again to interleave its halves
  (src/lib/OpenEXRCore/internal_zip.c:49-253 @ v3.5.5).
- **Who notices:** no output differs; ZIP and ZIPS reads are up to a tenth slower than they need
  be.
- **The port:** one pass with AVX2, both halves at once, the second from the sum of the first
  (`internal_zip_simd.rs`, `reconstruct_interleaved`); the ported kernels elsewhere.
- **How it is checked:** against the scalar versions for every length up to 400 and some larger
  (`internal_zip.rs`' unit test); the pixels against the wheel's in the heavy tier.
- **Status:** fixed in the port as deviation D-30 (speed only).

### I-46. An uncompressed chunk is read a channel's line at a time

- **Upstream:** `read_uncompressed_direct` calls the stream's read function for each line of each
  channel (src/lib/OpenEXRCore/decoding.c:92-150 @ v3.5.5): 17,520 system calls for an image of 20
  channels and 876 lines, more than ten times the time of copying the pixels.
- **Who notices:** no output differs; uncompressed files read into planes of their own types, the
  more so on several threads (I-47) and with small tiles (upstream's PR #2951, open).
- **The port:** one read of the chunk, its lines copied out (`decoding.rs`, `copy_lines`), when the
  chunk's size is that of its channels' lines. If that read fails or comes up short, nothing is
  reported and upstream's loop runs, which gives upstream's error. A file in memory
  (`Context::set_in_memory`, `open_bytes`) keeps upstream's loop: there a read is only a copy, and
  the buffer would add a second.
- **How it is checked:** `crates/openexr/tests/files.rs` counts the reads; the pixels against the
  wheel's, and every kind of damage against Core, in the heavy tier.
- **Status:** fixed in the port as deviation D-31 (speed only).

### I-47. A file's chunks are read one at a time

- **Upstream:** the C++ library reads every chunk's leader on the calling thread before it decodes
  any (src/lib/OpenEXR/ImfScanLineInputFile.cpp:416-520 @ v3.5.5), then each chunk's bytes with a call
  of their own. On Windows calls on one file handle wait for each other, whichever threads make them.
- **Who notices:** no output differs; files of small chunks (NONE, RLE, ZIPS, ZSTD) read by several
  threads.
- **The port:** a thread says which chunks it decodes next (`read_ahead.rs`,
  `Context::read_ahead`), and their bytes, leaders among them, are read up to 1 MiB at a time and
  Core's reads copied from there. Only chunks one after another in the file are read together, so
  no byte outside the read's own chunks is asked for, and none is read ahead twice. A read not held
  whole is made as upstream makes it, with its result and its error. Leaders are then read as the
  chunks are decoded: the read's error is still that of the first refused leader, whatever is wrong
  with the data of the chunks before it. A caller's own stream is never read ahead, nor is a DWA
  chunk of which only some channels are wanted (I-37).
- **How it is checked:** every damaged file of `tests/common/damage.rs`, on disk against its bytes in
  memory, which are not read ahead (`tests/files.rs`, `tests/heavy_files.rs`); chunks in any order in
  the file; which bytes are read (`read_ahead.rs`' unit tests); the order of the errors against
  Core's leaders. On 2026-12-29 the 440,424 outcomes of those files (pixels, reports, errors) were
  also compared with the code before the change: all the same.
- **Status:** fixed in the port as deviation D-32 (speed only).

### I-48. PIZ's encoder allocates its tables for each chunk

- **Upstream:** the C allocator hands the same blocks back from chunk to chunk; the port's tables
  were new `Vec`s, several of 0.5 MB, which Windows gives and takes back page by page.
- **Who notices:** no output differs; PIZ writes, and a little of DWA's.
- **The port:** the thread keeps them (`buffer_pool.rs`, as the decoder's).
- **How it is checked:** the codes against upstream's heap, the bytes against the wheel's (heavy
  tier), whose builds fill a kept buffer with a pattern first.
- **Status:** in the port as deviation D-33 (speed only).

### I-49. No ZIP level is fast

- **Upstream:** libdeflate 1.26's level 1 takes 0.69 to 0.95 of the time of level 4, the
  default (`external/deflate/lib/deflate_compress.c:2451-2523` @ libdeflate v1.26), so no setting
  makes ZIP writes much faster. libdeflate's pull request
  [#501](https://github.com/ebiggers/libdeflate/pull/501) (open on 2026-12-29) rewrites level 1:
  two positions hashed and compared at a time, a hash table never rebased, noise skipped, and
  tokens written eight at a time with AVX2.
- **Who notices:** whoever writes ZIP files and would rather wait less than have the smallest file.
- **The port:** has it apart from the levels (`openexr_deflate::Compressor::new_fast`), used only
  where a caller asks (`WriteOptions::fast_zip`): 4.4 to 5.9 times as fast as level 4 on the
  streams of three images. The streams are #501's byte for byte (`tests/fast_streams.rs`), and the
  wheel reads the files (`crates/openexr/tests/heavy_fast_zip.rs`).
- **Status:** in the port as deviation D-34, off unless asked for.

## Undefined behaviour the port does not copy

### U-1. A string created from no data has an unset terminator

- **Upstream:** `exr_attr_string_create_with_length` with NULL data and a positive length
  allocates `len + 1` bytes but zeroes only `len` of them (`memset (outs, 0, len)`), so the
  byte at `str[len]` is whatever the allocator returned
  (`src/lib/OpenEXRCore/string.c:132-139` @ v3.5.5). `exr_attr_string_set_with_length` zeroes
  all `len + 1` (line 221).
- **Who notices:** code that reads such a string as a C string (`%s`, `strcmp`) past its
  `length` bytes; Core itself creates them only to fill them right away.
- **The port:** zeroes the whole buffer, so `str[len]` is 0. Nothing Core writes depends on
  the byte.
- **Status:** the port's choice; listed for the owner's review.

### U-2. An array shorter than its stated length

- **Upstream:** the attribute constructors take a pointer and a count and copy (or keep) that
  many elements: `exr_attr_float_vector_create`/`_init_static`
  (`src/lib/OpenEXRCore/float_vector.c:61-127`), `exr_attr_bytes_create` (hint and data,
  `bytes.c:70-101`) and `exr_attr_preview_create` (`preview.c:54-76`) @ v3.5.5, and the
  setters that copy into an attribute of the same size: `exr_attr_set_bytes`,
  `exr_attr_set_float_vector`, `exr_attr_set_preview` and `exr_attr_set_string_vector`
  (`part_attr.c:1294-1405`, `1612-1702`, `1882-1976`, `2156-2279`). An array with fewer
  elements is read past its end. Likewise `exr_read_chunk` and `exr_read_deep_chunk`
  (`chunk.c:1519-1675`) write past the end of a buffer smaller than the chunk.
- **Who notices:** callers passing a count larger than their array; C cannot tell.
- **The port:** the array is a slice, so its length is known; a slice shorter than the count
  is refused with `EXR_ERR_INVALID_ARGUMENT` and its default message.
- **Status:** the port's choice; listed for the owner's review.

### U-3. A new m44d attribute is half zeroed

- **Upstream:** `attr_init` zeroes an `EXR_ATTR_M44D` value as an `exr_attr_m44f_t`, 64 of its
  128 bytes; the last eight doubles are what `alloc_fn` returned
  (`src/lib/OpenEXRCore/attributes.c:126-130` @ v3.5.5).
- **Who notices:** a caller that reads an m44d attribute it added before setting it; parsed
  attributes are filled from the file.
- **The port:** zeroes all sixteen doubles.
- **Status:** the port's choice; listed for the owner's review.

### U-4. exr_attr_set_channels on an attribute of another type

- **Upstream:** `exr_attr_set_channels` finds the attribute by name and, without checking its
  type, destroys `attr->chlist` and stores a channel list there
  (`src/lib/OpenEXRCore/part_attr.c:1446-1466` @ v3.5.5). On an attribute of another type
  that union member is another value read as a pointer: memory Core does not own is freed and
  written.
- **Who notices:** callers setting a channel list under a name already used by another type.
- **The port:** refuses it with `EXR_ERR_ATTR_TYPE_MISMATCH` and its default message, as the
  sibling setters refuse a type mismatch.
- **Status:** the port's choice; listed for the owner's review.

### U-5. exr_attr_set_user after a failed add, or with a built-in type name

- **Upstream:** `exr_attr_set_user` adds a missing attribute with
  `exr_attr_list_add_by_type` and then uses `attr->opaque` whatever the add returned
  (`src/lib/OpenEXRCore/part_attr.c:2531-2557` @ v3.5.5). After a failed add `attr` is NULL;
  with a built-in type name (`"int"`, `"box2i"`, ...) the attribute is not opaque and the
  union member read as `opaque` is another value.
- **Who notices:** callers passing an invalid name or type, or a built-in type name.
- **The port:** returns the add's error; a non-opaque attribute is refused with
  `EXR_ERR_ATTR_TYPE_MISMATCH` and its default message (the attribute stays added).
- **Status:** the port's choice; listed for the owner's review.

### U-6. Copying a required attribute name that has another type

- **Upstream:** `copy_attr`, under `exr_copy_unset_attributes`, adds a source attribute named
  `compression`, `dataWindow`, `displayWindow` or `lineOrder` with the source's type, and
  reads its value as that name's type to update the part (`srca->uc`, `*(srca->box2i)`)
  whatever the type is (`src/lib/OpenEXRCore/part_attr.c:257-325` @ v3.5.5); a copied
  `tiles` is read as a tile descriptor by `internal_exr_compute_tile_information` after the
  loop (line 577). A write
  context can hold such an attribute: `exr_attr_set_int (f, 0, "compression", 1)` adds an int
  named `compression`. Reading another type's union member reads a pointer's byte, or follows
  an int as a pointer.
- **Who notices:** callers copying from a part that holds a required name with a wrong type.
- **The port:** refuses the copy with `EXR_ERR_ATTR_TYPE_MISMATCH` and its default message,
  before adding anything; the attributes copied before it stay.
- **Status:** the port's choice; listed for the owner's review.

### U-7. A tile index past 2^31 within its level

- **Upstream:** `validate_and_compute_tile_chunk_off` adds `tiley * numx + tilex` to the chunk
  offset in `int` (`src/lib/OpenEXRCore/chunk.c:109` and `170` @ v3.5.5), which overflows for
  a level of more than 2^31 tiles; it then checks only `chunkoff >= chunk_count`. A header
  whose chunk count wrapped (I-4) can pass a negative offset, and the chunk table is read
  before its start.
- **Who notices:** crafted files with huge data windows and small tiles.
- **The port:** wraps the sum as the wheels' code does, and refuses a negative offset with the
  same `EXR_ERR_UNKNOWN` "Invalid tile chunk offset" error.
- **Status:** the port's choice; listed for the owner's review.

### U-8. States header validation already excludes

- **Upstream:** `read_and_validate_chunk_leader` divides by the part's lines per chunk
  (`src/lib/OpenEXRCore/chunk.c:381` @ v3.5.5), a hardware trap for 0, and
  `validate_and_compute_tile_chunk_off` indexes the tile level arrays by levels it has only
  compared with the level counts (lines 37-160). Header parsing and the tile information
  never leave 0 lines per chunk, nor arrays shorter than the counts.
- **Who notices:** nobody through the API; the checks keep the port from panicking should an
  internal state ever break them.
- **The port:** refuses 0 lines per chunk with `EXR_ERR_BAD_CHUNK_LEADER`, and level arrays
  shorter than the level counts with the existing "Tile descriptor data missing or corrupt".
- **Status:** the port's choice; listed for the owner's review.

### U-9. Decoding outside the caller's buffers

- **Upstream:** the decode pipeline writes each channel at `decode_to_ptr` plus the pixel
  and line strides, and reads the unpacked data by the channels' sizes, without bounds
  (`src/lib/OpenEXRCore/decoding.c:92-150`, `unpack.c:209-1299` @ v3.5.3); a layout that
  reaches outside the caller's memory writes outside it.
- **Who notices:** callers whose strides or buffers do not fit the chunk.
- **The port:** a channel names one of the run's buffers and an offset into it
  (`crates/openexr-core/src/coding.rs`, `BufferRef`). Before writing anything, each of the
  pipeline's own stages (the direct read and every unpack routine) works out the whole set
  of bytes it will write, with the routine's own pattern (the interleaved paths, for
  instance, start from channel 0's or channel `n - 1`'s position and advance by channel 0's
  line stride), and refuses a layout that reaches outside its buffer with
  `EXR_ERR_INVALID_ARGUMENT` and "Channel %d (%s): the output reaches outside buffer %d
  (bytes %lld to %lld; the buffer holds %llu)", leaving the buffers untouched; every store is
  bounds-checked as well. Layouts inside the buffers, negative strides included, decode as
  upstream does, byte for byte. Checked by `unpack::tests` (a buffer one byte short, a
  bottom-up tile, each fast path against `generic_unpack`). The deep unpackers check the same
  way: each channel's run of samples, or each pixel's samples at its pointer; a table of
  pointers (`EXR_DECODE_NON_IMAGE_DATA_AS_POINTERS`) is one of the run's buffers, each 8-byte
  entry a `BufferRef::to_pointer` value (0 for NULL), so that the strides count in
  `sizeof (void*)` as upstream's do.
- **Status:** the port's choice, made up front at the owner's request (2026-11-07).

### U-10. RLE coding writes up to a run past its output buffer

- **Upstream:** `internal_rle_compress` (behind `exr_rle_compress_buffer` and the RLE
  compressor) checks the output size only after writing each run, so the run that crosses
  the end of the buffer, up to 128 bytes, is written past it
  (`src/lib/OpenEXRCore/internal_rle.c:17-63` @ v3.5.5); the size it returns is then larger
  than the buffer.
- **Who notices:** callers of `exr_rle_compress_buffer` with a buffer smaller than the coded
  data; the RLE compressor's buffer is sized for its input (Phase 6 will say how much).
- **The port:** returns the same size and writes the same bytes inside the buffer, and
  nothing past it. Checked by `internal_rle::tests::rle_compress_stops_at_its_buffer`.
- **Status:** the port's choice; listed for the owner's review.

### U-11. exr_chunk_default_initialize divides by a zero tile size

- **Upstream:** `exr_chunk_default_initialize` divides by the tile width and height
  (`src/lib/OpenEXRCore/chunk.c:796-797` @ v3.5.5), which a write or temporary context can
  hold as 0 (`exr_set_tile_descriptor` stores any size); the division traps.
- **Who notices:** callers of the chunk initializer (the C++ library's compressors among
  them) on a part with a zero tile size.
- **The port:** refuses it with `EXR_ERR_INVALID_ARGUMENT`, as the function's other refusals.
- **Status:** the port's choice; listed for the owner's review.

### U-12. Encoding outside the caller's buffers

- **Upstream:** the pack stage reads each channel at `encode_from_ptr` plus the pixel and line
  strides, without bounds, and writes the packed buffer by the channels' sizes; the RLE stage
  and the write stage read the packed and compressed buffers by `packed_bytes` and
  `compressed_bytes` (`src/lib/OpenEXRCore/pack.c:20-188`, `internal_rle.c:93-124`,
  `encoding.c:31-94` @ v3.5.5). A layout that reaches outside the caller's memory reads
  outside it, and a channel without a pointer is read through NULL.
- **Who notices:** callers whose strides or buffers do not fit the chunk, or who change the
  pipeline's sizes or buffers between stages.
- **The port:** a channel names one of the run's input buffers and an offset into it. Before
  reading anything, the pack stage works out the whole set of bytes it will read and refuses
  a layout that reaches outside its buffer with `EXR_ERR_INVALID_ARGUMENT` and "Channel %d
  (%s): the input reaches outside buffer %d (bytes %lld to %lld; the buffer holds %llu)";
  every other read and write past a buffer, and a missing channel buffer, is refused with
  `EXR_ERR_INVALID_ARGUMENT`. Layouts inside the buffers encode as upstream does, byte for
  byte. Checked by `encoding::tests::input_one_byte_short_is_refused`.
- **Status:** the port's choice, as U-9.

### U-13. DWA reads past its AC buffer, and trusts its row layout

- **Upstream:** `DwaCompressor_uncompress` checks the AC count against the AC buffer only when
  the chunk has compressed AC data (`src/lib/OpenEXRCore/internal_dwa_compressor.h:978-986`
  @ v3.5.5); a chunk that claims AC values without any makes the lossy decoders read the
  buffer as far as the count says, past its end (`internal_dwa_decoder.h:138`). The decoders
  and the RLE and UNKNOWN copies write each channel's rows where the row layout puts them,
  without checking them against the unpacked buffer (`internal_dwa_decoder.h:590-776`,
  `internal_dwa_compressor.h:1245-1322`).
- **Who notices:** readers of corrupt DWAA/DWAB chunks.
- **The port:** the decoders read the AC buffer as far as it goes and refuse a chunk whose AC
  values run past it with `EXR_ERR_CORRUPT_CHUNK`; every read and write outside the planar,
  RLE and unpacked buffers is refused the same way. Chunks that stay inside their buffers
  decode as upstream decodes them, bit for bit.
- **Status:** the port's choice, as U-9.

### U-14. The DWA compressor goes on after its buffers fail to allocate

- **Upstream:** `DwaCompressor_compress` stores the result of `DwaCompressor_initializeBuffers`
  and overwrites it with the next call's before checking it
  (`src/lib/OpenEXRCore/internal_dwa_compressor.h:260-274` @ v3.5.5), so a chunk whose AC, DC,
  RLE or planar buffers could not be allocated is compressed through NULL pointers.
- **Who notices:** writers of DWAA/DWAB chunks too large for the memory at hand.
- **The port:** returns the allocation's `EXR_ERR_OUT_OF_MEMORY`. Every read and write the
  compressor makes outside its buffers is refused with `EXR_ERR_INVALID_ARGUMENT`, as U-12.
- **Status:** the port's choice, as U-9.

### U-15. OpenJPH reads an NLT segment past its end

- **Upstream:** `param_nlt::read` reads each field of an NLT segment and goes on when a read
  comes up short, using the field's uninitialized bytes; the codestream ignores its result
  (`external/OpenJPH/src/core/codestream/ojph_params.cpp:2596-2718` and
  `ojph_codestream_local.cpp:863` @ OpenJPH 0.32.0). For a LUT of 1-byte points it reads the
  size of the whole table's storage into the points, which lie at the storage's end, so it
  writes past the allocation and swallows the bytes after the segment.
- **Who notices:** readers of truncated or crafted HTJ2K chunks; OpenEXR writes 2- and 4-byte
  points only.
- **The port:** refuses the segment (an OpenJPH error with code 0 and no message), which
  Core reports as `EXR_ERR_CORRUPT_CHUNK`.
- **Status:** **closed**: OpenJPH 0.33.0 checks every read (errors 0x000501E1 to 0x000501E3,
  `ojph_params.cpp:2723-2854` @ OpenJPH 0.33.0) and reads 1-byte points one at a time; the
  port has upstream's code and messages.

### U-16. OpenJPH follows a missing DFS segment when sizing a component

- **Upstream:** `param_siz::get_recon_downsampling` looks up the DFS segment a COD or COC names
  and uses it without checking it was found
  (`external/OpenJPH/src/core/codestream/ojph_params.cpp:949-962` @ OpenJPH 0.32.0), so a
  codestream naming a DFS index it lacks makes `get_recon_width`/`get_recon_height`, which Core
  calls right after reading the headers, dereference NULL.
- **Who notices:** readers of crafted HTJ2K chunks; OpenEXR writes no DFS segment.
- **The port:** refuses it (an OpenJPH error), which Core reports as
  `EXR_ERR_CORRUPT_CHUNK`. The resolutions' own DFS checks (codes 0x00070001/2 and
  0x00070011/2) are ported as upstream's.
- **Status:** **closed**: OpenJPH 0.33.0 keeps the plain factor when the segment is missing
  (`ojph_params.cpp:966-981` @ OpenJPH 0.33.0), and so does the port.

### U-17. OpenJPH's block decoders write the row after an odd-height codeblock

- **Upstream:** the HT block decoders decode rows in pairs and write the second row of the last
  pair even when the codeblock's height is odd
  (`external/OpenJPH/src/core/coding/ojph_block_decoder32.cpp:1155-1309` @ OpenJPH 0.33.0, and
  `ojph_block_decoder64.cpp:1203-1312`); the codeblock's buffer is `stride * nominal height`
  (`ojph_codeblock.cpp:72-112`), so a codeblock of the nominal height with an odd one (1, with
  precincts of 2 rows at a level) writes a row into the next allocation of the codestream.
- **Who notices:** readers of crafted HTJ2K chunks; OpenEXR's codeblocks are 32 rows high.
- **The port:** gives each codeblock's buffer a spare row, which takes the write; the samples
  pulled are the same.
- **Status:** **closed**: OpenJPH 0.33.0's buffer holds an even number of rows
  (`ojph_codeblock.cpp:75-117` @ OpenJPH 0.33.0), and the port's is the same size.

### U-18. OpenJPH addresses a 64-bit irreversible codeblock's line as 64-bit samples

- **Upstream:** `codeblock::pull_line` hands the 64-bit conversion `line->i64 + line_offset`,
  but an irreversible line holds floats, so the floats land at `2 line_offset` and the clearing
  of a zero codeblock covers `2 cb_size.w` floats
  (`external/OpenJPH/src/core/codestream/ojph_codeblock.cpp:234-271` @ OpenJPH 0.33.0); past
  the first codeblock of a row it writes outside its place, and past the line's end outside
  the line.
- **Who notices:** readers of irreversible HTJ2K codestreams of more than 30 bit planes, which
  OpenEXR does not write.
- **The port:** writes where upstream writes while that is inside the line's storage, and
  refuses (an OpenJPH error) past it.
- **Status:** matched where upstream stays in its memory; the port's choice past it, as U-9.

### U-19. OpenJPH's block encoder reaches past its line arrays for 1024-wide codeblocks

- **Upstream:** `ojph_encode_codeblock32/64` keep a row's exponents and contexts in arrays of
  513 bytes (`e_val`, `cx_val`), two samples a byte plus one; for a codeblock 1024 samples wide
  the first row writes the 514th byte and the next rows read it, and the 514th byte of `cx_val`
  is read without being written
  (`external/OpenJPH/src/core/coding/ojph_block_encoder.cpp:542-1023` @ OpenJPH 0.33.0).
- **Who notices:** writers of codestreams with 1024-wide codeblocks; OpenEXR's are 128 wide.
- **The port:** gives the arrays room for it, zeroed, which is what the bytes would hold if
  nothing else wrote them.
- **Status:** the port's choice, as U-9.

### U-20. OpenJPH has no conversion for an irreversible codeblock of 64-bit samples

- **Upstream:** `codeblock_fun::init` sets `tx_to_cb64` to NULL for an irreversible
  codeblock (`external/OpenJPH/src/core/codestream/ojph_codeblock_fun.cpp:147-341`
  @ OpenJPH 0.33.0), and `codeblock::push` calls it for one whose precision exceeds 32 bits.
- **Who notices:** writers of irreversible codestreams of more than 30 bit planes; OpenEXR's
  lossy components are coded in 32 bits.
- **The port:** refuses the codeblock (an OpenJPH error), which Core reports as
  `EXR_ERR_INCORRECT_CHUNK`.
- **Status:** the port's choice, as U-9.

### U-21. Core keeps or releases write locks it should not

- **Upstream:** in a write context (`EXR_CONTEXT_WRITE`), `exr_get_chunk_table` and
  `exr_validate_chunk_table` take the context's lock (`EXR_LOCK_WRITE_AND_DEFINE_PART`) and
  return without releasing it (`src/lib/OpenEXRCore/part.c:447-502` @ v3.5.5), so the next call
  that locks deadlocks on Linux (a default pthread mutex) and recurses on Windows (a critical
  section); `exr_get_file_name` releases the lock without having taken it (`context.c:410-424`),
  undefined for both; and `exr_write_tile_chunk_info` keeps it when refusing a level above 255
  (`chunk.c:2036-2042`), which the level checks before it make unreachable.
- **Who notices:** callers of those functions on a context being written, from any thread.
- **The port:** has no locks: a context is borrowed (`&mut` to write), so these calls neither
  deadlock nor release anything.
- **Status:** the port's choice (`internal_structs.h`'s locks are Rust borrows,
  `upstream-map.toml`).

### U-22. OpenJPH's AVX-512 and AVX2 block encoders write their buffers unchecked

- **Upstream:** the AVX-512 block encoder's `mel_emit_bit` and `vlc_encode`
  (`external/OpenJPH/src/core/coding/ojph_block_encoder_avx512.cpp`), and the AVX2 encoder's
  `mel_emit_bits`, `vlc_drain` and `ms_drain` (`ojph_block_encoder_avx2.cpp`) @ OpenJPH 0.33.0,
  store into their buffers with no bound check; the buffers are sized "more than enough" (MEL
  192, VLC 2880, MagSgn 17477 bytes for 4096 samples), so no codeblock reaches the end.
- **Who notices:** no one with a valid codeblock; no OpenEXR codeblock comes near the sizes.
- **The port:** refuses a store past any of them with the generic encoder's messages
  (0x00020001 MEL, 0x00020002 VLC, 0x00020005 MagSgn) (`block_encoder_avx512.rs`,
  `block_encoder_avx2.rs`).
- **Status:** the port's choice, as U-9.

### I-50. PIZ's Huffman stream is read from one place, a whole chunk before the next stage

- **Upstream:** `fasthuf_decode` goes from code to code, each waiting for the one before
  (src/lib/OpenEXRCore/internal_huf.c:1597-1819 @ v3.5.5); `fasthuf_initialize` reads the code
  lengths twice, once to count them and once to place the symbols (:1132-1551); and
  `internal_exr_undo_piz` starts the wavelets once all of a chunk's values are there
  (src/lib/OpenEXRCore/internal_piz.c:625-790 @ v3.5.5).
- **Who notices:** no output differs. A PIZ read takes about twice the time it need take on one thread,
  and DWA's AC values with it. With many readers at once it is the memory a chunk goes through
  that counts: the values of a chunk (2 MB at 4096 pixels by 4 channels) are written, left, and
  read back by the wavelets, and by then two readers a core, or sixteen of them over 32 MB of
  third-level cache, have pushed each other's out. That, not the size of the Huffman tables, is
  why more readers stopped helping: smaller tables changed nothing.
- **The port:**
  - `internal_huf_quick.rs` cuts the stream into segments and reads four at once, three or four
    codes of each between refills, with their lookups interleaved. All but the first start at a
    guessed bit. The codes are then followed from the true place at the start of the stream, into
    each segment as far as a place its reading has been at too; the values from there on are
    taken over. Where there is none, the segment is read from the true place. A run repeats the
    value before it, so readings never meet before a run. The codes with a run, those longer than
    24 bits, and the stream's last ones, are read one at a time;
  - it does so in rounds of about 65,536 values, so that what it writes first and copies stays in
    the second-level cache;
  - as soon as a channel's values are there, its wavelets are undone (`internal_piz.rs`,
    `read_values`). Should the stream turn out to be damaged further on, everything is decoded
    again by the port of upstream's decoder, which gives upstream's error;
  - the code lengths are read once, into a list the symbols are placed from.
- **How it is checked:** the values and refusals against the ported decoder's, whole, in parts and
  as they are told to be ready, for good and damaged streams of up to 250,000 values
  (`internal_huf.rs`' unit tests); `tests/dwa_direct.rs` against the ported stages; the files
  against the wheel's, and damaged ones, in the heavy tier.
- **Status:** in the port as deviation D-35 (speed only).

### I-51. A chunk of a file in memory is copied before it is decoded

- **Upstream:** a stream is a function that copies bytes to a buffer of Core's
  (`exr_read_func_ptr_t`, src/lib/OpenEXRCore/openexr_context.h:132-138 @ v3.5.5), so a program
  that holds the file has each chunk copied to `packed_buffer` before it is decoded, and nothing
  can tell Core where the bytes are. (OpenEXR's C++ library can, for its own streams:
  `IStream::isMemoryMapped`.)
- **Who notices:** no output differs; a reader with files in memory pays for the copy and for the
  room it takes in the caches, more so with many readers at once.
- **The port:** `Context::set_held` takes a trait, `Held`, whose `bytes_at` lends the bytes of a
  range if they are all in memory in one piece, and compressed chunks are decoded from there. The
  safe API asks the caller's reader (`ReadAt::bytes_at`, whose default lends nothing) and lends
  the bytes of `open_bytes`. A chunk that is not lent, or whose place in the file `read_chunk`
  would refuse, is read as before, with the read function's result and errors. Chunk leaders,
  headers, tables and deep data are still copied, and `packed_buffer` is not filled for a chunk
  that was lent.
- **Not for uncompressed chunks,** which are read as before (I-46): copied once, straight from the
  caller's bytes, they were read 6 to 15% faster by one reader at a time but 1 to 10% slower by
  eight or more at once, on Windows and on Linux (`docs/baseline.md`). So many readers fill the
  memory bus, and there the copy through the cache costs nothing.
- **How it is checked:** `tests/held.rs`, readers that lend all, some or too few bytes against one
  that lends none: whole and damaged files of every compression, the reads that go on past
  damage, and what is asked of a reader that fails; `tests/files.rs` against files on disk.
- **Status:** in the port as deviation D-36 (speed only).

### I-52. HTJ2K and LJ2K decode every channel of a chunk to read any of them

- **Upstream:** `ht_undo_impl` pulls every line of every component from OpenJPH, which decodes all
  their code blocks (src/lib/OpenEXRCore/internal_ht.cpp:568-660 @ v3.5.5;
  external/OpenJPH/src/core/codestream/ojph_tile.cpp:457-576 @ OpenJPH 0.33.0); the unpack stage
  then copies the channels the caller gave a buffer for.
- **Who notices:** whoever reads some channels of many: RGBA of 64 channels costs as much as all.
- **The port:** where the decompress and unpack stages are Core's own, the components of the
  channels that have no buffer keep their place in the codestream (its headers and every packet are
  read and checked as before) but their code blocks are not decoded and their lines not
  transformed (`Codestream::skip_unwanted`). The three components of a colour transform are decoded
  together when any of them is wanted.
- **What goes unseen:** damage inside the code blocks of a channel that was not asked for. Upstream
  refuses the whole chunk for it, every channel with it. Damage to the chunk's or the codestream's
  headers, to any packet's header, or to a file cut short is refused as before, and so is any
  damage when every channel is asked for.
- **How it is checked:** `tests/dwa_direct.rs`, random files, layouts and damage against the ported
  stages: the same bytes, the same refusals but those above, and none missed when every channel is
  wanted.
- **Status:** waiting for the owner's answer (D-37), on a branch of its own.
