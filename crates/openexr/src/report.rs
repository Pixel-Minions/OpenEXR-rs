// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! Reads that go on past a bad chunk and say what became of each (the port's own: the C++
//! library has nothing like it).
//!
//! [`InputPart::read_pixels`] ends at the first chunk that cannot be read, as the C++ library
//! does, and leaves the caller without the rest and without knowing which chunk it was. The
//! reads here decode every chunk that can be decoded, to the same pixels, and return a
//! [`ReadReport`] with each chunk's [`ChunkState`]. Where a chunk was not decoded, every
//! slice's samples of its pixels hold the slice's fill value: never part of a chunk that was
//! refused half-way, nor what the buffer held before. No other byte is written.
//!
//! `Err` is for a read that cannot be made at all: a frame buffer that does not fit, a range
//! outside the part, or the storage itself failing (`EXR_ERR_READ_IO`, with the storage's
//! message). A bad chunk is never an `Err`.
//!
//! Damage that decodes to pixels without an error is not seen: PIZ, for one, stores no
//! checksum, and OpenEXR gives its pixels as they come (as `read_pixels` does). In a DWA,
//! HTJ2K or LJ2K chunk, damage to data only other channels need is not looked for
//! (docs/deviations.md, D-24 and D-37).

use std::sync::atomic::{AtomicBool, Ordering};

use openexr_core::chunk_info::ChunkInfo;
use openexr_core::decoding::DecodePipeline;
use openexr_core::read_trouble::{self, ReadTrouble};

use crate::attribute::{Box2i, Storage, V2};
use crate::error::{Error, ErrorCode, Result, alloc, product};
use crate::frame_buffer::{FrameBuffer, Slice};
use crate::read::{
    InputPart, Job, Placed, Share, Unit, bands, core, fill, invalid, no_subsampling, split, stride,
};

/// What became of a chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChunkState {
    /// Its pixels are in the frame buffer.
    Decoded,
    /// It is not in the file: the chunk table has no offset for it, or the file ends before it
    /// or inside it (a frame still being written, or cut short).
    Missing,
    /// It is in the file and OpenEXR refuses it, with this error.
    Refused(Error),
}

/// A chunk of a read, and what became of it.
#[derive(Debug, Clone, PartialEq)]
pub struct ChunkOutcome {
    /// The chunk's number in its part (its place in the chunk table).
    pub index: usize,
    /// The level it is of: `(0, 0)` for scanlines.
    pub level: (i32, i32),
    /// Its pixels that the read asked for, in the level's coordinates.
    pub window: Box2i,
    /// What became of it.
    pub state: ChunkState,
}

/// What became of every chunk of a read.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ReadReport {
    /// The chunks the read covers, by their number in the part.
    pub chunks: Vec<ChunkOutcome>,
}

impl ReadReport {
    /// Whether every chunk was decoded.
    pub fn is_complete(&self) -> bool {
        self.failed().next().is_none()
    }

    /// The chunks that were not decoded.
    pub fn failed(&self) -> impl Iterator<Item = &ChunkOutcome> {
        self.chunks
            .iter()
            .filter(|c| c.state != ChunkState::Decoded)
    }
}

/// The most chunks a part Core reads may have (`extract_chunk_table`,
/// src/lib/OpenEXRCore/chunk.c:526-637 @ v3.5.5).
const MAX_CHUNKS: i64 = 1024 * 1024;

/// A chunk to read: its number and level, the pixels wanted of it, and what Core finds it by.
pub(crate) struct Want {
    pub(crate) index: i32,
    pub(crate) level: (i32, i32),
    pub(crate) window: Box2i,
    find: Find,
}

/// What Core finds a chunk by.
#[derive(Clone, Copy)]
enum Find {
    /// The chunk's first line (Core's errors name the line asked for: the same one whatever
    /// lines are read), how many of its lines come before the first wanted, and how many after
    /// the last.
    Line {
        y: i32,
        skip: i32,
        ignore: i32,
    },
    Tile {
        x: i32,
        y: i32,
    },
}

impl Want {
    /// The chunk to decode, its leader read.
    pub(crate) fn job(&self, cinfo: ChunkInfo) -> Job {
        let (skip, ignore) = match self.find {
            Find::Line { skip, ignore, .. } => (skip, ignore),
            Find::Tile { .. } => (0, 0),
        };
        Job {
            cinfo,
            at: self.at(),
            skip,
            ignore,
        }
    }

    /// All the chunk's pixels, wanted or not.
    pub(crate) fn window_of_chunk(&self) -> Box2i {
        let mut w = self.window;
        if let Find::Line { skip, ignore, .. } = self.find {
            w.min.y -= skip;
            w.max.y += ignore;
        }
        w
    }
}

impl Placed for Want {
    fn at(&self) -> (i32, i32) {
        (self.window.min.x, self.window.min.y)
    }
}

/// A chunk's fate, or why the whole read ends: the storage failed (`Some`), or had failed at
/// another chunk (`None`).
type Fate = std::result::Result<ChunkState, Option<Error>>;

/// What `done`, just done on this thread for one chunk (its notes of trouble cleared before),
/// says of it: its result, or why the chunk cannot be read, or `Err` where the storage failed.
pub(crate) fn chunk_trouble<T>(done: Result<T>) -> Result<std::result::Result<T, ChunkState>> {
    Ok(match (done, read_trouble::take()) {
        // (a failed read that was made again and then succeeded is no failure)
        (Ok(v), None | Some(ReadTrouble::Storage(_))) => Ok(v),
        (Err(_), Some(ReadTrouble::Storage(m))) => return Err(storage_error(&m)),
        (_, Some(ReadTrouble::PastEnd)) => Err(ChunkState::Missing),
        (Err(e), None) if e.code() == ErrorCode::IncompleteChunkTable.code() => {
            Err(ChunkState::Missing)
        }
        (Err(e), None) => Err(ChunkState::Refused(e)),
    })
}

/// The slices of a read: all of them, and those the part lacks.
struct Slices {
    all: Vec<(Vec<u8>, Slice)>,
    lacking: Vec<Slice>,
    /// Whether the routines chosen for one chunk are those of every chunk: not where a chunk
    /// may have no line of a subsampled channel.
    keep: bool,
}

impl InputPart<'_> {
    /// Reads lines `y1` to `y2` into `fb` as [`InputPart::read_pixels`] does, but goes on past
    /// chunks that cannot be read: gives each chunk's fate, the good chunks' pixels, and each
    /// slice's fill value where a chunk is missing or refused.
    ///
    /// The report and the bytes are the same on any number of threads.
    pub fn read_pixels_report(
        &self,
        fb: &mut FrameBuffer<'_>,
        y1: i32,
        y2: i32,
    ) -> Result<ReadReport> {
        let (y1, y2) = if y2 < y1 { (y2, y1) } else { (y1, y2) };
        let dw = self.header().data_window();
        if y1 < dw.min.y || y2 > dw.max.y {
            return Err(invalid(format!(
                "Tried to read scan line outside the image file's data window: {y1} - {y2} vs datawindow {} - {}",
                dw.min.y, dw.max.y
            )));
        }
        match self.header().storage() {
            Storage::Scanline => self.scanlines_report(fb, dw, y1, y2),
            Storage::Tiled => self.tiled_lines_report(fb, dw, y1, y2),
            Storage::DeepScanline | Storage::DeepTiled => Err(invalid(
                "Deep parts are read with a DeepFrameBuffer, not a FrameBuffer",
            )),
            Storage::Unknown => Err(invalid("The part's type is unknown")),
        }
    }

    /// Reads tiles `dx` (first, last) by `dy` of level `level` into `fb` as
    /// [`InputPart::read_tiles`] does, but goes on past tiles that cannot be read, as
    /// [`InputPart::read_pixels_report`] does.
    pub fn read_tiles_report(
        &self,
        fb: &mut FrameBuffer<'_>,
        dx: (i32, i32),
        dy: (i32, i32),
        level: (i32, i32),
    ) -> Result<ReadReport> {
        if !self.is_valid_level(level.0, level.1) {
            return Err(invalid(format!(
                "Level coordinate ({}, {}) is invalid.",
                level.0, level.1
            )));
        }
        let dx = if dx.1 < dx.0 { (dx.1, dx.0) } else { dx };
        let dy = if dy.1 < dy.0 { (dy.1, dy.0) } else { dy };
        self.tile_range_report(fb, dx, dy, level)
    }

    fn scanlines_report(
        &self,
        fb: &mut FrameBuffer<'_>,
        dw: Box2i,
        y1: i32,
        y2: i32,
    ) -> Result<ReadReport> {
        let lacking = self.check_frame_buffer(fb, dw.min.x, dw.max.x, y1, y2)?;
        self.units_report(fb, &lacking, self.line_units(dw, y1, y2)?)
    }

    /// The chunks of lines `y1..=y2` of a scanline part.
    pub(crate) fn line_units(&self, dw: Box2i, y1: i32, y2: i32) -> Result<Vec<Unit<Want>>> {
        let spc = self.ctx().get_scanlines_per_chunk(self.p()).map_err(core)?;
        if spc < 1 {
            return Err(invalid("The part has no lines in its chunks"));
        }
        let (spc, top) = (i64::from(spc), i64::from(dw.min.y));
        let first = (i64::from(y1) - top) / spc;
        let last = (i64::from(y2) - top) / spc;
        self.check_chunk_count(last - first + 1)?;
        let mut units = Vec::with_capacity((last - first + 1) as usize);
        for index in first..=last {
            let start = top + index * spc;
            let end = (start + spc - 1).min(i64::from(dw.max.y));
            let (from, to) = (start.max(i64::from(y1)), end.min(i64::from(y2)));
            let rows = (from as i32, to as i32);
            units.push(Unit {
                jobs: vec![Want {
                    index: index as i32,
                    level: (0, 0),
                    window: Box2i {
                        min: V2 {
                            x: dw.min.x,
                            y: rows.0,
                        },
                        max: V2 {
                            x: dw.max.x,
                            y: rows.1,
                        },
                    },
                    find: Find::Line {
                        y: start as i32,
                        skip: (from - start) as i32,
                        ignore: (end - to) as i32,
                    },
                }],
                cols: (dw.min.x, dw.max.x),
                rows,
            });
        }
        Ok(units)
    }

    /// Lines of a tiled part's level 0: the whole part's tiles straight into `fb`; part of it,
    /// a row of tiles at a time through a buffer, as `buffered_read_pixels` reads them.
    fn tiled_lines_report(
        &self,
        fb: &mut FrameBuffer<'_>,
        dw: Box2i,
        y1: i32,
        y2: i32,
    ) -> Result<ReadReport> {
        let (_, tsy) = self.tile_size((0, 0))?;
        let (ntx, _) = self.num_tiles((0, 0))?;
        let dy = ((y1 - dw.min.y) / tsy, (y2 - dw.min.y) / tsy);
        if y1 == dw.min.y && y2 == dw.max.y {
            return self.tile_range_report(fb, (0, ntx - 1), dy, (0, 0));
        }
        let lacking = self.check_frame_buffer(fb, dw.min.x, dw.max.x, y1, y2)?;
        no_subsampling(fb)?;
        let w = dw.width() as usize;
        let cached: Vec<(Vec<u8>, Slice)> = fb
            .slices()
            .filter(|(n, _)| self.header().channel(n).is_some())
            .map(|(n, s)| (n.to_vec(), *s))
            .collect();
        let mut report = ReadReport::default();
        for j in dy.0..=dy.1 {
            let tile = self.data_window_for_tile(0, j, (0, 0))?;
            let mut bufs: Vec<Vec<u8>> = cached
                .iter()
                .map(|(_, s)| {
                    let size = s.sample_size() as u64;
                    alloc(
                        product(tile.height(), w as u64, size, "a row of tiles")?,
                        "a row of tiles",
                    )
                })
                .collect::<Result<_>>()?;
            let mut cache = FrameBuffer::new();
            for ((name, s), buf) in cached.iter().zip(bufs.iter_mut()) {
                let size = s.sample_size() as i64;
                let b = cache.add_bytes(buf);
                let origin = V2 {
                    x: dw.min.x,
                    y: tile.min.y,
                };
                let slice = Slice::new(s.pixel_type, b, 0, origin, size, size * w as i64);
                cache.insert(name, slice)?.fill_value = s.fill_value;
            }
            let row = self.tile_range_report(&mut cache, (0, ntx - 1), (j, j), (0, 0))?;
            let (a, b) = (y1.max(tile.min.y), y2.min(tile.max.y));
            report.chunks.extend(row.chunks.into_iter().map(|mut c| {
                c.window.min.y = c.window.min.y.max(a);
                c.window.max.y = c.window.max.y.min(b);
                c
            }));
            for ((_, s), buf) in cached.iter().zip(&bufs) {
                let size = s.sample_size();
                let out = fb.buffer_mut(s.buffer)?;
                for y in a..=b {
                    let row = (y - tile.min.y) as usize * w * size;
                    for (i, from) in buf[row..row + w * size].chunks_exact(size).enumerate() {
                        // checked by check_frame_buffer
                        let x = dw.min.x + i as i32;
                        let to = s.offset_of(x, y).expect("checked") as usize;
                        out[to..to + size].copy_from_slice(from);
                    }
                }
            }
            for name in &lacking {
                let s = *fb.slice(name).expect("a slice of fb");
                let out = fb.buffer_mut(s.buffer)?;
                fill(out, 0, &s, (dw.min.x, dw.max.x), (a, b))?;
            }
        }
        Ok(report)
    }

    fn tile_range_report(
        &self,
        fb: &mut FrameBuffer<'_>,
        dx: (i32, i32),
        dy: (i32, i32),
        level: (i32, i32),
    ) -> Result<ReadReport> {
        let first = self.data_window_for_tile(dx.0, dy.0, level)?;
        let last = self.data_window_for_tile(dx.1, dy.1, level)?;
        let lacking =
            self.check_frame_buffer(fb, first.min.x, last.max.x, first.min.y, last.max.y)?;
        no_subsampling(fb)?;
        self.units_report(fb, &lacking, self.tile_units(dx, dy, level)?)
    }

    /// The chunks of tiles `dx` by `dy` of a level, a row of tiles a unit.
    pub(crate) fn tile_units(
        &self,
        dx: (i32, i32),
        dy: (i32, i32),
        level: (i32, i32),
    ) -> Result<Vec<Unit<Want>>> {
        let first = self.data_window_for_tile(dx.0, dy.0, level)?;
        let last = self.data_window_for_tile(dx.1, dy.1, level)?;
        let count = |d: (i32, i32)| i64::from(d.1) - i64::from(d.0) + 1;
        self.check_chunk_count(count(dx).saturating_mul(count(dy)))?;
        let mut units = Vec::with_capacity(count(dy) as usize);
        for y in dy.0..=dy.1 {
            let mut jobs = Vec::with_capacity(count(dx) as usize);
            for x in dx.0..=dx.1 {
                let index = self
                    .ctx()
                    .tile_chunk_index(self.p(), x, y, level.0, level.1)
                    .map_err(core)?;
                jobs.push(Want {
                    index,
                    level,
                    window: self.data_window_for_tile(x, y, level)?,
                    find: Find::Tile { x, y },
                });
            }
            let row = jobs[0].window;
            units.push(Unit {
                jobs,
                cols: (first.min.x, last.max.x),
                rows: (row.min.y, row.max.y),
            });
        }
        Ok(units)
    }

    /// Refuses a read of more chunks than a part may have, with Core's error for such a part.
    fn check_chunk_count(&self, n: i64) -> Result<()> {
        if n > MAX_CHUNKS {
            self.ctx().get_chunk_table(self.p()).map_err(core)?;
            return Err(invalid(format!(
                "The part has more than {MAX_CHUNKS} chunks"
            )));
        }
        Ok(())
    }

    /// Reads the part's chunk table, if that was not done yet: `Err` only when the storage
    /// failed. A table that cannot be had otherwise is each chunk's trouble.
    pub(crate) fn load_chunk_table(&self) -> Result<()> {
        let _ = self.ctx().get_chunk_table(self.p());
        read_trouble::take();
        match self.ctx().chunk_table_storage_error(self.p()) {
            Some(m) => Err(storage_error(m)),
            None => Ok(()),
        }
    }

    /// Reads and decodes `units` into `fb`, on the file's threads where `read_pixels` would.
    fn units_report(
        &self,
        fb: &mut FrameBuffer<'_>,
        lacking: &[Vec<u8>],
        units: Vec<Unit<Want>>,
    ) -> Result<ReadReport> {
        let slices = Slices {
            all: fb.slices().map(|(n, s)| (n.to_vec(), *s)).collect(),
            lacking: lacking
                .iter()
                .map(|n| *fb.slice(n).expect("a slice of fb"))
                .collect(),
            keep: self.header().channels().iter().all(|c| c.y_sampling == 1),
        };
        self.check_places(&slices.all, &units)?;
        self.load_chunk_table()?;
        let nbuf = fb.buffer_count();
        let pool = self.pool();
        let stop = AtomicBool::new(false);
        let mut fates: Vec<(Want, Fate)> = Vec::new();
        if pool.is_parallel()
            && units.len() > 1
            && let Some(bands) = bands(&slices.all, &units, nbuf)
        {
            let mut outs = fb.outputs()?;
            let work: Vec<_> = units.into_iter().zip(split(&mut outs, &bands)).collect();
            let done = pool.map_init(
                work,
                |run| {
                    let jobs = run.iter().flat_map(|(u, _)| &u.jobs);
                    (None, self.read_ahead(&slices.all, jobs))
                },
                |(dec, _), (unit, mut share)| {
                    let one = |w: Want| {
                        let fate = self.chunk_report(&slices, &w, &mut share, dec, &stop);
                        (w, fate)
                    };
                    unit.jobs.into_iter().map(one).collect::<Vec<_>>()
                },
            );
            fates.extend(done.into_iter().flatten());
        } else {
            let mut share = Share {
                outs: fb.outputs()?,
                bases: vec![0; nbuf],
            };
            let mut dec = None;
            let _ahead = self.read_ahead(&slices.all, units.iter().flat_map(|u| &u.jobs));
            for w in units.into_iter().flat_map(|u| u.jobs) {
                let fate = self.chunk_report(&slices, &w, &mut share, &mut dec, &stop);
                fates.push((w, fate));
            }
        }
        let mut chunks = Vec::with_capacity(fates.len());
        let mut stopped = false;
        for (w, fate) in fates {
            match fate {
                Ok(state) => chunks.push(ChunkOutcome {
                    index: w.index as usize,
                    level: w.level,
                    window: w.window,
                    state,
                }),
                Err(Some(e)) => return Err(e),
                Err(None) => stopped = true,
            }
        }
        if stopped {
            // (a chunk is only left out after another one's failure, returned above)
            return Err(storage_error(b""));
        }
        Ok(ReadReport { chunks })
    }

    /// Refuses, before anything is read, the frame buffers `decode_chunk` refuses chunk by
    /// chunk: a stride past 32 bits, or a y-sampled slice whose chunk starts between samples,
    /// the sample before it (where Core is pointed to) outside the buffer.
    fn check_places(&self, slices: &[(Vec<u8>, Slice)], units: &[Unit<Want>]) -> Result<()> {
        for (name, s) in slices {
            if self.header().channel(name).is_none() {
                continue;
            }
            stride(s.x_stride)?;
            stride(s.y_stride)?;
            if s.x_sampling == 1 && s.y_sampling == 1 {
                continue; // checked by check_frame_buffer
            }
            for w in units.iter().flat_map(|u| &u.jobs) {
                let (x, y) = w.at();
                if s.offset_of(x, y).is_none_or(|o| o < 0) {
                    return Err(invalid("Slice's first sample is outside its buffer"));
                }
            }
        }
        Ok(())
    }

    /// Reads a chunk's leader.
    pub(crate) fn chunk_info(&self, w: &Want) -> Result<ChunkInfo> {
        let (ctx, p) = (self.ctx(), self.p());
        match w.find {
            Find::Line { y, .. } => ctx.read_scanline_chunk_info(p, y),
            Find::Tile { x, y } => ctx.read_tile_chunk_info(p, x, y, w.level.0, w.level.1),
        }
        .map_err(core)
    }

    /// [`Self::chunk_info`], whose errors name the first line asked for of the chunk, as the C++
    /// library's do.
    pub(crate) fn chunk_info_asked(&self, w: &Want) -> Result<ChunkInfo> {
        match w.find {
            Find::Line { .. } => (self.ctx())
                .read_scanline_chunk_info(self.p(), w.window.min.y)
                .map_err(core),
            Find::Tile { .. } => self.chunk_info(w),
        }
    }

    /// Reads and decodes one chunk; where that fails, fills its samples.
    fn chunk_report<'c>(
        &'c self,
        slices: &Slices,
        w: &Want,
        share: &mut Share<'_>,
        dec: &mut Option<DecodePipeline<'c>>,
        stop: &AtomicBool,
    ) -> Fate {
        if stop.load(Ordering::Relaxed) {
            return Err(None);
        }
        read_trouble::take();
        let info = self.chunk_info(w);
        // each chunk is decoded as if alone: what a decoder that remembers others makes of a
        // damaged one would depend on them, and so on the threads
        if !slices.keep {
            *dec = None;
        }
        let done = info.and_then(|cinfo| {
            let job = w.job(cinfo);
            let Share { outs, bases } = share;
            self.decode_chunk(&slices.all, &slices.lacking, &job, outs, bases, dec, true)
        });
        if done.is_err() {
            *dec = None;
        }
        let state = match chunk_trouble(done) {
            Ok(Ok(())) => return Ok(ChunkState::Decoded),
            Ok(Err(state)) => state,
            Err(e) => {
                stop.store(true, Ordering::Relaxed);
                return Err(Some(e));
            }
        };
        let cols = (w.window.min.x, w.window.max.x);
        let rows = (w.window.min.y, w.window.max.y);
        for (_, s) in &slices.all {
            let Share { outs, bases } = share;
            fill(outs[s.buffer], bases[s.buffer], s, cols, rows).map_err(Some)?;
        }
        Ok(state)
    }
}

/// The storage failed, with `message`.
fn storage_error(message: &[u8]) -> Error {
    let message = match message {
        b"" => openexr_core::base::get_default_error_message(ErrorCode::ReadIo.code()).to_owned(),
        m => String::from_utf8_lossy(m).into_owned(),
    };
    Error::new(ErrorCode::ReadIo, message)
}
