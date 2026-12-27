# Changelog

Every crate's version is our own semver; its build metadata names the upstream release it is an
exact port of (`+openexr.3.5.5`, `+libdeflate.1.26`, `+zstd.1.5.7`, `+openjph.0.33.0`). The five
crates are one port and are released together, each requiring the others' exact versions.

## 0.1.0 (unreleased)

The first release, prepared and not yet published (`PLAN.md` O13: published once the owner has
reviewed the API).

- `openexr-rs-core` 0.1.0+openexr.3.5.5: OpenEXRCore 3.5.5, every codec and SIMD path, at
  parity with the official build on Windows and Linux (`docs/m3.md`).
- `openexr-rs-deflate` 0.1.0+libdeflate.1.26, `openexr-rs-zstd` 0.1.0+zstd.1.5.7,
  `openexr-rs-openjph` 0.1.0+openjph.0.33.0: the libraries OpenEXR 3.5.5 bundles, as it uses
  them.
- `openexr-rs` 0.1.0+openexr.3.5.5 (library `openexr`): the safe API, reading and writing every
  kind of OpenEXR file, the C++ library's files byte for byte, threads on request
  (`docs/m4.md`).
- Moved from OpenEXR 3.5.3 to 3.5.5 before the first release: a header attribute of a wrong
  size no longer spoils the chunk table (upstream's #2868), LJ2K files are written as OpenJPH
  0.33.0 writes them, and deviation D-17 is upstream's own behaviour now.
- Reads that go on past a damaged or missing chunk and say what became of each:
  `InputPart::read_pixels_report` and `read_tiles_report`.
- Where a part's chunks are and which bytes a read takes, before it is made (`InputPart::chunks`,
  `read_pixels_ranges`, `read_tiles_ranges`), and files read through a reader that several
  threads call at once (`ReadAt`, `ReadOptions::open_read_at`).
- The most memory a read will hold, by the header alone, for the channels, lines and threads
  asked about: `InputPart::read_pixels_memory` and `read_tiles_memory`. What a thread keeps of a
  read's buffers is bounded by what the reads used at once, and HTJ2K and LJ2K decode in less.
- Reads and writes on several threads are up to 4 times faster: a pipeline dropped at the end of a
  run of chunks gives its buffers back to its thread, which made them anew for each chunk or two.
- A DWA chunk whose data for the channels stored losslessly inflates to more than its size is
  refused when all of them are read, as Core refuses it.
- DWAA and DWAB decode straight into the caller's buffers, only the channels asked for, with an
  AVX2 kernel: the same pixels, 2 to 3 times faster on one thread for RGBA, 20 times for RGBA out
  of a 64-channel file (`docs/improvements.md` I-37, `docs/deviations.md` D-24).
- Faster on both platforms, the same bytes and pixels: HTJ2K and LJ2K write in 0.61 to 0.73 of
  the time they took and read in 0.9; ZIPS, ZIP, PXR24, DWAA and DWAB write in 0.92 to 0.95; PXR24
  reads in 0.91 (`docs/baseline.md`, "Speed on Linux"; `docs/deviations.md` D-25 and D-26).
- PIZ on both platforms, the same bytes and pixels: reads in 0.6 of the time they took, writes in
  0.4, and decodes straight into the caller's buffers (`docs/improvements.md` I-42 to I-44,
  `docs/deviations.md` D-27 to D-29). ZIPS and ZIP read in 0.95 (I-45, D-30).
- Fixed: a DWA chunk's channels that no rule names (one deflate stream for all of them) were read
  without comparing its checksum when only some of them were asked for, so damage could come back
  as good pixels. It is now always refused, as Core refuses it. Reading one such channel of
  many takes longer for it (one of 60 at 3072x1728: 0.8 s on one thread, not 0.03); RGBA reads do
  not.
