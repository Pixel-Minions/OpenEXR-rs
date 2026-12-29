// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! A part's chunks and where they are in the file (the port's own): for a caller that fetches
//! a file's bytes itself, ahead of the reads.
//!
//! What each answer costs:
//!
//! - [`InputPart::chunk_table_range`]: nothing, the header says it;
//! - [`InputPart::chunks`]: the part's chunk table, one read the first time anything asks for it
//!   (and the leaders of the part's chunks where the table is not complete, which
//!   [`crate::ReadOptions::reconstruct_chunk_table`] turns off), nothing after;
//! - [`InputPart::read_pixels_ranges`] and [`InputPart::read_tiles_ranges`]: the table, then a read of
//!   each chunk's leader (8 to 24 bytes), and of the first 4 KiB of a DWA chunk over 64 KiB of
//!   which only some channels are asked for. The reads run on the file's threads.

use std::ops::Range;

use openexr_core::read_trouble;

use crate::attribute::{Box2i, PixelType, Storage};
use crate::error::{Error, Result};
use crate::read::{InputPart, Unit, core, invalid};
use crate::report::{ChunkState, Want, chunk_trouble};

/// What the chunk table says of a chunk. The chunk itself is not looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkFound {
    /// It starts at this byte of the file.
    At(u64),
    /// The table has no offset for it, or one past the end of the file, or the file ends inside
    /// the table: a chunk not written yet, or cut off.
    Missing,
    /// The table's offset is not one a chunk can have (it is before the chunks), or Core refuses
    /// the table.
    Damaged,
}

/// A chunk of a part, by the chunk table alone.
#[derive(Debug, Clone, PartialEq)]
pub struct ChunkPlace {
    /// Its number in the part (its place in the chunk table).
    pub index: usize,
    /// The level it is of: `(0, 0)` for scanlines.
    pub level: (i32, i32),
    /// Its pixels, in the level's coordinates.
    pub window: Box2i,
    /// Where the table says it starts.
    pub found: ChunkFound,
    /// The most bytes a sound chunk takes from there: its leader, and its pixels as they are
    /// uncompressed. (The library stores a chunk that packs to more as it is; how much less one takes,
    /// only its leader says.)
    pub max_size: u64,
}

impl ChunkPlace {
    /// Bytes that hold the whole chunk, if it is sound: from its start to as far as it can
    /// reach in a file of `file_size` bytes.
    pub fn max_range(&self, file_size: u64) -> Option<Range<u64>> {
        match self.found {
            ChunkFound::At(at) => Some(at..at.saturating_add(self.max_size).min(file_size)),
            _ => None,
        }
    }
}

/// The bytes a read takes of a chunk.
#[derive(Debug, Clone, PartialEq)]
pub struct ChunkRanges {
    /// The chunk's number in its part.
    pub index: usize,
    /// The level it is of.
    pub level: (i32, i32),
    /// Its pixels that the read asks for.
    pub window: Box2i,
    /// The bytes of the file, in its order, apart from each other; none of a chunk that
    /// `trouble` says cannot be read.
    pub ranges: Vec<Range<u64>>,
    /// Why the chunk cannot be read, as its leader tells ([`ChunkState::Missing`] or
    /// [`ChunkState::Refused`]); damage to its data only the read itself finds.
    pub trouble: Option<ChunkState>,
}

impl InputPart<'_> {
    /// The bytes of the file that hold the part's chunk table. Reads nothing.
    pub fn chunk_table_range(&self) -> Result<Range<u64>> {
        let at = self.ctx().get_chunk_table_offset(self.p()).map_err(core)?;
        let n = self.ctx().get_chunk_count(self.p()).map_err(core)?;
        Ok(at..at.saturating_add(8 * u64::from(n.max(0).unsigned_abs())))
    }

    /// Every chunk of a flat part's level (`(0, 0)` for a scanline part), in the chunk table's
    /// order. Reads the chunk table the first time, and nothing else. `Err` when the storage
    /// fails, or there is no such level.
    pub fn chunks(&self, level: (i32, i32)) -> Result<Vec<ChunkPlace>> {
        let h = self.header();
        let units = match h.storage() {
            Storage::Scanline if level == (0, 0) => {
                let dw = h.data_window();
                self.line_units(dw, dw.min.y, dw.max.y)?
            }
            Storage::Tiled if self.is_valid_level(level.0, level.1) => {
                let (nx, ny) = self.num_tiles(level)?;
                self.tile_units((0, nx - 1), (0, ny - 1), level)?
            }
            Storage::Scanline | Storage::Tiled => return Err(no_level(level)),
            _ => return Err(invalid("The part is not a flat one")),
        };
        self.load_chunk_table()?;
        read_trouble::take();
        let table = chunk_trouble(self.ctx().get_chunk_table(self.p()).map_err(core))?;
        let first = self.chunk_table_range()?.end;
        let size = self.ctx().file_size();
        let lead = self.leader_size();
        let place = |w: Want| {
            let found = match &table {
                Err(ChunkState::Missing) => ChunkFound::Missing,
                Err(_) => ChunkFound::Damaged,
                Ok((offsets, _)) => match offsets.get(w.index as usize) {
                    None | Some(0) => ChunkFound::Missing,
                    Some(&at) if at < first => ChunkFound::Damaged,
                    Some(&at) if size > 0 && at >= size as u64 => ChunkFound::Missing,
                    Some(&at) => ChunkFound::At(at),
                },
            };
            ChunkPlace {
                index: w.index as usize,
                level: w.level,
                window: w.window,
                found,
                max_size: self.pixel_bytes(w.window).saturating_add(lead),
            }
        };
        Ok(units.into_iter().flat_map(|u| u.jobs).map(place).collect())
    }

    /// The bytes [`InputPart::read_pixels`] and [`InputPart::read_pixels_report`] read for lines
    /// `y1` to `y2` of `channels`, chunk by chunk, each with its leader; the chunk table
    /// ([`InputPart::chunk_table_range`]) comes before them. Channels the part lacks cost nothing.
    ///
    /// For slices whose samples lie apart or side by side, as planes and interleaved pixels do:
    /// for others, and for damaged chunks, the reads may take the whole of a chunk that is given
    /// here in parts.
    pub fn read_pixels_ranges<N: AsRef<[u8]>>(
        &self,
        channels: &[N],
        y1: i32,
        y2: i32,
    ) -> Result<Vec<ChunkRanges>> {
        let (y1, y2) = if y2 < y1 { (y2, y1) } else { (y1, y2) };
        let mut chunks = self.ranges(channels, self.units_of_lines(y1, y2)?)?;
        for c in &mut chunks {
            c.window.min.y = c.window.min.y.max(y1);
            c.window.max.y = c.window.max.y.min(y2);
        }
        Ok(chunks)
    }

    /// The bytes [`InputPart::read_tiles`] and [`InputPart::read_tiles_report`] read for tiles `dx`
    /// by `dy` of a level, as [`InputPart::read_pixels_ranges`] gives them.
    pub fn read_tiles_ranges<N: AsRef<[u8]>>(
        &self,
        channels: &[N],
        dx: (i32, i32),
        dy: (i32, i32),
        level: (i32, i32),
    ) -> Result<Vec<ChunkRanges>> {
        if self.header().storage() != Storage::Tiled || !self.is_valid_level(level.0, level.1) {
            return Err(no_level(level));
        }
        let dx = (dx.0.min(dx.1), dx.0.max(dx.1));
        let dy = (dy.0.min(dy.1), dy.0.max(dy.1));
        self.ranges(channels, self.tile_units(dx, dy, level)?)
    }

    /// The chunks that hold lines `y1..=y2` (level 0 of a tiled part).
    pub(crate) fn units_of_lines(&self, y1: i32, y2: i32) -> Result<Vec<Unit<Want>>> {
        let h = self.header();
        let dw = h.data_window();
        self.check_lines(y1, y2)?;
        match h.storage() {
            Storage::Scanline => self.line_units(dw, y1, y2),
            Storage::Tiled => {
                let (_, th) = self.tile_size((0, 0))?;
                let (nx, _) = self.num_tiles((0, 0))?;
                let dy = ((y1 - dw.min.y) / th, (y2 - dw.min.y) / th);
                self.tile_units((0, nx - 1), dy, (0, 0))
            }
            _ => Err(invalid("The part is not a flat one")),
        }
    }

    /// Refuses lines outside the data window.
    pub(crate) fn check_lines(&self, y1: i32, y2: i32) -> Result<()> {
        let dw = self.header().data_window();
        if y1 < dw.min.y || y2 > dw.max.y {
            return Err(invalid(format!(
                "Lines {y1} to {y2} are not all in the data window ({} to {})",
                dw.min.y, dw.max.y
            )));
        }
        Ok(())
    }

    /// The bytes of a flat chunk's leader: the part number of a multipart file, the line or the
    /// tile and level, the size.
    pub(crate) fn leader_size(&self) -> u64 {
        let multipart = self.ctx().get_file_version_and_flags() & 0x1000 != 0;
        let place = match self.header().storage() {
            Storage::Tiled => 16,
            _ => 4,
        };
        u64::from(multipart) * 4 + place + 4
    }

    /// The bytes of the samples of every channel in `w`, uncompressed.
    pub(crate) fn pixel_bytes(&self, w: Box2i) -> u64 {
        let along = |lo: i32, hi: i32, s: i32| crate::frame_buffer::sample_count(lo, hi, s) as u64;
        let channels = self.header().channels().iter().map(|c| {
            let size = if c.pixel_type == PixelType::Half {
                2
            } else {
                4
            };
            along(w.min.x, w.max.x, c.x_sampling)
                .saturating_mul(along(w.min.y, w.max.y, c.y_sampling))
                .saturating_mul(size)
        });
        channels.fold(0, u64::saturating_add)
    }

    fn ranges<N: AsRef<[u8]>>(
        &self,
        channels: &[N],
        units: Vec<Unit<Want>>,
    ) -> Result<Vec<ChunkRanges>> {
        self.load_chunk_table()?;
        let named = |c: &crate::attribute::Channel| channels.iter().any(|n| n.as_ref() == c.name);
        let wanted: Vec<bool> = self.header().channels().iter().map(named).collect();
        let lead = self.leader_size();
        let wants: Vec<Want> = units.into_iter().flat_map(|u| u.jobs).collect();
        let one = |w: Want| {
            read_trouble::take();
            let read = self.chunk_info(&w).and_then(|c| {
                let data = self.ctx().chunk_ranges_read(self.p(), &c, &wanted);
                Ok((c.data_offset - lead, data.map_err(core)?))
            });
            let (ranges, trouble) = match chunk_trouble(read)? {
                Ok((at, mut data)) => {
                    data.push((at, at + lead));
                    (joined(data), None)
                }
                Err(state) => (Vec::new(), Some(state)),
            };
            Ok(ChunkRanges {
                index: w.index as usize,
                level: w.level,
                window: w.window,
                ranges,
                trouble,
            })
        };
        let all = self.pool().map_init(wants, |_| (), |(), w| one(w));
        all.into_iter().collect()
    }
}

/// The error for a level the part does not have.
pub(crate) fn no_level(level: (i32, i32)) -> Error {
    let (x, y) = level;
    invalid(format!("Level coordinate ({x}, {y}) is invalid."))
}

/// `spans` (start and end) in order, those that meet as one.
fn joined(mut spans: Vec<(u64, u64)>) -> Vec<Range<u64>> {
    spans.sort_unstable();
    let mut out: Vec<Range<u64>> = Vec::with_capacity(spans.len());
    for (a, b) in spans.into_iter().filter(|(a, b)| a < b) {
        match out.last_mut() {
            Some(last) if a <= last.end => last.end = last.end.max(b),
            _ => out.push(a..b),
        }
    }
    out
}
