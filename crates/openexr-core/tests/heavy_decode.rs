// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! Heavy tier (PLAN.md §8): images decode bit for bit as the official wheel decodes them, for
//! every codec the port decodes so far ([`DECODES`]).
//!
//! The images are upstream's test directory and small images the wheel writes in many channel
//! layouts (`oracle/write_images.py`). Each is read by the oracle (`oracle/dump_pixels.py`)
//! and by the port. Each part of scanline or tiled storage with one of [`DECODES`]'
//! compressions is decoded whole (level 0 of a tiled part, the level the wheel reads), twice:
//! into one planar buffer per channel, and, when its channels are the same size and not
//! subsampled, into one interleaved buffer in each channel order; and planar again with a gap
//! after every pixel. Each is compared byte for byte with the wheel's pixels. The two layouts reach the direct read and the unpack routines (planar,
//! interleaved, generic). An image the wheel reads but the port refuses fails the check; so
//! does a part whose pixels one of them decodes and the other refuses.

use std::path::{Path, PathBuf};
use std::process::Command;

use openexr_core::coding::BufferRef;
use openexr_core::context::{Context, Error};
use openexr_core::openexr_attr::{Compression, Storage};

/// The compressions the port decodes, with the wheel's names for them.
const DECODES: [(Compression, &str); 14] = [
    (Compression::NONE, "NO_COMPRESSION"),
    (Compression::RLE, "RLE_COMPRESSION"),
    (Compression::ZIPS, "ZIPS_COMPRESSION"),
    (Compression::ZIP, "ZIP_COMPRESSION"),
    (Compression::PIZ, "PIZ_COMPRESSION"),
    (Compression::PXR24, "PXR24_COMPRESSION"),
    (Compression::B44, "B44_COMPRESSION"),
    (Compression::B44A, "B44A_COMPRESSION"),
    (Compression::DWAA, "DWAA_COMPRESSION"),
    (Compression::DWAB, "DWAB_COMPRESSION"),
    (Compression::HTJ2K256, "HTJ2K256_COMPRESSION"),
    (Compression::HTJ2K32, "HTJ2K32_COMPRESSION"),
    (Compression::LJ2K, "LJ2K_COMPRESSION"),
    (Compression::ZSTD, "ZSTD_COMPRESSION"),
];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn oracle_script(script: &str) -> Command {
    let root = root();
    let mut c = Command::new("uv");
    c.args(["run", "--project"])
        .arg(root.join("oracle"))
        .args(["python", "-I"])
        .arg(root.join(script));
    c
}

/// A channel as the wheel decoded it.
struct OracleChannel {
    part: i32,
    name: Vec<u8>,
    data: Vec<u8>,
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

/// The wheel's channels of `image`, or its refusal.
fn oracle(image: &Path, out: &Path) -> Result<Vec<OracleChannel>, String> {
    let status = oracle_script("oracle/dump_pixels.py")
        .arg(image)
        .arg(out)
        .status()
        .expect("uv runs the oracle");
    assert!(status.success(), "oracle failed on {}", image.display());
    let manifest = std::fs::read_to_string(out.join("manifest.tsv")).expect("manifest");
    let mut chans = Vec::new();
    for line in manifest.lines().filter(|l| !l.is_empty()) {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols[0] == "error" {
            return Err(cols.get(1).unwrap_or(&"").to_string());
        }
        chans.push(OracleChannel {
            part: cols[0].parse().expect("part"),
            name: unhex(cols[2]),
            data: std::fs::read(out.join(cols[8])).expect("channel file"),
        });
    }
    Ok(chans)
}

/// How many of the coordinates `lo..=hi` are multiples of `s`: a channel's samples.
fn samples(lo: i32, hi: i32, s: i32) -> usize {
    (lo..=hi).filter(|v| v % s == 0).count()
}

/// A channel of a part: its name, bytes per element, sampling and sampled size.
struct Chan {
    name: Vec<u8>,
    bpe: usize,
    w: usize,
    h: usize,
}

/// A chunk of the part and the first row and column (in samples, per channel) it starts at.
struct ChunkAt {
    cinfo: openexr_core::chunk_info::ChunkInfo,
    x0: Vec<usize>,
    y0: Vec<usize>,
}

/// The port's decode of part `p`, planar and (when possible) interleaved: each channel's
/// name and pixels. `None` for a part this phase does not decode.
/// Each channel's name and pixels.
type Planes = Vec<(Vec<u8>, Vec<u8>)>;

fn decode_part(f: &Context, p: i32) -> Result<Option<(Planes, Vec<Planes>)>, Error> {
    let storage = f.get_storage(p)?;
    let comp = f.get_compression(p)?;
    if !DECODES.iter().any(|(c, _)| *c == comp)
        || (storage != Storage::SCANLINE && storage != Storage::TILED)
    {
        return Ok(None);
    }
    let dw = f.get_data_window(p)?;

    let probe = if storage == Storage::SCANLINE {
        f.read_scanline_chunk_info(p, dw.min.y)?
    } else {
        f.read_tile_chunk_info(p, 0, 0, 0, 0)?
    };
    let first = f.decoding_initialize(p, &probe)?;
    let chans: Vec<Chan> = first
        .channels
        .iter()
        .map(|c| Chan {
            name: c.channel_name.clone(),
            bpe: c.bytes_per_element as usize,
            w: samples(dw.min.x, dw.max.x, c.x_samples),
            h: samples(dw.min.y, dw.max.y, c.y_samples),
        })
        .collect();
    let sampling: Vec<(i32, i32)> = first
        .channels
        .iter()
        .map(|c| (c.x_samples, c.y_samples))
        .collect();
    drop(first);

    let mut chunks = Vec::new();
    if storage == Storage::SCANLINE {
        let lpc = f.get_scanlines_per_chunk(p)?;
        let mut y = dw.min.y;
        while y <= dw.max.y {
            let cinfo = f.read_scanline_chunk_info(p, y)?;
            let y0 = sampling
                .iter()
                .map(|&(_, ys)| samples(dw.min.y, cinfo.start_y - 1, ys))
                .collect();
            chunks.push(ChunkAt {
                cinfo,
                x0: vec![0; chans.len()],
                y0,
            });
            y += lpc;
        }
    } else {
        let (tx_n, ty_n) = f.get_tile_counts(p, 0, 0)?;
        let (tsx, tsy) = f.get_tile_sizes(p, 0, 0)?;
        for ty in 0..ty_n {
            for tx in 0..tx_n {
                let cinfo = f.read_tile_chunk_info(p, tx, ty, 0, 0)?;
                let n = chans.len();
                chunks.push(ChunkAt {
                    cinfo,
                    x0: vec![(tx * tsx) as usize; n],
                    y0: vec![(ty * tsy) as usize; n],
                });
            }
        }
    }

    // planar: buffer c holds channel c
    let mut planar: Vec<Vec<u8>> = chans.iter().map(|c| vec![0u8; c.w * c.h * c.bpe]).collect();
    for ch in &chunks {
        let mut d = f.decoding_initialize(p, &ch.cinfo)?;
        for (c, out) in d.channels.iter_mut().enumerate() {
            let k = &chans[c];
            out.data = Some(BufferRef {
                buffer: c,
                offset: (ch.y0[c] * k.w + ch.x0[c]) * k.bpe,
            });
            out.user_pixel_stride = k.bpe as i32;
            out.user_line_stride = (k.w * k.bpe) as i32;
        }
        f.decoding_choose_default_routines(p, &mut d)?;
        let mut outs: Vec<&mut [u8]> = planar.iter_mut().map(Vec::as_mut_slice).collect();
        f.decoding_run(p, &mut d, &mut outs)?;
    }
    let planar_out = chans.iter().map(|c| c.name.clone()).zip(planar).collect();

    // interleaved: one buffer, every channel's pixels side by side
    let same = chans
        .iter()
        .all(|c| c.bpe == chans[0].bpe && c.w == chans[0].w && c.h == chans[0].h)
        && sampling.iter().all(|&s| s == (1, 1));
    // planar with a gap after every pixel: each channel at its own pixel stride
    let mut spaced: Vec<Vec<u8>> = chans
        .iter()
        .map(|c| vec![0u8; c.w * c.h * c.bpe * 2])
        .collect();
    for ch in &chunks {
        let mut d = f.decoding_initialize(p, &ch.cinfo)?;
        for (c, out) in d.channels.iter_mut().enumerate() {
            let k = &chans[c];
            out.data = Some(BufferRef {
                buffer: c,
                offset: (ch.y0[c] * k.w + ch.x0[c]) * k.bpe * 2,
            });
            out.user_pixel_stride = (k.bpe * 2) as i32;
            out.user_line_stride = (k.w * k.bpe * 2) as i32;
        }
        f.decoding_choose_default_routines(p, &mut d)?;
        let mut outs: Vec<&mut [u8]> = spaced.iter_mut().map(Vec::as_mut_slice).collect();
        f.decoding_run(p, &mut d, &mut outs)?;
    }
    let spaced_out: Planes = chans
        .iter()
        .zip(spaced)
        .map(|(k, b)| {
            let plane = b
                .chunks(k.bpe * 2)
                .flat_map(|px| px[..k.bpe].to_vec())
                .collect();
            (k.name.clone(), plane)
        })
        .collect();

    let mut interleaved_out = Vec::new();
    for rev in [false, true] {
        if !same {
            break;
        }
        let (n, bpe, w, h) = (chans.len(), chans[0].bpe, chans[0].w, chans[0].h);
        // the slot of channel c in a pixel: c, or n - 1 - c in the reversed order
        let slot = |c: usize| if rev { n - 1 - c } else { c };
        let mut buf = [vec![0u8; w * h * n * bpe]];
        for ch in &chunks {
            let mut d = f.decoding_initialize(p, &ch.cinfo)?;
            for (c, out) in d.channels.iter_mut().enumerate() {
                out.data = Some(BufferRef {
                    buffer: 0,
                    offset: ((ch.y0[c] * w + ch.x0[c]) * n + slot(c)) * bpe,
                });
                out.user_pixel_stride = (n * bpe) as i32;
                out.user_line_stride = (w * n * bpe) as i32;
            }
            f.decoding_choose_default_routines(p, &mut d)?;
            let mut outs: Vec<&mut [u8]> = buf.iter_mut().map(Vec::as_mut_slice).collect();
            f.decoding_run(p, &mut d, &mut outs)?;
        }
        interleaved_out.push(
            chans
                .iter()
                .enumerate()
                .map(|(c, k)| {
                    let mut plane = Vec::with_capacity(w * h * bpe);
                    for px in 0..w * h {
                        let at = (px * n + slot(c)) * bpe;
                        plane.extend_from_slice(&buf[0][at..at + bpe]);
                    }
                    (k.name.clone(), plane)
                })
                .collect(),
        );
    }
    interleaved_out.insert(0, spaced_out);
    Ok(Some((planar_out, interleaved_out)))
}

fn images(scratch: &Path) -> Vec<PathBuf> {
    let dir = root().join("upstream/openexr/src/test/OpenEXRTest");
    let mut images: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("test images")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "exr"))
        .collect();
    let written = scratch.join("written");
    let status = oracle_script("oracle/write_images.py")
        .arg(&written)
        .args(DECODES.iter().map(|(_, n)| *n))
        .status()
        .expect("uv runs the oracle");
    assert!(status.success(), "write_images.py failed");
    images.extend(
        std::fs::read_dir(&written)
            .expect("written")
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "exr")),
    );
    images.sort();
    images
}

/// The reversible kernels of [`atk_images`], as `oracle/craft_atk.py`'s lifting steps
/// (`Eatk,Batk,Aatk`, OpenJPH's steps d[0], d[1]): each case of upstream's lifting loops
/// (`a == 1`, `a == -1`, the general case; the 5/3 predict takes `e == 1` only) with an
/// ATK-Eatk at and past the width of 32- and 64-bit lines, where C's shifts are undefined and
/// SIMD's are not, and the 5/3 kernel itself.
const ATK_KERNELS: [(&str, &[&str]); 7] = [
    ("rev53", &["2,2,1", "1,1,-1"]),
    ("upd32", &["32,2,1", "1,1,-1"]),
    ("neg33", &["2,2,1", "33,1,-1"]),
    ("gen35", &["35,2,2", "1,1,-1"]),
    ("upd64", &["64,2,1", "1,1,-1"]),
    ("neg255", &["2,2,1", "255,0,-1"]),
    ("gen70", &["70,-3,3", "1,1,-1"]),
];

/// Copies of the HTJ2K and LJ2K images among `images` with a codestream and a UINT channel,
/// which gets an explicit NLT segment of type 0 (`oracle/craft_atk.py`, `nlt0`): the wheel
/// reads it as zeros (docs/improvements.md, I-38).
fn nlt0_images(scratch: &Path, images: &[PathBuf]) -> Vec<PathBuf> {
    let dir = scratch.join("nlt0");
    std::fs::create_dir_all(&dir).unwrap();
    let mut out = Vec::new();
    for image in images {
        let name = image.file_name().unwrap().to_string_lossy().into_owned();
        if !name.starts_with("smooth_mixed_") || !name.contains("J2K") {
            continue;
        }
        let dst = dir.join(format!("nlt0_{name}"));
        let status = oracle_script("oracle/craft_atk.py")
            .arg(image)
            .arg(&dst)
            .arg("nlt0")
            .status()
            .expect("uv runs the oracle");
        assert!(status.success(), "craft_atk.py failed on {name}");
        out.push(dst);
    }
    assert!(!out.is_empty(), "no HTJ2K image with a UINT channel");
    out
}

/// Copies of the HTJ2K images among `images` that hold codestreams (the `smooth` layouts: 32-
/// and 64-bit lines, scanlines and partial tiles), each decoding with every kernel of
/// [`ATK_KERNELS`] (`oracle/craft_atk.py`). (LJ2K's codestreams take the irreversible
/// wavelet with a LUT nonlinearity, which OpenJPH refuses with a reversible kernel.)
fn atk_images(scratch: &Path, images: &[PathBuf]) -> Vec<PathBuf> {
    let dir = scratch.join("atk");
    std::fs::create_dir_all(&dir).unwrap();
    let mut out = Vec::new();
    for image in images {
        let name = image.file_name().unwrap().to_string_lossy().into_owned();
        if !name.starts_with("smooth_") || !name.contains("_HTJ2K") {
            continue;
        }
        for (kernel, steps) in ATK_KERNELS {
            let dst = dir.join(format!("{kernel}_{name}"));
            let status = oracle_script("oracle/craft_atk.py")
                .arg(image)
                .arg(&dst)
                .args(steps)
                .status()
                .expect("uv runs the oracle");
            assert!(status.success(), "craft_atk.py failed on {name}");
            out.push(dst);
        }
    }
    assert!(!out.is_empty(), "no HTJ2K image holds a codestream");
    out
}

/// Every `.exr` under `dir`, recursively.
fn exr_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("a directory")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            exr_files(&p, out);
        } else if p.extension().is_some_and(|e| e == "exr") {
            out.push(p);
        }
    }
}

/// The images of the decode check: [`images`], [`atk_images`]' and
/// [`nlt0_images`]' copies of them, the corpus (`corpus/openexr-images`, fetched
/// by `scripts/fetch-corpus.sh`, which the heavy tier needs), and damaged copies of all of
/// them (`oracle/native_accept_messages.py`'s: cut, 16 bytes of a chunk set to 0xff, a chunk's
/// size made huge), which the wheel decodes as far as it can. Files the C++ library wrote for
/// another version, the corpus's, are not the encode checks' (their bytes are not 3.5.5's).
/// Under SDE (`scripts/sde.sh`), only [`images`] and the copies: they hold every compression and layout,
/// and an emulated CPU runs many times slower.
fn decode_images(scratch: &Path) -> Vec<PathBuf> {
    let mut images = images(scratch);
    let atk = atk_images(scratch, &images);
    let nlt0 = nlt0_images(scratch, &images);
    images.extend(atk);
    images.extend(nlt0);
    if std::env::var_os("OPENEXR_RS_SDE").is_some() {
        return images;
    }
    let corpus = root().join("corpus/openexr-images");
    assert!(
        corpus.is_dir(),
        "{} is missing: fetch it with scripts/fetch-corpus.sh",
        corpus.display()
    );
    exr_files(&corpus, &mut images);
    let damaged = scratch.join("damaged");
    std::fs::create_dir_all(&damaged).unwrap();
    // (the list in a file: a command line of every path is too long for Windows)
    let list = scratch.join("files.txt");
    let names: Vec<String> = images
        .iter()
        .map(|f| f.to_string_lossy().into_owned())
        .collect();
    std::fs::write(&list, names.join("\n")).unwrap();
    let script = "import sys\nsys.path.insert(0, sys.argv[1])\nimport native_accept_messages as m\nfor p in open(sys.argv[3], encoding='utf-8').read().split(chr(10)):\n    m.damaged(p, sys.argv[2])\n";
    let mut c = Command::new("uv");
    let status = c
        .args(["run", "--project"])
        .arg(root().join("oracle"))
        .args(["python", "-I", "-c", script])
        .arg(root().join("oracle"))
        .arg(&damaged)
        .arg(&list)
        .status()
        .expect("uv runs the oracle");
    assert!(status.success(), "the damaged copies");
    exr_files(&damaged, &mut images);
    images
}

#[test]
fn images_decode_as_the_wheel_does() {
    let scratch =
        std::env::temp_dir().join(format!("openexr_rs_heavy_decode_{}", std::process::id()));
    let (mut parts_checked, mut layouts_checked, mut parts_skipped, mut parts_refused) =
        (0, 0, 0, 0);
    for (n, image) in decode_images(&scratch).iter().enumerate() {
        let out = scratch.join(n.to_string());
        let wheel = oracle(image, &out);
        let path = image.to_str().expect("utf-8 path");
        let port = Context::start_read(Some(path), None);
        let (wheel, f) = match (wheel, port) {
            (Err(_), _) => continue, // the wheel refuses it: acceptance is checked elsewhere
            (Ok(_), Err(e)) => panic!(
                "{}: the wheel reads it, the port refuses it: {e}",
                image.display()
            ),
            (Ok(w), Ok(f)) => (w, f),
        };
        for p in 0..f.get_count() {
            let wheel_read_it = wheel.iter().any(|c| c.part == p);
            let (planar, interleaved) = match decode_part(&f, p) {
                Ok(None) => {
                    parts_skipped += 1;
                    continue;
                }
                // the wheel could not read this part's pixels either
                Err(_) if !wheel_read_it => {
                    parts_refused += 1;
                    continue;
                }
                Err(e) => panic!(
                    "{}: part {p}: the wheel reads it, the port fails: {e}",
                    image.display()
                ),
                // the C++ library refuses a part whose chunk table Core does not validate
                // (ImfInputFile.cpp:439, ImfContext.cpp:858-861 @ v3.5.5, "Unable to use generic API to read with
                // (partially?) corrupt chunk table"), where Core reads the chunks there are
                Ok(Some(_)) if !wheel_read_it && f.validate_chunk_table(p).is_err() => {
                    parts_refused += 1;
                    continue;
                }
                Ok(Some(_)) if !wheel_read_it => {
                    panic!(
                        "{}: part {p}: the port decodes it, the wheel could not",
                        image.display()
                    )
                }
                Ok(Some(d)) => d,
            };
            let names = ["planar, spaced", "interleaved", "interleaved, reversed"];
            let layouts =
                std::iter::once(("planar", planar)).chain(names.into_iter().zip(interleaved));
            for (layout, chans) in layouts {
                for (name, data) in chans {
                    let w = wheel
                        .iter()
                        .find(|c| c.part == p && c.name == name)
                        .unwrap_or_else(|| {
                            panic!(
                                "{}: part {p} channel {name:?} not in the wheel's",
                                image.display()
                            )
                        });
                    assert!(
                        w.data == data,
                        "{}: part {p} channel {} ({layout}): pixels differ",
                        image.display(),
                        String::from_utf8_lossy(&name)
                    );
                }
                layouts_checked += 1;
            }
            parts_checked += 1;
        }
    }
    let _ = std::fs::remove_dir_all(&scratch);
    eprintln!(
        "parts compared: {parts_checked} ({layouts_checked} layouts); refused by both: {parts_refused}; deep parts (heavy_deep.rs): {parts_skipped}"
    );
    assert!(parts_checked > 0);
}

/// A write context into memory with `src`'s parts (copied, with a legacy header: the C++
/// library's attribute order), its header written; and the memory.
fn header_copy(src: &Context) -> Result<(Context, Memory), Error> {
    use openexr_core::context::{
        DefaultWriteMode, EXR_CONTEXT_FLAG_WRITE_LEGACY_HEADER, Initializer,
    };
    use std::sync::{Arc, Mutex};
    let mem = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&mem);
    let cinit = Initializer {
        write_fn: Some(Box::new(move |_, buf, off| {
            let mut m = sink.lock().unwrap();
            let end = off as usize + buf.len();
            if m.len() < end {
                m.resize(end, 0);
            }
            m[off as usize..end].copy_from_slice(buf);
            buf.len() as i64
        })),
        flags: EXR_CONTEXT_FLAG_WRITE_LEGACY_HEADER,
        ..Initializer::default()
    };
    let mut dst = Context::start_write(
        Some("<memory>"),
        DefaultWriteMode::WriteFileDirectly,
        Some(cinit),
    )?;
    for p in 0..src.get_count() {
        let name = src
            .get_name(p)
            .ok()
            .map(|n| String::from_utf8_lossy(n).into_owned());
        let q = dst.add_part(name.as_deref(), src.get_storage(p)?)?;
        dst.copy_unset_attributes(q, src, p)?;
    }
    dst.write_header()?;
    Ok((dst, mem))
}

/// The memory a [`header_copy`] context writes to.
type Memory = std::sync::Arc<std::sync::Mutex<Vec<u8>>>;

/// The header the port writes for `src`'s parts ([`header_copy`]).
fn rewrite_header(src: &Context) -> Result<Vec<u8>, Error> {
    let (_, mem) = header_copy(src)?;
    let bytes = mem.lock().unwrap().clone();
    Ok(bytes)
}

/// A single-part header without its `type` attribute: the record (name, type name, size,
/// value) is cut out, every other byte kept. The C++ library always writes `type`; a legacy
/// Core header leaves it out of single-part files (write_header.c:719-728 @ v3.5.5).
fn without_type_attr(header: &[u8]) -> Vec<u8> {
    let mut out = header[..8].to_vec();
    let mut at = 8;
    loop {
        let start = at;
        let name_end = at + header[at..].iter().position(|&b| b == 0).expect("name");
        if name_end == at {
            out.extend_from_slice(&header[at..]);
            return out;
        }
        let type_end = name_end
            + 1
            + header[name_end + 1..]
                .iter()
                .position(|&b| b == 0)
                .expect("type");
        let size =
            i32::from_le_bytes(header[type_end + 1..type_end + 5].try_into().unwrap()) as usize;
        at = type_end + 5 + size;
        if &header[start..name_end] != b"type" {
            out.extend_from_slice(&header[start..at]);
        }
    }
}

/// Heavy tier: the headers the wheel (the C++ library) writes come back byte for byte, but for
/// a single-part file's `type` attribute ([`without_type_attr`]), when the port writes them
/// from the attributes it read: every image written by
/// oracle/write_images.py, among them a header with an attribute of every type the binding
/// writes, and upstream's test images but the corrupt comp_invalid_unknown.exr and the
/// `*_with_*_type.exr` images, single-part files carrying a `type` attribute that a legacy
/// header leaves out.
#[test]
fn headers_rewrite_as_the_wheel_wrote_them() {
    let scratch =
        std::env::temp_dir().join(format!("openexr_rs_heavy_headers_{}", std::process::id()));
    let mut compared = 0;
    for image in images(&scratch) {
        let name = image.file_name().unwrap().to_string_lossy().into_owned();
        if name == "comp_invalid_unknown.exr" || name.contains("_with_") {
            continue;
        }
        let Ok(src) = Context::start_read(Some(image.to_str().unwrap()), None) else {
            continue;
        };
        let file = std::fs::read(&image).unwrap();
        let end = src.get_chunk_table_offset(0).unwrap() as usize;
        let mut file = file[..end].to_vec();
        if src.get_count() == 1 {
            file = without_type_attr(&file);
        }
        let end = file.len();
        let h = rewrite_header(&src).unwrap_or_else(|e| panic!("{name}: {e}"));
        if h[..] != file[..end] {
            let at = h
                .iter()
                .zip(&file[..end])
                .position(|(a, b)| a != b)
                .unwrap_or(h.len().min(end));
            let lo = at.saturating_sub(24);
            panic!(
                "{name}: the header differs at byte {at} (port {} bytes, file {end})
 port: {:?}
 file: {:?}",
                h.len(),
                String::from_utf8_lossy(&h[lo..(at + 24).min(h.len())]),
                String::from_utf8_lossy(&file[lo..(at + 24).min(end)])
            );
        }
        compared += 1;
    }
    let _ = std::fs::remove_dir_all(&scratch);
    eprintln!("headers compared: {compared}");
    assert!(compared > 0);
}

/// The compressions the port encodes whose decoded pixels encode back to the same chunks:
/// the lossless ones, and PXR24 (rounding a float to 24 bits twice changes nothing). The lossy
/// ones ([`LOSSY`]) are not idempotent: their encoding is checked on the original pixels, by
/// [`images_encode_from_their_pixels_as_the_wheel_wrote_them`] and the C++ half of upstream's
/// compression tests (`upstream_tests::compression`).
const ENCODES: [Compression; 9] = [
    Compression::NONE,
    Compression::RLE,
    Compression::ZIPS,
    Compression::ZIP,
    Compression::PIZ,
    Compression::PXR24,
    Compression::HTJ2K256,
    Compression::HTJ2K32,
    Compression::ZSTD,
];

/// A chunk of a file: its first line (or tile x, tile y and levels) and its information.
type FileChunk = (i32, i32, i32, i32, openexr_core::chunk_info::ChunkInfo);

/// Part `p`'s chunks, in the order the C++ library writes them: chunk order; for a
/// decreasing-Y part, from the bottom (scanlines), or each level from its top row of tiles
/// down (tiles). Each is its first line (or tile and levels) and its information.
fn chunks_in_write_order(src: &Context, p: i32) -> Result<Vec<FileChunk>, Error> {
    use openexr_core::openexr_attr::{LineOrder, TileLevelMode};
    let mut chunks = Vec::new();
    if src.get_storage(p)? == Storage::SCANLINE {
        let dw = src.get_data_window(p)?;
        let lpc = src.get_scanlines_per_chunk(p)?;
        let mut y = dw.min.y;
        while y <= dw.max.y {
            chunks.push((y, 0, 0, 0, src.read_scanline_chunk_info(p, y)?));
            y += lpc;
        }
    } else {
        let (nlx, nly) = src.get_tile_levels(p)?;
        let levels: Vec<(i32, i32)> =
            if src.get_tile_descriptor(p)?.2 == TileLevelMode::RIPMAP_LEVELS {
                (0..nly)
                    .flat_map(|ly| (0..nlx).map(move |lx| (lx, ly)))
                    .collect()
            } else {
                (0..nlx).map(|l| (l, l)).collect()
            };
        for (lx, ly) in levels {
            let (cx, cy) = src.get_tile_counts(p, lx, ly)?;
            for ty in 0..cy {
                for tx in 0..cx {
                    chunks.push((tx, ty, lx, ly, src.read_tile_chunk_info(p, tx, ty, lx, ly)?));
                }
            }
        }
    }
    chunks.sort_by_key(|c| c.4.idx);
    if src.get_storage(p)? == Storage::SCANLINE && src.get_lineorder(p)? == LineOrder::DECREASING_Y
    {
        chunks.reverse();
    } else if src.get_lineorder(p)? == LineOrder::DECREASING_Y {
        // tiles: each level from its top row down, each row left to right
        let mut first = std::collections::HashMap::new();
        for c in &chunks {
            let e = first.entry((c.2, c.3)).or_insert(c.4.idx);
            *e = (*e).min(c.4.idx);
        }
        chunks.sort_by_key(|c| (first[&(c.2, c.3)], std::cmp::Reverse(c.1), c.0));
    }
    Ok(chunks)
}

/// The file the port writes for `src` from its pixels: the header copied ([`header_copy`]),
/// then every chunk decoded into planar buffers and encoded by the encode pipeline with its
/// default stages.
fn reencode_file(src: &Context) -> Result<Vec<u8>, Error> {
    let (mut dst, mem) = header_copy(src)?;
    for p in 0..src.get_count() {
        let scan = src.get_storage(p)? == Storage::SCANLINE;
        for (a, b, lx, ly, rinfo) in chunks_in_write_order(src, p)? {
            let planar = |chans: &mut [openexr_core::coding::CodingChannelInfo]| {
                let mut bufs = Vec::new();
                for (i, c) in chans.iter_mut().enumerate() {
                    let bpe = i32::from(c.bytes_per_element);
                    c.user_pixel_stride = bpe;
                    c.user_line_stride = c.width * bpe;
                    c.data = Some(BufferRef {
                        buffer: i,
                        offset: 0,
                    });
                    bufs.push(vec![0u8; (c.width.max(0) * c.height.max(0) * bpe) as usize]);
                }
                bufs
            };
            let mut dec = src.decoding_initialize(p, &rinfo)?;
            let mut bufs = planar(&mut dec.channels);
            src.decoding_choose_default_routines(p, &mut dec)?;
            let mut outs: Vec<&mut [u8]> = bufs.iter_mut().map(|b| &mut b[..]).collect();
            src.decoding_run(p, &mut dec, &mut outs)?;

            let winfo = if scan {
                dst.write_scanline_chunk_info(p, a)?
            } else {
                dst.write_tile_chunk_info(p, a, b, lx, ly)?
            };
            let mut enc = dst.encoding_initialize(p, &winfo)?;
            planar(&mut enc.channels);
            dst.encoding_choose_default_routines(p, &mut enc)?;
            let ins: Vec<&[u8]> = bufs.iter().map(|b| &b[..]).collect();
            dst.encoding_run(p, &mut enc, &ins)?;
        }
    }
    let bytes = mem.lock().unwrap().clone();
    Ok(bytes)
}

/// The wheel's file as the port writes it: for a single-part file, without the `type`
/// attribute ([`without_type_attr`]) and with the chunk offsets moved back by its size.
fn as_port_writes(src: &Context, file: &[u8]) -> Vec<u8> {
    if src.get_count() != 1 {
        return file.to_vec();
    }
    let table = src.get_chunk_table_offset(0).unwrap() as usize;
    let n = src.get_chunk_count(0).unwrap() as usize;
    let mut out = without_type_attr(&file[..table]);
    let d = (table - out.len()) as u64;
    for e in file[table..table + 8 * n].as_chunks::<8>().0 {
        out.extend_from_slice(&(u64::from_le_bytes(*e) - d).to_le_bytes());
    }
    out.extend_from_slice(&file[table + 8 * n..]);
    out
}

/// Heavy tier: the files the wheel (the C++ library) writes come back byte for byte when the
/// port encodes their pixels again, but for a single-part file's `type` attribute
/// ([`as_port_writes`]): every scanline and tiled image of [`images`] whose parts all use one
/// of [`ENCODES`]' compressions, in every layout `oracle/write_images.py` writes (subsampled,
/// mixed types, decreasing-Y scanlines and tiles among them). Upstream's test images are
/// compared for NONE and RLE only: older libraries wrote them.
#[test]
fn images_encode_as_the_wheel_wrote_them() {
    let scratch =
        std::env::temp_dir().join(format!("openexr_rs_heavy_encode_{}", std::process::id()));
    let mut compared = 0;
    for image in images(&scratch) {
        let name = image.file_name().unwrap().to_string_lossy().into_owned();
        let Ok(src) = Context::start_read(Some(image.to_str().unwrap()), None) else {
            continue;
        };
        // upstream's test images were written by older libraries (ZIP's deflate streams are
        // zlib's, not libdeflate's, and comp_b44_piz.exr's PIZ chunks differ too), so only
        // the wheel's own files check the codecs but NONE and RLE
        let by_wheel = image.parent().is_some_and(|d| d.ends_with("written"));
        let encodable = (0..src.get_count()).all(|p| {
            src.get_compression(p).is_ok_and(|c| {
                ENCODES.contains(&c)
                    && (by_wheel || c == Compression::NONE || c == Compression::RLE)
            }) && src
                .get_storage(p)
                .is_ok_and(|s| s == Storage::SCANLINE || s == Storage::TILED)
        });
        if !encodable || name.contains("_with_") {
            continue;
        }
        let file = as_port_writes(&src, &std::fs::read(&image).unwrap());
        let out = reencode_file(&src).unwrap_or_else(|e| panic!("{name}: {e}"));
        if out != file {
            let at = out
                .iter()
                .zip(&file)
                .position(|(a, b)| a != b)
                .unwrap_or(out.len().min(file.len()));
            panic!(
                "{name}: the file differs at byte {at} (port {} bytes, wheel {})",
                out.len(),
                file.len()
            );
        }
        compared += 1;
    }
    let _ = std::fs::remove_dir_all(&scratch);
    eprintln!("files compared: {compared}");
    assert!(compared > 0);
}

/// The lossy compressions the port encodes: their files are compared from the pixels they
/// were written from ([`images_encode_from_their_pixels_as_the_wheel_wrote_them`]).
const LOSSY: [Compression; 5] = [
    Compression::B44,
    Compression::B44A,
    Compression::DWAA,
    Compression::DWAB,
    Compression::LJ2K,
];

/// The file the port writes for `src` from the pixels `oracle/write_images.py` wrote it from:
/// the header copied ([`header_copy`]), then every chunk's samples taken from the channels'
/// full-size input arrays (`raws`, by channel name; the wheel stores a subsampled channel as
/// the array's first samples, in raster order) and encoded by the encode pipeline with its
/// default stages.
fn encode_from_pixels(
    src: &Context,
    raws: &std::collections::HashMap<Vec<u8>, Vec<u8>>,
) -> Result<Vec<u8>, Error> {
    let (mut dst, mem) = header_copy(src)?;
    for p in 0..src.get_count() {
        let scan = src.get_storage(p)? == Storage::SCANLINE;
        let dw = src.get_data_window(p)?;
        assert!(
            dw.min.x == 0 && dw.min.y == 0,
            "the written images start at 0, 0"
        );
        let full_w = dw.max.x + 1;
        // a tile chunk's start is its tile index (level 0: the written images have one level)
        let tile = if scan {
            (1, 1)
        } else {
            let (tx, ty, ..) = src.get_tile_descriptor(p)?;
            (tx as i32, ty as i32)
        };
        for (a, b, lx, ly, rinfo) in chunks_in_write_order(src, p)? {
            let (x0, y0) = if scan {
                (rinfo.start_x, rinfo.start_y)
            } else {
                (rinfo.start_x * tile.0, rinfo.start_y * tile.1)
            };
            let winfo = if scan {
                dst.write_scanline_chunk_info(p, a)?
            } else {
                dst.write_tile_chunk_info(p, a, b, lx, ly)?
            };
            let mut enc = dst.encoding_initialize(p, &winfo)?;
            let mut bufs = Vec::new();
            for (i, c) in enc.channels.iter_mut().enumerate() {
                let bpe = i32::from(c.bytes_per_element);
                c.user_pixel_stride = bpe;
                c.user_line_stride = c.width * bpe;
                c.data = Some(BufferRef {
                    buffer: i,
                    offset: 0,
                });
                let raw = &raws[&c.channel_name];
                let e = bpe as usize;
                let sw = full_w / c.x_samples;
                let mut buf = Vec::new();
                for y in y0..y0 + rinfo.height {
                    if y % c.y_samples != 0 {
                        continue;
                    }
                    for x in x0..x0 + rinfo.width {
                        if x % c.x_samples != 0 {
                            continue;
                        }
                        let at = ((y / c.y_samples) * sw + x / c.x_samples) as usize * e;
                        buf.extend_from_slice(&raw[at..at + e]);
                    }
                }
                assert_eq!(
                    buf.len(),
                    (c.width * c.height * bpe) as usize,
                    "chunk samples"
                );
                bufs.push(buf);
            }
            dst.encoding_choose_default_routines(p, &mut enc)?;
            let ins: Vec<&[u8]> = bufs.iter().map(|b| &b[..]).collect();
            dst.encoding_run(p, &mut enc, &ins)?;
        }
    }
    let bytes = mem.lock().unwrap().clone();
    Ok(bytes)
}

/// Heavy tier: the lossy files the wheel (the C++ library) writes come back byte for byte,
/// but for a single-part file's `type` attribute ([`as_port_writes`]), when the port encodes
/// the pixels they were written from: every layout `oracle/write_images.py` writes (single
/// lossy channels, color sets, float and uint channels, subsampled, perceptually linear and
/// decreasing-Y channels, scanlines and tiles), for each of [`LOSSY`]' compressions.
#[test]
fn images_encode_from_their_pixels_as_the_wheel_wrote_them() {
    let scratch =
        std::env::temp_dir().join(format!("openexr_rs_heavy_lossy_{}", std::process::id()));
    let mut compared = 0;
    for image in images(&scratch) {
        let name = image.file_name().unwrap().to_string_lossy().into_owned();
        let Some(dir) = image.parent().filter(|d| d.ends_with("written")) else {
            continue;
        };
        let src = Context::start_read(Some(image.to_str().unwrap()), None).unwrap();
        let lossy =
            (0..src.get_count()).all(|p| src.get_compression(p).is_ok_and(|c| LOSSY.contains(&c)));
        if !lossy {
            continue;
        }
        let stem = name.strip_suffix(".exr").unwrap();
        let mut raws = std::collections::HashMap::new();
        for p in 0..src.get_count() {
            let chlist = src.get_channels(p).unwrap();
            for c in chlist.entries() {
                let cname = c.name.as_bytes().to_vec();
                let file = dir
                    .join("raw")
                    .join(format!("{stem}.{}.raw", String::from_utf8_lossy(&cname)));
                raws.insert(cname, std::fs::read(&file).expect("the layout's pixels"));
            }
        }
        let file = as_port_writes(&src, &std::fs::read(&image).unwrap());
        let out = encode_from_pixels(&src, &raws).unwrap_or_else(|e| panic!("{name}: {e}"));
        if out != file {
            let at = out
                .iter()
                .zip(&file)
                .position(|(a, b)| a != b)
                .unwrap_or(out.len().min(file.len()));
            panic!(
                "{name}: the file differs at byte {at} (port {} bytes, wheel {})",
                out.len(),
                file.len()
            );
        }
        compared += 1;
    }
    let _ = std::fs::remove_dir_all(&scratch);
    eprintln!("files compared: {compared}");
    assert!(compared > 0);
}
