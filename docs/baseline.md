# Baseline: upstream OpenEXRCore and the oracle, 2026-11-06

What the pinned upstream does on this workstation, before any porting. Everything here was run
locally. There is no CI yet (owner, 2026-11-06).

## Machine and tools

| | |
|---|---|
| CPU | AMD Ryzen 9 9950X3D (Zen 5: SSE2 through AVX-512, F16C) |
| Windows | Windows 11 Pro 10.0.26300; MSVC 19.44.35229 (rez `msvc-14.44.35207`), Windows SDK 10.0.26100.0 |
| Linux | Rocky Linux 9.8 (glibc 2.34) in Docker on WSL2 (`docker/rocky9`); GCC 11.5.0 |
| Build tools | cmake 4.4.4 and ninja 1.13.0 from PyPI through `uvx`; uv 0.11.7 |
| Upstream | `upstream/openexr` at `v3.5.5`, 486e238dd28ba6fed22528005b05f9f15bef0cc0 (`v3.5.3` until 2026-12-26) |
| Imath | Not vendored: upstream's CMake fetches it with `FetchContent` (`OPENEXR_IMATH_TAG`, `cmake/OpenEXRSetup.cmake:336-361`), `v3.2.3` = 5f27ba266d3ea1565e912570c30b5eafc89959f1. OpenEXRCore includes its `half.h` for half conversion (`internal_coding.h:15-24`) and `ImathConfig.h` (`openexr_config.h:12`); the C++ library and OpenEXRCoreTest link it |
| Vendored | libdeflate v1.26, zstd v1.5.7, OpenJPH 0.33.0 (0.32.0 until 2026-12-26) (`external/`) |

## Upstream build

`scripts/upstream-build.cmd` (Windows, inside the MSVC rez environment) and
`scripts/upstream-build.sh` (Linux, through `scripts/rocky9.sh`) configure upstream out of tree
under `target/`, with the dependency settings of the official wheel (upstream `pyproject.toml`,
`[tool.scikit-build.cmake.define]`): `OPENEXR_FORCE_INTERNAL_{DEFLATE,IMATH,OPENJPH,ZSTD}=ON`,
`BUILD_SHARED_LIBS=OFF`, position-independent code. They build `OpenEXRCoreTest`, which links
OpenEXRCore, the C++ OpenEXR library and Imath, and run the `OpenEXRCore` ctest label.

```
avr --non-interactive --run-as-tool --no-validation -p rez run rez-env msvc-14.44.35207 -- cmd /c scripts\upstream-build.cmd Release -j 8
scripts/rocky9.sh scripts/upstream-build.sh Release -j 8
```

| Platform | Configuration | Result | Wall time |
|---|---|---|---|
| Windows, MSVC 19.44 | Release (`/O2 /Ob2`) | **73/73 passed** | 4.6 s |
| Windows, MSVC 19.44 | Debug | **73/73 passed** | 17.3 s |
| Rocky Linux 9.8, GCC 11.5 | Release | **74/74 passed** | 15.5 s |

The 73 tests are the `define_openexrcore_tests` list in
`src/test/OpenEXRCoreTest/CMakeLists.txt` (10 base, 10 attribute, 3 color metadata, 15 read,
14 write, 21 compression), the same as the `TEST` entries of `main.cpp`. `CorePerfTest` is
built by the same CMake file but isn't a test; it belongs to the profiling step, later.

**Build difference that matters for bits.** CMake's probe `OPENEXR_IMF_HAVE_GCC_INLINE_ASM_AVX`
fails under MSVC and succeeds under GCC. Without it, `check_for_x86_simd`
(`internal_cpuid.h:93-113`) sets the `xgetbv` result to 0, so on Windows AVX and F16C always
read as absent: the DWA AVX and F16C paths (`internal_dwa_simd.h`) never run there. On Linux
they are chosen at run time from CPUID.

## The oracle

`oracle/` is a uv project pinned to `openexr==3.5.5` and `numpy==2.3.5` on Python 3.13
(`oracle/uv.lock`), like OpenColorIO-rs's. `oracle/smoke.py` writes three channels (every half
bit pattern, and random float and uint bit patterns from a fixed seed) with each of the 14
compressions, in a scanline and a tiled part, reads them back and compares the bits. It also
writes each file twice and records each file's SHA-256 and the SHA-256 of every decoded channel,
and opens the 41 `.exr` files of `src/test/OpenEXRTest` and `src/wrappers/python/tests`.

```
uv run --project oracle python -I oracle/smoke.py target/oracle-smoke/windows upstream/openexr/src/test/OpenEXRTest/*.exr upstream/openexr/src/wrappers/python/tests/*.exr
scripts/rocky9.sh uv run --project oracle --locked python -I oracle/smoke.py target/rocky9/oracle-smoke ...
```

Results, identical on both platforms:
- **28/28 cases pass.** Every pixel type comes back bit for bit through every codec that is
  lossless for it: NONE, RLE, ZIPS, ZIP, PIZ, ZSTD, HTJ2K256 and HTJ2K32 for all three types;
  PXR24 for half and uint; B44 and B44A for float and uint; DWAA and DWAB for uint. Writing the
  same pixels twice gives the same bytes, for every codec.
- Lossy channels, reported rather than checked: PXR24 changes 65,278 of 65,536 random floats;
  B44 and B44A change 49,664 of the 65,536 half patterns; DWAA and DWAB change 59,072 of them
  (`R`) and keep the float channel `Z` exactly, since the DWA classifier stores channels it
  doesn't name losslessly. LJ2K at its default quality kept all three channels exactly on this
  input.
- Of the 41 test images, 31 open and 10 are refused with upstream's own errors (four
  `comp_bad_*`, `comp_early_eof_piz`, `comp_invalid_unknown`, `comp_short_decode_piz`, `invalid`
  and `invalid_shared_attrs_multipart`, deliberately broken, and `comp_b44`, whose channels'
  shapes differ); the listing is identical on both platforms.

**Windows against Linux, the same machine.** All 28 written files are byte-identical between the
`win_amd64` and the `manylinux_2_28_x86_64` wheels, including libdeflate, zstd, DWA and HTJ2K
output. Decoded pixels are identical too, with one exception: **DWAA and DWAB decode 2 of the
65,536 half values of `R` differently** (pixel (124, 198) in both: `0x8000` on Windows,
`0x8001` on Linux; one bit). Both wheels read the same file. This is the run-time CPU dispatch
above: the Linux wheel takes the AVX/F16C path on this CPU, the Windows wheel the SSE2/scalar
one. The port must reproduce both (PLAN.md D12, decision O3).

## What the wheel reaches in OpenEXRCore

The extension exports only `PyInit_OpenEXR`; Core's C API isn't callable from Python. The
binding (`src/wrappers/python/PyOpenEXR.cpp`) drives the C++ `Imf` classes, and in 3.5 these
reach Core as follows (the `exr_*` calls of `src/lib/OpenEXR/*.cpp`):
- **Reading:** `MultiPartInputFile` opens a Core context (`ImfContext.cpp`: `exr_start_read`),
  so Core parses every header (`parse_header.c`), validates it and reads the chunk table
  (`chunk.c`). The scanline, tiled and deep readers decode through `exr_decoding_*` and
  `exr_read_*chunk*`, so `decoding.c`, `unpack.c`, `coding.c` and every decompressor run.
- **Writing:** the C++ writers write the header and chunk table themselves (`ImfHeader`,
  `ImfOutputFile`), but compress through Core. `ImfCompressor.cpp:39-73` opens a temporary
  Core context (`exr_start_temporary_context`), copies the header into it
  (`Context::addHeader`, Core's part and attribute API) and sets the codec levels
  (`exr_set_*_compression_level`); `ImfCompressor.cpp:190-218` then runs
  `exr_encoding_initialize`, `exr_encoding_update` and `exr_compress_chunk` on data the C++
  side has already packed. So every compressor runs, at every level, but `pack.c` and
  `exr_encoding_run` don't.
- **Not reached:** Core's own writer (`exr_start_write`, `write_header.c`; `ImfContext.cpp`
  has a write mode, but nothing in the C++ library uses it), packing (`pack.c`), Core's error
  codes and messages for API misuse, and `exr_print_*` (`debug.c`).

## The source-built Core harness (PLAN.md O1, owner 2026-11-07)

`oracle/native/core_harness.c`, built by `scripts/oracle-native-build.cmd` (Windows, in the MSVC
rez environment) or `scripts/oracle-native-build.sh` (Rocky Linux 9) from the pinned submodule
with the wheel's settings (`oracle/native/CMakeLists.txt`, as `scripts/upstream-build.*`), into
`target/oracle-native/`. It drives OpenEXRCore 3.5.5 through its public C API only:
`core_harness info` (`exr_start_read`, `exr_print_context_info`, and with `--read` every chunk
decoded, Core's messages on stderr through its default handler) and `core_harness recompress`
(a file rewritten through Core alone: its header by `write_header.c`, its chunks packed by
`pack.c` and compressed at the levels asked for). It is used only for what the wheel can't
reach, and only where it reproduces the wheel:

| Check | Windows (2026-11-07) | Rocky Linux 9 |
|---|---|---|
| `oracle/native_accept.py`: every layout of `oracle/write_images.py`, rewritten from its uncompressed copy into each of the 14 compressions by Core alone, against the wheel's own file of that compression, chunk by chunk | 2145 chunks byte-identical; 46 not, all from two upstream bugs of Core's writer, where the harness is not accepted: I-14 (the `attrs` layout's bytes attribute, which Core refuses to write) and I-23 (B44 and B44A on parts without half channels) | 2026-11-08: the same, 2145 and 46 |
| `oracle/native_accept_messages.py`: the 53 images of upstream's test tree and the `write_images.py` set, each also cut, with 16 bytes of its first chunk set to 0xff, and with its first chunk's size set to 0x7fffffff: every Core message the wheel prints is printed by the harness, byte for byte | 1300 files, 627 with messages from the wheel, none missed | 2026-11-08: 1292 files, 623 with messages, none missed |

The port is checked against it by `crates/openexr-core/tests/heavy_harness.rs` (heavy tier,
Windows, 2026-11-07): every image of upstream's test tree and of `write_images.py`, whole and
damaged as above (1278 files), opened and read chunk by chunk as `core_harness info --read`
does, per-chunk results, a digest (FNV-1a 64) of every decoded chunk's bytes, and Core's and
OpenJPH's messages, line for line, with header parsing silent and not; and
`exr_print_context_info`'s verbose text, byte for byte: identical but for the lines of the
waived deviations D-4 (178) and D-6 (5). Every `write_images.py` layout, the multipart files
of `oracle/write_multipart.py`, and upstream's images that decode cleanly (multipart.0001.exr,
mipmapped tiles, real pictures among them) rewritten by Core alone into each compression,
ZIP and ZIPS at levels 0-9, ZSTD at -1 to 22, DWAA and DWAB at five levels: the header byte
for byte and every chunk by index, 2909 rewrites identical; left out, D-10, D-17 and D-18
(124), and the ZSTD levels whose strategies are not yet ported (969). Upstream's pictures
found a port bug the wheel's images could not: libdeflate's `min_lens` table had two entries
wrong (fixed).

2026-11-08, with the corpus (`scripts/fetch-corpus.sh`: openexr-images at e38ffb07, 97
images) and every ZSTD level ported, Windows: 1612 files read and printed (the corpus whole
and damaged among them), identical but for D-4 (178) and D-6 (9); 5068 rewrites (the
corpus's at each compression's default level), identical, with the chunks of D-10, D-17 and
D-18 left out (3367, nearly all D-17's mip-level edge tiles of the corpus's tiled files). And
`core_harness convert`: each of the six conversions between half, float and uint, over every
input (2^16 halfs, 2^32 floats and uints), through Core's pack and unpack routines, as
digests per 2^24 inputs: the port's 2052 digests equal Core's, and its three one-line files
equal Core's byte for byte; on Rocky Linux 9 too (its harness unpacks halves to floats with
F16C on this CPU).

zstd frames past `ZSTD_CURRENT_MAX` (2026-11-08, Windows): `core_harness zstd-big`, a 3.76 GB
frame at levels 1, 3, 5, 9, 13, 16, 19 and 22, and 1 GB frames continuing four at a time at
levels 1, 9, 13, 16 and 22 (`tests/heavy_zstd_big.rs`): every digest equal to Core's, level 22
with long distance matching; both checks 227 s; peak memory 14.7 GB (Core) and 18.2 GB (port).

## Rocky Linux 9 (2026-11-08)

`scripts/rocky9.sh` runs the reference container (`docker/rocky9`, image `openexr-rs-rocky9:2`:
Rocky Linux 9.8, GCC 11.5, uv, and rust-toolchain.toml's Rust 1.99.1), the checkout at `/work`,
Linux build output (cargo's included) in a volume at `/work/target/rocky9`. On this machine (AMD
Ryzen 9 9950X3D: AVX-512F, AVX2, F16C, BMI1 and BMI2) `scripts/rocky9.sh cargo xtask gate --full`
passes: the fast tier and the heavy one, the wheel's decode and encode checks (DWA's AVX inverse
DCT and F16C conversions, the F16C half kernel and zstd's assembly Huffman loop among the paths
taken) and the comparison with the Linux harness.

The run found one difference of the platforms, now ported: the Linux wheel's OpenJPH builds its
AVX-512 irreversible lifting with GCC in `-std=gnu++14`, which contracts `p + f * (m + n)` and
`p - f * (m + n)` into fused multiply-adds; the wheel's whole module holds exactly those five
(`vfmadd213ps` three times, `vfnmadd213ps` twice), and the port computes them fused on GCC-built
x86-64 at OpenJPH's AVX-512 level (`crates/openexr-openjph/src/transform.rs`). MSVC does not
contract, so the Windows wheel lifts unfused.

A second difference of the platforms, ported: for an ATK-Eatk past a sample's width, the Linux
wheel's GCC-vectorized general lifting loops shift differently from the Windows wheel's scalar
ones (`docs/improvements.md`, I-33).

## Speed (2026-11-08, Windows)

`scripts/bench.py`: Core (`core_harness bench`, the wheel's build settings, MSVC `/O2`) and the
port (`cargo run --release -p openexr-rs-core --example bench`, the same work through the port's
API), single-threaded, on three corpus images (Blobbies: scanlines, 5 channels; Ocean: tiles;
Beachball/singlepart.0001: 20 channels; about 1 MP each) rewritten by Core into each
compression: every chunk decoded into planar buffers (the file's reads included), and every
chunk encoded with a `write_fn` that writes nothing; best of 7 runs over 3 rounds, summed over
the images. The port's time over Core's, before the speed work and after each round
(profiles: `perf` on Rocky Linux 9, of the port and, side by side, of Core's harness):

| Compression | Decode, before | round 1 | round 2 | round 3 | Encode, before | round 1 | round 2 | round 3 |
|---|---|---|---|---|---|---|---|---|
| NONE | 1.02 | 1.02 | 1.02 | 1.02 | 5.00 | 0.43 | 0.44 | 0.41 |
| RLE | 0.45 | 0.46 | 0.43 | 0.39 | 1.20 | 0.93 | 0.88 | 1.00 |
| ZIPS | 1.62 | 1.35 | 1.28 | 1.12 | 1.66 | 1.30 | 1.17 | 1.23 |
| ZIP | 1.58 | 1.29 | 1.04 | 0.87 | 1.58 | 1.23 | 1.09 | 1.02 |
| PIZ | 1.03 | 1.04 | 1.06 | 0.95 | 0.95 | 0.86 | 0.86 | 0.83 |
| PXR24 | 1.43 | 1.19 | 1.15 | 0.94 | 1.66 | 1.28 | 1.13 | 1.07 |
| B44 | 0.80 | 0.80 | 0.74 | 0.45 | 1.15 | 0.84 | 0.85 | 0.73 |
| B44A | 0.80 | 0.82 | 0.76 | 0.43 | 1.12 | 0.81 | 0.82 | 0.69 |
| DWAA | 1.31 | 1.32 | 1.29 | 0.82 | 1.17 | 1.14 | 1.05 | 0.90 |
| DWAB | 1.18 | 1.15 | 1.13 | 0.83 | 1.18 | 1.10 | 1.04 | 0.90 |
| HTJ2K256 | 1.55 | 1.56 | 1.53 | 1.47 | 1.46 | 1.31 | 1.29 | 1.27 |
| HTJ2K32 | 1.34 | 1.30 | 1.31 | 1.30 | 1.36 | 1.28 | 1.26 | 1.25 |
| LJ2K | 1.73 | 1.79 | 1.75 | 1.70 | 1.81 | 1.44 | 1.42 | 1.40 |
| ZSTD | 1.44 | 1.07 | 1.05 | 0.93 | 1.50 | 1.18 | 1.17 | 1.25 |

The changes, none of which changes a byte: packing takes a line whose every read and store is in
bounds through a loop specialized to its types (a copy for the same type), where the per-sample
checks cannot fail; ZIP's predictor and interleave work as upstream's SSE2 versions do, in
eight-byte words; libdeflate's hash-chain matchfinder masks its table indices (a no-op) so that
they need no bounds checks, and its decoder copies match words without `memmove`; zstd's row
matchfinder compares tags as upstream's SWAR branch does; Core's ZSTD delta and byte shuffles
run without per-element checks; Adler-32 sums sixteen lanes; LJ2K's float rounding needs no
library call. Round 2: unpacking takes a line whose every store is in bounds through a loop
specialized to its types, as packing does; libdeflate's matchfinder and `lz_extend` are inlined
where upstream's are `forceinline` (Core's whole lazy compressor is one function), the lazy
compressor is compiled for each mode, and the matchfinder's bucket prefetches are restored as
plain loads. Round 3: the codecs' and pipelines' buffers come from a per-thread pool
(`buffer_pool.rs`), zeroed to the length asked as a new one is, instead of fresh pages for every
chunk; ZIP's predictor waits on one byte add per word; Adler-32 keeps per-lane running sums, so it
vectorizes. What remains is mostly where Core
uses SIMD the port does not (OpenJPH's block coders, libdeflate's decoder, DWA) and zeroed
buffers' zeroing where upstream leaves them uninitialized.

### After the SIMD kernels (2026-11-08, Windows)

With every SIMD path ported (OpenJPH's block coders, wavelets and conversions; ZIP's, DWA's,
the ZSTD codec's and libdeflate's kernels; zstd's BMI2 builds on GCC) and the compressed buffer
taken unzeroed, `scripts/bench.py 7 3` on a quiet machine, the port's time over Core's:

| Compression | Decode | Encode |
|---|---|---|
| NONE | 1.02 | 0.41 |
| RLE | 0.40 | 0.67 |
| ZIPS | 0.94 | 1.00 |
| ZIP | 0.82 | 0.97 |
| PIZ | 0.91 | 0.85 |
| PXR24 | 0.86 | 1.01 |
| B44 | 0.46 | 0.70 |
| B44A | 0.44 | 0.67 |
| DWAA | 0.79 | 0.87 |
| DWAB | 0.81 | 0.89 |
| HTJ2K256 | 1.06 | 0.88 |
| HTJ2K32 | 0.90 | 0.97 |
| LJ2K | 1.03 | 0.94 |
| ZSTD | 0.82 | 1.05 |

(ZSTD encoding on Linux stays about 1.2 to 1.35 times Core's: `docs/deferred.md`.)

## Emulated CPUs (2026-11-08)

`scripts/sde.sh <cpu>` with SDE 10.13.1, `tests/heavy_decode.rs` (the wheel's decode, header
and encode checks, with the crafted ATK kernels; under SDE the `write_images` layouts), the
port and the wheel on the same emulated CPU, at `28ff921`: all four checks pass at nhm, snb,
ivb, hsw and skx, on Windows and on Rocky Linux 9 (ten runs, 33 to 55 minutes each). One
Windows ivb run first failed before the oracle ran: SDE could not attach to the wheel's Python
process (its log: `WIN_FOLLOW_CHILD: Failed to inject`), with a concurrent big-frame check using
most of the memory; alone, and on rerun, it passes.

### Buffers reused unzeroed (2026-11-09, Windows)

The decode and encode pipelines' buffers, and DWA's planar buffers, are taken from the
per-thread pool with their contents unspecified, as upstream's `alloc_fn` leaves them (only
DWA's AC, DC and RLE buffers stay zeroed, as upstream memsets them); heavy-tier builds fill them
with a pattern (`buffer_pool::reused`), and `gate --full` passes on Windows and Rocky Linux 9
(308 tests each). `scripts/bench.py 7 3`, the port's time over Core's:

| Compression | Decode | Encode |
|---|---|---|
| NONE | 1.02 | 0.38 |
| RLE | 0.38 | 0.74 |
| ZIPS | 0.91 | 0.99 |
| ZIP | 0.80 | 0.99 |
| PIZ | 0.89 | 0.85 |
| PXR24 | 0.82 | 1.03 |
| B44 | 0.42 | 0.69 |
| B44A | 0.41 | 0.66 |
| DWAA | 0.78 | 0.84 |
| DWAB | 0.79 | 0.86 |
| HTJ2K256 | 1.03 | 0.88 |
| HTJ2K32 | 0.96 | 0.94 |
| LJ2K | 1.00 | 0.91 |
| ZSTD | 0.64 | 1.03 |

## The safe API's speed (2026-11-09, Windows; remeasured after the thread pools)

`scripts/bench_api.py 5`: the files of `scripts/bench.py` (Blobbies, scanlines; Ocean, tiles;
singlepart.0001, 20 channels; each rewritten by Core into all 14 compressions), each read whole
and written whole, by the wheel (the C++ library: `OpenEXR.File(..., num_threads=n)` and
`File.write`) and by the API (`Image::read` from memory, `Image::write_to` into memory), the
best of 5, milliseconds summed over the three images. One thread is the calling thread alone
on both sides (the C++ library's `num_threads=1` is a worker beside it, which overlaps
compression with the rest: its writes then take about half as long); the right half is 32
threads (the C++ library's pool set to 32 with `set_global_thread_count`). The wheel's times
include building its numpy arrays and writing to a file; the API's, its owned planes and
writing into memory. This machine: AMD Ryzen 9 9950X3D, 16 cores, 32 threads.

One thread on the left, 32 on the right:

| Compression | Read C++ | Read API | Write C++ | Write API | Read C++ | Read API | Write C++ | Write API |
|---|---|---|---|---|---|---|---|---|
| NONE | 60.7 | 9.1 | 53.5 | 20.7 | 161.2 | 8.9 | 31.3 | 19.5 |
| RLE | 110.8 | 40.6 | 117.9 | 61.4 | 26.9 | 11.2 | 31.9 | 32.4 |
| ZIPS | 50.0 | 43.6 | 251.3 | 190.4 | 29.2 | 12.2 | 50.8 | 36.6 |
| ZIP | 42.0 | 37.9 | 227.1 | 194.8 | 11.5 | 16.5 | 29.1 | 33.2 |
| PIZ | 93.4 | 98.7 | 286.8 | 264.1 | 17.0 | 25.9 | 41.4 | 59.2 |
| PXR24 | 50.9 | 44.4 | 195.2 | 179.8 | 11.6 | 23.3 | 24.6 | 32.3 |
| B44 | 30.7 | 27.7 | 103.3 | 77.8 | 13.9 | 15.5 | 26.1 | 27.7 |
| B44A | 26.0 | 23.9 | 110.7 | 71.1 | 13.2 | 14.6 | 23.6 | 26.7 |
| DWAA | 75.5 | 63.7 | 733.5 | 712.1 | 15.0 | 27.3 | 133.2 | 132.6 |
| DWAB | 72.9 | 63.5 | 470.8 | 459.9 | 23.3 | 25.6 | 183.8 | 175.9 |
| HTJ2K256 | 76.2 | 84.1 | 171.4 | 140.5 | 37.3 | 33.5 | 60.0 | 52.8 |
| HTJ2K32 | 77.1 | 91.5 | 225.2 | 149.0 | 41.3 | 34.8 | 42.2 | 46.0 |
| LJ2K | 87.0 | 97.8 | 180.0 | 153.3 | 43.4 | 37.8 | 63.5 | 56.5 |
| ZSTD | 69.2 | 44.7 | 267.5 | 190.5 | 25.7 | 12.3 | 29.5 | 35.8 |

- **One thread:** the API reads as fast as the C++ library or faster, but for the HTJ2K family
  (HTJ2K32 1.19 times the C++ library's time, LJ2K 1.12, HTJ2K256 1.10) and PIZ (1.06), and
  writes faster for every compression. OpenJPH's line, codeblock and coded-byte buffers come
  from a pool each thread keeps (`crates/openexr-openjph/src/mem.rs`), as upstream carves them
  from allocators it keeps from one codestream to the next; that took HTJ2K32's read from 1.83
  times the C++ library's time to 1.19, and its write from 1.18 to 0.66. The C++ library's
  times vary by about 10% from run to run.
- **32 threads:** reads decode their chunks in parallel straight into the caller's buffers, and
  writes pack and compress theirs in parallel, a chunk one `write_pixels` gives whole packed
  straight from the caller's frame buffer (lines given over several calls, and tiles, are
  staged first). A `Threads::Count(n)` pool is the process's, kept from file to file as the
  C++ library keeps its global pool (it was the file's own, its threads and their buffers
  started anew for each file, which made HTJ2K32 slower on 32 threads than on 4: 265 ms to
  read, now 35). Reads are faster than the C++ library's for NONE, RLE, ZIPS, ZSTD and the
  HTJ2K family, slower for the rest (up to 2 times its time, PXR24); writes are faster for
  NONE, ZIPS, DWAA, DWAB, HTJ2K256 and LJ2K, slower for the rest (up to 1.43 times, PIZ,
  whose tiled image is staged: `docs/deferred.md`).

After the table, PIZ and B44 (owner, 2026-11-09, the PIZ and B44 proposal): PIZ's working
buffers (its words, bitmap and lookup table, and the fast Huffman decoder's tables) come from
the per-thread pool (`buffer_pool::Kept`), zeroed as new ones, encoder and decoder; B44 decodes
a chunk of unsampled channels straight into its lines (I-36, D-23). Core's decode alone
(`crates/openexr-core/examples/bench.rs`, best of 9, ms, before and after): PIZ Blobbies
36.7 to 32.1, Ocean 21.6 to 16.8, singlepart.0001 35.2 to 31.1; B44 4.38 to 3.37, 3.17 to
2.36, 14.7 to 11.3; B44A 3.56 to 2.53, 3.15 to 2.40, 10.7 to 7.0. The API's whole-file reads
(the three images summed, ms, 1 and 32 threads): PIZ 100 to 87 and 27 to 17; B44 27 to 22
and 15.5 to 11.3; B44A 23 to 17 and 14.5 to 11.

### DWA for a viewer (2026-12-25, Windows)

What I-37 (D-24) gives a program that shows frames: a few channels of a file in memory read as
halves side by side, by one thread, by a pool of 12, and by 12 readers at once each reading
whole frames (a player filling its cache). `cargo run --release -p openexr-rs --example
viewer_bench -- 12`, at `4c4dae0` and with I-37, the two builds run by turns; 12th Gen Intel(R) Core(TM) i9-12900KF, 16 cores.
3072x1728, milliseconds and frames a second, before and after:

| File | Read | 1 thread | 12 threads | 12 readers |
|---|---|---|---|---|
| RGBA, DWAB | R G B A | 114 to 60 ms | 26.6 to 11.2 ms | 69 to 144 fps |
| RGBA, DWAA | R G B A | 174 to 64 ms | 30.6 to 16.5 ms | 42 to 68 fps |
| 64 channels, DWAB | R G B A | 2009 to 99 ms | 514 to 16.8 ms | 3.1 to 74 fps |
| 64 channels, DWAB | one other (deflate) | 2060 to 89 ms | 506 to 36.1 ms | 3.1 to 60 fps |
| 21 colour layers, DWAB | R G B A | 2776 to 133 ms | 575 to 40.4 ms | 2.5 to 45 fps |
| 21 colour layers, DWAB | the last layer | 2879 to 950 ms | 578 to 149 ms | 2.4 to 7.6 fps |

The codecs it does not touch are the same within the noise (three runs each by turns, 1 thread
and 12 readers): ZIP 51 ms and 194 fps before and after; PIZ 95.6 ms and 91 fps, 94.6 and 90;
B44A 24.7 ms and 321 fps, 24.5 and 320.

Checked at `223b625` (2026-12-26, AMD Ryzen 9 9950X3D): `cargo xtask gate --full` passes on
Windows and `scripts/rocky9.sh cargo xtask gate --full` on Rocky Linux 9, 177 tests in the fast
tier and 210 in the heavy one on each, none ignored. `scripts/sde.sh` at nhm, snb, ivb and hsw,
on both platforms: `tests/dwa_direct.rs` (2 tests), `tests/heavy_decode.rs` (4) and the wide
kernel's unit test pass, eight runs of 53 to 74 minutes. (On Linux SDE stops at an instruction
the CPU lacks, so the CPUs before hsw do take the older kernels; on Windows that check is off.)

The same benchmark there, on Windows, one run, with I-37 only (another CPU than the table above:
not a before and after):

| File | Read | 1 thread | 12 threads | 12 readers |
|---|---|---|---|---|
| RGBA, DWAB | R G B A | 44.1 ms | 9.6 ms | 208 fps |
| RGBA, DWAA | R G B A | 46.2 ms | 6.6 ms | 201 fps |
| RGBA, ZIP | R G B A | 39.1 ms | 5.7 ms | 238 fps |
| RGBA, PIZ | R G B A | 71.8 ms | 11.0 ms | 131 fps |
| RGBA, B44A | R G B A | 19.7 ms | 3.8 ms | 391 fps |
| 64 channels, DWAB | R G B A | 45.4 ms | 9.9 ms | 200 fps |
| 64 channels, DWAB | one other (deflate) | 29.6 ms | 16.1 ms | 103 fps |
| 21 colour layers, DWAB | R G B A | 63.0 ms | 18.8 ms | 103 fps |
| 21 colour layers, DWAB | the last layer | 481.8 ms | 96.0 ms | 18.7 fps |

## The move to 3.5.5 (2026-12-27)

From `v3.5.3` to `v3.5.5` (OpenJPH 0.32.0 to 0.33.0), then the additions to the safe crate
(damaged chunks reported one by one, a part's chunks and the bytes a read takes, a read's memory
by the header alone).

| Check | Windows | Rocky Linux 9 |
|---|---|---|
| Upstream's Core tests, Release | 73/73 | 74/74: `OpenEXRCore.vendoredSymbols` needs `nm`, and is not built with MSVC |
| `oracle/smoke.py` | 28/28; of the 41 images 31 open, 10 are refused | the same; DWAA's and DWAB's `R` differs from Windows' as before |
| `oracle/native_accept.py` | 2145 chunks identical, 14 not, all I-14's `attrs` layout (upstream fixed I-23) | the same |
| `oracle/native_accept_messages.py` | 1290 files, 621 with messages, none missed | the same |
| `cargo xtask gate --full`, the move alone (`026563b`) | 180 tests in the fast tier, 214 in the heavy one | the same |
| `cargo xtask gate --full`, with the additions (`82f8a5e`) | 198 and 233 | the same |
| `scripts/sde.sh` at nhm, snb, ivb and hsw (`b13b1b6`, whose kernels are the last): `dwa_direct` (2 tests), `heavy_decode` (4) and the wide kernel's unit test | pass | pass |

No test ignored. The gates and the emulated CPUs ran on GitHub's machines (4 cores), the gate in
parts whose counts are the whole gate's (branch `ci-checks`, at the owner's request), and the
additions' gate at `b13b1b6` on this machine's Windows too. On Windows at nhm and snb the
emulated runs first asked too much: unit tests that compare with the CPU's own AVX and F16C,
which those CPUs lack, fail there by saying so.

**Core alone, Windows** (`scripts/bench.py`'s files and method, one thread, best of 15; the times over
Core 3.5.5's, and over the port's before the move, `8b7362d`):

| Compression | Decode, over Core | over the port before | Encode, over Core | over the port before |
|---|---|---|---|---|
| NONE | 1.01 | 0.99 | 0.29 | 0.75 |
| RLE | 0.38 | 0.99 | 0.71 | 0.96 |
| ZIPS | 0.90 | 0.98 | 1.01 | 1.00 |
| ZIP | 0.82 | 1.00 | 0.98 | 1.00 |
| PIZ | 0.80 | 1.00 | 0.83 | 1.02 |
| PXR24 | 0.74 | 0.86 | 1.00 | 0.98 |
| B44 | 0.35 | 1.01 | 0.70 | 1.00 |
| B44A | 0.29 | 1.02 | 0.67 | 1.00 |
| DWAA | 0.47 | 1.00 | 0.94 | 0.84 |
| DWAB | 0.49 | 0.99 | 0.90 | 0.85 |
| HTJ2K256 | 0.72 | 0.87 | 0.78 | 0.93 |
| HTJ2K32 | 0.56 | 0.84 | 0.67 | 0.92 |
| LJ2K | 0.76 | 0.88 | 0.81 | 0.98 |
| ZSTD | 0.50 | 0.81 | 0.99 | 0.96 |

**Core alone, Rocky Linux 9** (at `b13b1b6`; GCC's Core; one thread, ms summed over the three images):

| Compression | Decode, ms, Core | the port | Encode, ms, Core | the port |
|---|---|---|---|---|
| NONE | 10.54 | 11.01 | 5.44 | 1.80 |
| RLE | 40.9 | 37.7 | 59.3 | 50.9 |
| ZIPS | 37.1 | 37.5 | 162.6 | 179.1 |
| ZIP | 42.4 | 32.4 | 166.6 | 185.9 |
| PIZ | 91.3 | 80.7 | 246 | 230 |
| PXR24 | 35.4 | 36.6 | 149 | 171 |
| B44 | 35.3 | 15.5 | 73.6 | 66.5 |
| B44A | 29.5 | 10.9 | 72.0 | 61.9 |
| DWAA | 43.1 | 36.5 | 578 | 621 |
| DWAB | 39.4 | 35.7 | 359 | 381 |
| HTJ2K256 | 60.5 | 68.4 | 119 | 126 |
| HTJ2K32 | 59.3 | 69.4 | 117 | 131 |
| LJ2K | 68.6 | 80.5 | 132 | 148 |
| ZSTD | 26.6 | 30.1 | 148 | 179 |

GCC's Core stays faster than the port in ZIPS, ZIP, PXR24 and DWA encoding (libdeflate's
compressor, 1.06 to 1.15 times its time), HTJ2K and LJ2K (1.13 to 1.18 decoding, 1.06 to 1.12
encoding), ZSTD (1.13 and 1.21) and NONE decoding (1.05). Nothing is slower than before the move.

**The safe API and the C++ library, Windows** (`scripts/bench_api.py 9`, ms summed over the three
images, one thread on the left, 32 on the right):

| Compression | Read C++ | Read API | Write C++ | Write API | Read C++ | Read API | Write C++ | Write API |
|---|---|---|---|---|---|---|---|---|
| NONE | 60.2 | 8.9 | 46.3 | 21.1 | 218.3 | 8.5 | 31.6 | 19.5 |
| RLE | 106.6 | 39.5 | 100.1 | 58.8 | 26.5 | 9.9 | 31.2 | 10.9 |
| ZIPS | 47.4 | 42.2 | 205.5 | 189.8 | 24.6 | 10.0 | 34.6 | 16.6 |
| ZIP | 38.6 | 37.3 | 186.0 | 195.4 | 10.2 | 8.6 | 24.2 | 17.8 |
| PIZ | 89.8 | 85.8 | 259.8 | 258.7 | 15.3 | 15.2 | 36.1 | 36.2 |
| PXR24 | 43.5 | 39.0 | 169.0 | 180.5 | 10.4 | 9.3 | 22.1 | 16.3 |
| B44 | 28.4 | 20.3 | 91.2 | 74.0 | 12.6 | 8.4 | 20.7 | 15.0 |
| B44A | 23.8 | 15.9 | 89.4 | 67.4 | 11.5 | 7.7 | 18.7 | 14.5 |
| DWAA | 65.1 | 38.6 | 659.5 | 634.6 | 13.9 | 10.4 | 49.7 | 45.8 |
| DWAB | 67.4 | 37.4 | 419.3 | 388.8 | 21.7 | 15.7 | 139.0 | 132.3 |
| HTJ2K256 | 71.2 | 68.2 | 154.7 | 124.5 | 37.4 | 29.1 | 59.3 | 46.6 |
| HTJ2K32 | 72.8 | 76.1 | 198.8 | 136.0 | 39.1 | 17.9 | 39.0 | 28.5 |
| LJ2K | 82.2 | 80.4 | 171.3 | 143.4 | 41.7 | 33.3 | 62.7 | 52.2 |
| ZSTD | 65.6 | 35.5 | 203.5 | 184.2 | 22.6 | 10.2 | 24.4 | 16.5 |

The safe API is slower in three: writing ZIP and PXR24 on one thread (1.05 and 1.07 times) and
reading HTJ2K32 on one (1.05). On 32 threads the decoders and encoders gave none of their buffers
back to their threads until `9ca0afe`: before it PXR24 read in 22.5 ms and DWAA wrote in 97.9.

**A viewer's reads, Windows** (`viewer_bench`, before the move and after, best of three runs each,
by turns), 6560x3100:

| File | Read | 1 thread, ms | 12 threads, ms | 12 readers, frames/s |
|---|---|---|---|---|
| RGBA, DWAB | R G B A | 169.5 to 166.6 | 22.8 to 23.3 | 48.6 to 48.6 |
| RGBA, DWAA | R G B A | 171.4 to 168.4 | 22.0 to 22.5 | 49.5 to 50.3 |
| RGBA, ZIP | R G B A | 147.6 to 146.7 | 20.9 to 18.7 | 58.7 to 59.4 |
| RGBA, PIZ | R G B A | 263.4 to 268.2 | 40.0 to 38.6 | 28.5 to 27.5 |
| RGBA, B44A | R G B A | 70.1 to 71.7 | 15.5 to 13.3 | 88.6 to 88.3 |
| 64 channels, DWAB | R G B A | 172.3 to 169.0 | 22.8 to 22.9 | 48.1 to 48.3 |
| 64 channels, DWAB | key00.red | 224.5 to 108.1 | 56.0 to 51.8 | 13.9 to 22.6 |
| 21 color layers, DWAB | R G B A | 356.5 to 282.8 | 53.4 to 53.2 | 15.7 to 24.6 |
| 21 color layers, DWAB | layer19.R layer19.G layer19.B | 1904.2 to 1856.2 | 226.9 to 236.7 | 4.7 to 4.8 |

3072x1728:

| File | Read | 1 thread, ms | 12 threads, ms | 12 readers, frames/s |
|---|---|---|---|---|
| RGBA, DWAB | R G B A | 45.1 to 43.5 | 9.7 to 9.6 | 191.4 to 191.7 |
| RGBA, DWAA | R G B A | 45.9 to 44.4 | 6.6 to 6.6 | 193.7 to 190.7 |
| RGBA, ZIP | R G B A | 38.6 to 38.4 | 5.5 to 4.6 | 232.8 to 237.9 |
| RGBA, PIZ | R G B A | 70.1 to 71.1 | 11.2 to 10.9 | 117.5 to 113.7 |
| RGBA, B44A | R G B A | 18.4 to 18.5 | 3.7 to 3.6 | 357.3 to 362.7 |
| 64 channels, DWAB | R G B A | 44.5 to 43.5 | 9.5 to 9.6 | 187.0 to 187.2 |
| 64 channels, DWAB | key00.red | 28.7 to 28.7 | 15.4 to 15.2 | 92.2 to 93.7 |
| 21 color layers, DWAB | R G B A | 61.8 to 60.7 | 16.4 to 16.3 | 105.7 to 108.4 |
| 21 color layers, DWAB | layer19.R layer19.G layer19.B | 468.0 to 469.2 | 94.9 to 97.7 | 14.9 to 15.0 |

## Speed on Linux (2026-12-27)

Branch `linux-speed`: libdeflate's match search, zstd's, OpenJPH's block coders, wavelets and
lines (D-25), and PXR24's HALF lines (D-26). Core alone, one thread, best of 12 (four rounds by
turns, three runs each), ms summed over the three images of `scripts/bench.py`; "before" is
`4e2cb02`, the port `55ea8f6`. Runs differ by 1 to 2%.

**Rocky Linux 9, GCC's Core:**

| Compression | Decode, ms, Core | before | the port | over Core | Encode, ms, Core | before | the port | over Core |
|---|---|---|---|---|---|---|---|---|
| NONE | 10.2 | 10.8 | 10.8 | 1.07 | 5.4 | 1.7 | 1.7 | 0.32 |
| RLE | 40.5 | 37.2 | 37.1 | 0.92 | 58.9 | 54.9 | 55.1 | 0.94 |
| ZIPS | 36.8 | 37.2 | 37.3 | 1.01 | 160.7 | 179.1 | 169.5 | 1.05 |
| ZIP | 41.7 | 31.8 | 32.0 | 0.77 | 164.1 | 184.4 | 174.7 | 1.06 |
| PIZ | 89.3 | 78.7 | 78.3 | 0.88 | 241.6 | 217.2 | 217.8 | 0.90 |
| PXR24 | 34.3 | 33.6 | 30.4 | 0.89 | 145.6 | 170.2 | 159.5 | 1.10 |
| B44 | 33.8 | 14.9 | 14.8 | 0.44 | 72.0 | 64.8 | 65.0 | 0.90 |
| B44A | 28.2 | 10.3 | 10.4 | 0.37 | 69.4 | 60.3 | 60.4 | 0.87 |
| DWAA | 41.1 | 35.0 | 35.1 | 0.85 | 564.1 | 603.9 | 553.4 | 0.98 |
| DWAB | 36.7 | 33.6 | 33.8 | 0.92 | 350.1 | 371.8 | 342.0 | 0.98 |
| HTJ2K256 | 54.6 | 63.0 | 57.2 | 1.05 | 111.9 | 116.5 | 73.6 | 0.66 |
| HTJ2K32 | 56.7 | 67.4 | 60.6 | 1.07 | 114.7 | 125.8 | 78.8 | 0.69 |
| LJ2K | 65.6 | 75.7 | 69.3 | 1.06 | 124.0 | 137.4 | 100.3 | 0.81 |
| ZSTD | 25.3 | 29.1 | 29.0 | 1.14 | 145.1 | 176.0 | 175.8 | 1.21 |

**Windows, MSVC's Core:**

| Compression | Decode, ms, Core | before | the port | over Core | Encode, ms, Core | before | the port | over Core |
|---|---|---|---|---|---|---|---|---|
| NONE | 48.8 | 49.4 | 49.3 | 1.01 | 5.4 | 1.6 | 1.6 | 0.30 |
| RLE | 99.8 | 36.1 | 36.2 | 0.36 | 76.1 | 54.3 | 54.2 | 0.71 |
| ZIPS | 46.2 | 38.9 | 39.0 | 0.85 | 178.0 | 179.3 | 168.9 | 0.95 |
| ZIP | 40.5 | 32.0 | 32.4 | 0.80 | 191.1 | 187.3 | 175.8 | 0.92 |
| PIZ | 98.4 | 79.5 | 78.7 | 0.80 | 287.3 | 239.4 | 238.9 | 0.83 |
| PXR24 | 46.4 | 33.9 | 30.7 | 0.66 | 172.4 | 172.4 | 160.6 | 0.93 |
| B44 | 49.2 | 16.9 | 16.3 | 0.33 | 91.7 | 63.6 | 63.8 | 0.70 |
| B44A | 42.4 | 11.6 | 11.3 | 0.27 | 89.3 | 58.9 | 58.8 | 0.66 |
| DWAA | 73.1 | 33.8 | 34.1 | 0.47 | 644.2 | 601.2 | 553.8 | 0.86 |
| DWAB | 69.4 | 32.3 | 32.4 | 0.47 | 413.1 | 373.5 | 346.7 | 0.84 |
| HTJ2K256 | 90.9 | 62.9 | 57.1 | 0.63 | 148.6 | 114.3 | 70.3 | 0.47 |
| HTJ2K32 | 126.3 | 68.1 | 61.1 | 0.48 | 190.9 | 123.4 | 76.4 | 0.40 |
| LJ2K | 102.0 | 75.6 | 68.9 | 0.68 | 165.4 | 134.8 | 96.7 | 0.58 |
| ZSTD | 68.2 | 31.7 | 31.8 | 0.47 | 173.4 | 171.4 | 169.1 | 0.98 |

Nothing is slower than before, and on Windows nothing is slower than Core but NONE decoding
(1.01, within the noise). On Linux GCC's Core stays faster in ZSTD (1.14 decoding, 1.21
encoding), the encoding of ZIPS, ZIP and PXR24 (1.05 to 1.10), the decoding of HTJ2K and LJ2K
(1.05 to 1.07) and of NONE (1.07).

**The safe API and the C++ library, Windows** (`scripts/bench_api.py 3`, ms summed over the three
images, one thread on the left, 32 on the right):

| Compression | Read C++ | Read API | Write C++ | Write API | Read C++ | Read API | Write C++ | Write API |
|---|---|---|---|---|---|---|---|---|
| NONE | 60.6 | 8.4 | 50.9 | 21.3 | 134.5 | 9.3 | 30.9 | 20.0 |
| RLE | 104.9 | 39.9 | 101.9 | 59.9 | 20.4 | 10.2 | 29.7 | 13.8 |
| ZIPS | 47.0 | 42.5 | 211.6 | 178.9 | 17.2 | 11.0 | 53.0 | 17.8 |
| ZIP | 38.1 | 36.8 | 185.2 | 183.7 | 12.8 | 9.2 | 31.2 | 18.5 |
| PIZ | 88.2 | 86.7 | 261.2 | 260.1 | 16.8 | 15.3 | 43.9 | 36.0 |
| PXR24 | 43.2 | 35.9 | 172.7 | 169.0 | 10.9 | 10.1 | 26.5 | 16.6 |
| B44 | 27.9 | 22.4 | 99.6 | 74.2 | 11.2 | 8.5 | 23.9 | 15.9 |
| B44A | 23.3 | 16.7 | 90.9 | 69.4 | 11.2 | 8.4 | 23.0 | 14.8 |
| DWAA | 65.5 | 39.1 | 651.6 | 567.9 | 13.4 | 10.0 | 52.3 | 44.2 |
| DWAB | 66.5 | 37.7 | 410.8 | 358.5 | 20.2 | 13.8 | 123.3 | 106.6 |
| HTJ2K256 | 71.1 | 62.2 | 156.6 | 79.3 | 33.1 | 24.5 | 53.3 | 31.4 |
| HTJ2K32 | 70.3 | 66.2 | 205.7 | 84.4 | 40.0 | 20.5 | 39.2 | 26.4 |
| LJ2K | 80.0 | 75.5 | 172.5 | 105.7 | 35.7 | 27.8 | 54.7 | 36.7 |
| ZSTD | 64.2 | 35.4 | 214.4 | 179.8 | 16.5 | 9.9 | 25.7 | 17.8 |

The safe API is as fast as the C++ library or faster for every compression, reading and writing,
on one thread and on 32.

## PIZ and ZIPS (2026-12-27)

Branch `piz-speed`: PIZ's Huffman coder, wavelet and tables (D-27, D-28), PIZ straight into the
caller's buffers (D-29), ZIP's predictor and interleave in one pass (D-30), and DWA's shared
deflate stream always checked to its end (I-37). Core alone, one thread, best of 9 (three rounds
by turns, three runs each), ms summed over the three images of `scripts/bench.py`; "before" is
`4e2cb02`, so `linux-speed`'s gains are in it too. Runs differ by 1 to 2%.

**Windows, MSVC's Core:**

| Compression | Decode, ms, Core | before | the port | over Core | Encode, ms, Core | before | the port | over Core |
|---|---|---|---|---|---|---|---|---|
| NONE | 48.8 | 49.0 | 49.3 | 1.01 | 5.3 | 1.6 | 1.6 | 0.30 |
| RLE | 99.0 | 36.0 | 36.0 | 0.36 | 76.0 | 54.1 | 54.2 | 0.71 |
| ZIPS | 46.0 | 38.8 | 36.5 | 0.79 | 178.3 | 178.6 | 166.9 | 0.94 |
| ZIP | 40.5 | 32.0 | 29.8 | 0.74 | 191.1 | 186.9 | 173.1 | 0.91 |
| PIZ | 98.3 | 79.2 | 47.1 | 0.48 | 287.9 | 238.0 | 102.6 | 0.36 |
| PXR24 | 47.1 | 33.7 | 30.2 | 0.64 | 172.6 | 171.9 | 157.9 | 0.91 |
| B44 | 48.8 | 16.6 | 16.4 | 0.34 | 91.3 | 63.6 | 63.4 | 0.69 |
| B44A | 42.0 | 11.4 | 11.3 | 0.27 | 89.7 | 58.7 | 58.7 | 0.65 |
| DWAA | 73.2 | 33.7 | 32.1 | 0.44 | 644.7 | 599.9 | 542.4 | 0.84 |
| DWAB | 68.8 | 32.3 | 27.9 | 0.41 | 411.6 | 371.6 | 325.3 | 0.79 |
| HTJ2K256 | 89.9 | 62.5 | 56.6 | 0.63 | 145.8 | 113.5 | 68.9 | 0.47 |
| HTJ2K32 | 124.8 | 67.8 | 60.7 | 0.49 | 187.0 | 123.0 | 75.5 | 0.40 |
| LJ2K | 101.6 | 75.0 | 68.9 | 0.68 | 163.0 | 133.5 | 95.0 | 0.58 |
| ZSTD | 66.7 | 31.7 | 31.7 | 0.48 | 172.7 | 170.8 | 168.5 | 0.98 |

**Rocky Linux 9, GCC's Core:**

| Compression | Decode, ms, Core | before | the port | over Core | Encode, ms, Core | before | the port | over Core |
|---|---|---|---|---|---|---|---|---|
| NONE | 10.0 | 10.6 | 10.7 | 1.07 | 5.3 | 1.8 | 1.7 | 0.32 |
| RLE | 40.4 | 37.1 | 37.0 | 0.92 | 58.6 | 54.8 | 54.9 | 0.94 |
| ZIPS | 36.7 | 36.9 | 35.1 | 0.95 | 159.8 | 177.7 | 167.5 | 1.05 |
| ZIP | 42.0 | 31.7 | 29.9 | 0.71 | 163.4 | 184.3 | 172.9 | 1.06 |
| PIZ | 89.3 | 78.7 | 48.4 | 0.54 | 242.8 | 217.1 | 79.4 | 0.33 |
| PXR24 | 34.3 | 33.4 | 30.0 | 0.87 | 145.5 | 169.4 | 157.3 | 1.08 |
| B44 | 33.8 | 14.9 | 14.7 | 0.43 | 72.1 | 64.9 | 64.7 | 0.90 |
| B44A | 28.2 | 10.2 | 10.4 | 0.37 | 69.6 | 60.2 | 60.2 | 0.86 |
| DWAA | 41.4 | 34.9 | 33.7 | 0.81 | 562.8 | 602.8 | 547.2 | 0.97 |
| DWAB | 36.8 | 33.4 | 29.4 | 0.80 | 348.2 | 369.1 | 321.9 | 0.92 |
| HTJ2K256 | 54.5 | 62.1 | 56.4 | 1.04 | 111.0 | 115.8 | 72.3 | 0.65 |
| HTJ2K32 | 56.1 | 67.6 | 60.3 | 1.07 | 114.2 | 125.4 | 78.5 | 0.69 |
| LJ2K | 64.8 | 75.4 | 69.0 | 1.07 | 123.5 | 135.5 | 98.6 | 0.80 |
| ZSTD | 25.4 | 29.0 | 29.0 | 1.14 | 144.1 | 175.1 | 174.0 | 1.21 |

**A viewer's reads, Windows** (`viewer_bench -- 12`, 3072x1728, `4e2cb02` and `piz-speed`, best of
two runs each, by turns):

| File | Read | 1 thread, ms | 12 threads, ms | 12 readers, frames/s |
|---|---|---|---|---|
| RGBA, DWAB | R G B A | 42.1 to 36.3 | 7.3 to 6.3 | 247.0 to 280.6 |
| RGBA, DWAA | R G B A | 43.5 to 37.4 | 5.1 to 4.4 | 245.5 to 291.9 |
| RGBA, ZIP | R G B A | 37.3 to 35.8 | 3.5 to 3.8 | 292.9 to 307.1 |
| RGBA, PIZ | R G B A | 69.4 to 41.7 | 8.4 to 5.0 | 153.3 to 258.1 |
| RGBA, B44A | R G B A | 18.3 to 18.0 | 2.3 to 2.2 | 548.1 to 537.7 |
| 64 channels, DWAB | R G B A | 42.6 to 36.6 | 7.3 to 6.6 | 245.6 to 284.2 |
| 64 channels, DWAB | key00.red | 28.7 to 807.3 | 16.7 to 146.8 | 95.7 to 13.0 |
| 21 color layers, DWAB | R G B A | 59.6 to 53.3 | 15.8 to 14.7 | 129.5 to 134.3 |
| 21 color layers, DWAB | layer19.R layer19.G layer19.B | 455.3 to 321.7 | 76.8 to 54.8 | 17.6 to 26.7 |

Slower than before is one row, `key00.red` of 64 channels: one of 60 channels that share a deflate
stream. All of the stream is inflated and its checksum compared now, where `4e2cb02` stopped at
the wanted channel and could return damaged pixels as good ones.

**The safe API and the C++ library, Windows** (`scripts/bench_api.py 3`, ms summed over the three
images, one thread on the left, 32 on the right):

| Compression | Read C++ | Read API | Write C++ | Write API | Read C++ | Read API | Write C++ | Write API |
|---|---|---|---|---|---|---|---|---|
| NONE | 63.1 | 9.1 | 44.6 | 22.0 | 142.7 | 9.3 | 30.7 | 20.8 |
| RLE | 110.7 | 41.5 | 101.6 | 67.5 | 20.6 | 10.7 | 28.7 | 13.2 |
| ZIPS | 48.8 | 42.1 | 212.4 | 182.0 | 16.2 | 10.7 | 51.0 | 17.2 |
| ZIP | 40.0 | 36.5 | 190.2 | 187.7 | 12.7 | 9.3 | 31.8 | 17.4 |
| PIZ | 91.0 | 53.5 | 267.4 | 116.5 | 18.2 | 11.2 | 43.7 | 30.5 |
| PXR24 | 42.3 | 35.4 | 165.5 | 165.7 | 10.0 | 9.9 | 23.9 | 16.2 |
| B44 | 27.7 | 20.8 | 91.2 | 73.6 | 11.7 | 8.6 | 23.2 | 15.4 |
| B44A | 23.7 | 16.1 | 89.7 | 67.3 | 10.4 | 8.1 | 21.0 | 14.1 |
| DWAA | 64.0 | 38.5 | 649.9 | 564.6 | 13.2 | 10.8 | 53.4 | 43.8 |
| DWAB | 66.5 | 33.5 | 411.6 | 337.1 | 19.8 | 14.1 | 124.7 | 104.5 |
| HTJ2K256 | 69.5 | 62.0 | 153.6 | 78.3 | 32.1 | 24.3 | 52.2 | 30.7 |
| HTJ2K32 | 70.3 | 66.3 | 203.2 | 84.0 | 40.4 | 20.1 | 39.3 | 26.6 |
| LJ2K | 79.2 | 74.1 | 172.3 | 105.3 | 35.3 | 27.6 | 54.0 | 36.9 |
| ZSTD | 64.2 | 35.6 | 207.8 | 177.3 | 15.7 | 9.8 | 24.2 | 17.6 |

**Checks**, on `21064ea` (the documentation apart, the last commit):

| Check | Windows | Rocky Linux 9 |
|---|---|---|
| `cargo xtask gate --full` | 457 tests pass, none ignored | the same |
| `scripts/sde.sh`: Core's unit tests, `dwa_direct` (5 tests) and `heavy_decode` (4) | nhm: pass (127 unit tests; the 5 that compare an emulation with the CPU's own AVX or F16C instruction were left out, as Nehalem has neither) | hsw: pass (132) |

snb and ivb were not run, nor each of nhm and hsw on the other platform: the new kernels ask only
for AVX2, which nhm lacks and hsw has.

## Release 0.1.0 (2026-12-28)

On `74d77ac`, the release commit; the tag adds only this record and the date. Its code is that of
`21064ea`, whose `cargo xtask gate --full` is in the table above.

| Check | Windows | Rocky Linux 9 |
|---|---|---|
| `cargo xtask gate` | pass | |
| `cargo package` of the five crates, each compiled from its package | pass | pass |
| `scripts/sde.sh` at nhm, snb, ivb, hsw and skx: `dwa_direct` (5 tests) and `heavy_decode` (4) | pass, all five | pass, all five |
| The same, Core's unit tests | pass: nhm 127, snb 128, ivb, hsw and skx 132 | the same |

Left out of the unit tests, as before, are those that compare an emulation with an instruction the
CPU lacks: the 4 for F16C at nhm and snb, and the one for AVX at nhm. None ignored.

## Reads from files, PIZ writes and fast ZIP (2026-12-29)

What `docs/speed-research.md` ranked first (D-31 to D-34). Windows, Ryzen 9 9950X3D, the three
images of `scripts/bench.py`, against `75b6db9`, both builds run in turn; ms, the best run.

**Whole-file reads by path** (`Image::read`, the file in the page cache), time after over before:

| | 1 thread | 8 | 32 |
|---|---|---|---|
| NONE, singlepart.0001 (20 channels) | 0.18 | 0.09 | 0.10 |
| ZIPS, singlepart.0001 | 0.90 | 0.59 | 0.41 |
| ZSTD, singlepart.0001 | 0.92 | 0.70 | 0.44 |

The other compressions, whose decoding takes far longer than their reading, are within 0.96 to 1.03.

**Every codec**, summed over the images: Core alone (the `bench` example, one thread) and the API
in memory (`api_bench`), before and after:

| | Decode | Encode | API write, 1 thread | API write, 32 |
|---|---|---|---|---|
| NONE | 48.3 to 6.7 | 1.7 to 1.6 | 20.7 to 20.8 | 19.6 to 18.4 |
| PIZ | 47.2 to 47.4 | 101.9 to 74.8 | 112.5 to 81.3 | 29.0 to 15.6 |

The other twelve are within 0.99 to 1.02 in Core, but for RLE's and DWAB's encoding (0.89 and
0.97); the API's reads of all 14 are within 0.97 to 1.04, which is the noise between runs.

**`WriteOptions::fast_zip`** (D-34). The compressor alone, on the ZIP chunks of each image, against
level 4, the default, and the C code it translates (built with clang for this CPU's instructions):

| | Level 4 | Fast | C | Size, fast over level 4 |
|---|---|---|---|---|
| Blobbies | 55.1 | 12.6 | 9.5 | 1.018 |
| Ocean | 47.1 | 8.0 | 6.6 | 1.064 |
| singlepart.0001 | 61.4 | 13.8 | 10.7 | 1.127 |

A whole write through the API (`api_bench ... fast`), summed over the images, default to fast:

| | 1 thread | 8 | 32 |
|---|---|---|---|
| ZIP | 178.1 to 54.4 | 30.4 to 14.0 | 17.4 to 13.4 |
| ZIPS | 172.9 to 61.2 | 29.4 to 15.1 | 16.1 to 12.7 |

On many threads what is left is mostly not compression. The streams were compared with the C
program's on 60 more sets of `tests/fast_streams.rs`' inputs (other seeds, 80,700 streams): the same.

**Against Core, one thread** (`scripts/bench.py 4 3`, ms summed over the three images; on Linux the files
lay on the container's own disk):

| | Decode, Windows | | Encode, Windows | | Decode, Linux | | Encode, Linux | |
|---|---|---|---|---|---|---|---|---|
| NONE | 47.6 to 6.7 | 0.14 | 5.3 to 1.6 | 0.29 | 8.5 to 3.4 | 0.40 | 5.3 to 1.5 | 0.29 |
| RLE | 95.4 to 36.3 | 0.38 | 75.9 to 48.2 | 0.64 | 40.3 to 37.0 | 0.92 | 59.0 to 48.8 | 0.83 |
| ZIPS | 43.6 to 36.4 | 0.84 | 178.5 to 168.8 | 0.95 | 36.5 to 34.5 | 0.95 | 160.2 to 169.1 | 1.06 |
| ZIP | 40.3 to 29.8 | 0.74 | 194.9 to 176.0 | 0.90 | 41.8 to 29.8 | 0.71 | 164.1 to 175.4 | 1.07 |
| PIZ | 98.2 to 47.4 | 0.48 | 287.3 to 75.0 | 0.26 | 90.2 to 48.7 | 0.54 | 242.6 to 76.5 | 0.32 |
| PXR24 | 46.3 to 30.2 | 0.65 | 172.8 to 160.2 | 0.93 | 34.6 to 30.0 | 0.87 | 146.9 to 160.2 | 1.09 |
| B44 | 49.4 to 16.2 | 0.33 | 91.5 to 63.5 | 0.69 | 34.1 to 15.4 | 0.45 | 71.9 to 65.3 | 0.91 |
| B44A | 41.8 to 11.4 | 0.27 | 89.1 to 58.6 | 0.66 | 28.3 to 10.7 | 0.38 | 69.8 to 60.2 | 0.86 |
| DWAA | 71.8 to 32.5 | 0.45 | 641.4 to 541.0 | 0.84 | 41.2 to 33.6 | 0.82 | 565.0 to 545.0 | 0.96 |
| DWAB | 68.5 to 28.2 | 0.41 | 412.2 to 316.0 | 0.77 | 36.6 to 29.6 | 0.81 | 349.9 to 320.2 | 0.91 |
| HTJ2K256 | 89.2 to 56.9 | 0.64 | 145.8 to 70.5 | 0.48 | 54.6 to 56.7 | 1.04 | 111.4 to 74.3 | 0.67 |
| HTJ2K32 | 125.1 to 60.9 | 0.49 | 187.5 to 76.6 | 0.41 | 56.6 to 60.4 | 1.07 | 114.4 to 80.1 | 0.70 |
| LJ2K | 101.3 to 68.8 | 0.68 | 163.1 to 96.6 | 0.59 | 64.5 to 68.8 | 1.07 | 124.5 to 99.8 | 0.80 |
| ZSTD | 64.4 to 31.7 | 0.49 | 171.8 to 169.8 | 0.99 | 25.1 to 29.3 | 1.17 | 145.3 to 177.8 | 1.22 |

**The C++ library (the wheel) and the safe API, Windows** (`scripts/bench_api.py 5`, ms summed over the
three images; the wheel reads a cached file, the API its bytes in memory):

| | Read, 1 thread | Write, 1 thread | Read, 32 | Write, 32 |
|---|---|---|---|---|
| NONE | 59.6 to 8.5 | 44.5 to 21.2 | 125.7 to 8.6 | 30.9 to 19.3 |
| RLE | 104.1 to 39.3 | 94.6 to 64.3 | 19.6 to 9.9 | 27.6 to 12.6 |
| ZIPS | 45.7 to 39.8 | 199.1 to 174.4 | 15.3 to 10.0 | 42.7 to 16.5 |
| ZIP | 37.8 to 34.9 | 180.8 to 179.8 | 9.9 to 9.1 | 25.4 to 17.4 |
| PIZ | 87.2 to 51.6 | 259.0 to 81.8 | 14.8 to 10.0 | 39.5 to 15.9 |
| PXR24 | 42.2 to 35.3 | 163.2 to 164.0 | 10.1 to 8.8 | 22.2 to 16.0 |
| B44 | 27.7 to 20.6 | 90.0 to 74.4 | 10.7 to 8.3 | 22.5 to 14.5 |
| B44A | 23.5 to 16.0 | 88.4 to 67.0 | 10.2 to 7.6 | 20.0 to 14.5 |
| DWAA | 64.0 to 37.3 | 653.9 to 545.8 | 14.4 to 9.4 | 51.2 to 39.6 |
| DWAB | 67.1 to 33.2 | 409.1 to 320.8 | 19.6 to 13.6 | 123.9 to 96.8 |
| HTJ2K256 | 69.5 to 62.0 | 154.4 to 77.6 | 32.2 to 23.4 | 51.9 to 29.9 |
| HTJ2K32 | 70.6 to 66.4 | 199.3 to 84.4 | 40.0 to 17.3 | 39.5 to 25.6 |
| LJ2K | 79.6 to 74.0 | 170.3 to 104.3 | 35.5 to 27.0 | 53.9 to 35.7 |
| ZSTD | 64.0 to 35.1 | 203.9 to 177.2 | 15.4 to 9.5 | 24.6 to 16.8 |

**Linux, before and after** (`api_bench`, in memory): every codec within the noise between runs. A
copy of the old binary differs from it by up to 3% on the sum for NONE, as the new one does. PIZ's
writes gain nothing there: glibc's allocator already gave the tables' memory back from chunk to chunk.
An in-memory read of NONE on one thread was 1.12 at `dea2617`, from a second copy of each chunk and a
search for read-ahead at each line; a file in memory now has neither.

**Checks**, on the commit that adds this section:

| Check | Windows | Rocky Linux 9 |
|---|---|---|
| `cargo xtask gate`, and clippy with the heavy features | pass | pass |
| The heavy tier, in parts | 260 tests pass, none ignored | the same |

`scripts/sde.sh` ran at nhm and hsw on Windows on `dea2617`: Core's DWA unit tests, `dwa_direct`,
`heavy_decode`, `fast_streams`, `compress_round_trip`, and the API's `files` and `heavy_fast_zip` all
pass. What changed since has no SIMD.

## Release 0.1.1 (2026-12-29)

On `9168d22`, the release commit; the tag adds only this record. Its code is that of the section
above, whose checks ran the heavy tier.

| Check | Windows | Rocky Linux 9 |
|---|---|---|
| `cargo xtask gate` | pass | |
| `cargo package` of the five crates, each compiled from its package | pass | pass |
| `scripts/sde.sh` at nhm, snb, ivb, hsw and skx: `dwa_direct` (5 tests) and `heavy_decode` (4) | pass, all five | pass, all five |
| The same, `fast_streams` (1), `compress_round_trip` (2), the API's `files` (4) and `heavy_fast_zip` (4) | pass, all five | pass, all five |
| The same, Core's unit tests | pass: nhm 129, snb 130, ivb, hsw and skx 134 | the same |

Left out of the unit tests are the ones 0.1.0's run left out, at nhm and snb. None ignored.

## Decoding from memory (2026-12-29)

For a viewer that loads each frame into memory and gives it to the library through
`ReadOptions::open_read_at` (D-35 and D-36). Windows, Ryzen 9 9950X3D, `viewer_bench` at 4096 x 2160,
RGBA halves, v0.1.1 against `d5d660e`, both built in release and run in turn: the median of 5 runs
and, in brackets, the least and the most. The caller's reader lends its bytes (`ReadAt::bytes_at`),
which v0.1.1 cannot be told. Ratios of times under 1 and of frames over 1 are gains.

| | 1 thread, ms, v0.1.1 | branch | ratio | 16 readers, frames/s, v0.1.1 | branch | ratio | 24 readers, frames/s, v0.1.1 | branch | ratio |
|---|---|---|---|---|---|---|---|---|---|
| NONE | 11.8 (11.8-11.8) | 11.9 (11.7-19.4) | 1.01 | 314.8 (313.8-315.7) | 318.2 (308.5-319.9) | 1.01 | 305.4 (302.9-306.4) | 305.6 (304.8-306.7) | 1.00 |
| NONE, planes | 3.3 (3.1-3.4) | 3.1 (3.1-3.3) | 0.94 | 321.4 (315.1-322.4) | 321.7 (318.7-322.9) | 1.00 | 303.4 (303.1-304.9) | 303.7 (302.7-304.8) | 1.00 |
| RLE | 60.8 (60.3-61.6) | 59.3 (58.9-70.1) | 0.98 | 161.6 (160.8-163.2) | 168.8 (165.0-170.9) | 1.04 | 234.5 (233.6-236.9) | 243.1 (241.6-244.7) | 1.04 |
| ZIPS | 65.6 (65.2-66.2) | 65.1 (65.0-65.5) | 0.99 | 173.2 (172.8-176.9) | 176.1 (174.9-178.8) | 1.02 | 250.7 (248.2-252.1) | 256.2 (253.5-258.5) | 1.02 |
| ZIP | 61.7 (61.1-62.2) | 61.2 (61.1-62.0) | 0.99 | 187.4 (183.9-187.8) | 186.3 (184.6-189.3) | 0.99 | 264.8 (264.5-268.2) | 272.5 (269.3-274.6) | 1.03 |
| PIZ | 71.7 (70.9-72.0) | 38.9 (38.7-39.6) | 0.54 | 150.9 (148.7-152.1) | 226.5 (225.9-227.2) | 1.50 | 212.2 (209.1-213.0) | 295.2 (294.8-295.6) | 1.39 |
| PIZ, grainy | 140.4 (139.4-141.1) | 48.3 (47.6-48.9) | 0.34 | 74.8 (73.1-78.8) | 193.2 (191.0-194.4) | 2.58 | 107.3 (106.6-108.6) | 254.9 (254.6-255.4) | 2.38 |
| PXR24 | 63.1 (62.9-63.5) | 62.7 (62.6-63.7) | 0.99 | 176.5 (176.0-177.5) | 179.7 (178.6-180.7) | 1.02 | 250.0 (245.7-252.1) | 260.6 (257.9-262.5) | 1.04 |
| B44 | 31.9 (31.7-34.1) | 31.2 (31.0-31.3) | 0.98 | 243.0 (236.2-244.7) | 259.4 (259.1-265.0) | 1.07 | 302.9 (295.8-307.2) | 332.4 (330.1-335.3) | 1.10 |
| B44A | 30.6 (30.2-30.9) | 30.2 (30.1-30.7) | 0.99 | 256.5 (251.9-259.1) | 269.9 (268.3-272.8) | 1.05 | 321.5 (308.8-322.2) | 345.5 (337.3-346.9) | 1.07 |
| DWAA | 64.2 (64.0-65.0) | 58.7 (58.3-59.1) | 0.91 | 167.5 (164.4-168.0) | 174.5 (173.2-177.1) | 1.04 | 238.6 (237.4-239.7) | 247.0 (245.5-250.3) | 1.04 |
| DWAB | 63.3 (62.8-63.8) | 57.9 (57.7-58.3) | 0.91 | 155.8 (154.5-156.3) | 163.5 (161.8-164.5) | 1.05 | 191.8 (190.9-192.9) | 208.9 (205.2-209.8) | 1.09 |
| HTJ2K256 | 77.9 (77.7-77.9) | 77.1 (76.3-77.8) | 0.99 | 82.8 (81.2-82.9) | 87.9 (87.7-89.0) | 1.06 | 82.6 (81.6-83.1) | 89.3 (86.6-90.0) | 1.08 |
| HTJ2K32 | 82.8 (82.3-83.4) | 82.4 (82.3-82.7) | 1.00 | 87.5 (85.1-87.9) | 91.7 (90.4-91.7) | 1.05 | 114.2 (112.7-115.0) | 121.3 (120.6-122.1) | 1.06 |
| LJ2K | 80.4 (80.1-80.8) | 79.6 (79.1-79.7) | 0.99 | 88.5 (87.5-89.7) | 92.3 (91.4-92.5) | 1.04 | 92.8 (92.5-93.8) | 97.8 (96.8-98.0) | 1.05 |
| ZSTD | 52.0 (51.3-54.6) | 51.5 (51.0-51.8) | 0.99 | 191.3 (187.1-193.2) | 191.3 (189.5-194.1) | 1.00 | 270.9 (266.3-273.1) | 270.3 (267.6-272.9) | 1.00 |

**PIZ, frames a second by readers at once** (another 5 runs):

| | 1 reader, v0.1.1 | branch | ratio | 8, v0.1.1 | branch | ratio | 12, v0.1.1 | branch | ratio | 16, v0.1.1 | branch | ratio | 24, v0.1.1 | branch | ratio |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| PIZ | 14.0 (14.0-14.1) | 25.2 (23.7-25.7) | 1.80 | 80.1 (78.8-82.9) | 127.2 (125.6-129.0) | 1.59 | 118.7 (116.8-119.5) | 181.5 (180.2-185.6) | 1.53 | 150.3 (150.0-152.5) | 228.5 (227.0-231.0) | 1.52 | 212.1 (211.3-212.7) | 296.0 (295.3-296.2) | 1.40 |
| PIZ, grainy | 7.1 (7.1-7.2) | 20.4 (20.1-20.8) | 2.87 | 41.2 (40.8-41.6) | 106.5 (104.1-107.7) | 2.58 | 58.7 (58.3-60.9) | 152.8 (152.0-153.7) | 2.60 | 76.0 (74.0-78.7) | 192.6 (190.3-193.3) | 2.53 | 108.9 (106.5-113.9) | 254.8 (251.5-256.5) | 2.34 |

"Grainy" is a frame in which nearly every value differs from the one before. 295 to 330 frames a second is
about what this machine's memory lets through: uncompressed files, which are only copied, get no
more.

**Why more PIZ readers stopped helping.** Not the size of the Huffman tables: smaller ones changed
nothing. Each reader wrote a chunk's values out (2 MB), then read them back for the wavelets, and
many readers pushed each other's out of the third-level cache. On the half of this processor with
32 MB of it (8 cores; the other half has 96), frames a second for 8 and 16 readers:

| | v0.1.1 | Four places at once, a chunk at a time | About 65,536 values at a time | And from the caller's bytes |
|---|---|---|---|---|
| PIZ | 75, 139 | 108, 112 | 108, 162 | 106, 181 |
| PIZ, grainy | 37, 70 | 85, 87 | 85, 117 | 87, 149 |

**What lending the bytes gives** (the same build, with and without it, medians of 3 runs):

| | 1 thread, ms | 16 readers | 24 readers |
|---|---|---|---|
| RLE, ZIPS, ZIP, PXR24, DWAA, ZSTD | 0.99 to 1.02 | 1.00 to 1.02 | 0.99 to 1.05 |
| B44, B44A | 0.98 | 1.06 to 1.07 | 1.07 to 1.09 |
| PIZ; grainy | 1.01; 0.98 | 0.99; 1.05 | 1.00; 1.13 |
| DWAB | 0.98 | 1.06 | 1.11 |
| HTJ2K256, HTJ2K32, LJ2K | 0.99 to 1.00 | 1.04 to 1.06 | 1.05 to 1.08 |
| NONE, had it been kept | 0.93 | 0.97 | 0.97 |

Uncompressed chunks are therefore read as in 0.1.1 (I-51). Copied straight from the caller's bytes,
their frames a second against the two copies of 0.1.1:

| | 1 reader | 8 readers | 16 | 24 |
|---|---|---|---|---|
| Windows, side by side | 1.06 | 0.98 | 0.94 | 0.96 |
| Windows, planes | 1.08 | 0.91 | 0.93 | 0.98 |
| Linux, side by side | 1.14 | 0.96 | 0.98 | 0.98 |
| Linux, planes | 1.14 | 0.98 | 0.98 | 0.99 |

**Some channels of HTJ2K and LJ2K** (D-37): R, G, B and A of a file of 64 channels, the same frame size and
route, with and without it, medians of 3 runs. Files of RGBA alone take the same time.

| | 1 thread, ms, before | after | ratio | 16 readers, frames/s, before | after | ratio | 24 readers, before | after | ratio |
|---|---|---|---|---|---|---|---|---|---|
| HTJ2K256 | 1279.9 | 107.9 | 0.08 | 2.7 | 27.3 | 10.11 | 1.7 | 7.4 | 4.35 |
| HTJ2K32 | 1296.8 | 150.5 | 0.12 | 2.6 | 21.9 | 8.42 | 1.6 | 5.8 | 3.62 |
| LJ2K | 1483.2 | 116.5 | 0.08 | 2.3 | 22.2 | 9.65 | 0.8 | 2.3 | 2.87 |

**Core alone** (the `bench` example, one thread, ms summed over the three images of `scripts/bench.py`,
5 rounds in turn): decoding, and the ratio of the encoding, which has not changed.

| | v0.1.1 | branch | ratio | encode |
|---|---|---|---|---|
| NONE | 7.1 (6.8-7.6) | 7.1 (6.8-9.0) | 1.00 | 1.01 |
| RLE | 37.4 (37.2-38.6) | 38.3 (38.3-38.5) | 1.02 | 1.11 |
| ZIPS | 38.5 (38.0-38.9) | 38.2 (38.2-38.3) | 0.99 | 0.99 |
| ZIP | 31.0 (30.9-31.4) | 31.3 (31.1-31.4) | 1.01 | 0.98 |
| PIZ | 49.3 (49.0-49.5) | 31.5 (31.4-31.7) | 0.64 | 1.00 |
| PXR24 | 31.4 (31.2-31.5) | 31.6 (31.3-32.4) | 1.00 | 0.98 |
| B44 | 16.8 (16.7-16.9) | 16.8 (16.7-16.8) | 1.00 | 1.00 |
| B44A | 11.7 (11.7-11.8) | 11.8 (11.8-11.9) | 1.01 | 1.00 |
| DWAA | 33.6 (33.5-33.7) | 33.2 (33.1-34.6) | 0.99 | 1.00 |
| DWAB | 29.3 (29.1-29.4) | 26.8 (26.7-26.8) | 0.92 | 1.00 |
| HTJ2K256 | 58.3 (58.2-58.5) | 58.0 (57.6-58.2) | 0.99 | 0.99 |
| HTJ2K32 | 64.3 (64.3-64.9) | 64.2 (64.2-64.3) | 1.00 | 0.99 |
| LJ2K | 69.6 (69.4-75.0) | 69.4 (69.3-69.6) | 1.00 | 0.99 |
| ZSTD | 33.2 (33.1-33.4) | 33.5 (33.4-33.8) | 1.01 | 1.01 |

RLE's encoding, of which no line changed, differs with where the compiler puts it in this program: through
the API (`api_bench`) it takes 0.97 to 1.01 of v0.1.1's time.

**Against OpenEXRCore 3.5.5** (`core_harness bench`, the same three images, one thread, Windows, 5 rounds in turn):

| | C++, ms | branch, ms | ratio |
|---|---|---|---|
| PIZ | 105.4 (102.1-106.4) | 32.2 (31.4-33.1) | 0.31 |
| DWAA | 74.5 | 32.3 | 0.43 |
| DWAB | 71.4 | 26.2 | 0.37 |

The README's figures are of `scripts/bench.py`'s method (the best run; ms): Windows PIZ 97.8 and 30.4 (0.31),
DWAA 71.9 and 31.7 (0.44), DWAB 68.4 and 25.5 (0.37); Linux, from files inside the container, PIZ 89.3 and
29.6 (0.33), DWAA 41.1 and 32.7 (0.80), DWAB 36.7 and 26.6 (0.72).

**PIZ by path** (`ReadOptions::open`, a whole file from the page cache, ms, the median of 15): Blobbies 24.4 to
13.2 on one thread and 4.3 to 3.7 on 32; Ocean 10.5 to 6.5 and 3.1 to 2.6; singlepart.0001 20.3 to 17.8 and
6.2 to 6.2.

**Linux** (Rocky Linux 9 in a container on the same machine, 5 runs in turn; its many-reader numbers vary
more from run to run):

| | 1 thread, ms, v0.1.1 | branch | ratio | 16 readers, frames/s, v0.1.1 | branch | ratio | 24 readers, frames/s, v0.1.1 | branch | ratio |
|---|---|---|---|---|---|---|---|---|---|
| NONE | 12.5 (12.3-12.7) | 12.8 (12.5-12.9) | 1.02 | 296.2 (286.6-304.5) | 296.7 (287.6-298.8) | 1.00 | 291.5 (287.2-296.6) | 286.3 (284.9-292.5) | 0.98 |
| NONE, planes | 6.0 (5.8-6.2) | 6.4 (6.2-6.6) | 1.07 | 295.4 (287.3-302.7) | 285.3 (278.5-291.1) | 0.97 | 293.3 (285.7-299.9) | 289.3 (280.1-293.5) | 0.99 |
| RLE | 68.6 (68.5-68.8) | 68.4 (67.8-69.3) | 1.00 | 180.8 (177.7-187.9) | 180.6 (172.3-184.9) | 1.00 | 222.8 (218.3-229.2) | 225.4 (218.8-230.7) | 1.01 |
| ZIPS | 65.4 (64.3-66.7) | 64.8 (64.6-66.7) | 0.99 | 201.2 (194.9-202.8) | 203.2 (194.2-205.2) | 1.01 | 257.0 (255.1-264.9) | 262.0 (258.4-263.8) | 1.02 |
| ZIP | 61.1 (60.2-61.8) | 61.1 (60.5-61.2) | 1.00 | 212.2 (205.3-218.9) | 211.8 (207.5-219.6) | 1.00 | 269.6 (256.7-273.9) | 266.8 (260.5-279.0) | 0.99 |
| PIZ | 76.8 (73.6-79.4) | 41.4 (40.5-44.1) | 0.54 | 163.4 (159.7-173.4) | 263.5 (243.0-270.3) | 1.61 | 191.9 (188.7-210.6) | 287.2 (251.0-299.1) | 1.50 |
| PIZ, grainy | 157.3 (146.3-159.3) | 52.2 (50.0-54.0) | 0.33 | 82.2 (78.2-90.1) | 223.4 (213.2-234.8) | 2.72 | 107.8 (100.6-112.4) | 245.3 (230.4-258.5) | 2.28 |
| PXR24 | 63.2 (62.4-67.0) | 62.7 (62.3-63.1) | 0.99 | 201.6 (199.3-211.7) | 208.5 (197.7-211.2) | 1.03 | 253.9 (249.3-261.9) | 261.2 (251.7-264.1) | 1.03 |
| B44 | 31.8 (31.0-32.1) | 30.5 (30.3-30.7) | 0.96 | 309.1 (293.7-330.5) | 328.1 (311.6-331.3) | 1.06 | 321.9 (306.0-336.4) | 332.2 (319.1-345.7) | 1.03 |
| B44A | 30.4 (29.7-30.6) | 29.4 (29.2-29.9) | 0.97 | 317.0 (307.6-340.6) | 336.5 (320.2-339.7) | 1.06 | 326.7 (321.6-341.3) | 336.2 (326.1-353.6) | 1.03 |
| DWAA | 70.5 (69.5-71.8) | 64.2 (63.8-67.9) | 0.91 | 182.3 (174.6-188.6) | 199.0 (190.8-200.7) | 1.09 | 226.4 (217.0-235.0) | 244.2 (238.8-245.9) | 1.08 |
| DWAB | 68.2 (66.9-70.3) | 64.0 (63.0-67.2) | 0.94 | 166.8 (159.3-179.6) | 184.8 (176.0-188.8) | 1.11 | 173.5 (165.7-198.0) | 199.7 (196.4-209.6) | 1.15 |
| HTJ2K256 | 80.0 (77.0-84.9) | 79.8 (77.6-82.5) | 1.00 | 84.9 (80.0-91.4) | 96.1 (86.2-96.9) | 1.13 | 72.6 (68.0-80.9) | 82.3 (72.4-88.9) | 1.13 |
| HTJ2K32 | 80.8 (79.3-82.8) | 81.7 (80.7-84.1) | 1.01 | 109.4 (103.7-123.9) | 110.5 (88.1-125.1) | 1.01 | 112.1 (98.0-125.6) | 113.8 (94.3-122.3) | 1.02 |
| LJ2K | 80.6 (78.9-88.9) | 86.9 (82.2-97.8) | 1.08 | 97.8 (86.8-103.1) | 92.7 (71.0-106.5) | 0.95 | 87.6 (79.3-94.1) | 85.6 (68.7-98.2) | 0.98 |
| ZSTD | 50.2 (49.8-50.6) | 50.6 (50.2-53.8) | 1.01 | 242.2 (230.1-256.7) | 239.6 (191.8-255.8) | 0.99 | 291.7 (281.4-295.5) | 287.2 (264.7-294.4) | 0.98 |

The two that look slower there on one thread, NONE into planes and LJ2K, were read again, 8 runs each in
turn: 5.8 to 5.9 ms and 83.7 to 81.8.

**Frames a second for PIZ on Linux** (3 runs):

| | 1 reader, v0.1.1 | branch | ratio | 8, v0.1.1 | branch | ratio | 12, v0.1.1 | branch | ratio | 16, v0.1.1 | branch | ratio | 24, v0.1.1 | branch | ratio |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| PIZ | 13.5 (13.0-13.5) | 24.0 (23.6-24.1) | 1.78 | 95.5 (90.9-96.4) | 162.0 (159.6-165.0) | 1.70 | 136.7 (129.0-137.4) | 220.9 (206.5-233.8) | 1.62 | 161.1 (157.1-174.8) | 246.2 (237.3-266.6) | 1.53 | 195.5 (185.8-211.1) | 265.5 (264.2-290.5) | 1.36 |
| PIZ, grainy | 6.4 (6.4-6.9) | 18.8 (18.5-19.7) | 2.94 | 44.7 (44.4-45.5) | 132.2 (126.3-135.4) | 2.96 | 68.3 (65.5-70.9) | 186.7 (184.3-202.4) | 2.73 | 84.7 (78.7-85.0) | 212.7 (203.9-232.3) | 2.51 | 108.6 (103.2-112.9) | 231.1 (216.8-257.4) | 2.13 |

**Damaged files, against v0.1.1.** 48,000 cases (160 files, each damaged at random in 299 ways, a ninth of them
cut short as well; images of `oracle/write_images.py` and small ones of the corpus): every error's code and
text, every report of `read_pixels_report` on one thread and on three, and every pixel are the same. 6,000
of them are PIZ files, of which a whole read refuses 1,469, and 12,000 DWA files (4,499).

**Checks**, on `d5d660e` (what follows it is documents only):

| Check | Windows | Rocky Linux 9 |
|---|---|---|
| `cargo xtask gate`, and clippy with the heavy features | pass | pass |
| The heavy tier, in parts | 263 tests pass, none ignored | the same |

`scripts/sde.sh` was not run: no file of SIMD code changed.

## Release 0.1.2 (2026-12-30)

On `e7c6366`, the release commit; the tag adds only this record. The whole heavy tier ran on `e8754cd`,
whose library code is the same: all of it passed on both platforms (264 tests) but
`every_chunk_is_read_or_reported`, which allowed D-37's unseen damage for DWA only. The owner approved
the same for HTJ2K and LJ2K, and that test, with the others that read, ran again on the release commit.

| Check | Windows | Rocky Linux 9 |
|---|---|---|
| `cargo xtask gate`, and clippy with the heavy features | pass | on `e8754cd`: pass |
| `cargo package` of the five crates, each compiled from its package | pass | pass |
| `heavy_chunks`, `heavy_read`, `heavy_levels` and `heavy_deep` | pass | pass |
| `scripts/sde.sh` at nhm, snb, ivb, hsw and skx: `dwa_direct` (7 tests) and `heavy_decode` (4) | pass, all five | pass, all five |
| The same, `fast_streams` (1), `compress_round_trip` (2), the API's `files` (4), `held` (3) and `heavy_fast_zip` (4) | pass, all five | pass, all five |
| The same, Core's unit tests | pass: nhm 129, snb 130, ivb, hsw and skx 134 | the same |

Left out of the unit tests are the ones 0.1.0's run left out, at nhm and snb. None ignored.
