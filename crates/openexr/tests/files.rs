// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! Fast tier: files on disk, read ahead, against their bytes in memory: whole ones, with their
//! chunks in any order, and some of each compression's damaged ones (every one in the heavy
//! tier, `heavy_files.rs`); and an image read into again.

mod common;

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::damage::{ALL, damages, large, wholes};
use common::files::{Dir, leaders_come_first, reordered, same_reads};
use openexr::{Compression, Image, Pixels, ReadAt, ReadOptions, Threads};

/// `one` of each compression, given its number, on threads; the sums of what they count.
fn each(one: impl Fn(usize, Compression) -> (usize, usize) + Sync) -> (usize, usize) {
    let next = AtomicUsize::new(0);
    let sum = (AtomicUsize::new(0), AtomicUsize::new(0));
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                while let i = next.fetch_add(1, Ordering::Relaxed)
                    && let Some(&c) = ALL.get(i)
                {
                    let (good, refused) = one(i, c);
                    sum.0.fetch_add(good, Ordering::Relaxed);
                    sum.1.fetch_add(refused, Ordering::Relaxed);
                }
            });
        }
    });
    (sum.0.into_inner(), sum.1.into_inner())
}

#[test]
fn a_file_reads_as_its_bytes() {
    let (good, refused) = each(|_, c| {
        let dir = Dir::new(&format!("files-{c:?}"));
        let path = dir.path("f.exr");
        let mut n = 0;
        for w in [wholes(c), large(c)].concat() {
            let backwards = reordered(&w, |o| o.reverse());
            let mixed = reordered(&w, |o| o.sort_by_key(|i| (i * 7919 % 31, *i)));
            for (how, bytes) in [("as is", &w.bytes), ("back", &backwards), ("mixed", &mixed)] {
                std::fs::write(&path, bytes).unwrap();
                n += same_reads(&format!("{} {how}", w.name), &path, bytes).0;
            }
        }
        (n, 0)
    });
    assert!(good > 1000 && refused == 0, "{good}");
}

#[test]
fn a_damaged_file_reads_as_its_bytes() {
    let (good, refused) = each(|i, c| {
        let dir = Dir::new(&format!("damaged-{c:?}"));
        let path = dir.path("f.exr");
        let (mut good, mut refused) = (0, 0);
        for w in wholes(c) {
            for d in damages(&w).into_iter().skip(i % 29).step_by(29) {
                std::fs::write(&path, &d.bytes).unwrap();
                let (g, r) = same_reads(&d.name, &path, &d.bytes);
                (good, refused) = (good + g, refused + r);
            }
            if w.name.ends_with("scan") {
                leaders_come_first(&w, &path);
            }
        }
        (good, refused)
    });
    assert!(good > 500 && refused > 300, "{good} {refused}");
}

/// Bytes that count the reads of them.
struct Counted(Vec<u8>, Arc<AtomicUsize>);

impl ReadAt for Counted {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.1.fetch_add(1, Ordering::Relaxed);
        self.0.read_at(buf, offset)
    }

    fn size(&self) -> io::Result<u64> {
        self.0.size()
    }
}

/// An uncompressed chunk is asked for once, not a channel's line at a time: its leader, then
/// its data.
#[test]
fn an_uncompressed_chunk_is_read_at_once() {
    for w in [wholes(Compression::None), large(Compression::None)].concat() {
        let count = Arc::new(AtomicUsize::new(0));
        let from = Counted(w.bytes.clone(), count.clone());
        let file = ReadOptions::new().open_read_at("m", from).unwrap();
        count.store(0, Ordering::Relaxed);
        let image = Image::from_file(&file).unwrap();
        assert!(!image.parts.is_empty());
        let reads = count.load(Ordering::Relaxed);
        // (each part's table, and its first leader read once more)
        let chunks: usize = w.parts.iter().map(Vec::len).sum();
        assert!(reads <= 2 * (chunks + w.parts.len()), "{}: {reads}", w.name);
    }
}

/// An image read into again is what a new one is, whatever it held, in the same memory.
#[test]
fn an_image_is_read_into_again() {
    let upstream = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../upstream/openexr/src/test/"
    );
    let open = |bytes: Vec<u8>| {
        let options = ReadOptions::new().threads(Threads::Count(3));
        options.open_bytes("m", bytes).unwrap()
    };
    let mut files = Vec::new();
    for c in [Compression::Zip, Compression::None, Compression::Piz] {
        for w in [wholes(c), large(c)].concat() {
            files.push(open(w.bytes));
        }
    }
    for name in [
        "OpenEXRTest/v1.7.test.interleaved.exr",
        "OpenEXRTest/v1.7.test.tiled.exr",
        "bin/test_images/42.deep.exr",
        "bin/test_images/objectid.deep.exr",
    ] {
        files.push(open(std::fs::read(format!("{upstream}{name}")).unwrap()));
    }
    let mut image = Image { parts: Vec::new() };
    for f in files.iter().chain(files.iter().rev()) {
        image.read_from(f).unwrap();
        assert!(image == Image::from_file(f).unwrap());
        // (what it holds next must not show)
        for ch in image.parts.iter_mut().flat_map(|p| &mut p.channels) {
            match &mut ch.pixels {
                Pixels::Half(v) => v.fill(0x7e55),
                Pixels::Float(v) => v.fill(-7.5),
                Pixels::Uint(v) => v.fill(!0),
            }
        }
    }

    let places = |i: &Image| -> Vec<*const u8> {
        let channels = i.parts.iter().flat_map(|p| &p.channels);
        let mut all: Vec<_> = channels.map(|c| c.pixels.as_bytes().as_ptr()).collect();
        all.sort();
        all
    };
    let before = places(&image);
    image.read_from(&files[0]).unwrap();
    assert_eq!(before, places(&image));

    // a file that cannot be read leaves nothing of the one before
    let mut cut = wholes(Compression::Zip).swap_remove(0);
    cut.bytes.truncate(cut.parts[0][1].offset);
    assert!(image.read_from(&open(cut.bytes)).is_err());
    assert!(image.parts.is_empty());
}
