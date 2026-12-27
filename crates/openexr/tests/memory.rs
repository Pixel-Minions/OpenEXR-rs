// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! Fast tier: what a read is said to hold in memory against what an allocator counts, in every
//! compression, on one thread and several; and headers whose sizes overflow.

mod common;

use common::damage::{ALL, Whole, large, wholes};
use openexr::{
    ErrorCode, FrameBuffer, InputPart, MultiPartInputFile, ReadOptions, Slice, Storage, Threads,
};
use openexr_testkit::alloc::{Counting, peak_of};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn open(bytes: &[u8], threads: usize) -> openexr::Result<MultiPartInputFile> {
    let options = ReadOptions::new().threads(Threads::Count(threads));
    options.open_bytes("m", bytes.to_vec())
}

/// The peak of `read` into a plane for each of `names`, made before it.
fn peak(
    part: &InputPart<'_>,
    names: &[Vec<u8>],
    level: (i32, i32),
    read: impl FnOnce(&mut FrameBuffer<'_>),
) -> u64 {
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
        slices.push((name, s));
    }
    let mut fb = FrameBuffer::new();
    for b in &mut bufs {
        fb.add_bytes(b);
    }
    for (name, s) in slices {
        fb.insert(name, s).unwrap();
    }
    peak_of(|| read(&mut fb)).0 as u64
}

/// Reads `w` in several ways, each within what it was said to hold.
fn check(w: &Whole, bytes: &[u8], threads: usize) {
    let within = |what: &str, got: u64, said: u64| {
        assert!(got <= said, "{} {what}: {got} of {said}", w.name);
    };
    for p in 0..w.parts.len() {
        let Ok(file) = open(bytes, threads) else {
            continue;
        };
        let part = file.part(p).unwrap();
        let dw = part.header().data_window();
        let all: Vec<Vec<u8>> = part
            .header()
            .channels()
            .iter()
            .map(|c| c.name.clone())
            .collect();
        let (a, b) = (dw.min.y, dw.max.y);
        for names in [&all[..], &all[..1]] {
            for (y1, y2) in [(a, b), (a + 1, b), (a + 2, a + 2)] {
                let said = part.read_pixels_memory(names, y1, y2, threads).unwrap();
                assert!(said.packed + said.per_thread <= said.total);
                let got = peak(&part, names, (0, 0), |fb| {
                    let _ = part.read_pixels(fb, y1, y2);
                });
                within("lines", got, said.total);
                let got = peak(&part, names, (0, 0), |fb| {
                    let _ = part.read_pixels_report(fb, y1, y2);
                });
                within("lines, each told", got, said.total);
            }
            if part.header().storage() != Storage::Tiled {
                continue;
            }
            for l in 0..2 {
                let (nx, ny) = part.num_tiles((l, l)).unwrap();
                let (dx, dy) = ((0, nx - 1), (0, ny - 1));
                let said = part.read_tiles_memory(names, dx, dy, (l, l), threads);
                let got = peak(&part, names, (l, l), |fb| {
                    let _ = part.read_tiles_report(fb, dx, dy, (l, l));
                });
                within("tiles", got, said.unwrap().total);
            }
        }
    }
}

/// One test: the allocator counts every thread's.
#[test]
fn reads_hold_no_more_than_they_are_said_to() {
    for (i, c) in ALL.into_iter().enumerate() {
        let (small, large) = (wholes(c), large(c));
        // threads of its own, which kept nothing from other reads: this one, then a pool; the
        // largest read first, which so holds the most
        for threads in [1, 2 + i] {
            std::thread::scope(|s| {
                s.spawn(|| {
                    let w = &large[0];
                    let file = open(&w.bytes, threads).unwrap();
                    let part = file.part(0).unwrap();
                    let dw = part.header().data_window();
                    let all = part.header().channels().iter().map(|c| c.name.clone());
                    let all: Vec<Vec<u8>> = all.collect();
                    let (a, b) = (dw.min.y, dw.max.y);
                    let said = part.read_pixels_memory(&all, a, b, threads).unwrap().total;
                    let got = peak(&part, &all, (0, 0), |fb| {
                        part.read_pixels(fb, a, b).unwrap()
                    });
                    let ratio = said as f64 / got as f64;
                    println!("{c:?}, {threads} threads: said {said}, held {got}: {ratio:.1}");
                    assert!(got <= said, "{} {threads} threads: {got} of {said}", w.name);
                    for w in large.iter().chain(&small) {
                        check(w, &w.bytes, threads);
                    }
                });
            });
        }
        // damaged: every chunk's data, and their first bytes
        for w in small.iter().chain(&large) {
            let mut bytes = w.bytes.clone();
            for (i, place) in w.parts.iter().flatten().enumerate() {
                let data = &mut bytes[place.offset + place.lead..place.end];
                let at = if i % 2 == 0 { 0 } else { data.len() / 2 };
                let n = data.len().min(at + 16);
                data[at..n].iter_mut().for_each(|b| *b = !*b);
            }
            std::thread::scope(|s| {
                s.spawn(|| check(w, &bytes, 1));
            });
        }
    }
    hostile_headers();
}

/// Sizes at and past the ends of 32 bits: a large number, or an error.
fn hostile_headers() {
    let set = |bytes: &mut [u8], name: &[u8], at: usize, v: u32| {
        let i = bytes.windows(name.len()).position(|w| w == name).unwrap() + name.len() + 4;
        bytes[i + at..i + at + 4].copy_from_slice(&v.to_le_bytes());
    };
    let sizes = [
        0,
        1,
        0x3fff_fffe,
        0x3fff_ffff,
        0x7fff_fffe,
        0x7fff_ffff,
        0x8000_0000,
        !0,
    ];
    let (mut opened, mut most) = (0, 0);
    for c in ALL {
        for w in wholes(c) {
            for v in sizes {
                for field in 0..6 {
                    let mut bytes = w.bytes.clone();
                    let tiled = w.name.ends_with("tiled");
                    match field {
                        0..4 => set(&mut bytes, b"dataWindow\0box2i\0", 4 * field, v),
                        4 => {
                            set(&mut bytes, b"dataWindow\0box2i\0", 8, v);
                            set(&mut bytes, b"dataWindow\0box2i\0", 12, v);
                        }
                        _ if tiled => {
                            set(&mut bytes, b"tiles\0tiledesc\0", 0, v);
                            set(&mut bytes, b"tiles\0tiledesc\0", 4, v);
                            set(&mut bytes, b"dataWindow\0box2i\0", 8, v & 0x7fff_ffff);
                        }
                        _ => continue,
                    }
                    let Ok(file) = open(&bytes, 1) else {
                        continue;
                    };
                    opened += 1;
                    for p in 0..file.parts() {
                        let part = file.part(p).unwrap();
                        let dw = part.header().data_window();
                        let ends = (dw.min.y, dw.max.y);
                        for threads in [1, 12, usize::MAX] {
                            match part.read_pixels_memory(&["R"], ends.0, ends.1, threads) {
                                Ok(m) => {
                                    assert!(m.packed.saturating_add(m.per_thread) <= m.total);
                                    most = m.total.max(most);
                                }
                                Err(e) => assert_ne!(e.code(), ErrorCode::Success.code()),
                            }
                            let d = (0, i32::MAX);
                            let _ = part.read_tiles_memory(&["R"], d, d, (0, 0), threads);
                        }
                    }
                }
            }
        }
    }
    assert!(opened > 100, "{opened} opened");
    assert!(most > 1 << 40, "{most}");
}
