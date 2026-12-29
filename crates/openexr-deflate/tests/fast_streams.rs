// SPDX-License-Identifier: MIT
// Copyright 2016 Eric Biggers

//! The fast compressor (`Compressor::new_fast`, D-34): its zlib streams are, byte for byte,
//! those of the C code it translates, and decompress to their input. The expected values are
//! what libdeflate's pull request #501 (commit c1e6052572c0601e51510c8d6f24158055b84a0e) gives
//! at level 1 for the same inputs: the streams' total size, and the Adler-32 of them all, one
//! after the other. That program reads each group's inputs from a file which
//! `FAST_STREAMS_DUMP=<directory>` makes this test write: the number of inputs, then for each a
//! 0, its size (all 32-bit little-endian) and its bytes.

use openexr_deflate::{Compressor, Decompressor, LibdeflateResult, adler32, zlib_compress_bound};

/// A 64-bit LCG.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u32) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 32) as u32 % n
    }
}

/// `n` bytes of one of eight shapes.
fn shape(rng: &mut Rng, kind: usize, n: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(n + 600);
    while v.len() < n {
        match kind {
            // Noise, of many values and of few
            0 => v.push(rng.below(256) as u8),
            1 => v.push(rng.below(3) as u8),
            // Runs of one byte, some past the longest match
            2 => {
                let (b, len) = (rng.below(256) as u8, 1 + rng.below(600) as usize);
                v.extend(std::iter::repeat_n(b, len));
            }
            // Copies from up to 40000 bytes back, some past the window, between literals
            3 if v.len() > 8 => {
                let back = 1 + rng.below(v.len().min(40_000) as u32) as usize;
                let from = v.len() - back;
                for i in 0..3 + rng.below(70) as usize {
                    v.push(v[from + i]);
                }
                for _ in 0..rng.below(5) {
                    v.push(rng.below(256) as u8);
                }
            }
            // A short period
            4 => v.push((v.len() % 7 * 31) as u8),
            // ZIP's bytes of a smooth image: small differences around 128
            5 => v.push((128 + rng.below(4) + rng.below(4) - 3) as u8),
            // Noise with, now and then, something to find: the skipping
            6 => {
                for _ in 0..rng.below(5000) {
                    v.push(rng.below(256) as u8);
                }
                v.extend(b"found again, found again");
            }
            7 => v.extend([b"open", b"exr ", b"half", b"line"][rng.below(4) as usize]),
            _ => v.push(rng.below(20) as u8),
        }
    }
    v.truncate(n);
    v
}

/// The inputs of a group.
fn inputs(group: &str) -> Vec<Vec<u8>> {
    let mut rng = Rng(501);
    let all = |sizes: &[usize], rng: &mut Rng| {
        let mut v = Vec::new();
        for &n in sizes {
            for kind in 0..8 {
                v.push(shape(rng, kind, n));
            }
        }
        v
    };
    match group {
        // Passed through, compressed by small inputs' code, and just past it
        "small" => (0..=1200).map(|n| shape(&mut rng, n % 8, n)).collect(),
        "medium" => all(&[2047, 2048, 2200, 4999, 10_007, 32_768, 33_333], &mut rng),
        // One block, the longest one, and several
        "large" => all(&[65_535, 65_536, 70_534, 70_535, 70_600, 200_001], &mut rng),
        // The parts of one input differ
        "mixed" => (0..40)
            .map(|_| {
                let mut v = Vec::new();
                for _ in 0..12 {
                    let (kind, n) = (rng.below(8) as usize, rng.below(20_000) as usize);
                    v.extend(shape(&mut rng, kind, n));
                }
                v
            })
            .collect(),
        _ => unreachable!("{group}"),
    }
}

fn dump(group: &str, inputs: &[Vec<u8>]) {
    let Some(dir) = std::env::var_os("FAST_STREAMS_DUMP") else {
        return;
    };
    let mut d = (inputs.len() as u32).to_le_bytes().to_vec();
    for i in inputs {
        d.extend(0u32.to_le_bytes());
        d.extend((i.len() as u32).to_le_bytes());
        d.extend(i);
    }
    let path = std::path::Path::new(&dir).join(format!("{group}.bin"));
    std::fs::write(path, d).expect("the dump");
}

#[test]
fn streams_are_those_of_the_c_code() {
    let expected = [
        ("small", 297544, 0x79c8980f),
        ("medium", 271674, 0xd0ba01cd),
        ("large", 1692671, 0x84763962),
        ("mixed", 1847148, 0xc1028526),
    ];
    // One compressor for all, as a thread keeps it
    let mut c = Compressor::new_fast();
    let mut got = Vec::new();
    for (group, ..) in expected {
        let inputs = inputs(group);
        dump(group, &inputs);
        let (mut size, mut sum) = (0, 1);
        for (i, input) in inputs.iter().enumerate() {
            let mut out = vec![0u8; zlib_compress_bound(input.len())];
            let n = c.zlib_compress(input, &mut out);
            assert!(n > 0, "{group} {i}: no output");
            size += n;
            sum = adler32(sum, Some(&out[..n]));

            let mut back = vec![0u8; input.len()];
            let (mut used, mut made) = (0, 0);
            let res = Decompressor::new().zlib_decompress_ex(
                &out[..n],
                &mut back,
                Some(&mut used),
                Some(&mut made),
            );
            assert_eq!(res, LibdeflateResult::Success, "{group} {i}");
            assert_eq!((used, made), (n, input.len()), "{group} {i}");
            assert!(back == *input, "{group} {i}: bytes differ");

            // An exact fit is the same stream, and one byte less gives nothing.
            let mut fit = vec![0u8; n];
            assert_eq!(c.zlib_compress(input, &mut fit), n, "{group} {i}: a fit");
            assert!(fit == out[..n], "{group} {i}: a fit's bytes");
            assert_eq!(c.zlib_compress(input, &mut fit[1..]), 0, "{group} {i}");
        }
        got.push((group, size, sum));
    }
    assert_eq!(got, expected);
}
