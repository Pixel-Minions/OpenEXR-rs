# openexr-rs-deflate

An exact Rust port of [libdeflate](https://github.com/ebiggers/libdeflate) 1.26, as
[OpenEXR](https://openexr.com) 3.5.5 bundles it: the DEFLATE decompressor, and the compressor
at every level, 0 to 12, with zlib framing and Adler-32, including libdeflate's BMI2 decoder
and vector Adler-32.

Beside the levels, `Compressor::new_fast` is level 1 of libdeflate's pull request
[#501](https://github.com/ebiggers/libdeflate/pull/501): several times as fast, in streams a few
percent larger that any inflater reads, but not those of any level of 1.26.

It exists for [`openexr-rs-core`](https://crates.io/crates/openexr-rs-core): ported line by
line, and accepted only where its streams are the ones the official OpenEXR 3.5.5 build
writes, byte for byte. Its API is the part of libdeflate's that OpenEXR calls.

Built and checked on x86-64 Windows (MSVC) and x86-64 Linux (glibc). Minimum Rust version:
1.99.1. How the port is checked: the [repository](https://github.com/Pixel-Minions/OpenEXR-rs).

## License

MIT, as libdeflate (`LICENSE`). The fast compressor is Copyright 2026 Parker Loflin, under the
same license.
