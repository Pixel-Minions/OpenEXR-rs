// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! Fast tier: a caller's reader that has its bytes in memory (`ReadAt::bytes_at`), all of them
//! or some, against one that only copies them: the same pixels and the same errors, for whole
//! files and damaged ones; and `read_at` is asked for what is not in memory, and only for that.

mod common;

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::damage::{ALL, damages, large, wholes};
use common::files::same_ways;
use openexr::{Compression, Image, ReadAt, ReadOptions, Threads};

/// What a [`Store`] has in memory.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Has {
    Nothing,
    All,
    /// Blocks of this many bytes, every other one, as a cache may.
    Blocks(usize),
    /// Everything, but it gives a byte less than it is asked for.
    Short,
}

/// A caller's file: its bytes, what is in memory, the place that cannot be read, and what it was
/// asked for.
struct Store {
    bytes: Arc<Vec<u8>>,
    has: Has,
    broken: Option<u64>,
    copied: Arc<AtomicUsize>,
    lent: Arc<AtomicUsize>,
}

impl Store {
    fn new(bytes: &Arc<Vec<u8>>, has: Has) -> Store {
        Store {
            bytes: bytes.clone(),
            has,
            broken: None,
            copied: Arc::default(),
            lent: Arc::default(),
        }
    }
}

impl ReadAt for Store {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let end = offset + buf.len() as u64;
        if self.broken.is_some_and(|b| offset <= b && b < end) {
            return Err(io::Error::other("the store lost it"));
        }
        self.copied.fetch_add(1, Ordering::Relaxed);
        self.bytes.read_at(buf, offset)
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.bytes.len() as u64)
    }

    fn bytes_at(&self, offset: u64, len: usize) -> Option<&[u8]> {
        let bytes = self.bytes.bytes_at(offset, len)?;
        let (from, last) = (offset as usize, offset as usize + len.max(1) - 1);
        let bytes = match self.has {
            Has::Nothing => return None,
            Has::All => bytes,
            Has::Blocks(n) if from / n == last / n && (from / n).is_multiple_of(2) => bytes,
            Has::Blocks(_) => return None,
            Has::Short => &bytes[..len - 1],
        };
        self.lent.fetch_add(1, Ordering::Relaxed);
        Some(bytes)
    }
}

const SOME: [Has; 3] = [Has::All, Has::Blocks(3000), Has::Short];

#[test]
fn bytes_in_memory_read_as_copied_ones() {
    let open = |bytes: &Arc<Vec<u8>>, has| {
        let bytes = bytes.clone();
        move |o: ReadOptions| o.open_read_at("m", Store::new(&bytes, has))
    };
    let one = |i: usize, c| {
        let (mut good, mut refused) = (0, 0);
        for w in [wholes(c), large(c)].concat() {
            let bytes = Arc::new(w.bytes.clone());
            for has in SOME {
                let what = format!("{} {has:?}", w.name);
                good += same_ways(&what, open(&bytes, Has::Nothing), open(&bytes, has)).0;
            }
        }
        for w in wholes(c) {
            for (n, d) in (damages(&w).into_iter().skip(i % 31).step_by(31)).enumerate() {
                let bytes = Arc::new(d.bytes);
                let has = SOME[n % 2];
                let what = format!("{} {has:?}", d.name);
                let (g, r) = same_ways(&what, open(&bytes, Has::Nothing), open(&bytes, has));
                (good, refused) = (good + g, refused + r);
            }
        }
        (good, refused)
    };
    let (good, refused) = std::thread::scope(|s| {
        let ones: Vec<_> = (0..4)
            .map(|t| {
                let some = ALL.into_iter().enumerate().skip(t).step_by(4);
                s.spawn(move || some.map(|(i, c)| one(i, c)).collect::<Vec<_>>())
            })
            .collect();
        let all = ones
            .into_iter()
            .flat_map(|t| t.join().expect("reads alike"));
        all.fold((0, 0), |(a, b), (g, r)| (a + g, b + r))
    });
    assert!(good > 1000 && refused > 300, "{good} {refused}");
}

/// No compressed chunk in memory is copied, and none is asked for that is not there.
#[test]
fn only_what_is_not_in_memory_is_copied() {
    for c in ALL {
        for w in large(c) {
            let bytes = Arc::new(w.bytes.clone());
            let counts = |has| {
                let store = Store::new(&bytes, has);
                let (copied, lent) = (store.copied.clone(), store.lent.clone());
                let options = ReadOptions::new().threads(Threads::Serial);
                let file = options.open_read_at("m", store).unwrap();
                copied.store(0, Ordering::Relaxed);
                assert!(!Image::from_file(&file).unwrap().parts.is_empty());
                (copied.load(Ordering::Relaxed), lent.load(Ordering::Relaxed))
            };
            let (nothing, all) = (counts(Has::Nothing), counts(Has::All));
            assert_eq!(nothing.1, 0);
            // (an image is a part's first level: 3 by 2 tiles of the tiled one)
            if c == Compression::None {
                assert_eq!(all, nothing, "{}: not lent", w.name);
                continue;
            }
            let chunks = if w.name.ends_with("tiled") {
                6
            } else {
                w.parts[0].len()
            };
            assert!(all.1 >= chunks, "{}: {all:?} of {chunks}", w.name);
            // (the chunks' leaders are still read)
            assert!(
                all.0 + chunks <= nothing.0,
                "{}: {all:?} {nothing:?}",
                w.name
            );
        }
    }
}

/// A chunk that is not in memory and cannot be read gives `read_at`'s error, as it does without
/// `bytes_at`; the same chunk in memory is read, if it is compressed.
#[test]
fn a_reader_that_fails_is_only_asked_for_the_rest() {
    for c in ALL {
        let w = &large(c)[0];
        let bytes = Arc::new(w.bytes.clone());
        // (far from the header, which is read in blocks)
        let place = *w.parts[0].last().unwrap();
        let read = |has| {
            let mut store = Store::new(&bytes, has);
            store.broken = Some((place.end - 1) as u64);
            let options = ReadOptions::new().threads(Threads::Serial);
            let file = options.open_read_at("m", store).unwrap();
            Image::from_file(&file).map(|_| ())
        };
        let want = read(Has::Nothing).unwrap_err();
        // (one block from the file's start on, which ends in the chunk)
        let got = read(Has::Blocks(place.end - 1)).unwrap_err();
        assert_eq!(
            (want.code(), want.to_string()),
            (got.code(), got.to_string())
        );
        assert_eq!(read(Has::All).is_ok(), c != Compression::None, "{}", w.name);
    }
}
