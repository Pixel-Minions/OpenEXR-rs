// SPDX-License-Identifier: BSD-2-Clause
// Copyright (c) 2019, Aous Naman

//! Port of `ojph_mem.h` (external/OpenJPH/src/core/openjph/ojph_mem.h:1-290 @ OpenJPH 0.33.0)
//! and `ojph_mem.cpp` (external/OpenJPH/src/core/others/ojph_mem.cpp:1-143 @ OpenJPH 0.33.0):
//! line buffers. Upstream carves every buffer of a codestream out of one allocation
//! (`mem_fixed_allocator`), each aligned to 64 bytes, with `pre_size` elements before it for
//! the wavelet's extension; the port gives each line its own vector of the same layout, its
//! contents unspecified as upstream's: every sample is written before it is read, but for the
//! codestream's own lines, which it zeroes (docs/improvements.md, I-38).

use std::cell::RefCell;
use std::ops::{Deref, DerefMut};

use crate::arch::{BYTE_ALIGNMENT, calc_aligned_size};

/// The bytes of buffers a thread keeps for reuse, at most.
const POOL_BYTES: usize = 256 << 20;

/// A thread's buffers of one element type, by class (a power of two), kept for reuse: upstream carves a
/// codestream's buffers out of allocators it keeps from one codestream to the next
/// (`mem_fixed_allocator`, `mem_elastic_allocator`); here each buffer, given back when it is
/// dropped, serves the next chunk the thread decodes or encodes, instead of the allocator
/// being asked again for each line of each chunk (which threads decoding at once contend for).
pub(crate) struct Pool<T> {
    /// The buffers of 2^i elements.
    free: [Vec<Box<[T]>>; CLASSES],
    /// The bytes of `free`'s buffers.
    kept: usize,
    /// The bytes of the buffers taken and not given back.
    in_use: usize,
    /// The most `in_use` has been.
    peak: usize,
}

/// The size classes of a [`Pool`]: a power of two for each bit of a size.
const CLASSES: usize = usize::BITS as usize;

impl<T> Pool<T> {
    const fn new() -> Pool<T> {
        Pool {
            free: [const { Vec::new() }; CLASSES],
            kept: 0,
            in_use: 0,
            peak: 0,
        }
    }

    /// A kept buffer of a class. When there is none, buffers of other classes are freed until
    /// what the thread holds with the new one, in use and kept, is no more than the most it ever
    /// had in use at once (the estimate of a read's memory rests on it).
    fn take(&mut self, class: usize) -> Option<Box<[T]>> {
        let bytes = class * size_of::<T>();
        self.in_use += bytes;
        self.peak = self.peak.max(self.in_use);
        if let Some(v) = self.free[class.ilog2() as usize].pop() {
            self.kept -= bytes;
            return Some(v);
        }
        while self.in_use + self.kept > self.peak {
            // (the class that holds the most)
            let held = |i: &usize| (self.free[*i].len() << i, *i);
            let i = (0..CLASSES).max_by_key(held)?;
            self.free[i].pop()?;
            self.kept -= size_of::<T>() << i;
        }
        None
    }

    fn give_back(&mut self, v: Box<[T]>) {
        let class = v.len() - align_slack::<T>();
        let bytes = class * size_of::<T>();
        self.in_use = self.in_use.saturating_sub(bytes);
        if self.kept + bytes <= POOL_BYTES {
            self.kept += bytes;
            self.free[class.ilog2() as usize].push(v);
        }
    }
}

/// An element type a [`Pooled`] buffer holds, with its thread's pool.
pub(crate) trait Poolable: Copy + Default + 'static {
    /// What heavy-tier builds fill an unspecified buffer with.
    const PATTERN: Self;
    fn with_pool<R>(f: impl FnOnce(&mut Pool<Self>) -> R) -> Option<R>;
}

macro_rules! poolable {
    ($t:ty, $pool:ident, $pattern:expr) => {
        thread_local! {
            static $pool: RefCell<Pool<$t>> = const { RefCell::new(Pool::new()) };
        }
        impl Poolable for $t {
            const PATTERN: $t = $pattern;
            fn with_pool<R>(f: impl FnOnce(&mut Pool<Self>) -> R) -> Option<R> {
                $pool
                    .try_with(|p| p.try_borrow_mut().ok().map(|mut p| f(&mut p)))
                    .ok()
                    .flatten()
            }
        }
    };
}

poolable!(i32, POOL_I32, 0x25A5_A5A5);
poolable!(i64, POOL_I64, 0x25A5_A5A5_25A5_A5A5);
poolable!(u8, POOL_U8, 0xA5);
poolable!(f32, POOL_F32, 1.0e9);
poolable!(u32, POOL_U32, 0xA5A5_A5A5);
poolable!(u64, POOL_U64, 0xA5A5_A5A5_A5A5_A5A5);

/// A buffer of `T`s taken from the thread's [`Pool`] and given back to it when dropped, its first
/// element aligned to 64 bytes, as upstream aligns each of its own (`calc_aligned_ptr`).
#[derive(Default)]
pub(crate) struct Pooled<T: Poolable> {
    /// The allocation, zeroed when it was made: a class of elements and [`align_slack`].
    v: Box<[T]>,
    /// Where the buffer starts in it.
    at: usize,
    /// Where it ends.
    end: usize,
}

/// The elements an allocation has beyond its class, for the buffer to start aligned.
const fn align_slack<T>() -> usize {
    BYTE_ALIGNMENT as usize / size_of::<T>()
}

impl<T: Poolable> Pooled<T> {
    /// `n` zeros: a buffer of that size class the thread kept, cleared, or a new one.
    pub(crate) fn zeroed(n: usize) -> Self {
        let mut b = Self::unspecified(n);
        b.fill(T::default());
        b
    }

    /// `n` elements whose contents are unspecified, as upstream leaves its own: for a buffer
    /// written before it is read. Heavy-tier builds fill it with a pattern, so that a read of
    /// an element not written first would change an output the checks compare.
    pub(crate) fn unspecified(n: usize) -> Self {
        if n == 0 {
            return Self::default();
        }
        let class = n.next_power_of_two();
        let kept = T::with_pool(|p| p.take(class)).flatten();
        #[cfg_attr(not(feature = "heavy"), allow(unused_mut))]
        let mut v = kept
            .unwrap_or_else(|| vec![T::default(); class + align_slack::<T>()].into_boxed_slice());
        let at = v.as_ptr().align_offset(BYTE_ALIGNMENT as usize);
        let at = if at < align_slack::<T>() { at } else { 0 };
        #[cfg(feature = "heavy")]
        v.fill(T::PATTERN);
        Pooled { v, at, end: at + n }
    }
}

impl<T: Poolable> Drop for Pooled<T> {
    fn drop(&mut self) {
        let v = std::mem::take(&mut self.v);
        if v.is_empty() {
            return;
        }
        T::with_pool(move |p| p.give_back(v));
    }
}

impl<T: Poolable> Clone for Pooled<T> {
    fn clone(&self) -> Self {
        let mut c = Pooled::unspecified(self.len());
        c.copy_from_slice(self);
        c
    }
}

impl<T: Poolable> Deref for Pooled<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        &self.v[self.at..self.end]
    }
}

impl<T: Poolable> DerefMut for Pooled<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.v[self.at..self.end]
    }
}

impl<T: Poolable + std::fmt::Debug> std::fmt::Debug for Pooled<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.deref().fmt(f)
    }
}

thread_local! {
    static SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// The most bytes of precinct scratch a thread keeps: what the streams the library writes need
/// is 5.4 MiB.
const SCRATCH_BYTES: usize = 8 << 20;

/// A codestream's precinct scratch, megabytes of which a precinct uses a few bytes: the
/// thread's, taken by one codestream after another. Its contents are unspecified, as
/// upstream's; every tag tree is written before it is read.
#[derive(Debug, Clone, Default)]
pub(crate) struct Scratch(Vec<u8>);

impl Scratch {
    pub(crate) fn of(n: usize) -> Self {
        let mut v = SCRATCH.try_with(RefCell::take).unwrap_or_default();
        if v.len() < n {
            drop(v);
            v = vec![0; n];
        }
        if cfg!(feature = "heavy") {
            v[..n].fill(0xA5);
        }
        Scratch(v)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let v = std::mem::take(&mut self.0);
        if (1..=SCRATCH_BYTES).contains(&v.len()) {
            let _ = SCRATCH.try_with(|s| {
                let mut s = s.borrow_mut();
                if s.len() < v.len() {
                    *s = v;
                }
            });
        }
    }
}

impl Deref for Scratch {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl DerefMut for Scratch {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

/// `line_buf`'s flags (external/OpenJPH/src/core/openjph/ojph_mem.h:163-171 @ OpenJPH 0.33.0).
pub(crate) const LFT_UNDEFINED: u32 = 0x00;
pub(crate) const LFT_32BIT: u32 = 0x04;
pub(crate) const LFT_64BIT: u32 = 0x08;
pub(crate) const LFT_INTEGER: u32 = 0x10;
pub(crate) const LFT_SIZE_MASK: u32 = 0x0F;

/// A line's samples: `si32`, `si64` or `float` (upstream's union of pointers).
#[derive(Debug, Clone, Default)]
pub(crate) enum LineData {
    #[default]
    None,
    I32(Pooled<i32>),
    I64(Pooled<i64>),
    F32(Pooled<f32>),
}

/// Port of `line_buf` (external/OpenJPH/src/core/openjph/ojph_mem.h:160-190 @ OpenJPH 0.33.0):
/// a line of `size` samples with `pre_size` samples before it. `data` holds the samples from
/// the first of the `pre_size` ones: sample `i` of the line is element `pre_size + i`.
#[derive(Debug, Clone, Default)]
pub(crate) struct LineBuf {
    pub(crate) size: usize,
    pub(crate) pre_size: u32,
    pub(crate) flags: u32,
    pub(crate) data: LineData,
}

/// The elements a buffer of `num_ele` samples of `elem` bytes takes after its start, as
/// `post_alloc_data` reserves them (`calc_aligned_size`), with the slack of the alignment.
fn reserved(num_ele: usize, elem: usize) -> usize {
    let n = BYTE_ALIGNMENT as usize;
    calc_aligned_size(num_ele, elem, n) + n.div_ceil(elem)
}

/// `n` samples rounded up to whole vectors of `lanes`, where the lines have `rooms` for them:
/// upstream's SIMD loops end so, in the lines' padding, whose samples nothing reads. `n` itself
/// where a line has no such room.
#[inline]
pub(crate) fn whole(n: u32, lanes: u32, rooms: &[usize]) -> u32 {
    let up = n.next_multiple_of(lanes);
    if rooms.iter().all(|&room| up as usize <= room) {
        up
    } else {
        n
    }
}

/// The elements of `elem` bytes a line's buffer has before its sample 0: at least `pre_size`, and
/// whole alignments of them, for sample 0 to be aligned as `post_alloc_data` aligns it.
fn lead(pre_size: u32, elem: u32) -> u32 {
    pre_size.next_multiple_of(BYTE_ALIGNMENT / elem)
}

impl LineBuf {
    /// The samples the line has from its sample `at` on, its padding with them.
    #[inline]
    pub(crate) fn room(&self, at: u32) -> usize {
        let len = match &self.data {
            LineData::None => 0,
            LineData::I32(v) => v.len(),
            LineData::I64(v) => v.len(),
            LineData::F32(v) => v.len(),
        };
        len.saturating_sub(self.pre_size as usize + at as usize)
    }

    /// Port of `line_buf::wrap` (external/OpenJPH/src/core/others/ojph_mem.cpp:53-80
    /// @ OpenJPH 0.33.0) on a buffer of `post_alloc_data<si32>`: an integer line of 32 bits.
    pub(crate) fn new_i32(num_ele: usize, pre_size: u32) -> Self {
        let pre_size = lead(pre_size, 4);
        LineBuf {
            size: num_ele,
            pre_size,
            flags: LFT_32BIT | LFT_INTEGER,
            data: LineData::I32(Pooled::unspecified(
                pre_size as usize + reserved(num_ele, 4),
            )),
        }
    }

    /// `line_buf::wrap` on a buffer of `post_alloc_data<si64>`: an integer line of 64 bits.
    pub(crate) fn new_i64(num_ele: usize, pre_size: u32) -> Self {
        let pre_size = lead(pre_size, 8);
        LineBuf {
            size: num_ele,
            pre_size,
            flags: LFT_64BIT | LFT_INTEGER,
            data: LineData::I64(Pooled::unspecified(
                pre_size as usize + reserved(num_ele, 8),
            )),
        }
    }

    /// `line_buf::wrap` on a buffer of `post_alloc_data<float>`.
    pub(crate) fn new_f32(num_ele: usize, pre_size: u32) -> Self {
        let pre_size = lead(pre_size, 4);
        LineBuf {
            size: num_ele,
            pre_size,
            flags: LFT_32BIT,
            data: LineData::F32(Pooled::unspecified(
                pre_size as usize + reserved(num_ele, 4),
            )),
        }
    }

    /// The line's `si32` samples from sample 0 (`line->i32`).
    pub(crate) fn i32(&self) -> &[i32] {
        match &self.data {
            LineData::I32(v) => &v[self.pre_size as usize..],
            _ => panic!("a 32-bit integer line"),
        }
    }

    pub(crate) fn i32_mut(&mut self) -> &mut [i32] {
        let p = self.pre_size as usize;
        match &mut self.data {
            LineData::I32(v) => &mut v[p..],
            _ => panic!("a 32-bit integer line"),
        }
    }

    /// The line's `si64` samples from sample 0 (`line->i64`).
    pub(crate) fn i64(&self) -> &[i64] {
        match &self.data {
            LineData::I64(v) => &v[self.pre_size as usize..],
            _ => panic!("a 64-bit integer line"),
        }
    }

    pub(crate) fn i64_mut(&mut self) -> &mut [i64] {
        let p = self.pre_size as usize;
        match &mut self.data {
            LineData::I64(v) => &mut v[p..],
            _ => panic!("a 64-bit integer line"),
        }
    }

    /// The line's `float` samples from sample 0 (`line->f32`).
    pub(crate) fn f32(&self) -> &[f32] {
        match &self.data {
            LineData::F32(v) => &v[self.pre_size as usize..],
            _ => panic!("a float line"),
        }
    }

    pub(crate) fn f32_mut(&mut self) -> &mut [f32] {
        let p = self.pre_size as usize;
        match &mut self.data {
            LineData::F32(v) => &mut v[p..],
            _ => panic!("a float line"),
        }
    }

    /// All of an `si32` line's elements, `pre_size` before sample 0 (`line->i32 - pre_size`).
    pub(crate) fn raw_i32_mut(&mut self) -> (&mut [i32], usize) {
        let p = self.pre_size as usize;
        match &mut self.data {
            LineData::I32(v) => (v, p),
            _ => panic!("a 32-bit integer line"),
        }
    }

    pub(crate) fn raw_i64_mut(&mut self) -> (&mut [i64], usize) {
        let p = self.pre_size as usize;
        match &mut self.data {
            LineData::I64(v) => (v, p),
            _ => panic!("a 64-bit integer line"),
        }
    }

    pub(crate) fn raw_f32_mut(&mut self) -> (&mut [f32], usize) {
        let p = self.pre_size as usize;
        match &mut self.data {
            LineData::F32(v) => (v, p),
            _ => panic!("a float line"),
        }
    }
}
