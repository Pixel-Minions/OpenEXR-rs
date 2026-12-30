// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! Heavy tier: the reads that go on past bad chunks (`read_pixels_report`,
//! `read_tiles_report`), against Core 3.5.5 reading each chunk by itself (`core_harness
//! chunks`), and that against the wheel for the whole files.
//!
//! Files of every compression, scanline and tiled (every mipmap level), subsampled, single and
//! multipart, are damaged in every way of `common/damage.rs`, and read into several layouts of
//! frame buffer, with the chunk table rebuilt and not, on one thread and several. Every byte
//! of every buffer is checked: Core's pixels where Core decodes the chunk, the slice's fill
//! value where it does not, and what the buffer held before everywhere else. Every chunk's
//! state is checked: `Decoded` where Core decodes it, `Missing` for exactly the chunks the
//! damage took out of the file, `Refused` with Core's code and message for the others.

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::damage::{ALL, Damaged, Whole, damages, wholes};
use common::{harness, oracle, root, wheel_pixels};
use openexr::{
    Box2i, ChunkOutcome, ChunkState, Compression, ErrorCode, FrameBuffer, InputPart, PixelType,
    ReadOptions, ReadReport, Slice, Storage, Threads, V2, half,
};

/// A chunk as Core reads it alone.
struct CoreChunk {
    /// Tile numbers, or 0 and the first line.
    at: (i32, i32),
    code: i32,
    message: String,
    /// Its channels' samples, in their types, channel after channel (empty where it failed).
    pixels: Vec<u8>,
}

/// Core's chunks by part and level, in the chunk table's order.
type CoreFile = BTreeMap<(usize, i32, i32), Vec<CoreChunk>>;

/// What Core gives for each of `files` (`None`: it does not open the file).
fn core_chunks(files: &[&[u8]], dir: &Path, rebuild: bool) -> Vec<Option<CoreFile>> {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    let paths: Vec<_> = (0..files.len())
        .map(|i| dir.join(format!("{i}.exr")))
        .collect();
    for (p, b) in paths.iter().zip(files) {
        std::fs::write(p, b).unwrap();
    }
    let list = dir.join("list.txt");
    common::write_list(&list, &paths);
    let mut run = Command::new(harness());
    run.arg("chunks").arg(&list).arg(dir);
    if !rebuild {
        run.arg("--no-rebuild");
    }
    assert!(run.status().expect("the harness runs").success());
    (0..files.len())
        .map(|i| {
            let text = std::fs::read_to_string(dir.join(format!("{i}.tsv"))).unwrap();
            let data = std::fs::read(dir.join(format!("{i}.bin"))).unwrap();
            let mut at = 0;
            let mut out = CoreFile::new();
            for line in text.lines() {
                let c: Vec<&str> = line.split('\t').collect();
                if c[0] == "error" {
                    return None;
                }
                let int = |i: usize| c[i].parse::<i32>().unwrap();
                let n: usize = c[8].parse().unwrap();
                out.entry((int(0) as usize, int(1), int(2)))
                    .or_default()
                    .push(CoreChunk {
                        at: (int(3), int(4)),
                        code: int(5),
                        // (upstream's wording, corrected in the port: D-6)
                        message: String::from_utf8(common::unhex(c[7]))
                            .unwrap()
                            .replace("Preparing read scanline", "Preparing to read scanline"),
                        pixels: data[at..at + n].to_vec(),
                    });
                at += n;
            }
            assert_eq!(at, data.len());
            Some(out)
        })
        .collect()
}

/// The pixels of chunk `c` of a level whose window is `lw`.
fn chunk_window(part: &InputPart<'_>, level: (i32, i32), lw: Box2i, c: &CoreChunk) -> Box2i {
    let (min, w, h) = match part.header().tiles() {
        Some(t) => {
            let (w, h) = (t.x_size as i32, t.y_size as i32);
            let min = V2 {
                x: lw.min.x + c.at.0 * w,
                y: lw.min.y + c.at.1 * h,
            };
            (min, w, h)
        }
        None => {
            assert_eq!(level, (0, 0));
            let lines = lines_per_chunk(part.header().compression());
            let min = V2 {
                x: lw.min.x,
                y: c.at.1,
            };
            (min, lw.width() as i32, lines)
        }
    };
    Box2i {
        min,
        max: V2 {
            x: (min.x + w - 1).min(lw.max.x),
            y: (min.y + h - 1).min(lw.max.y),
        },
    }
}

/// `exr_compression_lines` (src/lib/OpenEXRCore/compression.c @ v3.5.5), as Core gives it.
fn lines_per_chunk(c: Compression) -> i32 {
    openexr_core::compression::compression_lines_per_chunk(openexr_core::openexr_attr::Compression(
        c.value().into(),
    ))
}

fn is_sample(v: i32, s: i32) -> bool {
    v % s == 0
}

/// A frame buffer to read into: its slices (each with the number of the part's channel it is,
/// if it is one) and its buffers' lengths in bytes.
struct Layout {
    slices: Vec<(Vec<u8>, Option<usize>, Slice)>,
    lens: Vec<usize>,
    /// What to ask for.
    ask: Ask,
}

#[derive(Clone, Copy, Debug)]
enum Ask {
    Lines(i32, i32),
    Tiles((i32, i32), (i32, i32), (i32, i32)),
}

const FILL: [f64; 3] = [0.75, 3.5, 77.0];

/// Every channel in a plane of its own type, 3 bytes before the first and 5 between lines;
/// and a channel the part lacks.
fn planes(part: &InputPart<'_>, w: Box2i, ask: Ask) -> Layout {
    let mut l = Layout {
        slices: Vec::new(),
        lens: Vec::new(),
        ask,
    };
    let h = part.header();
    let mut add = |name: &[u8], c: Option<usize>, t: PixelType, s: i32| {
        let across = (w.min.x..=w.max.x).filter(|x| is_sample(*x, s)).count();
        let down = (w.min.y..=w.max.y).filter(|y| is_sample(*y, s)).count();
        let row = across * t.size() + 5;
        // a row before the first, where the pointer of a chunk between samples falls
        let mut slice = Slice::new(t, l.lens.len(), 3 + row, w.min, t.size() as i64, row as i64);
        (slice.x_sampling, slice.y_sampling) = (s, s);
        slice.fill_value = FILL[l.lens.len() % 3];
        l.slices.push((name.to_vec(), c, slice));
        l.lens.push(3 + row * (down + 2));
    };
    for (i, c) in h.channels().iter().enumerate() {
        add(&c.name, Some(i), c.pixel_type, c.x_sampling);
    }
    add(b"none such", None, PixelType::Float, 1);
    l
}

/// The half channels B, G and R side by side in pixels of 10 bytes, bottom line first; the
/// other channels not asked for, their bytes between the pixels.
fn pixels(part: &InputPart<'_>, w: Box2i, ask: Ask) -> Option<Layout> {
    let h = part.header();
    let row = w.width() as i64 * 10 + 6;
    let mut slices = Vec::new();
    for (k, name) in ["R", "G", "B"].iter().enumerate() {
        let c = h
            .channels()
            .iter()
            .position(|c| c.name == name.as_bytes())?;
        let first = (w.height() as i64 - 1) * row + 2 * k as i64;
        let mut s = Slice::new(PixelType::Half, 0, first as usize, w.min, 10, -row);
        s.fill_value = FILL[k];
        slices.push((name.as_bytes().to_vec(), Some(c), s));
    }
    Some(Layout {
        slices,
        lens: vec![(row * w.height() as i64) as usize],
        ask,
    })
}

const BEFORE: u8 = 0xCD;

fn read(part: &InputPart<'_>, l: &Layout, bufs: &mut [Vec<u8>]) -> openexr::Result<ReadReport> {
    let mut fb = FrameBuffer::new();
    for b in bufs {
        fb.add_bytes(b);
    }
    for (name, _, s) in &l.slices {
        fb.insert(name, *s)?;
    }
    match l.ask {
        Ask::Lines(a, b) => part.read_pixels_report(&mut fb, a, b),
        Ask::Tiles(x, y, level) => part.read_tiles_report(&mut fb, x, y, level),
    }
}

/// The sample `s` stores for its fill value.
fn fill_bytes(s: &Slice) -> Vec<u8> {
    match s.pixel_type {
        PixelType::Half => half::from_f32(s.fill_value as f32).to_ne_bytes().to_vec(),
        PixelType::Float => (s.fill_value as f32).to_ne_bytes().to_vec(),
        _ => (s.fill_value as u32).to_ne_bytes().to_vec(),
    }
}

/// Stores `c`'s pixels of `ask` (its pixels are those of `w`) as `l` asks, or the fill values.
fn store(
    part: &InputPart<'_>,
    l: &Layout,
    w: Box2i,
    ask: Box2i,
    good: Option<&CoreChunk>,
    bufs: &mut [Vec<u8>],
) {
    let channels = part.header().channels();
    let count = |lo: i32, hi: i32, s: i32| (lo..=hi).filter(|v| is_sample(*v, s)).count();
    let mut starts = Vec::new();
    let mut at = 0;
    for c in channels {
        let n = count(w.min.x, w.max.x, c.x_sampling) * count(w.min.y, w.max.y, c.y_sampling);
        starts.push(at);
        at += n * c.pixel_type.size();
    }
    if let Some(c) = good {
        assert_eq!(at, c.pixels.len());
    }
    for (_, c, s) in &l.slices {
        let size = s.pixel_type.size();
        let fill = fill_bytes(s);
        let across = count(w.min.x, w.max.x, s.x_sampling);
        for y in (ask.min.y..=ask.max.y).filter(|y| is_sample(*y, s.y_sampling)) {
            let row = count(w.min.y, y - 1, s.y_sampling);
            let first = count(w.min.x, ask.min.x - 1, s.x_sampling);
            let cols = (ask.min.x..=ask.max.x).filter(|x| is_sample(*x, s.x_sampling));
            for (col, x) in (first..).zip(cols) {
                let from = match (good, c) {
                    (Some(g), Some(c)) => {
                        let at = starts[*c] + (row * across + col) * size;
                        &g.pixels[at..at + size]
                    }
                    _ => &fill[..],
                };
                let to = s.offset_of(x, y).unwrap() as usize;
                bufs[s.buffer][to..to + size].copy_from_slice(from);
            }
        }
    }
}

fn clip(a: Box2i, b: Box2i) -> Option<Box2i> {
    let w = Box2i {
        min: V2 {
            x: a.min.x.max(b.min.x),
            y: a.min.y.max(b.min.y),
        },
        max: V2 {
            x: a.max.x.min(b.max.x),
            y: a.max.y.min(b.max.y),
        },
    };
    (w.min.x <= w.max.x && w.min.y <= w.max.y).then_some(w)
}

/// The layouts to read `part` in.
fn layouts(part: &InputPart<'_>) -> Vec<Layout> {
    let dw = part.header().data_window();
    let (top, bottom) = (dw.min.y, dw.max.y);
    // from inside the first chunk to inside the last but one, at most
    let lines = match part.header().storage() {
        Storage::Tiled => (top + 5, top + 19),
        _ => {
            let n = lines_per_chunk(part.header().compression());
            (top + n / 2, top + n + n / 2 + 1)
        }
    };
    let mut all = vec![
        planes(part, dw, Ask::Lines(top, bottom)),
        planes(part, dw, Ask::Lines(lines.0, lines.1)),
    ];
    all.extend(pixels(part, dw, Ask::Lines(top, bottom)));
    all.extend(pixels(part, dw, Ask::Lines(lines.1, lines.0)));
    if part.header().storage() == Storage::Tiled {
        for l in 0..part.num_levels().unwrap().0 {
            let (nx, ny) = part.num_tiles((l, l)).unwrap();
            let w = part.data_window_for_level((l, l)).unwrap();
            all.push(planes(
                part,
                w,
                Ask::Tiles((0, nx - 1), (0, ny - 1), (l, l)),
            ));
            if l == 0 {
                all.extend(pixels(part, w, Ask::Tiles((1, nx - 1), (0, 0), (0, 0))));
            }
        }
    }
    all
}

#[derive(Default)]
struct Tally {
    reads: AtomicUsize,
    decoded: AtomicUsize,
    missing: AtomicUsize,
    refused: AtomicUsize,
    unseen: AtomicUsize,
}

/// Checks every read of `d` against Core's chunks of it (`core`) and of the whole file
/// (`whole`).
fn check(w: &Whole, d: &Damaged, core: &CoreFile, whole: &CoreFile, rebuild: bool, t: &Tally) {
    for threads in [Threads::Serial, Threads::Count(4), Threads::Auto] {
        let file = ReadOptions::new()
            .threads(threads)
            .reconstruct_chunk_table(rebuild)
            .open_bytes("m", d.bytes.clone())
            .unwrap_or_else(|e| panic!("{}: Core opens it: {e}", d.name));
        for p in 0..file.parts() {
            let part = file.part(p).unwrap();
            for (n, l) in layouts(&part).iter().enumerate() {
                let what = format!("{} part {p} layout {n} {threads:?} {rebuild}", d.name);
                let mut bufs: Vec<Vec<u8>> = l.lens.iter().map(|&n| vec![BEFORE; n]).collect();
                let mut expected = bufs.clone();
                let report = read(&part, l, &mut bufs).unwrap_or_else(|e| panic!("{what}: {e}"));
                t.reads.fetch_add(1, Ordering::Relaxed);
                let level = match l.ask {
                    Ask::Lines(..) => (0, 0),
                    Ask::Tiles(_, _, level) => level,
                };
                let lw = match part.header().storage() {
                    Storage::Tiled => part.data_window_for_level(level).unwrap(),
                    _ => part.header().data_window(),
                };
                let mut wanted = lw;
                match l.ask {
                    Ask::Lines(a, b) => (wanted.min.y, wanted.max.y) = (a.min(b), a.max(b)),
                    Ask::Tiles(x, y, level) => {
                        wanted.min = part.data_window_for_tile(x.0, y.0, level).unwrap().min;
                        wanted.max = part.data_window_for_tile(x.1, y.1, level).unwrap().max;
                    }
                }
                // the levels' chunks follow each other in the chunk table
                let before: usize = core
                    .range((p, 0, 0)..(p, level.0, level.1))
                    .map(|(_, c)| c.len())
                    .sum();
                let mut outcomes = report.chunks.iter();
                for (i, c) in core[&(p, level.0, level.1)].iter().enumerate() {
                    let cw = chunk_window(&part, level, lw, c);
                    let Some(ask) = clip(cw, wanted) else {
                        continue;
                    };
                    let o: &ChunkOutcome = outcomes.next().expect("an outcome a chunk");
                    let index = before + i;
                    assert_eq!((o.index, o.level, o.window), (index, level, ask), "{what}");
                    let what = format!("{what} chunk {index}");
                    let gone = d.missing.contains(&(p, index));
                    let mut good = (c.code == 0).then_some(c);
                    match &o.state {
                        ChunkState::Decoded => {
                            t.decoded.fetch_add(1, Ordering::Relaxed);
                            if good.is_none() {
                                // damage to what only the other channels need (D-24, D-37)
                                let apart = [
                                    Compression::Dwaa,
                                    Compression::Dwab,
                                    Compression::Htj2k256,
                                    Compression::Htj2k32,
                                    Compression::Lj2k,
                                ];
                                let some = l.slices.len() < part.header().channels().len();
                                assert!(
                                    apart.contains(&w.compression) && some && !gone,
                                    "{what}: decoded, Core: {}",
                                    c.message
                                );
                                t.unseen.fetch_add(1, Ordering::Relaxed);
                                good = Some(&whole[&(p, level.0, level.1)][i]);
                            }
                        }
                        ChunkState::Missing => {
                            t.missing.fetch_add(1, Ordering::Relaxed);
                            assert!(good.is_none() && gone, "{what}: missing: {}", c.message);
                        }
                        ChunkState::Refused(e) => {
                            t.refused.fetch_add(1, Ordering::Relaxed);
                            assert!(good.is_none() && !gone, "{what}: refused: {e}");
                            assert_eq!(e.code(), c.code, "{what}: {e}, Core: {}", c.message);
                            let code = ErrorCode::BadChunkLeader.code();
                            assert!(
                                e.message() == c.message || e.code() != code,
                                "{what}: {e}, Core: {}",
                                c.message
                            );
                        }
                    }
                    store(&part, l, cw, ask, good, &mut expected);
                }
                assert!(
                    outcomes.next().is_none(),
                    "{what}: more outcomes than chunks"
                );
                for (b, (got, want)) in bufs.iter().zip(&expected).enumerate() {
                    if let Some(i) = (0..got.len()).find(|&i| got[i] != want[i]) {
                        let (g, w) = (got[i], want[i]);
                        panic!("{what}: buffer {b} byte {i} is {g:#x}, not {w:#x}: {report:?}");
                    }
                }
            }
        }
    }
}

/// The harness's chunks of the whole files are the wheel's pixels.
fn check_wheel(scratch: &Path, files: &[(&Whole, &CoreFile)]) {
    let dir = scratch.join("wheel");
    std::fs::create_dir_all(&dir).unwrap();
    let paths: Vec<_> = (0..files.len())
        .map(|i| dir.join(format!("{i}.exr")))
        .collect();
    for (p, (w, _)) in paths.iter().zip(files) {
        std::fs::write(p, &w.bytes).unwrap();
    }
    let list = dir.join("list.txt");
    common::write_list(&list, &paths);
    let script = root().join("oracle/dump_pixels.py");
    oracle(&[
        script.as_os_str(),
        "--many".as_ref(),
        list.as_os_str(),
        dir.as_os_str(),
    ]);
    for (i, (w, core)) in files.iter().enumerate() {
        let channels = wheel_pixels(&dir.join(i.to_string())).expect("the wheel reads it");
        let file = ReadOptions::new().open_bytes("m", w.bytes.clone()).unwrap();
        for p in 0..file.parts() {
            let part = file.part(p).unwrap();
            let dw = part.header().data_window();
            let mut l = planes(&part, dw, Ask::Lines(0, 0));
            l.slices.pop();
            l.lens.pop();
            for ((_, _, s), len) in l.slices.iter_mut().zip(&mut l.lens) {
                let row = s.y_stride - 5;
                (s.offset, s.y_stride) = (0, row);
                *len = (dw.min.y..=dw.max.y)
                    .filter(|y| is_sample(*y, s.y_sampling))
                    .count()
                    * row as usize;
            }
            let mut bufs: Vec<Vec<u8>> = l.lens.iter().map(|&n| vec![BEFORE; n]).collect();
            for c in &core[&(p, 0, 0)] {
                let cw = chunk_window(&part, (0, 0), dw, c);
                assert_eq!(c.code, 0, "{}: {}", w.name, c.message);
                store(&part, &l, cw, cw, Some(c), &mut bufs);
            }
            for (name, c, s) in &l.slices {
                let wheel = channels
                    .iter()
                    .find(|w| w.part == p && w.name == *name)
                    .expect("the wheel's channel");
                assert!(c.is_some());
                assert!(bufs[s.buffer] == wheel.data, "{} part {p}", w.name);
            }
        }
    }
}

#[test]
fn every_chunk_is_read_or_reported() {
    let scratch = std::env::temp_dir().join(format!("openexr_rs_chunks_{}", std::process::id()));
    let tally = Tally::default();
    let next = AtomicUsize::new(0);
    let files = AtomicUsize::new(0);
    std::thread::scope(|s| {
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
        for _ in 0..ALL.len().min(threads) {
            s.spawn(|| {
                while let Some(&c) = ALL.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let scratch = scratch.join(format!("{c:?}"));
                    std::fs::create_dir_all(&scratch).unwrap();
                    let wholes = wholes(c);
                    let bytes: Vec<&[u8]> = wholes.iter().map(|w| &w.bytes[..]).collect();
                    let core = core_chunks(&bytes, &scratch.join("core"), true);
                    let core: Vec<CoreFile> = core.into_iter().map(Option::unwrap).collect();
                    let tied: Vec<_> = wholes.iter().zip(&core).collect();
                    check_wheel(&scratch, &tied);
                    for (w, whole) in tied {
                        let damaged = damages(w);
                        let bytes: Vec<&[u8]> = damaged.iter().map(|d| &d.bytes[..]).collect();
                        for rebuild in [true, false] {
                            let core = core_chunks(&bytes, &scratch.join("core"), rebuild);
                            for (d, core) in damaged.iter().zip(core) {
                                let core = core.unwrap_or_else(|| panic!("{} opens", d.name));
                                check(w, d, &core, whole, rebuild, &tally);
                                files.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }
            });
        }
    });
    let n = |a: &AtomicUsize| a.load(Ordering::Relaxed);
    println!(
        "files: {}, reads: {}, chunks decoded: {}, missing: {}, refused: {}, damage not looked at: {}",
        n(&files),
        n(&tally.reads),
        n(&tally.decoded),
        n(&tally.missing),
        n(&tally.refused),
        n(&tally.unseen)
    );
    assert!(n(&tally.missing) > 0 && n(&tally.refused) > 0);
    let _ = std::fs::remove_dir_all(&scratch);
}
