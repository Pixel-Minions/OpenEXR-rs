// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! Fast tier: where the chunks are, and which bytes a read takes, against the bytes the reads
//! really ask a reader for; and the reader itself, called by several threads at once.

mod common;

use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use common::damage::{ALL, Whole, large, wholes};
use openexr::{
    ChunkFound, ChunkRanges, ChunkState, Compression, ErrorCode, FrameBuffer, InputPart,
    MultiPartInputFile, ReadAt, ReadOptions, Slice, Storage, Threads,
};

/// A file in memory that notes every range asked of it.
#[derive(Default)]
struct Noted {
    bytes: Vec<u8>,
    asked: Mutex<Vec<Range<u64>>>,
}

impl Noted {
    /// What was asked since the last call, in the file's order, what meets joined.
    fn take(&self) -> Vec<Range<u64>> {
        joined(std::mem::take(&mut self.asked.lock().unwrap()))
    }
}

impl ReadAt for Noted {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let asked = offset..offset + buf.len() as u64;
        self.asked.lock().unwrap().push(asked);
        self.bytes.read_at(buf, offset)
    }

    fn size(&self) -> io::Result<u64> {
        self.bytes.size()
    }
}

fn joined(mut all: Vec<Range<u64>>) -> Vec<Range<u64>> {
    all.sort_by_key(|r| (r.start, r.end));
    let mut out: Vec<Range<u64>> = Vec::new();
    for r in all {
        match out.last_mut() {
            Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
            _ => out.push(r),
        }
    }
    out
}

fn open(bytes: &[u8], threads: Threads) -> (Arc<Noted>, MultiPartInputFile) {
    let noted = Arc::new(Noted {
        bytes: bytes.to_vec(),
        ..Default::default()
    });
    let options = ReadOptions::new()
        .threads(threads)
        .reconstruct_chunk_table(false);
    let file = options.open_read_at("m", noted.clone()).unwrap();
    noted.take();
    (noted, file)
}

/// The chunk table and `chunks`' ranges.
fn announced(part: &InputPart<'_>, chunks: &[ChunkRanges]) -> Vec<Range<u64>> {
    let table = part.chunk_table_range().unwrap();
    let ranges = chunks.iter().flat_map(|c| c.ranges.iter().cloned());
    joined(std::iter::once(table).chain(ranges).collect())
}

/// Reads `names` over lines or tiles that cover rows `y1..=y2` of a level, into a plane each.
fn read_into(
    part: &InputPart<'_>,
    names: &[&str],
    level: (i32, i32),
    read: impl FnOnce(&mut FrameBuffer<'_>),
) {
    let h = part.header();
    let dw = h.data_window();
    let (w, rows) = match h.storage() {
        Storage::Tiled => part.level_size(level).unwrap(),
        _ => (dw.width() as i32, dw.height() as i32),
    };
    let mut bufs: Vec<Vec<u8>> = Vec::new();
    let mut slices = Vec::new();
    for (i, name) in names.iter().enumerate() {
        let c = h.channel(name).unwrap();
        let size = c.pixel_type.size();
        let row = (w as usize + 1) * size;
        bufs.push(vec![0; row * (rows as usize + 2)]);
        let mut s = Slice::new(c.pixel_type, i, row, dw.min, size as i64, row as i64);
        (s.x_sampling, s.y_sampling) = (c.x_sampling, c.y_sampling);
        slices.push((*name, s));
    }
    let mut fb = FrameBuffer::new();
    for b in &mut bufs {
        fb.add_bytes(b);
    }
    for (name, s) in slices {
        fb.insert(name, s).unwrap();
    }
    read(&mut fb);
}

/// All the channels, each channel alone, and the first with the last.
fn lists<'a>(part: &'a InputPart<'_>) -> Vec<Vec<&'a str>> {
    let all: Vec<&str> = part
        .header()
        .channels()
        .iter()
        .map(|c| std::str::from_utf8(&c.name).unwrap())
        .collect();
    let mut lists: Vec<Vec<&str>> = all.iter().map(|&c| vec![c]).collect();
    lists.push(vec![all[0], all[all.len() - 1]]);
    lists.push(all);
    lists
}

/// Checks every kind of read of `w`; how many chunks were read in parts.
fn check(w: &Whole) -> usize {
    let mut parted = 0;
    for p in 0..w.parts.len() {
        for threads in [Threads::Serial, Threads::Count(3)] {
            let (noted, file) = open(&w.bytes, threads);
            let part = file.part(p).unwrap();
            let h = part.header();
            let dw = h.data_window();
            let tiled = h.storage() == Storage::Tiled;
            let levels = match tiled {
                true => part.num_levels().unwrap().0,
                false => 1,
            };
            // the list costs the table once
            let mut places = Vec::new();
            for l in 0..levels {
                places.extend(part.chunks((l, l)).unwrap());
            }
            assert_eq!(noted.take(), [part.chunk_table_range().unwrap()]);
            assert_eq!(places.len(), w.parts[p].len(), "{}", w.name);
            for (i, (got, want)) in places.iter().zip(&w.parts[p]).enumerate() {
                assert_eq!(got.index, i, "{}", w.name);
                assert_eq!(got.found, ChunkFound::At(want.offset as u64), "{}", w.name);
                let reach = got.max_range(w.bytes.len() as u64).unwrap();
                assert!(reach.end >= want.end as u64, "{} {i}", w.name);
            }
            for names in lists(&part) {
                let mut same = |level, chunks: Vec<ChunkRanges>, read: &dyn Fn(&InputPart<'_>)| {
                    for c in &chunks {
                        assert_eq!(c.trouble, None);
                        assert_eq!(c.level, level);
                        let place = w.parts[p][c.index];
                        let whole = place.offset as u64..place.end as u64;
                        assert_eq!(c.ranges[0].start, whole.start, "{}", w.name);
                        if names.len() == h.channels().len() {
                            assert_eq!(c.ranges, [whole], "{}", w.name);
                        } else {
                            assert!(c.ranges.last().unwrap().end <= whole.end);
                            parted += usize::from(c.ranges != [whole]);
                        }
                    }
                    // (a file of its own: the table is read once)
                    let (noted, file) = open(&w.bytes, threads);
                    let part = file.part(p).unwrap();
                    read(&part);
                    let want = announced(&part, &chunks);
                    assert_eq!(noted.take(), want, "{} {names:?} {level:?}", w.name);
                };
                let (a, b) = (dw.min.y, dw.max.y);
                for (y1, y2) in [(a, b), (a + 20.min(b - a), b), (a + 1, a + 1), (b, a)] {
                    let chunks = part.read_pixels_ranges(&names, y1, y2).unwrap();
                    same((0, 0), chunks.clone(), &|part| {
                        read_into(part, &names, (0, 0), |fb| {
                            part.read_pixels(fb, y1, y2).unwrap()
                        });
                    });
                    same((0, 0), chunks, &|part| {
                        read_into(part, &names, (0, 0), |fb| {
                            assert!(part.read_pixels_report(fb, y1, y2).unwrap().is_complete())
                        });
                    });
                }
                for l in 0..if tiled { levels } else { 0 } {
                    let (nx, ny) = part.num_tiles((l, l)).unwrap();
                    for (dx, dy) in [((0, nx - 1), (0, ny - 1)), ((nx - 1, nx - 1), (0, 0))] {
                        let chunks = part.read_tiles_ranges(&names, dx, dy, (l, l)).unwrap();
                        same((l, l), chunks.clone(), &|part| {
                            read_into(part, &names, (l, l), |fb| {
                                part.read_tiles(fb, dx, dy, (l, l)).unwrap()
                            });
                        });
                        same((l, l), chunks, &|part| {
                            read_into(part, &names, (l, l), |fb| {
                                let r = part.read_tiles_report(fb, dx, dy, (l, l));
                                assert!(r.unwrap().is_complete())
                            });
                        });
                    }
                }
            }
        }
    }
    parted
}

#[test]
fn reads_ask_for_the_bytes_announced() {
    std::thread::scope(|s| {
        for c in ALL {
            s.spawn(move || {
                for w in wholes(c) {
                    assert_eq!(check(&w), 0, "{}: small chunks are read whole", w.name);
                }
                for w in large(c) {
                    let dwa = matches!(c, Compression::Dwaa | Compression::Dwab);
                    assert_eq!(check(&w) > 0, dwa, "{}", w.name);
                }
            });
        }
    });
}

/// A chunk's leader is read to know its size, and no more of it.
#[test]
fn announcing_costs_the_leaders() {
    for c in ALL {
        for w in wholes(c) {
            for (p, chunks) in w.parts.iter().enumerate() {
                let (noted, file) = open(&w.bytes, Threads::Count(2));
                let part = file.part(p).unwrap();
                let dw = part.header().data_window();
                let ranges = part.read_pixels_ranges(&["R"], dw.min.y, dw.max.y).unwrap();
                let leaders = ranges.iter().map(|r| {
                    let c = chunks[r.index];
                    c.offset as u64..(c.offset + c.lead) as u64
                });
                let table = part.chunk_table_range().unwrap();
                let want = joined(std::iter::once(table).chain(leaders).collect());
                assert_eq!(noted.take(), want, "{}", w.name);
            }
        }
    }
}

#[test]
fn chunks_that_cannot_be_read_say_why() {
    for c in [Compression::None, Compression::Zip, Compression::Dwaa] {
        for w in wholes(c) {
            for (p, places) in w.parts.iter().enumerate() {
                let n = places.len();
                let last = places[n - 1];
                let mut bytes = w.bytes.clone();
                bytes[places[0].offset + last.lead - 8] ^= 0x40; // a coordinate
                bytes[places[1].entry..places[1].entry + 8].fill(0);
                bytes[places[2].entry..places[2].entry + 8]
                    .copy_from_slice(&(w.bytes.len() as u64).to_le_bytes());
                let (_, file) = open(&bytes, Threads::Serial);
                let part = file.part(p).unwrap();
                let found: Vec<_> = part.chunks((0, 0)).unwrap()[..3]
                    .iter()
                    .map(|c| c.found)
                    .collect();
                let at = ChunkFound::At(places[0].offset as u64);
                assert_eq!(found, [at, ChunkFound::Missing, ChunkFound::Missing]);
                let dw = part.header().data_window();
                let ranges = part.read_pixels_ranges(&["R"], dw.min.y, dw.max.y).unwrap();
                read_into(&part, &[], (0, 0), |fb| {
                    let report = part.read_pixels_report(fb, dw.min.y, dw.max.y).unwrap();
                    assert_eq!(report.chunks.len(), ranges.len());
                    for (r, c) in ranges.iter().zip(&report.chunks) {
                        assert_eq!((r.index, r.window), (c.index, c.window));
                        match &r.trouble {
                            None => assert_eq!(c.state, ChunkState::Decoded),
                            Some(t) => {
                                assert_eq!(*t, c.state, "{}", w.name);
                                assert!(r.ranges.is_empty());
                            }
                        }
                    }
                    assert_eq!(report.failed().count(), 3);
                });
            }
        }
    }
}

/// A reader whose reads wait, once told to, until two that read chunks' data are inside at the
/// same moment.
struct Meeting {
    bytes: Vec<u8>,
    on: AtomicBool,
    inside: Mutex<u32>,
    came: Condvar,
    met: AtomicU32,
}

impl ReadAt for Meeting {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        // (the leaders, which `read_pixels` reads one after another, are 24 bytes at most)
        if buf.len() > 24 && self.on.load(Ordering::SeqCst) {
            let mut inside = self.inside.lock().unwrap();
            *inside += 1;
            self.came.notify_all();
            let met = |n: &mut u32| *n < 2 && self.met.load(Ordering::SeqCst) == 0;
            let wait = Duration::from_secs(20);
            inside = self.came.wait_timeout_while(inside, wait, met).unwrap().0;
            if *inside >= 2 {
                self.met.store(*inside, Ordering::SeqCst);
                self.on.store(false, Ordering::SeqCst);
            }
            *inside -= 1;
        }
        self.bytes.read_at(buf, offset)
    }

    fn size(&self) -> io::Result<u64> {
        self.bytes.size()
    }
}

#[test]
fn two_threads_are_inside_the_reader_at_once() {
    for w in [&wholes(Compression::Zip)[0], &wholes(Compression::Piz)[1]] {
        let reader = Arc::new(Meeting {
            bytes: w.bytes.clone(),
            on: AtomicBool::new(false),
            inside: Mutex::new(0),
            came: Condvar::new(),
            met: AtomicU32::new(0),
        });
        let file = ReadOptions::new()
            .threads(Threads::Count(2))
            .open_read_at("m", reader.clone())
            .unwrap();
        let part = file.part(0).unwrap();
        part.chunks((0, 0)).unwrap(); // the table, which one thread reads
        reader.on.store(true, Ordering::SeqCst);
        let dw = part.header().data_window();
        read_into(&part, &["R"], (0, 0), |fb| {
            part.read_pixels(fb, dw.min.y, dw.max.y).unwrap()
        });
        assert_eq!(reader.met.load(Ordering::SeqCst), 2, "{}", w.name);
    }
}

/// A reader that gives a few bytes at a time, is interrupted, and may fail.
struct Slow {
    bytes: Vec<u8>,
    calls: AtomicU32,
    down: AtomicBool,
}

impl ReadAt for Slow {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        if self.down.load(Ordering::Relaxed) {
            return Err(io::Error::other("the share is gone"));
        }
        if self.calls.fetch_add(1, Ordering::Relaxed).is_multiple_of(3) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let n = buf.len().min(7);
        self.bytes.read_at(&mut buf[..n], offset)
    }

    fn size(&self) -> io::Result<u64> {
        self.bytes.size()
    }
}

#[test]
fn a_reader_that_gives_little_or_fails() {
    for w in wholes(Compression::Zips) {
        let slow = Arc::new(Slow {
            bytes: w.bytes.clone(),
            calls: AtomicU32::new(0),
            down: AtomicBool::new(false),
        });
        let file = ReadOptions::new().open_read_at("m", slow.clone()).unwrap();
        for p in 0..file.parts() {
            let part = file.part(p).unwrap();
            let dw = part.header().data_window();
            let all = part.read_pixels_ranges(&["R"], dw.min.y, dw.max.y).unwrap();
            assert!(all.iter().all(|c| c.trouble.is_none()));
            read_into(&part, &[], (0, 0), |fb| {
                part.read_pixels(fb, dw.min.y, dw.max.y).unwrap()
            });
        }
        slow.down.store(true, Ordering::Relaxed);
        let part = file.part(0).unwrap();
        let y = part.header().data_window().min.y;
        let e = part.read_pixels_ranges(&["R"], y, y).unwrap_err();
        assert_eq!(e.code(), ErrorCode::ReadIo.code());
        assert!(e.message().contains("the share is gone"), "{e}");
    }
    // a size that cannot be had is no file
    struct Lost;
    impl ReadAt for Lost {
        fn read_at(&self, _: &mut [u8], _: u64) -> io::Result<usize> {
            unreachable!("nothing to read")
        }
        fn size(&self) -> io::Result<u64> {
            Err(io::Error::other("no such share"))
        }
    }
    let e = ReadOptions::new().open_read_at("m", Lost).err().unwrap();
    assert_eq!(e.code(), ErrorCode::FileAccess.code());
    assert!(e.message().contains("no such share"), "{e}");
}

/// A file on disk, by the standard library's own reads at a place.
#[test]
fn a_file_is_a_reader() {
    let w = &wholes(Compression::Rle)[1];
    let path = std::env::temp_dir().join(format!("openexr_rs_read_at_{}.exr", std::process::id()));
    std::fs::write(&path, &w.bytes).unwrap();
    let file = ReadOptions::new()
        .open_read_at("m", std::fs::File::open(&path).unwrap())
        .unwrap();
    let part = file.part(0).unwrap();
    let dw = part.header().data_window();
    read_into(&part, &["R"], (0, 0), |fb| {
        part.read_pixels(fb, dw.min.y, dw.max.y).unwrap()
    });
    drop(file);
    std::fs::remove_file(&path).unwrap();
}
