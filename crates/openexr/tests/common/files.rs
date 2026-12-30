// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! Files on disk, which are read ahead (`openexr_core::read_ahead`), against the same bytes in
//! memory, which are not: every read gives the same, and the same errors.

use std::path::{Path, PathBuf};

use openexr::{ErrorCode, FrameBuffer, InputPart, MultiPartInputFile, ReadOptions, Slice, Threads};

use super::damage::Whole;

/// A directory of this test's own, gone when dropped.
pub(crate) struct Dir(PathBuf);

impl Dir {
    pub(crate) fn new(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("openexr-rs-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `w` with its chunks in another order in the file: `order` of the places of all of them.
pub(crate) fn reordered(w: &Whole, order: impl Fn(&mut Vec<usize>)) -> Vec<u8> {
    let mut places: Vec<_> = w.parts.iter().flatten().collect();
    places.sort_by_key(|p| p.offset);
    let mut at: Vec<usize> = (0..places.len()).collect();
    order(&mut at);
    let mut out = w.bytes[..places[0].offset].to_vec();
    for i in at {
        let p = places[i];
        let to = (out.len() as u64).to_le_bytes();
        out[p.entry..p.entry + 8].copy_from_slice(&to);
        out.extend_from_slice(&w.bytes[p.offset..p.end]);
    }
    assert_eq!(out.len(), w.bytes.len());
    out
}

/// What a read returned with its buffers, or its error's code and text.
type Outcome<R> = Result<(R, Vec<Vec<u8>>), (i32, String)>;

/// What `read` makes of planes of `part`'s first `n` channels: the buffers only where it
/// succeeds.
fn planes<R>(
    part: &InputPart<'_>,
    n: usize,
    read: impl FnOnce(&mut FrameBuffer<'_>) -> openexr::Result<R>,
) -> Outcome<R> {
    let h = part.header();
    let dw = h.data_window();
    let count = |lo: i32, hi: i32, s: i32| (lo..=hi).filter(|v| v % s == 0).count();
    let mut bufs: Vec<Vec<u8>> = Vec::new();
    let mut slices = Vec::new();
    for (i, c) in h.channels().iter().take(n).enumerate() {
        let row = count(dw.min.x, dw.max.x, c.x_sampling) * c.pixel_type.size();
        // (a row before the first, where a chunk between samples is pointed)
        let rows = count(dw.min.y, dw.max.y, c.y_sampling) + 1;
        bufs.push(vec![0xCD; row * rows]);
        let size = c.pixel_type.size() as i64;
        let mut s = Slice::new(c.pixel_type, i, row, dw.min, size, row as i64);
        (s.x_sampling, s.y_sampling) = (c.x_sampling, c.y_sampling);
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
    r.map(|r| (r, bufs)).map_err(|e| (e.code(), e.to_string()))
}

/// Reads the file at `path`, which holds `bytes`, and the bytes, in several ways each; returns
/// how many reads of pixels succeeded and how many were refused.
pub(crate) fn same_reads(what: &str, path: &Path, bytes: &[u8]) -> (usize, usize) {
    let name = path.to_str().unwrap();
    let in_memory = |options: ReadOptions| options.open_bytes(name, bytes.to_vec());
    same_ways(what, in_memory, |options| options.open(path))
}

/// [`same_reads`] of what two ways to open a file give.
pub(crate) fn same_ways(
    what: &str,
    one: impl Fn(ReadOptions) -> openexr::Result<MultiPartInputFile>,
    other: impl Fn(ReadOptions) -> openexr::Result<MultiPartInputFile>,
) -> (usize, usize) {
    let (mut good, mut refused) = (0, 0);
    for rebuild in [false, true] {
        let options = ReadOptions::new().reconstruct_chunk_table(rebuild);
        let one = |threads| one(options.threads(threads));
        let other = |threads| other(options.threads(threads));
        let want = one(Threads::Serial);
        let got = other(Threads::Serial);
        let (want, got) = match (want, got) {
            (Ok(w), Ok(g)) => (w, g),
            (Err(w), Err(g)) => {
                assert_eq!(w.to_string(), g.to_string(), "{what}: opening");
                continue;
            }
            (w, g) => panic!("{what}: {:?} and {:?}", w.err(), g.err()),
        };
        let many = (
            one(Threads::Count(4)).unwrap(),
            other(Threads::Count(4)).unwrap(),
        );
        for p in 0..want.parts() {
            let part = |f| MultiPartInputFile::part(f, p).unwrap();
            let h = part(&want).header();
            let dw = h.data_window();
            let all = h.channels().len();
            let (a, b) = (dw.min.y, dw.max.y);
            for (n, y1, y2) in [(all, a, b), (1, a, b), (all, a + 1, b - 1)] {
                let lines = |f| planes(&part(f), n, |fb| part(f).read_pixels(fb, y1, y2));
                let told = |f| planes(&part(f), n, |fb| part(f).read_pixels_report(fb, y1, y2));
                let told_want = told(&want);
                // (on as many threads each: a decoder goes from chunk to chunk, and what it makes
                // of a damaged one may depend on those before it; not so where each is told)
                for (i, (f, g)) in [(&want, &got), (&many.0, &many.1)].into_iter().enumerate() {
                    let what = format!("{what}: part {p}, {n} channels, {y1} to {y2}, {i}");
                    let (want, got) = (lines(f), lines(g));
                    match want {
                        Ok(_) => good += 1,
                        Err(_) => refused += 1,
                    }
                    assert!(got == want, "{what}: {:?}, not {:?}", got.err(), want.err());
                    assert!(told(g) == told_want, "{what}, each told");
                }
            }
        }
    }
    (good, refused)
}

/// The error a read of every line of part 0 gives is that of the first chunk whose leader Core
/// refuses, whatever is wrong with the data of the chunks before it.
pub(crate) fn leaders_come_first(w: &Whole, path: &Path) {
    let chunks = &w.parts[0];
    let (first, last) = (&chunks[0], &chunks[chunks.len() - 1]);
    let mut bytes = w.bytes.clone();
    // the first chunk's data, and the size in the last one's leader
    let data = first.offset + first.lead;
    bytes[data..first.end].fill(0xff);
    let size = last.offset + last.lead - 4;
    bytes[size..size + 4].copy_from_slice(&(-1i32).to_le_bytes());
    std::fs::write(path, &bytes).unwrap();
    let ctx = openexr_core::Context::start_read(
        path.to_str(),
        Some(openexr_core::Initializer {
            error_handler: Some(std::sync::Arc::new(|_| {})),
            ..Default::default()
        }),
    )
    .unwrap();
    let dw = ctx.get_data_window(0).unwrap();
    let lines = ctx.get_scanlines_per_chunk(0).unwrap();
    let want = (dw.min.y..=dw.max.y)
        .step_by(lines as usize)
        .find_map(|y| ctx.read_scanline_chunk_info(0, y).err())
        .expect("a leader is refused");
    let want = String::from_utf8(want.message.unwrap()).unwrap();
    assert!(!want.is_empty());
    for threads in [Threads::Serial, Threads::Count(3)] {
        let file = ReadOptions::new().threads(threads).open(path).unwrap();
        let part = file.part(0).unwrap();
        let n = part.header().channels().len();
        let e = planes(&part, n, |fb| part.read_pixels(fb, dw.min.y, dw.max.y)).unwrap_err();
        assert_eq!(e.0, ErrorCode::BadChunkLeader.code(), "{}", w.name);
        assert!(e.1.contains(&want), "{}: {} and {want}", w.name, e.1);
    }
}
