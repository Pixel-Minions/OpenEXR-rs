# Changelog

Every crate's version is our own semver; its build metadata names the upstream release it is an
exact port of (`+openexr.3.5.5`, `+libdeflate.1.26`, `+zstd.1.5.7`, `+openjph.0.33.0`). The five
crates are one port and are released together, each requiring the others' exact versions.

## 0.1.2 (2026-12-30)

Matches **OpenEXR 3.5.5**.

Faster decoding, most of all for a viewer that reads from memory. The same pixels and file bytes,
and the same errors but for one case (HTJ2K and LJ2K, below); the API only grew. All figures: RGBA
halves at 4096 x 2160 on Windows, a 16-core processor.

- **PIZ reads, against 0.1.1**, by path or from memory: about half the time on one thread (72 ms to
  39; a very grainy frame 140 to 48), and with 16 readers at once 1.5 times the frames (grainy 2.6),
  with 24 readers 1.4 times (grainy 2.4) (D-35). Until now more than about 12 readers gained little.
- **DWAA and DWAB reads, against 0.1.1**, by path or from memory: 0.91 of the time on one thread,
  from the same change.
- **From memory only: `ReadAt::bytes_at`.** A caller's reader can lend the bytes it already holds,
  and compressed chunks are decoded from there instead of being copied first (D-36). Existing
  readers compile and work as before; those that implement it get up to 13% more frames with 16 or
  24 readers at once (B44, B44A, DWAB, HTJ2K, LJ2K and grainy PIZ; the others about nothing), and
  about nothing on one thread. `open_bytes` and `Vec<u8>` lend theirs already, so they gain without
  a change. Files without compression are read as in 0.1.1.
- **Some channels of an HTJ2K or LJ2K file**, by path or from memory: only the channels asked for
  are decoded (D-37). RGBA of 64 channels takes 0.08 to 0.12 of 0.1.1's time on one thread (HTJ2K256
  1,280 ms to 108); a file that holds only what is read takes the same time as before.
  **What changes:** damage inside the compressed data of a channel that was not asked for is no
  longer seen, where 0.1.1 refused the whole chunk (as with DWAA and DWAB since 0.1.0). Damaged
  headers and files cut short are still refused, and so is any damage when every channel is read.
- **By path** nothing else changes, nor do writes.
- **Against the C++ library** (OpenEXRCore 3.5.5, decoding alone, one thread, three images): PIZ
  takes 0.31 of its time on Windows and 0.33 on Linux, DWAA 0.44 and 0.80, DWAB 0.37 and 0.72.
- **Known limits.** Those of 0.1.1.

## 0.1.1 (2026-12-29)

Matches **OpenEXR 3.5.5**.

Faster, with the same pixels and the same file bytes. The API only grew: what compiles with 0.1.0
compiles with 0.1.1.

- **Faster reads from files.** A file opened by its path is read up to 1 MiB of chunks at a time
  (D-32), and an uncompressed chunk in one read (D-31): most on several threads, and for files
  without compression. `Context::set_in_memory` says a caller's stream is only a copy from memory.
- **`Image::read_from`** reads into an image already there and reuses its memory.
- **Faster PIZ writes** (D-33), the same bytes.
- **`WriteOptions::fast_zip`**, off by default: ZIP and ZIPS parts written about 3 times as fast on
  one thread, into files a few percent larger. Any EXR reader takes them, with the same pixels,
  but their bytes are not the ones the official library writes (D-34).
- **Speed.** On Windows, against the C++ library, each compression reads as fast or faster, on one
  thread and on 32, and writes likewise (ZIP and PXR24 on one thread take the same time): PIZ reads
  in 0.59 of its time and writes in 0.32. Every table is in `docs/baseline.md`.
- **Known limits.** Those of 0.1.0, but that uncompressed files now read faster than with GCC's
  OpenEXRCore on Linux too. It is still faster in ZSTD (the port takes 1.17 of its time to read and
  1.22 to write), in writing ZIPS, ZIP and PXR24 (1.06 to 1.09) and in reading HTJ2K and LJ2K (1.04
  to 1.07).

## 0.1.0 (2026-12-28)

Matches **OpenEXR 3.5.5**.

The first release: OpenEXRCore 3.5.5 and a safe API over it, in Rust, checked byte by byte
against the official `openexr==3.5.5` wheel on the same OS and CPU.

- **The crates.**
  - `openexr-rs` 0.1.0+openexr.3.5.5 (library `openexr`): the safe API, without `unsafe`. This is
    the one to use.
  - `openexr-rs-core` 0.1.0+openexr.3.5.5: OpenEXRCore, every codec and SIMD path, its C API in
    Rust form (`docs/m3.md`).
  - `openexr-rs-deflate` 0.1.0+libdeflate.1.26, `openexr-rs-zstd` 0.1.0+zstd.1.5.7 and
    `openexr-rs-openjph` 0.1.0+openjph.0.33.0: the libraries OpenEXR 3.5.5 bundles, as it uses
    them.
- **Platforms.** x86-64 Windows (MSVC) and x86-64 Linux (glibc); the crates do not compile on
  others yet. Rust 1.99.1 or newer.
- **Reading and writing.** Scanline, tiled, multi-part and deep files, every level and all 14
  compressions, the C++ library's files byte for byte; into and out of the caller's buffers in any
  layout; on several threads on request (`docs/m4.md`).
- **For viewers and files still being written.**
  - Reads that go on past a damaged or missing chunk and say what became of each:
    `InputPart::read_pixels_report` and `read_tiles_report`.
  - Where a part's chunks are and which bytes a read takes, before it is made (`InputPart::chunks`,
    `read_pixels_ranges`, `read_tiles_ranges`), and files read through a reader that several
    threads call at once (`ReadAt`, `ReadOptions::open_read_at`).
  - The most memory a read will hold, by the header alone: `InputPart::read_pixels_memory` and
    `read_tiles_memory`.
- **Speed.** On Windows the safe API reads and writes every compression as fast as the C++ library
  or faster, on one thread and on 32: PIZ reads in 0.59 of its time and writes in 0.44. PIZ, DWAA,
  DWAB and B44 decode straight into the caller's buffers, PIZ, DWAA and DWAB only the channels
  asked for. Every table is in `docs/baseline.md`.
- **Where it differs from OpenEXR 3.5.5.** Every pixel read is the same. Where OpenEXRCore's own
  writer has a bug, the port writes the file the C++ library writes. Those cases, and the corrected
  error text and refusals, are in `docs/deviations.md`, each with its reason.
- **Known limits.**
  - On Linux, OpenEXRCore built with GCC is still faster in ZSTD (the port takes 1.14 of its time
    to read and 1.21 to write), in writing ZIPS, ZIP and PXR24 (1.05 to 1.08) and in reading
    HTJ2K, LJ2K and uncompressed files (1.04 to 1.07).
  - Reading one channel that DWAA or DWAB stores by deflate, out of many, takes as long as checking
    all of them: one of 60 at 3072x1728 takes 0.8 s on one thread. RGBA reads do not.
  - When only some of a DWAA or DWAB file's lossy channels are read, damage past the last one
    wanted is not seen: that data has no checksum (D-24).
  - Deep reads and writes run on one thread.
