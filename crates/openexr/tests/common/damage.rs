// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! Files in memory, of every compression, with chunks damaged or missing in known ways: for the
//! reads that go on past a bad chunk. The files are inputs; what their pixels are, the wheel
//! and Core say.

use std::collections::BTreeSet;
use std::io::Cursor;

use openexr::{
    Box2i, Channel, Compression, FrameBuffer, Header, LevelMode, PixelType, RoundingMode, Slice,
    Storage, TileDescription, V2, WriteOptions,
};

pub(crate) const ALL: [Compression; 14] = [
    Compression::None,
    Compression::Rle,
    Compression::Zips,
    Compression::Zip,
    Compression::Piz,
    Compression::Pxr24,
    Compression::B44,
    Compression::B44a,
    Compression::Dwaa,
    Compression::Dwab,
    Compression::Htj2k256,
    Compression::Htj2k32,
    Compression::Lj2k,
    Compression::Zstd,
];

/// Where a chunk is in its file.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Place {
    pub(crate) offset: usize,
    /// The bytes before its packed data: the part number, the coordinates, the size.
    pub(crate) lead: usize,
    pub(crate) end: usize,
    /// Where its offset is in the file.
    pub(crate) entry: usize,
}

/// A whole file, and its chunks by part.
#[derive(Debug, Clone)]
pub(crate) struct Whole {
    pub(crate) name: String,
    pub(crate) compression: Compression,
    pub(crate) bytes: Vec<u8>,
    pub(crate) parts: Vec<Vec<Place>>,
}

fn window(x: i32, y: i32, w: i32, h: i32) -> Box2i {
    Box2i {
        min: V2 { x, y },
        max: V2 {
            x: x + w - 1,
            y: y + h - 1,
        },
    }
}

/// Lines enough for three chunks and part of a fourth.
fn height(c: Compression) -> i32 {
    match c {
        Compression::None | Compression::Rle | Compression::Zips => 9,
        Compression::Dwab | Compression::Htj2k256 | Compression::Lj2k => 777,
        _ => 105,
    }
}

/// `(name, type, sampling)` of each channel.
type Channels = &'static [(&'static str, PixelType, i32)];

const RGBA: Channels = &[
    ("A", PixelType::Half, 1),
    ("B", PixelType::Half, 1),
    ("G", PixelType::Half, 1),
    ("R", PixelType::Half, 1),
];
const MIXED: Channels = &[
    ("A", PixelType::Half, 1),
    ("B", PixelType::Half, 1),
    ("G", PixelType::Half, 1),
    ("R", PixelType::Half, 1),
    ("Z", PixelType::Float, 1),
    ("id", PixelType::Uint, 1),
];
const SAMPLED: Channels = &[
    ("BY", PixelType::Half, 2),
    ("RY", PixelType::Half, 2),
    ("Y", PixelType::Half, 1),
];
/// Chunks of 16 or 32 lines start between a channel's samples here.
const SAMPLED3: Channels = &[("C", PixelType::Half, 3), ("Y", PixelType::Half, 1)];

fn header(c: Compression, w: Box2i, channels: Channels, tiles: Option<TileDescription>) -> Header {
    let mut h = Header::new(w);
    h.set_display_window(window(0, 0, 40, 30)); // (one for every part)
    for &(name, t, s) in channels {
        let mut ch = Channel::new(name, t);
        (ch.x_sampling, ch.y_sampling) = (s, s);
        h.insert_channel(ch);
    }
    h.set_compression(c);
    match tiles {
        Some(t) => {
            h.set_storage(Storage::Tiled);
            h.set_tiles(t);
        }
        None => h.set_storage(Storage::Scanline),
    }
    h
}

/// Values that compress: a gradient, with noise over a third of the lines.
fn plane(w: Box2i, t: PixelType, s: i32, seed: u32) -> Vec<u8> {
    let mut out = Vec::new();
    let mut r = seed.wrapping_mul(2_654_435_761) | 1;
    for y in (w.min.y..=w.max.y).filter(|y| y % s == 0) {
        for x in (w.min.x..=w.max.x).filter(|x| x % s == 0) {
            r = r.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = if y % 3 == 0 {
                (r >> 20) as f32 / 40960.0
            } else {
                0.0
            };
            let v = 0.2 + (x + 50) as f32 / 90.0 + (y + 50) as f32 / 700.0 + seed as f32 + noise;
            match t {
                PixelType::Half => out.extend(openexr::half::from_f32(v).to_ne_bytes()),
                PixelType::Float => out.extend(v.to_ne_bytes()),
                _ => out.extend(((v * 1000.0) as u32).to_ne_bytes()),
            }
        }
    }
    out
}

fn frame<'a>(h: &Header, w: Box2i, planes: &'a [Vec<u8>]) -> FrameBuffer<'a> {
    let mut fb = FrameBuffer::new();
    for (c, p) in h.channels().iter().zip(planes) {
        let id = fb.add_bytes(p);
        let size = c.pixel_type.size() as i64;
        let across = (w.min.x..=w.max.x)
            .filter(|x| x % c.x_sampling == 0)
            .count() as i64;
        let mut s = Slice::new(c.pixel_type, id, 0, w.min, size, size * across);
        (s.x_sampling, s.y_sampling) = (c.x_sampling, c.y_sampling);
        fb.insert(&c.name, s).unwrap();
    }
    fb
}

fn planes(h: &Header, w: Box2i) -> Vec<Vec<u8>> {
    h.channels()
        .iter()
        .enumerate()
        .map(|(i, c)| plane(w, c.pixel_type, c.x_sampling, i as u32))
        .collect()
}

pub(crate) fn write(headers: &[Header]) -> openexr::Result<Vec<u8>> {
    let mut out = WriteOptions::new().create_writer("m", Cursor::new(Vec::new()), headers)?;
    for (p, h) in headers.iter().enumerate() {
        let mut part = out.part(p)?;
        let dw = h.data_window();
        let Some(t) = h.tiles() else {
            let planes = planes(h, dw);
            part.write_pixels(&frame(h, dw, &planes), dw.height() as i32)?;
            continue;
        };
        for l in 0.. {
            let Ok((nx, ny)) = part.num_tiles((l, l)) else {
                break;
            };
            let (lw, lh) = part.level_size((l, l))?;
            let w = window(dw.min.x, dw.min.y, lw, lh);
            let planes = planes(h, w);
            part.write_tiles(&frame(h, w, &planes), (0, nx - 1), (0, ny - 1), (l, l))?;
            if t.level_mode == LevelMode::One || (lw, lh) == (1, 1) {
                break;
            }
        }
    }
    Ok(out.finish()?.into_inner())
}

/// The chunks of each part of a whole file, by its chunk tables and leaders.
fn places(bytes: &[u8]) -> Vec<Vec<Place>> {
    let file = openexr::ReadOptions::new()
        .open_bytes("m", bytes.to_vec())
        .unwrap();
    let data = bytes.to_vec();
    let size = data.len() as i64;
    let init = openexr_core::Initializer {
        read_fn: Some(Box::new(move |_, buf, at| {
            let from = &data[(at as usize).min(data.len())..];
            let n = buf.len().min(from.len());
            buf[..n].copy_from_slice(&from[..n]);
            n as i64
        })),
        size_fn: Some(Box::new(move || size)),
        ..Default::default()
    };
    let ctx = openexr_core::Context::start_read(Some("m"), Some(init)).unwrap();
    let multi = file.parts() > 1;
    let mut parts = Vec::new();
    for (p, h) in file.headers().iter().enumerate() {
        let tiled = h.storage() == Storage::Tiled;
        let lead = if multi { 4 } else { 0 } + if tiled { 16 } else { 4 } + 4;
        let at = ctx.get_chunk_table_offset(p as i32).unwrap() as usize;
        let (table, _) = ctx.get_chunk_table(p as i32).unwrap();
        let place = |(i, &o): (usize, &u64)| {
            let offset = o as usize;
            let size = bytes[offset + lead - 4..offset + lead].try_into().unwrap();
            Place {
                offset,
                lead,
                end: offset + lead + i32::from_le_bytes(size) as usize,
                entry: at + 8 * i,
            }
        };
        parts.push(table.iter().enumerate().map(place).collect());
    }
    parts
}

/// Files of compression `c`: scanlines, tiles in mipmap levels, subsampled channels, and
/// several parts.
pub(crate) fn wholes(c: Compression) -> Vec<Whole> {
    let tiles = Some(TileDescription {
        x_size: 16,
        y_size: 16,
        level_mode: LevelMode::Mipmap,
        rounding_mode: RoundingMode::Down,
    });
    let h = height(c);
    let mut a = header(c, window(-5, 3, 37, h), RGBA, None);
    let mut b = header(c, window(2, -4, 40, 30), RGBA, tiles);
    let mut z = header(c, window(0, 0, 20, h), MIXED, None);
    let scan = header(c, window(-5, 3, 37, h), MIXED, None);
    let tiled = header(c, window(3, -7, 40, 30), MIXED, tiles);
    let sampled = header(c, window(0, 0, 38, h + 1), SAMPLED, None);
    let sampled3 = header(c, window(0, 0, 39, h), SAMPLED3, None);
    a.set_name("a");
    b.set_name("b");
    z.set_name("z");
    wholes_of(
        c,
        vec![
            ("scan", vec![scan]),
            ("tiled", vec![tiled]),
            ("sampled", vec![sampled]),
            ("sampled3", vec![sampled3]),
            ("parts", vec![a, b, z]),
        ],
    )
}

/// A file of large chunks: one a read of some channels may read in parts (over 64 KiB packed,
/// for the compressions that do so).
pub(crate) fn large(c: Compression) -> Vec<Whole> {
    let lines = height(c).min(300);
    let tiles = Some(TileDescription {
        x_size: 200,
        y_size: 150,
        level_mode: LevelMode::Mipmap,
        rounding_mode: RoundingMode::Down,
    });
    let tiled = header(c, window(3, -7, 420, 200), MIXED, tiles);
    wholes_of(
        c,
        vec![
            (
                "wide",
                vec![header(c, window(-5, 3, 1500, lines + 9), MIXED, None)],
            ),
            ("tiled", vec![tiled]),
        ],
    )
}

fn wholes_of(c: Compression, files: Vec<(&str, Vec<Header>)>) -> Vec<Whole> {
    let mut all = Vec::new();
    for (name, headers) in files {
        let bytes = match write(&headers) {
            Ok(b) => b,
            // (OpenJPH takes sampling by powers of 2 only)
            Err(_)
                if name == "sampled3"
                    && [
                        Compression::Htj2k256,
                        Compression::Htj2k32,
                        Compression::Lj2k,
                    ]
                    .contains(&c) =>
            {
                continue;
            }
            Err(e) => panic!("{c:?} {name}: {e}"),
        };
        let parts = places(&bytes);
        assert!(parts.iter().all(|p| p.len() > 1), "{c:?} {name}: {parts:?}");
        all.push(Whole {
            name: format!("{c:?}.{name}"),
            compression: c,
            bytes,
            parts,
        });
    }
    all
}

/// A damaged copy of a file.
#[derive(Debug, Clone)]
pub(crate) struct Damaged {
    pub(crate) name: String,
    pub(crate) bytes: Vec<u8>,
    /// The chunks (part, number) the copy no longer holds, or no longer says where they are.
    pub(crate) missing: BTreeSet<(usize, usize)>,
}

/// `w` damaged in every way: chunks' data and leaders, the chunk tables, and the file cut
/// short at each chunk's edges and inside it.
pub(crate) fn damages(w: &Whole) -> Vec<Damaged> {
    let mut all = Vec::new();
    let mut add = |name: String, bytes: Vec<u8>, missing: BTreeSet<(usize, usize)>| {
        all.push(Damaged {
            name: format!("{}.{name}", w.name),
            bytes,
            missing,
        });
    };
    add("whole".into(), w.bytes.clone(), BTreeSet::new());
    let none = BTreeSet::new;
    for (p, chunks) in w.parts.iter().enumerate() {
        let n = chunks.len();
        let data = |b: &mut Vec<u8>, c: &Place| {
            let size = c.end - c.offset - c.lead;
            let mid = c.offset + c.lead + size / 2;
            let len = 16.min(c.end - mid);
            b[mid..mid + len].fill(0xff);
        };
        let front = |b: &mut Vec<u8>, c: &Place| {
            let from = c.offset + c.lead;
            for v in &mut b[from..c.end.min(from + 8)] {
                *v = !*v;
            }
        };
        for i in BTreeSet::from([0, n / 2, n - 1]) {
            let mut b = w.bytes.clone();
            data(&mut b, &chunks[i]);
            add(format!("p{p}.data{i}"), b, none());
            let mut b = w.bytes.clone();
            front(&mut b, &chunks[i]);
            add(format!("p{p}.front{i}"), b, none());
            // the leader: each of its fields
            for at in (0..chunks[i].lead).step_by(4) {
                let mut b = w.bytes.clone();
                // (a size one less, not more: the file might end inside the chunk then)
                let v = &mut b[chunks[i].offset + at];
                *v = if at + 4 == chunks[i].lead {
                    v.wrapping_sub(1)
                } else {
                    *v ^ 1
                };
                add(format!("p{p}.leader{i}.{at}"), b, none());
            }
            let size = chunks[i].offset + chunks[i].lead - 4;
            for v in [0, -1, i32::MAX] {
                let mut b = w.bytes.clone();
                b[size..size + 4].copy_from_slice(&v.to_le_bytes());
                add(format!("p{p}.size{i}.{v}"), b, none());
            }
            for (name, v) in [("low", 3u64), ("far", 1 << 40), ("wild", u64::MAX)] {
                let mut b = w.bytes.clone();
                b[chunks[i].entry..chunks[i].entry + 8].copy_from_slice(&v.to_le_bytes());
                let gone = if v > 3 {
                    BTreeSet::from([(p, i)])
                } else {
                    none()
                };
                add(format!("p{p}.offset{i}.{name}"), b, gone);
            }
        }
        let mut b = w.bytes.clone();
        chunks.iter().step_by(2).for_each(|c| data(&mut b, c));
        add(format!("p{p}.several"), b, none());
        for (name, step) in [("zero", 1), ("holes", 2)] {
            let mut b = w.bytes.clone();
            let mut gone = none();
            for (i, c) in chunks.iter().enumerate().skip(step - 1).step_by(step) {
                b[c.entry..c.entry + 8].fill(0);
                gone.insert((p, i));
            }
            add(format!("p{p}.{name}"), b, gone);
        }
    }
    // cut: before the first chunk table's end, then at and in each chunk
    let mut cuts = BTreeSet::new();
    let first = w.parts[0][0].entry;
    cuts.extend([first + 4, first + 8 * w.parts[0].len()]);
    for c in w.parts.iter().flatten() {
        let data = c.offset + c.lead;
        cuts.extend([c.offset, c.offset + 5, data, (data + c.end) / 2, c.end - 1]);
    }
    for at in cuts {
        let mut gone = none();
        for (p, chunks) in w.parts.iter().enumerate() {
            let ends = chunks.iter().enumerate().filter(|(_, c)| c.end > at);
            gone.extend(ends.map(|(i, _)| (p, i)));
        }
        add(format!("cut{at}"), w.bytes[..at].to_vec(), gone);
    }
    all
}
