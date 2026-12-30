// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! Reading ahead of a run of chunks (no upstream counterpart: speed only,
//! docs/improvements.md, I-47).
//!
//! Core reads a chunk's leader, then its data; an uncompressed chunk, a channel's line at a
//! time. Each is a call to the system, and on Windows the calls on one file wait for each
//! other, whichever threads make them. Here a thread that says which chunks it is about to read
//! ([`Context::read_ahead`]) has their bytes read many at a time, and Core's reads copied from
//! those. Only Core's own file stream is read ahead: a caller's stream is asked for what Core
//! asks for.
//!
//! What a read gives cannot change: a window holds the file's bytes, and a read it does not hold
//! whole, for whatever reason (the file ends, the storage fails), is made as if there were
//! none, with its own result and its own error. No byte outside the chunks named is read, and
//! none is read ahead twice, whatever the order of the chunks.

use std::cell::RefCell;
use std::marker::PhantomData;

use crate::chunk_info::ChunkInfo;
use crate::context::{Context, ContextCore, Held, ReadFn, read_quietly};
use crate::openexr_attr::Compression;

/// The most bytes read at once.
pub(crate) const WINDOW: u64 = 1 << 20;

/// Bytes of the file to read at once: whole chunks, one after another.
struct Window {
    from: u64,
    to: u64,
    /// Whether they were read already.
    used: bool,
}

struct Ahead {
    /// The context whose file is read ahead ([`ContextCore::id`]); 0 when none is.
    id: u64,
    /// In the file's order, apart from each other.
    windows: Vec<Window>,
    /// The bytes of the file `bytes` starts with, from the first to the end.
    from: u64,
    to: u64,
    /// The thread's, kept.
    bytes: Vec<u8>,
}

thread_local! {
    static AHEAD: RefCell<Ahead> = const {
        RefCell::new(Ahead { id: 0, windows: Vec::new(), from: 0, to: 0, bytes: Vec::new() })
    };
}

/// A thread's reads are made ahead while this lives ([`Context::read_ahead`]).
#[derive(Debug)]
pub struct ReadAhead<'c> {
    active: bool,
    /// (borrows the context, and stays on its thread)
    of: PhantomData<(&'c Context, *const ())>,
}

impl Drop for ReadAhead<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = AHEAD.try_with(|a| {
                let mut a = a.borrow_mut();
                a.id = 0;
                a.windows.clear();
                (a.from, a.to) = (0, 0);
            });
        }
    }
}

/// Gives `f` the `n` bytes at `offset` of `core`'s file, which `read` reads, if they are read ahead on this thread.
pub(crate) fn with_bytes<R>(
    core: &ContextCore,
    read: &ReadFn,
    offset: u64,
    n: usize,
    f: impl FnOnce(&[u8]) -> R,
) -> Option<R> {
    if !core.default_stream {
        return None;
    }
    let ahead = |a: &RefCell<Ahead>| {
        // (a stream's function that itself reads a file finds this borrowed: not ahead)
        let mut a = a.try_borrow_mut().ok()?;
        if a.id != core.id {
            return None;
        }
        let end = offset.checked_add(n as u64)?;
        if offset < a.from || end > a.to {
            let i = a.windows.partition_point(|w| w.to <= offset);
            let w = a.windows.get_mut(i)?;
            if w.used || offset < w.from || end > w.to {
                return None;
            }
            w.used = true;
            let (from, len) = (w.from, (w.to - w.from) as usize);
            (a.from, a.to) = (0, 0);
            if a.bytes.len() < len {
                a.bytes = vec![0; WINDOW as usize];
            }
            let got = read_quietly(read, &mut a.bytes[..len], from);
            (a.from, a.to) = (from, from + got.min(len) as u64);
            if offset < a.from || end > a.to {
                return None;
            }
        }
        let at = (offset - a.from) as usize;
        Some(f(&a.bytes[at..at + n]))
    };
    AHEAD.try_with(ahead).ok().flatten()
}

impl Context {
    /// Tells Core that the caller's read function only copies from memory, so that many small
    /// reads cost no more than one: an uncompressed chunk is then read straight into the
    /// caller's buffers, a line of a channel at a time as upstream reads it, and copied once
    /// (docs/improvements.md, I-46). What the reads give, and their errors, are the same.
    pub fn set_in_memory(&mut self, in_memory: bool) {
        self.in_memory = in_memory;
    }

    /// Gives Core the file's bytes where they are in memory, all or some: a compressed chunk
    /// whose data is there is decoded from it, without the copy that the read function would make
    /// for each (docs/improvements.md, I-51). Everything else is read as ever: chunks that are
    /// not there, headers, chunk tables and leaders, deep data and parts without compression.
    /// What a read gives, and its errors, are the same; but where the data is not copied,
    /// [`crate::decoding::DecodePipeline::packed_buffer`] is not filled.
    pub fn set_held(&mut self, held: Box<dyn Held>) {
        self.held = Some(held);
    }

    /// The data of compressed chunk `cinfo`, if it is in memory and nothing is wrong with the
    /// chunk that [`Self::read_chunk`] would find.
    ///
    /// Not of an uncompressed one: copied once, from where it is to the caller's buffers, it was
    /// read faster by one reader but slower by many at once, which the memory's speed limits
    /// (docs/improvements.md, I-51).
    pub(crate) fn held_chunk(&self, part_index: i32, cinfo: &ChunkInfo) -> Option<&[u8]> {
        let held = self.held.as_ref()?;
        let part = self.part_read_only(part_index).ok()?;
        let size = usize::try_from(cinfo.packed_size).ok()?;
        if size == 0
            || part.comp_type == Compression::NONE
            || (cinfo.idx < 0 || cinfo.idx >= part.chunk_count)
            || cinfo.type_ != part.storage_mode.0 as u8
            || cinfo.compression != part.comp_type.0 as u8
            || (self.file_size > 0
                && cinfo.data_offset.checked_add(cinfo.packed_size)? > self.file_size as u64)
        {
            return None;
        }
        let bytes = held.bytes_at(cinfo.data_offset, size)?;
        (bytes.len() == size).then_some(bytes)
    }

    /// Tells Core that this thread is about to read chunks of flat part `part_index`, each given
    /// by its place in the chunk table and the most bytes it takes there, its leader among them:
    /// until what this returns is dropped, its reads of them are made ahead, up to 1 MiB at a
    /// time, if the file is read through Core's own file stream. The chunk table is the only
    /// thing read here. What the reads give, and their errors, are the same.
    pub fn read_ahead(
        &self,
        part_index: i32,
        chunks: impl IntoIterator<Item = (usize, u64)>,
    ) -> ReadAhead<'_> {
        let active = self.start_ahead(part_index, chunks).unwrap_or(false);
        ReadAhead {
            active,
            of: PhantomData,
        }
    }

    fn start_ahead(
        &self,
        part_index: i32,
        chunks: impl IntoIterator<Item = (usize, u64)>,
    ) -> Option<bool> {
        let read = self.read_fn.as_ref().filter(|_| self.core.default_stream)?;
        let table = self.loaded_chunk_table(part_index)?;
        let starts = self.chunk_starts(read);
        let size = u64::try_from(self.file_size).unwrap_or(u64::MAX);
        // from each chunk's start to the next chunk's, whichever part's it is
        let mut spans: Vec<(u64, u64)> = (chunks.into_iter())
            .filter_map(|(i, most)| {
                let from = *table.get(i)?;
                let next = starts.get(starts.partition_point(|&s| s <= from));
                let to = from.saturating_add(most).min(size);
                Some((from, next.map_or(to, |&n| to.min(n))))
            })
            .filter(|&(from, to)| from != 0 && from < to && to - from <= WINDOW)
            .collect();
        spans.sort_unstable();
        AHEAD
            .try_with(|a| {
                let mut a = a.try_borrow_mut().ok()?;
                // (one at a time: a read inside another one is made as it is)
                if a.id != 0 {
                    return None;
                }
                a.windows.clear();
                for (from, to) in spans {
                    match a.windows.last_mut() {
                        Some(w) if from < w.to => {}
                        Some(w) if from == w.to && to - w.from <= WINDOW => w.to = to,
                        _ => a.windows.push(Window {
                            from,
                            to,
                            used: false,
                        }),
                    }
                }
                a.id = self.id;
                (a.from, a.to) = (0, 0);
                Some(true)
            })
            .ok()
            .flatten()
    }

    /// Where every chunk of the file starts, of every part, in the file's order: by the chunk
    /// tables as they are in the file. Only a hint of where a chunk ends; nothing is checked.
    fn chunk_starts(&self, read: &ReadFn) -> &[u64] {
        self.chunk_starts.get_or_init(|| {
            let mut all = Vec::new();
            if self.parts.len() > 1 {
                // (the tables lie one after another)
                let of = |p: &crate::context::Part| {
                    let n = 8 * u64::from(p.chunk_count.max(0).unsigned_abs());
                    (p.chunk_table_offset, p.chunk_table_offset.saturating_add(n))
                };
                let from = self.parts.iter().map(|p| of(p).0).min().unwrap_or(0);
                let to = self.parts.iter().map(|p| of(p).1).max().unwrap_or(0);
                if to - from <= 64 << 20 && i64::try_from(to).is_ok_and(|to| to <= self.file_size) {
                    let mut raw = vec![0; (to - from) as usize];
                    let got = read_quietly(read, &mut raw, from);
                    raw.truncate(got);
                    all.extend(
                        raw.as_chunks::<8>()
                            .0
                            .iter()
                            .map(|b| u64::from_le_bytes(*b)),
                    );
                }
            }
            for p in 0..self.parts.len() {
                all.extend(self.loaded_chunk_table(p as i32).unwrap_or_default());
            }
            all.sort_unstable();
            all.dedup();
            all
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::context::Initializer;
    use crate::upstream_tests::read::test_image_dir;

    type Reads = Arc<Mutex<Vec<(u64, u64)>>>;

    /// A context over `file` that notes the reads made of it, as if it were Core's own stream.
    fn noted(file: &Arc<Vec<u8>>) -> (Context, Reads) {
        let reads = Reads::default();
        let (data, notes, size) = (file.clone(), reads.clone(), file.len() as i64);
        let init = Initializer {
            read_fn: Some(Box::new(move |_, buf, at| {
                let from = &data[(at as usize).min(data.len())..];
                let n = buf.len().min(from.len());
                buf[..n].copy_from_slice(&from[..n]);
                notes.lock().unwrap().push((at, at + n as u64));
                n as i64
            })),
            size_fn: Some(Box::new(move || size)),
            ..Initializer::default()
        };
        let mut ctxt = Context::start_read(Some("noted"), Some(init)).expect("start_read");
        ctxt.core.default_stream = true;
        (ctxt, reads)
    }

    /// Whatever the order of the chunks, they are what the file holds, read in few pieces that
    /// hold nothing but them, none of it twice; and another context's reads are its own.
    #[test]
    fn chunks_are_read_together() {
        let path = test_image_dir() + "v1.7.test.interleaved.exr";
        let file = Arc::new(std::fs::read(&path).expect("test image"));
        let (ctxt, reads) = noted(&file);
        let (other, other_reads) = noted(&file);
        let dw = ctxt.get_data_window(0).unwrap();
        let first = ctxt.read_scanline_chunk_info(0, dw.min.y).unwrap();
        other.read_scanline_chunk_info(0, dw.min.y).unwrap();
        let lines = ctxt.get_scanlines_per_chunk(0).unwrap();
        let most = first.unpacked_size + 8;
        let all: Vec<usize> = (0..ctxt.get_chunk_count(0).unwrap() as usize).collect();
        let every = |step: usize| -> Vec<usize> {
            let n = all.len();
            assert!(n % step != 0);
            (0..n).map(|i| i * step % n).collect()
        };
        for order in [
            all.clone(),
            all.iter().rev().copied().collect(),
            every(7),
            all[3..9].to_vec(),
        ] {
            reads.lock().unwrap().clear();
            let ahead = ctxt.read_ahead(0, order.iter().map(|&i| (i, most)));
            let mut within = Vec::new();
            for &i in &order {
                let y = dw.min.y + i as i32 * lines;
                let c = ctxt.read_scanline_chunk_info(0, y).unwrap();
                let mut got = vec![0; c.packed_size as usize];
                ctxt.read_chunk(0, &c, Some(&mut got)).unwrap();
                let at = c.data_offset as usize;
                assert_eq!(got, file[at..at + got.len()]);
                within.push((c.data_offset - 8, c.data_offset + c.packed_size));

                other_reads.lock().unwrap().clear();
                other.read_scanline_chunk_info(0, y).unwrap();
                assert_eq!(other_reads.lock().unwrap().len(), 1);
            }
            drop(ahead);
            within.sort_unstable();
            let mut made = reads.lock().unwrap().clone();
            made.sort_unstable();
            // (the image is under 1 MiB, its chunks one after another)
            assert_eq!(made.len(), 1);
            assert_eq!(made[0], (within[0].0, within[within.len() - 1].1));
        }
        // once it is dropped, nothing is read ahead
        reads.lock().unwrap().clear();
        ctxt.read_scanline_chunk_info(0, dw.min.y).unwrap();
        assert_eq!(
            *reads.lock().unwrap(),
            [(first.data_offset - 8, first.data_offset)]
        );
    }

    /// A chunk said to take less than it does, or that the file ends inside of, is read as if
    /// nothing were read ahead.
    #[test]
    fn what_is_not_ahead_is_read_as_ever() {
        let path = test_image_dir() + "v1.7.test.interleaved.exr";
        let whole = Arc::new(std::fs::read(&path).expect("test image"));
        let (ctxt, _) = noted(&whole);
        let y = ctxt.get_data_window(0).unwrap().min.y;
        let c = ctxt.read_scanline_chunk_info(0, y).unwrap();
        let read = |ctxt: &Context| {
            let mut got = vec![7; c.packed_size as usize];
            let r = ctxt.read_chunk(0, &c, Some(&mut got));
            (r.map_err(|e| (e.code, e.message)), got)
        };
        let want = read(&ctxt);
        assert!(want.0.is_ok());
        for most in [0, 1, 8, 100, c.packed_size + 7, u64::MAX] {
            let _ahead = ctxt.read_ahead(0, [(0, most)]);
            assert_eq!(read(&ctxt), want, "{most}");
        }
        let cut = Arc::new(whole[..c.data_offset as usize + 5].to_vec());
        let (mut ctxt, _) = noted(&cut);
        // (a size the stream does not keep to: the read finds the end)
        ctxt.file_size = whole.len() as i64;
        let want = read(&ctxt);
        let _ahead = ctxt.read_ahead(0, [(0, u64::MAX)]);
        assert_eq!(read(&ctxt), want);
    }
}
