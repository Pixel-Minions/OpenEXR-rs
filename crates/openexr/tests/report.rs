// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! Fast tier: the reads that report each chunk, against the plain reads: what `Err` is for,
//! a storage that fails told apart from a damaged file, and one file of each compression with
//! a chunk refused, missing or cut. Every kind of damage, against Core, is in the heavy tier
//! (`heavy_chunks.rs`).

mod common;

use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use common::damage::{ALL, Whole, wholes};
use openexr::{
    ChunkState, Compression, ErrorCode, FrameBuffer, InputPart, MultiPartInputFile, ReadOptions,
    ReadReport, Slice, Storage, Threads,
};

/// The whole part's channels, each in its type in a plane, by `read`.
fn planes<R>(
    part: &InputPart<'_>,
    before: u8,
    read: impl FnOnce(&mut FrameBuffer<'_>) -> R,
) -> (R, Vec<Vec<u8>>) {
    let h = part.header();
    let dw = h.data_window();
    let count = |lo: i32, hi: i32, s: i32| (lo..=hi).filter(|v| v % s == 0).count();
    let mut bufs: Vec<Vec<u8>> = Vec::new();
    let mut slices = Vec::new();
    for (i, c) in h.channels().iter().enumerate() {
        let row = count(dw.min.x, dw.max.x, c.x_sampling) * c.pixel_type.size();
        // (a row before the first, where a chunk between samples is pointed)
        let rows = count(dw.min.y, dw.max.y, c.y_sampling) + 1;
        bufs.push(vec![before; row * rows]);
        let size = c.pixel_type.size() as i64;
        let mut s = Slice::new(c.pixel_type, i, row, dw.min, size, row as i64);
        (s.x_sampling, s.y_sampling) = (c.x_sampling, c.y_sampling);
        s.fill_value = 1.0;
        slices.push((c.name.clone(), s));
    }
    let mut fb = FrameBuffer::new();
    for b in &mut bufs {
        fb.add_bytes(b);
    }
    for (name, s) in slices {
        fb.insert(name, s).unwrap();
    }
    let r = read(&mut fb);
    drop(fb);
    (r, bufs)
}

fn report(part: &InputPart<'_>) -> (openexr::Result<ReadReport>, Vec<Vec<u8>>) {
    let dw = part.header().data_window();
    planes(part, 0xCD, |fb| {
        part.read_pixels_report(fb, dw.min.y, dw.max.y)
    })
}

fn open(bytes: Vec<u8>, threads: Threads) -> MultiPartInputFile {
    let options = ReadOptions::new()
        .threads(threads)
        .reconstruct_chunk_table(false);
    options.open_bytes("m", bytes).unwrap()
}

#[test]
fn a_bad_chunk_costs_its_own_pixels_only() {
    for c in ALL {
        for w in wholes(c) {
            let good = open(w.bytes.clone(), Threads::Serial);
            for (p, places) in w.parts.iter().enumerate() {
                let part = good.part(p).unwrap();
                let dw = part.header().data_window();
                let (r, whole) = planes(&part, 0xCD, |fb| part.read_pixels(fb, dw.min.y, dw.max.y));
                r.unwrap();
                let (r, same) = report(&part);
                assert!(r.unwrap().is_complete(), "{}", w.name);
                assert!(whole == same, "{}", w.name);
                // a refused chunk (its first coordinate) and one with no offset
                let mut bytes = w.bytes.clone();
                let coordinate = usize::from(w.parts.len() > 1) * 4;
                bytes[places[0].offset + coordinate] ^= 0x40;
                bytes[places[2].entry..places[2].entry + 8].fill(0);
                let mut seen = Vec::new();
                for threads in [Threads::Serial, Threads::Count(3)] {
                    let bad = open(bytes.clone(), threads);
                    let (r, bufs) = report(&bad.part(p).unwrap());
                    let r = r.unwrap();
                    let failed: Vec<usize> = r.failed().map(|c| c.index).collect();
                    assert_eq!(failed, [0, 2], "{}", w.name);
                    let ChunkState::Refused(e) = &r.chunks[0].state else {
                        panic!("{}: {:?}", w.name, r.chunks[0]);
                    };
                    assert_eq!(e.code(), ErrorCode::BadChunkLeader.code());
                    assert_eq!(r.chunks[2].state, ChunkState::Missing);
                    // the other chunks' samples are the whole file's, these the fill value
                    for (c, (got, want)) in
                        part.header().channels().iter().zip(bufs.iter().zip(&whole))
                    {
                        let size = c.pixel_type.size();
                        let fill = match size {
                            2 => openexr::half::from_f32(1.0).to_ne_bytes().to_vec(),
                            _ if c.pixel_type == openexr::PixelType::Float => {
                                1f32.to_ne_bytes().to_vec()
                            }
                            _ => 1u32.to_ne_bytes().to_vec(),
                        };
                        let xs: Vec<i32> = (dw.min.x..=dw.max.x)
                            .filter(|x| x % c.x_sampling == 0)
                            .collect();
                        let ys = (dw.min.y..=dw.max.y).filter(|y| y % c.y_sampling == 0);
                        for (row, y) in ys.enumerate() {
                            for (col, &x) in xs.iter().enumerate() {
                                let at = ((row + 1) * xs.len() + col) * size;
                                let bad = r.failed().any(|c| {
                                    let w = c.window;
                                    (w.min.x..=w.max.x).contains(&x)
                                        && (w.min.y..=w.max.y).contains(&y)
                                });
                                let want = if bad { &fill } else { &want[at..at + size] };
                                assert_eq!(&got[at..at + size], want, "{} {x} {y}", w.name);
                            }
                        }
                        assert!(got[..xs.len() * size].iter().all(|&b| b == 0xCD));
                    }
                    seen.push((r, bufs));
                }
                assert!(seen[0] == seen[1], "{}: threads differ", w.name);
            }
        }
    }
}

/// A file whose storage can be made to fail from some offset on.
struct Share {
    file: Cursor<Vec<u8>>,
    down: Arc<AtomicBool>,
    from: Arc<AtomicU64>,
}

impl Read for Share {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let end = self.file.position() + buf.len() as u64;
        if self.down.load(Ordering::Relaxed) && end > self.from.load(Ordering::Relaxed) {
            return Err(io::Error::other("the share is gone"));
        }
        self.file.read(buf)
    }
}

impl Seek for Share {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.file.seek(to)
    }
}

/// `w`, whose storage fails from byte `from` on once opened.
fn failing(w: &Whole, from: usize, threads: Threads) -> MultiPartInputFile {
    let down = Arc::new(AtomicBool::new(false));
    let share = Share {
        file: Cursor::new(w.bytes.clone()),
        down: down.clone(),
        from: Arc::new(AtomicU64::new(from as u64)),
    };
    let options = ReadOptions::new().threads(threads);
    let file = options.open_reader("share", share).unwrap();
    down.store(true, Ordering::Relaxed);
    file
}

#[test]
fn a_storage_that_fails_is_an_error_not_a_bad_chunk() {
    for c in [
        Compression::None,
        Compression::Zip,
        Compression::Dwaa,
        Compression::Htj2k32,
    ] {
        for w in wholes(c) {
            for threads in [Threads::Serial, Threads::Count(3)] {
                // (of level 0, which is what is read: 3 by 2 tiles)
                let last = match w.name.ends_with(".tiled") {
                    true => w.parts[0][5],
                    false => *w.parts[0].last().unwrap(),
                };
                // at the chunk table, a chunk's leader, and its data
                for from in [w.parts[0][0].entry, last.offset, last.offset + last.lead] {
                    let file = failing(&w, from, threads);
                    let part = file.part(0).unwrap();
                    for again in 0..2 {
                        let e = report(&part).0.unwrap_err();
                        assert_eq!(e.code(), ErrorCode::ReadIo.code(), "{} {e}", w.name);
                        assert!(e.message().contains("the share is gone"), "{again}: {e}");
                    }
                }
            }
        }
    }
}

#[test]
fn a_file_that_ends_is_missing_chunks_whatever_reads_it() {
    for c in [Compression::None, Compression::Zips, Compression::Dwab] {
        for w in wholes(c) {
            let last = w.parts[0].last().unwrap();
            let cut = w.bytes[..last.offset + last.lead + 3].to_vec();
            for file in [
                ReadOptions::new().open_bytes("m", cut.clone()).unwrap(),
                ReadOptions::new()
                    .open_reader("m", Cursor::new(cut))
                    .unwrap(),
            ] {
                let part = file.part(0).unwrap();
                if part.header().storage() == Storage::Tiled {
                    // the last chunk is the smallest level's one tile
                    let l = part.num_levels().unwrap().0 - 1;
                    let mut fb = FrameBuffer::new();
                    let r = part
                        .read_tiles_report(&mut fb, (0, 0), (0, 0), (l, l))
                        .unwrap();
                    assert_eq!(r.chunks[0].state, ChunkState::Missing);
                    assert_eq!(r.chunks[0].index, w.parts[0].len() - 1);
                    assert_eq!(r.chunks[0].level, (l, l));
                    continue;
                }
                let r = report(&part).0.unwrap();
                let failed: Vec<_> = r.failed().collect();
                assert_eq!(failed.len(), 1, "{}", w.name);
                assert_eq!(failed[0].index, w.parts[0].len() - 1);
                assert_eq!(failed[0].state, ChunkState::Missing);
            }
        }
    }
}

#[test]
fn a_read_that_cannot_be_made_is_an_error() {
    let w = &wholes(Compression::Zip)[0];
    let file = open(w.bytes.clone(), Threads::Serial);
    let part = file.part(0).unwrap();
    let dw = part.header().data_window();
    let mut fb = FrameBuffer::new();
    assert!(
        part.read_pixels_report(&mut fb, dw.min.y - 1, dw.max.y)
            .is_err()
    );
    assert!(
        part.read_tiles_report(&mut fb, (0, 0), (0, 0), (0, 0))
            .is_err()
    );
    // a slice that does not fit, with a chunk that could not be read either
    let mut short = vec![0u16; 5];
    let mut fb = FrameBuffer::new();
    let b = fb.add_buffer(&mut short);
    let s = Slice::new(openexr::PixelType::Half, b, 0, dw.min, 2, 2);
    fb.insert("R", s).unwrap();
    assert!(
        part.read_pixels_report(&mut fb, dw.min.y, dw.max.y)
            .is_err()
    );
    // no channels: the chunks are still read
    let r = part
        .read_pixels_report(&mut FrameBuffer::new(), dw.min.y, dw.max.y)
        .unwrap();
    assert!(r.is_complete());
    assert_eq!(r.chunks.len(), w.parts[0].len());
}

/// A DWA chunk whose unknown data, wanted whole, inflates to more than its size: Core refuses
/// it (as its stages do here, asked for no channel), and so must a read of every channel.
#[test]
fn a_dwa_chunk_with_too_much_data_is_refused() {
    let w = wholes(Compression::Dwaa)
        .into_iter()
        .find(|w| w.name.ends_with(".tiled"))
        .unwrap();
    let c = w.parts[0][0];
    let mut refused = 0;
    for at in (c.offset + c.lead + 120..c.end - 16).step_by(48) {
        let mut bytes = w.bytes.clone();
        bytes[at..at + 16].fill(0xff);
        let path = std::env::temp_dir().join(format!("openexr_rs_dwa_{}.exr", std::process::id()));
        std::fs::write(&path, &bytes).unwrap();
        let quiet = openexr_core::Initializer {
            error_handler: Some(Arc::new(|_| {})),
            ..Default::default()
        };
        let ctx = openexr_core::Context::start_read(path.to_str(), Some(quiet)).unwrap();
        let info = ctx.read_tile_chunk_info(0, 0, 0, 0, 0).unwrap();
        let mut d = ctx.decoding_initialize(0, &info).unwrap();
        ctx.decoding_choose_default_routines(0, &mut d).unwrap();
        let core = ctx.decoding_run(0, &mut d, &mut []).map_err(|e| e.code);
        drop(d);
        drop(ctx);
        std::fs::remove_file(&path).unwrap();
        let file = open(bytes, Threads::Serial);
        let part = file.part(0).unwrap();
        let read = planes(&part, 0, |fb| part.read_tile(fb, 0, 0, (0, 0))).0;
        assert_eq!(read.map_err(|e| e.code()), core, "damage at {at}");
        refused += usize::from(core.is_err());
    }
    assert!(refused > 0);
}
