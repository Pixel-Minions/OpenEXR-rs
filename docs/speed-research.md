# Speed research: what could make reads and writes much faster (2026-12-29)

Research only: no code in the repository changed. Measurements were made with throwaway programs
outside it, on this machine (Ryzen 9 9950X3D, Windows 11), at `75b6db9`, on the three images of
`scripts/bench.py`. Each number is marked **measured** (here, today), **published** (by someone
else, on their data) or **estimate** (arithmetic from the first two, not a result).

**Since (2026-12-29):** items 1 to 4 are in the port (D-31 to D-33 and `Image::read_from`), and so
is the fast ZIP write mode, off unless asked for (D-34). Their results are in `docs/baseline.md`,
"Reads from files, PIZ writes and fast ZIP". The text below is the research as it was.

## The answer in short

The codecs are close to what is known to be possible with today's algorithms. The largest
losses are now around them: how files are read, how output memory is obtained, and how work is
split over threads. Inside the codecs there are four real leads: PIZ with two cursors in one
stream, libdeflate's newer decoder, SIMD for float channels in HTJ2K, and OpenJPH's newer encoder
writers. Compiler settings are not a lever (2 to 6%).

## Ranked: same pixels, same files

| # | What | Helps | Evidence | Size of the gain | Work |
|---|---|---|---|---|---|
| 1 | Read an uncompressed chunk with one read, not one per channel per line | NONE reads from a file | measured | 46.5 ms now; the same bytes in 36 KB reads take 5.5 ms | small |
| 2 | Stop sharing one synchronous file handle between threads; read several chunks at once | Every threaded read from a file: NONE, ZIPS, ZSTD, RLE most | measured | ZIPS at 32 threads 12.1 ms from a file, 3.1 ms from memory; ZSTD 12.6 and 3.4 | small to medium |
| 3 | Let `Image::read` reuse memory | Whole-image reads on many threads | measured | ZIP at 32 threads 7.5 ms into new memory, 1.6 ms into warm buffers | small (an API addition) |
| 4 | Keep PIZ's encode tables between chunks | PIZ writes | measured (another allocator) | 19% and 30% less time on two images | small |
| 5 | Two cursors in one PIZ Huffman stream | PIZ reads (DWA's AC values too) | measured prototype | Huffman loop 0.53 to 0.61 of one cursor's time; about 20 to 25% of a whole read (estimate) | medium |
| 6 | libdeflate's PR #511 decoder, on top of 1.27 | ZIP, ZIPS, PXR24, DWA reads | measured | 0.42 to 0.97 of 1.26's inflate time | medium; wait for the merge |
| 7 | libdeflate 1.27's deep-search links | DWA writes | measured | DWAA Ocean 0.67; the other DWA streams 0.92 to 1.05 | medium |
| 8 | SIMD for 64-bit codeblocks | HTJ2K, LJ2K with FLOAT or UINT channels | profile measured; nobody has published one | that scalar code is 26% of a read, 29% of a write; twice as fast would save about 13 to 15% (estimate) | large |
| 9 | OpenJPH #442's encoder writers | HTJ2K writes | published | 1.86 times less encode time on 8 to 16-bit frames; the port has part of it already (D-25) | medium |
| 10 | Split work inside a chunk | DWAB, HTJ2K256 at 8 threads and more | measured limit | DWAB stops at 4 threads: 4.3 ms at 4, 4.6 at 32 | large |
| 11 | zstd #5155 (merged after 1.6.0) and #4841 (open) | ZSTD | published | decode +7 to 11%, encode +6 to 7% on their data | medium |

### 1 and 2. Files

`read_uncompressed_direct` (`crates/openexr-core/src/decoding.rs:273`) makes a read per channel
per line, as upstream does. For 20 channels and 876 lines that is 17,520 system calls. Threads
make it worse, because Windows runs the operations on a synchronous handle one at a time
([CreateFile](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-createfilea),
[Raymond Chen](https://devblogs.microsoft.com/oldnewthing/?p=3433)). Whole reads through the API,
ms, all measured, file in the page cache:

| singlepart.0001 (20 channels, 32 MB) | 1 thread | 8 | 32 |
|---|---|---|---|
| NONE, from a file | 46.5 | 104.2 | 128.2 |
| NONE, from memory | 3.4 | 3.2 | 2.2 |
| ZIPS, from a file | 22.3 | 10.3 | 12.1 |
| ZIPS, from memory | 17.5 | 4.4 | 3.1 |
| ZSTD, from a file | 26.5 | 10.7 | 12.6 |
| ZSTD, from memory | 22.2 | 5.3 | 3.4 |

The same 32 MB read directly, ms:

| Read size | 1 thread | 16 threads, one handle | 16 threads, a handle each | 16 threads, one overlapped handle |
|---|---|---|---|---|
| 7 KB | 13.2 | 30.2 | 8.2 | 7.4 |
| 36 KB | 5.5 | 10.0 | 4.1 | 3.7 |
| 1 MB | 3.4 | 4.6 | 2.5 | 2.0 |
| whole file, one read | 3.0 | | | |

- The simplest form is one large read of all the chunks a call needs, then decoding from that
  memory. It should help most on network storage, where each small read waits for a round trip;
  that was **not measured**.
- Handles must be opened again, not cloned: a clone shares the lock.
- A handle per thread needs no `unsafe`. Overlapped reads would, and need the owner's approval.
- Memory mapping also avoids the lock (ZIPS 4.2 ms at 32 threads), but a file that shrinks or a
  network that drops then crashes the process. Not recommended as a default.
- Upstream has the same problem with small tiles: PR
  [#2951](https://github.com/AcademySoftwareFoundation/openexr/pull/2951) (open) takes
  8x8 uncompressed tiles from 272.8 to 28.4 ms.

### 3. Output memory

A new 32 MB image costs about 7,800 page faults. That sets a floor of 7 to 8 ms that no codec
work can lower:

| singlepart.0001, 32 threads, ms | `Image::read` (new memory) | `read_pixels` (warm buffers) |
|---|---|---|
| ZIP | 7.5 | 1.6 |
| PIZ | 7.5 | 2.8 |
| DWAA | 7.2 | 1.6 |
| ZSTD | 9.2 | 3.4 |

A viewer should call `read_pixels` into buffers it keeps; that works today. For `Image`, add a
way to read into an existing image. `PrefetchVirtualMemory` made first touch slower. Large pages
need an administrator's privilege. `docs/baseline.md`'s 32-thread read table is mostly measuring
this floor.

### 4. PIZ writes

`internal_huf_compress` allocates several 0.5 MB tables per chunk (`internal_huf.rs`, from line
1767). Windows gives blocks that size straight from the kernel and takes them back each time: 15
to 20% of a PIZ write is spent there. Swapping only the allocator took writes from 56.9 to 0.70
of that and from 62.7 to 0.81. `buffer_pool::Kept`, already used for the decoder, would do the
same without a new dependency.

### 5. PIZ reads: two cursors in one stream

A PIZ chunk is one Huffman stream, so each code waits for the one before. But a decoder started
at a wrong bit soon falls into step with the right one. Measured on every chunk of the three
images, 8,253 wrong starts:

| | Blobbies | Ocean | singlepart.0001 |
|---|---|---|---|
| Bits until in step: median | 44 | 43 | 10 |
| 99% within | 531 | 363 | 158 |
| Worst | 2,605 | 882 | 870 |
| Never | 0 | 0 | 0 |
| One cursor, ms | 21.9 | 12.6 | 25.4 |
| Two cursors, ms | 12.0 | 6.6 | 15.6 |
| The port's Huffman loop today, ms | 18.2 | 7.2 | 12.6 |

- A chunk is over a million bits, so the overlap is negligible.
- The output was compared with one cursor's and is identical. A real version checks the meeting
  point against true positions, and falls back to today's decoder if there is none, so a wrong
  guess can cost time but not pixels.
- The prototype reads one value a lookup, where the port reads two. That is why the port wins on
  singlepart.0001. The two ideas have to be combined, and the combination is **not measured**.
  The prototype also leaves out joining the pieces and damage checks, and its cursors started at
  true code boundaries.
- Three or more cursors were slower than two in this simple version. Oodle gained 1.5 times going
  from 3 to 6 streams on Zen 4
  ([Giesen](https://fgiesen.wordpress.com/2023/10/29/entropy-decoding-in-oodle-data-x86-64-6-stream-huffman-decoders/)),
  so hand tuning may find more.
- With 32 copies running at once two cursors still took 0.60 of one's time.
- The basis is [Klein and Wiseman 2003](https://u.cs.biu.ac.il/~wiseman/computer2003.pdf). No CPU
  implementation for PIZ was found.
- Building the tables is another 17 to 18% of a read on two of the images, and worth a separate look.

**Done after 0.1.1** (D-35, I-50), otherwise than suggested here:

- What held one cursor back was the number of instructions, not only the wait for each lookup. With
  fewer of them, four places read at once beat two, on every image and at every length of stream from
  4,096 bits up, so there is no choice to make per chunk.
- Two values a lookup gave nothing with several cursors: a lookup held 1.28 values on most images
  (1.8 on singlepart.0001) for 1.4 times the instructions. Dropped, for DWA too.
- Also without gain: five or six places, five or six codes a refill, places read one after another
  instead of interleaved, and BMI2 shifts.
- Building the tables takes about a third less: the code lengths are read once, not twice.

### 6 and 7. libdeflate

The port is of 1.26. Built with one compiler (clang through zig) and run on the actual streams,
time over 1.26's, every compressed output byte-identical:

| | 1.27 decode | #511 decode | 1.27 encode |
|---|---|---|---|
| ZIP: Blobbies, Ocean, singlepart | 1.02, 0.90, 0.95 | 0.94, 0.71, 0.91 | 0.96, 0.92, 0.92 |
| ZIPS | 1.01, 0.90, 0.98 | 0.97, 0.71, 0.93 | 0.95, 0.94, 0.93 |
| PXR24 | 1.01, 1.00, 0.98 | 0.97, 0.78, 0.91 | 0.91, 0.95, 0.95 |
| DWAA | 0.91, 0.78, 0.90 | 0.68, 0.42, 0.86 | 1.05, 0.67, 1.00 |
| DWAB | 0.89, 0.95, 0.87 | 0.64, 0.86, 0.81 | 1.03, 0.92, 0.94 |

- [1.27](https://github.com/ebiggers/libdeflate/blob/master/NEWS.md) advertises about +20% decoding
  and +62% for level 9. EXR data gets much less.
- [#511](https://github.com/ebiggers/libdeflate/pull/511) is the maintainer's own and still open. It
  can report a different error for some damaged streams, which the refusal checks would notice.
- No other inflate library is worth trying: libdeflate already beat zlib-ng, ISA-L and zlib on
  every one of these files.
- ZIP writes stay 72 to 80% match search, and no published trick speeds that up with the same output.

### 8 to 10. HTJ2K and big chunks

- Any 32-bit channel (depth, position, IDs) goes through `ojph_decode_codeblock64` and
  `ojph_encode_codeblock64`, which are scalar here and in OpenJPH. No SIMD version was found
  anywhere. Only the magnitude step needs 64-bit lanes; the rest could reuse the 32-bit kernels.
- [OpenJPH #442](https://github.com/aous72/OpenJPH/issues/442) has byte-identical, faster AVX-512
  writers on a fork. [#285](https://github.com/aous72/OpenJPH/pull/285) decodes two codeblocks at
  once: 8.6% on Zen 5 for 16-bit lossless.
- DWAB has 256 lines a chunk: this image has 4 chunks, so more than 4 threads do nothing. Within a
  frame only splitting a chunk's stages helps. A player gets the same from decoding several frames
  at once, which works today.

## Only on request: valid files, but not the official library's bytes

| What | Evidence | Result |
|---|---|---|
| "Fast ZIP" writing with libdeflate [#501](https://github.com/ebiggers/libdeflate/pull/501) (open) | measured against 1.27 at level 4 | 4.7 to 6.1 times faster compression; files 1.8%, 6.4% and 12.7% larger. ISA-L's level 1 was slower and larger on all three |
| Store a chunk raw unless it shrinks by, say, 5% | none published, not measured | decoding becomes a copy for noisy float channels |
| A new codec: byte deltas and bit packing, then optionally zstd | [published by Aras Pranckevicius](https://github.com/aras-p/test_exr_htj2k_jxl), 16 threads, Ryzen 5950X | reads 6.7 to 8.0 GB/s against ZIP's 2.5, with smaller files; no other program could open them |

The fast ZIP mode is the only way found to make ZIP writes several times faster, and every EXR
program can read its files.

## Not worth pursuing now

- **GPU, for reads into memory.** tinyexr's CUDA path is
  [slower than its own CPU path](https://github.com/syoyo/tinyexr/blob/release/doc/performance-vs-openexr.md)
  for ZIP (0.67), ZIPS (0.15) and PIZ (0.93). ZIP has only 50 to 110 chunks a frame to run in
  parallel. For a viewer that keeps pixels on the GPU, HTJ2K is the credible codec
  ([4K lossless at 402 fps on a GTX 1080](https://kakadusoftware.com/wp-content/uploads/ICIP2019_GPU.pdf)).
- **Hardware compression engines.** Intel's are in server CPUs; NVIDIA's are in data-centre cards only.
- **Compiler settings.** Average time over nine codecs, two images: this CPU's instructions 0.94 to
  0.97, one codegen unit 0.97 to 0.99, profile-guided 0.95 to 0.99. Profile-guided builds also
  can't be shipped in a crate. The exception: B44 writes took 0.81 to 0.85 with this CPU's
  instructions, so an AVX2 or AVX-512 kernel there is worth a look.
- **IoRing, non-temporal stores, pinning threads.** No numbers were found that support them here.

## To watch

- OpenEXR [PR #2963](https://github.com/AcademySoftwareFoundation/openexr/pull/2963) (open) changes
  DWAB's decoded pixels on SSE2, to match AVX. The Windows reference would change with it.
- zstd [1.6.0](https://github.com/facebook/zstd/releases/tag/v1.6.0) is out; the port is of 1.5.7. Its
  notes list a security fix in streaming decompression, which the port may or may not have.
- Taking newer libdeflate, zstd or OpenJPH code than OpenEXR 3.5.5 bundles is the owner's decision:
  the bytes stay the same, but each needs a deviation entry.

## Suggested order

1. Items 1 to 4: small, measured, and larger than anything left in the codecs.
2. Item 5, PIZ with two cursors and pairs together, keeping today's decoder as the fallback.
3. Item 6 when #511 merges, with item 7 in the same move.
4. The owner's decision on a "fast ZIP" write mode.
5. Item 8, if float channels in HTJ2K matter in production.

## How it was measured, and its limits

- Profiles: a sampling thread at about 1 kHz over the code of
  `crates/openexr-core/examples/bench.rs`, with one to seven runs at once; shares are good to a few
  points.
- Times are the best of several runs. The compiler and allocator table ran two at a time, once each,
  so differences under about 5% there mean nothing.
- Three images, none a camera plate. The PIZ and libdeflate results should be repeated on
  production frames first.
- Only Windows was measured, always with files in the page cache: no cold disk, no network share.
- Pull requests' titles, states and claims were read directly for libdeflate, zstd #5155 and #4841,
  OpenJPH #442, and OpenEXR #2951 and #2963. Other published numbers were gathered by research
  agents and not checked again.
