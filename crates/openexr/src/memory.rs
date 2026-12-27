// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! What a read will hold in memory, before it is made (the port's own): for a caller that
//! decides how many files or threads to read at once.

use crate::attribute::Storage;
use crate::chunks::no_level;
use crate::error::Result;
use crate::read::{InputPart, core, invalid};

/// The most memory a read holds at once, beside the caller's own buffers: never less than it
/// takes, and often two or three times as much (for DWAA and DWAB about ten times), since a chunk
/// is taken to pack to nothing less than its pixels, and its data to be the kind that takes the
/// most. `u64::MAX` where the header's sizes overflow.
///
/// Not counted: what the threads kept from earlier reads (the codecs' buffers, which this one
/// uses again), and for HTJ2K and LJ2K a stream divided otherwise than the library divides
/// its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadMemory {
    /// The packed bytes held: a chunk's on each thread. (A caller that fetches the file ahead
    /// of the reads holds those bytes besides: [`InputPart::read_pixels_ranges`] says how many.)
    pub packed: u64,
    /// The most each thread holds beside its packed bytes: the unpacked chunk, and the codec's
    /// buffers and tables.
    pub per_thread: u64,
    /// The most the read holds in all, on the threads asked about.
    pub total: u64,
}

/// What a read holds for each chunk whatever its size: where it is, what became of it (Core's
/// error for one refused).
const PER_CHUNK: u64 = 1024;

impl InputPart<'_> {
    /// The most memory [`InputPart::read_pixels`] or [`InputPart::read_pixels_report`] holds to
    /// read lines `y1` to `y2` of `channels` on `threads` threads (1 for
    /// [`crate::Threads::Serial`]). By the header alone: reads nothing.
    ///
    /// Fewer channels save little: a damaged chunk is decoded whole whichever are wanted.
    pub fn read_pixels_memory<N: AsRef<[u8]>>(
        &self,
        channels: &[N],
        y1: i32,
        y2: i32,
        threads: usize,
    ) -> Result<ReadMemory> {
        let (y1, y2) = if y2 < y1 { (y2, y1) } else { (y1, y2) };
        let h = self.header();
        let dw = h.data_window();
        self.check_lines(y1, y2)?;
        let rows = |size: i64| {
            let of = |y: i32| (i64::from(y) - i64::from(dw.min.y)) / size.max(1);
            (of(y2) - of(y1) + 1).unsigned_abs()
        };
        match h.storage() {
            Storage::Scanline => {
                let spc = self.ctx().get_scanlines_per_chunk(self.p());
                let n = rows(i64::from(spc.map_err(core)?));
                self.memory(channels.len(), n, n, 0, threads)
            }
            Storage::Tiled => {
                let (_, th) = self.tile_size((0, 0))?;
                let (nx, _) = self.num_tiles((0, 0))?;
                let n = rows(i64::from(th));
                // lines that are not all of the part's come through a row of tiles
                let across = (i64::from(dw.max.x) - i64::from(dw.min.x) + 1).unsigned_abs();
                let row = match (y1, y2) == (dw.min.y, dw.max.y) {
                    true => 0,
                    false => across
                        .saturating_mul(th.max(0).unsigned_abs().into())
                        .saturating_mul(4 * channels.len() as u64),
                };
                let tiles = n.saturating_mul(nx.max(0).unsigned_abs().into());
                self.memory(channels.len(), tiles, n, row, threads)
            }
            _ => Err(invalid("The part is not a flat one")),
        }
    }

    /// The most memory [`InputPart::read_tiles`] or [`InputPart::read_tiles_report`] holds to read
    /// tiles `dx` by `dy` of a level, as [`InputPart::read_pixels_memory`] gives it.
    pub fn read_tiles_memory<N: AsRef<[u8]>>(
        &self,
        channels: &[N],
        dx: (i32, i32),
        dy: (i32, i32),
        level: (i32, i32),
        threads: usize,
    ) -> Result<ReadMemory> {
        if self.header().storage() != Storage::Tiled || !self.is_valid_level(level.0, level.1) {
            return Err(no_level(level));
        }
        let count = |d: (i32, i32)| u64::from(d.1.abs_diff(d.0)) + 1;
        let tiles = count(dx).saturating_mul(count(dy));
        self.memory(channels.len(), tiles, count(dy), 0, threads)
    }

    /// The memory of a read of `chunks` chunks in `units` tasks, with `row` bytes of its own.
    fn memory(
        &self,
        channels: usize,
        chunks: u64,
        units: u64,
        row: u64,
        threads: usize,
    ) -> Result<ReadMemory> {
        let m = self.ctx().decode_memory(self.p()).map_err(core)?;
        let threads = (threads.max(1) as u64).min(units.max(1));
        let table = self.chunk_table_range()?;
        // a slice's share of each task's buffers, and its place in the read
        let shares = units.saturating_mul(channels as u64).saturating_mul(128);
        let shared = [
            (table.end - table.start).saturating_mul(2),
            chunks.saturating_mul(PER_CHUNK),
            shares,
            row,
            64 << 10,
        ];
        let packed = m.packed.saturating_mul(threads);
        let working = m.working.saturating_mul(threads);
        let total = shared
            .into_iter()
            .fold(packed.saturating_add(working), u64::saturating_add);
        Ok(ReadMemory {
            packed,
            per_thread: m.working,
            total,
        })
    }
}
