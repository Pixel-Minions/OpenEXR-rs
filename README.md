# OpenEXR-rs

An exact Rust port of [OpenEXR](https://github.com/AcademySoftwareFoundation/openexr) **3.5.5**,
beginning with OpenEXRCore, accepted only on byte-by-byte parity with the official build.

```sh
cargo add openexr-rs      # https://crates.io/crates/openexr-rs, the library `openexr`
```

It compiles on x86-64 Windows (MSVC) and x86-64 Linux (glibc), with Rust 1.99.1 or newer.

## Status

**OpenEXRCore 3.5.5 is ported** (milestone M3, 2026-11-08), with the three libraries it
bundles:

| Crate | What it is | Rust lines |
|---|---|---|
| `openexr-rs-core` (`crates/openexr-core`) | OpenEXRCore: contexts and streams, every attribute type, header parsing and writing, chunk tables, decoding and encoding pipelines, deep data, `exr_print_*`, and every codec: NONE, RLE, ZIPS, ZIP, PIZ, PXR24, B44, B44A, DWAA, DWAB, HTJ2K256, HTJ2K32, LJ2K, ZSTD | 42,900 |
| `openexr-rs-deflate` (`crates/openexr-deflate`) | libdeflate 1.26: the decompressor and the compressor at every level, 0 to 12 | 6,400 |
| `openexr-rs-zstd` (`crates/openexr-zstd`) | zstd 1.5.7: the decompressor and the compressor at every level, 1 to 22, every strategy, the block splitter, long distance matching and index overflow correction | 13,800 |
| `openexr-rs-openjph` (`crates/openexr-openjph`) | OpenJPH 0.33.0: the HTJ2K decoder and encoder, the wavelets, colour transforms and codestream | 24,700 |
| `openexr-testkit` (`crates/openexr-testkit`) | Test-only: the platform C runtime and the CPU as references | 530 |
| `openexr-rs` (`crates/openexr`, library `openexr`) | **M4, done:** a safe Rust API over the Core port, with the C++ library's names, no `unsafe`: opening files (a path, a `Read + Seek`, bytes), every part's `Header` and `Attribute`s, reading every part's pixels into the caller's buffers (`FrameBuffer`, `Slice`, `InputPart`: scanlines, tiles, levels, line ranges, interleaved and subsampled channels, conversions, fill values; deep parts' sample counts and samples through `DeepFrameBuffer`), and `Image::read` for a whole file, as the wheel and Core read them; writing files (`MultiPartOutputFile`, `OutputFile`, `OutputPart`: scanlines, tiles and every level, deep parts, every compression; `Image::write`), the wheel's files byte for byte; threads through `rayon` on request | 6,700 |

Every SIMD path upstream has is ported (ZIP's SSE2/SSE4.1, DWA's SSE2/AVX/F16C, libdeflate's
BMI2 decoder and vector Adler-32, zstd's BMI2 builds and SSE2 row search, OpenJPH's SSSE3, AVX2
and AVX-512 kernels), each chosen as the wheel's build chooses it, so the port computes what the
official build computes on each platform and CPU.

Core's API is its C API in Rust form (contexts, chunk infos, decode and encode pipelines). On top
of it, `openexr-rs` is a safe Rust API (milestone M4, `docs/m4.md`): reading and writing, flat
and deep, every level and compression, threads on request, writing the C++ library's files byte
for byte. The OpenEXR C++ library itself comes later, as far as its features are wanted (M5).

## How parity is checked

Expected values come only from the official build, upstream's own tests, or the platform; never
from the port's own output (`CLAUDE.md`, rule 2). Comparisons are exact: pixels bit for bit,
files and chunks byte for byte, messages character for character.

- **The oracle:** the official `openexr==3.5.5` wheel (`oracle/`, pinned with uv). Every
  layout, channel type, sampling, tiling and compression the wheel writes decodes to its pixels
  and encodes to its bytes, headers and chunk tables included.
- **The source-built harness** (`oracle/native`): Core 3.5.5 itself, built with the wheel's
  settings, for what the wheel cannot reach: Core's header writer and packer, every codec level,
  Core's messages and `exr_print_context_info`, every half, float and uint conversion over all
  2^32 inputs, zstd frames past 3.5 GB. It is accepted only where it reproduces the wheel.
- **Upstream's tests:** all 74 OpenEXRCoreTest tests, 72 ported verbatim and 2 not applicable
  (they only exercise NULL contexts and C struct versioning).
- **The corpus:** [openexr-images](https://github.com/AcademySoftwareFoundation/openexr-images)
  at a pinned commit, plus damaged copies of every image (cut, overwritten, with impossible chunk
  sizes), read, decoded and rewritten as the wheel and Core do.
- **Platforms and CPUs:** Windows x86-64 (MSVC wheel) and Rocky Linux 9 x86-64 (GCC wheel),
  whose builds differ in places the port follows (DWA, OpenJPH's fused lifting, ATK shifts:
  `docs/baseline.md`); and, under Intel SDE, Nehalem, Sandy Bridge, Ivy Bridge, Haswell and
  Skylake-SP on both platforms.

Where upstream has a bug that changes outputs, the port copies it and logs it, unless the owner
approved a deviation (`docs/improvements.md`: 51 `I-` entries for upstream's bugs and slow paths,
22 `U-` entries for its undefined behaviour). The 36 deviations (`docs/deviations.md`, one closed
since) are mostly corrected error text, writer bugs and faster code, with 18 waivers for the
outputs they change (`docs/waivers.md`, one closed since). Pixels stay bit-exact, and so do files,
except where Core's own writer has a bug: there the port writes the C++ library's file.

## Speed

The safe API against the C++ library (the wheel), whole files read and written, on Windows: as
fast or faster for every compression, on one thread and on 32.

Three ways to go faster: `Image::read_from` reuses an image's memory from file to file;
`ReadAt::bytes_at` lets a reader of your own lend the bytes it has in memory, which helps when many
frames are decoded at once; and `WriteOptions::fast_zip` writes ZIP and ZIPS about 3 times as fast on one thread, into files 2 to
13% larger that any EXR reader takes but that are not the C++ library's byte for byte.

Against Core itself (the harness, the wheel's build settings), single-threaded: the port's time
over Core's, decoding and encoding three corpus images rewritten into each compression. The
numbers are in `docs/baseline.md`, "Reads from files, PIZ writes and fast ZIP", and for decoding PIZ and DWA
"Decoding from memory".

| | NONE | RLE | ZIPS | ZIP | PIZ | PXR24 | B44 | B44A | DWAA | DWAB | HTJ2K256 | HTJ2K32 | LJ2K | ZSTD |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| Decode, Windows | 0.14 | 0.38 | 0.84 | 0.74 | 0.31 | 0.65 | 0.33 | 0.27 | 0.44 | 0.37 | 0.64 | 0.49 | 0.68 | 0.49 |
| Encode, Windows | 0.29 | 0.64 | 0.95 | 0.90 | 0.26 | 0.93 | 0.69 | 0.66 | 0.84 | 0.77 | 0.48 | 0.41 | 0.59 | 0.99 |
| Decode, Linux | 0.40 | 0.92 | 0.95 | 0.71 | 0.33 | 0.87 | 0.45 | 0.38 | 0.80 | 0.72 | 1.04 | 1.07 | 1.07 | 1.17 |
| Encode, Linux | 0.29 | 0.83 | 1.06 | 1.07 | 0.32 | 1.09 | 0.91 | 0.86 | 0.96 | 0.91 | 0.67 | 0.70 | 0.80 | 1.22 |

On Linux, against GCC's build, ZSTD stays the slowest: `docs/deferred.md`. The pipelines'
buffers are reused without clearing where upstream leaves its `malloc` uninitialized
(heavy-tier builds poison them, so a read before a write would change a checked output).

## Building and testing

The toolchain is pinned in `rust-toolchain.toml` (Rust 1.99.1). Everything runs locally.

| Command | What it does |
|---|---|
| `cargo xtask gate` | The fast tier: fmt, clippy, the guards (headers, `unsafe` allowlist, citations, `upstream-map.toml`) and the unit and ported upstream tests |
| `cargo xtask gate --full` | Adds the heavy tier: every check against the wheel, the harness, the corpus and the exhaustive sweeps |
| `scripts/rocky9.sh cargo xtask gate --full` | The same on Rocky Linux 9, in Docker |
| `scripts/sde.sh <cpu> cargo test ...` | A test run on an emulated CPU (nhm, snb, ivb, hsw, skx) |
| `uv run --no-project python -I scripts/bench.py` | The speed comparison with Core |

The heavy tier needs the oracle (`uv run --project oracle python -I oracle/smoke.py`), the
harness (`scripts/oracle-native-build.cmd` on Windows, in the MSVC rez environment, or
`scripts/oracle-native-build.sh` on Linux) and the corpus (`scripts/fetch-corpus.sh`).
`CLAUDE.md` lists every command.

## Where things are

- `PLAN.md`: the plan, the definition of done (§3), and the owner's decisions (§14).
- `CLAUDE.md`: the rules the port is written by.
- `upstream-map.toml`: every upstream file in scope, its Rust target and its status.
- `docs/baseline.md`: results of record (upstream's tests, the oracle, the harness, Rocky Linux,
  SDE, speed).
- `docs/improvements.md`, `docs/deviations.md`, `docs/waivers.md`: upstream bugs, approved
  deviations and their waivers.
- `docs/deferred.md`: what is left for later.
- `docs/m3.md`: the Core parity milestone, what it covers and how it was checked.
- `docs/m4.md`: the safe API milestone.
- `CHANGELOG.md`: releases.
- `upstream/`: OpenEXR v3.5.5 and Imath v3.2.3 as submodules.

## License

BSD-3-Clause, as upstream (`LICENSE`, `NOTICE`). The translated libdeflate (MIT), zstd (BSD),
OpenJPH (BSD-2-Clause) and Imath (BSD-3-Clause) code keeps its own license, and DWA comes with
DreamWorks' patent grant: `THIRD-PARTY-NOTICES.md`.
