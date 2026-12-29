// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! Zeroed buffers, reused within a thread (no upstream counterpart: speed only).
//!
//! Upstream allocates its codec and pipeline buffers with `malloc` for each chunk, and the C
//! allocator hands the freed blocks straight back. The port's buffers are zeroed `Vec`s (it
//! cannot read memory it has not written); allocating a large one for each chunk costs fresh
//! pages, which the operating system faults in and clears before the zeroing even starts.
//! Here a buffer given back is kept, and taken again zeroed to the length asked: the same
//! contents as a new one, `n` zeros, so nothing a codec computes can change. A thread keeps
//! at most [`MAX_BUFFERS`] buffers of each element type and [`MAX_BYTES`] bytes in all, and
//! makes room for a new one by freeing others ([`take`]).

use std::cell::RefCell;
use std::collections::TryReserveError;

/// The most buffers a thread keeps, of each element type.
const MAX_BUFFERS: usize = 16;
/// The most bytes a thread keeps, of each element type.
const MAX_BYTES: usize = 256 << 20;

/// An element type the pool keeps buffers of: zero is its default.
pub(crate) trait Pooled: Copy + Default + 'static {
    /// What heavy-tier builds fill a [`reused`] buffer with.
    const PATTERN: Self;
    fn with_pool<R>(f: impl FnOnce(&mut Pool<Self>) -> R) -> Option<R>;
}

/// What a thread keeps of one element type.
pub(crate) struct Pool<T> {
    /// The buffers to take, those idle the longest first.
    idle: Vec<Vec<T>>,
    /// The bytes of the buffers taken and not given back, but for small ones.
    in_use: usize,
    /// The most `in_use` has been.
    peak: usize,
    /// The bytes held past `peak` ([`allow`]).
    spare: usize,
}

impl<T> Pool<T> {
    const fn new() -> Pool<T> {
        Pool {
            idle: Vec::new(),
            in_use: 0,
            peak: 0,
            spare: 0,
        }
    }

    /// Counts a buffer of `n` bytes among those in use.
    fn taken(&mut self, n: usize) {
        if n > SMALL_ROOM {
            self.in_use = self.in_use.saturating_add(n);
            self.peak = self.peak.max(self.in_use);
        }
    }
}

thread_local! {
    static POOL_U8: RefCell<Pool<u8>> = const { RefCell::new(Pool::new()) };
    static POOL_U16: RefCell<Pool<u16>> = const { RefCell::new(Pool::new()) };
    static POOL_U32: RefCell<Pool<u32>> = const { RefCell::new(Pool::new()) };
    static POOL_U64: RefCell<Pool<u64>> = const { RefCell::new(Pool::new()) };
    static POOL_I32: RefCell<Pool<i32>> = const { RefCell::new(Pool::new()) };
}

impl Pooled for u8 {
    const PATTERN: u8 = 0xA5;
    fn with_pool<R>(f: impl FnOnce(&mut Pool<u8>) -> R) -> Option<R> {
        // (None once the thread's storage is gone, at its exit)
        POOL_U8.try_with(|p| f(&mut p.borrow_mut())).ok()
    }
}

impl Pooled for u16 {
    const PATTERN: u16 = 0xA5A5;
    fn with_pool<R>(f: impl FnOnce(&mut Pool<u16>) -> R) -> Option<R> {
        POOL_U16.try_with(|p| f(&mut p.borrow_mut())).ok()
    }
}

impl Pooled for u32 {
    const PATTERN: u32 = 0xA5A5_A5A5;
    fn with_pool<R>(f: impl FnOnce(&mut Pool<u32>) -> R) -> Option<R> {
        POOL_U32.try_with(|p| f(&mut p.borrow_mut())).ok()
    }
}

impl Pooled for u64 {
    const PATTERN: u64 = 0xA5A5_A5A5_A5A5_A5A5;
    fn with_pool<R>(f: impl FnOnce(&mut Pool<u64>) -> R) -> Option<R> {
        POOL_U64.try_with(|p| f(&mut p.borrow_mut())).ok()
    }
}

impl Pooled for i32 {
    const PATTERN: i32 = 0x25A5_A5A5;
    fn with_pool<R>(f: impl FnOnce(&mut Pool<i32>) -> R) -> Option<R> {
        POOL_I32.try_with(|p| f(&mut p.borrow_mut())).ok()
    }
}

/// `n` zeros from the thread's pool ([`zeroed`]), given back when dropped: for a codec's
/// working buffers, which upstream `malloc`s (or keeps on the stack) for each chunk. The same
/// contents as `vec![0; n]`, which it falls back to (and aborts as) when no buffer can be had.
pub(crate) struct Kept<T: Pooled>(Vec<T>);

impl<T: Pooled> Kept<T> {
    pub(crate) fn zeroed(n: usize) -> Kept<T> {
        Kept(zeroed(n).unwrap_or_else(|_| vec![T::default(); n]))
    }

    /// No elements, and no buffer.
    pub(crate) fn none() -> Kept<T> {
        Kept(Vec::new())
    }

    /// `n` elements whose contents are unspecified ([`reused`]).
    pub(crate) fn reused(n: usize) -> Kept<T> {
        Kept::reused_of(n, n)
    }

    /// `n` elements whose contents are unspecified, of a size up to `bound` ([`reused_of`]).
    pub(crate) fn reused_of(n: usize, bound: usize) -> Kept<T> {
        Kept(reused_of(n, bound).unwrap_or_else(|_| vec![T::default(); n]))
    }
}

impl<T: Pooled> Drop for Kept<T> {
    fn drop(&mut self) {
        give_back(std::mem::take(&mut self.0));
    }
}

impl<T: Pooled> std::ops::Deref for Kept<T> {
    type Target = Vec<T>;
    fn deref(&self) -> &Vec<T> {
        &self.0
    }
}

impl<T: Pooled> std::ops::DerefMut for Kept<T> {
    fn deref_mut(&mut self) -> &mut Vec<T> {
        &mut self.0
    }
}

impl<T: Pooled + std::fmt::Debug> std::fmt::Debug for Kept<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// The largest buffer (in bytes) any small request may take: what a request of [`SMALL`]
/// allocates.
const SMALL_ROOM: usize = SMALL + SMALL / 8;
/// Requests of at most this many bytes neither make room for themselves nor count.
const SMALL: usize = 16 << 10;

/// The most bytes a thread's small buffers of one element type take.
pub(crate) const SMALL_KEPT: u64 = (MAX_BUFFERS * SMALL_ROOM) as u64;

/// The most bytes a request of at most `bound` bytes holds: the capacity of a new buffer, or of
/// the largest kept one it may take ([`take`]).
pub(crate) const fn held(bound: u64) -> u64 {
    let new = bound.saturating_add(bound / 8);
    if new > SMALL_ROOM as u64 {
        new
    } else {
        SMALL_ROOM as u64
    }
}

/// Lets the thread keep `spare` bytes in byte buffers beyond the most it had in use at once
/// ([`take`]), until told otherwise: for a codec that uses its buffers one after another, which
/// would otherwise free one to make the next, for each chunk. Buffers of other types get none.
pub(crate) fn allow(spare: usize) {
    u8::with_pool(|p| p.spare = spare);
    u16::with_pool(|p| p.spare = 0);
    u32::with_pool(|p| p.spare = 0);
    u64::with_pool(|p| p.spare = 0);
    i32::with_pool(|p| p.spare = 0);
}

/// Lets the thread keep whatever its buffers were ([`give_back`]'s limits apart): for a write,
/// whose memory nothing promises (`Context::decode_memory` is for reads).
pub(crate) fn allow_all() {
    u8::with_pool(|p| p.spare = usize::MAX);
    u16::with_pool(|p| p.spare = usize::MAX);
    u32::with_pool(|p| p.spare = usize::MAX);
    u64::with_pool(|p| p.spare = usize::MAX);
    i32::with_pool(|p| p.spare = usize::MAX);
}

/// A kept buffer for `n` elements, of those the one with the least `key`; when there is none,
/// a new one with room for `room` elements (or for `n`, if so many cannot be had).
///
/// A buffer serves a request it is large enough for and not much too large: at most twice its
/// size, or what a request of `bound` elements (the most this one ever asks for) would get. And
/// a new one makes room for itself: idle buffers are freed until what the thread holds, in use
/// and kept, is no more than the most it ever had in use at once, and what it is [`allow`]ed;
/// first the smallest that makes room enough, or else the largest (a small one's place is not
/// made by freeing a large one the next chunk takes again). So, with nothing allowed, it holds no
/// more than its requests held at once may (each at most [`held`] of its bound, or twice its
/// size), but for small buffers: the estimate of a read's memory (`memory.rs`) rests on it.
fn take<T: Pooled, K: Ord>(
    n: usize,
    bound: usize,
    room: usize,
    key: impl Fn(&Vec<T>) -> K,
) -> Result<Vec<T>, TryReserveError> {
    let bytes = |n: usize| n.saturating_mul(size_of::<T>());
    let most = bytes(n)
        .saturating_mul(2)
        .max(usize::try_from(held(bytes(bound) as u64)).unwrap_or(usize::MAX));
    let kept = T::with_pool(|p| {
        let best = p
            .idle
            .iter()
            .enumerate()
            .filter(|(_, v)| v.capacity() >= n && bytes(v.capacity()) <= most)
            .min_by_key(|(_, v)| key(v))
            .map(|(i, _)| i);
        if let Some(i) = best {
            let v = p.idle.remove(i);
            p.taken(bytes(v.capacity()));
            return Some(v);
        }
        p.taken(bytes(room));
        let large = |v: &Vec<T>| bytes(v.capacity()) > SMALL_ROOM;
        let mut idle: usize = p
            .idle
            .iter()
            .filter(|v| large(v))
            .map(|v| bytes(v.capacity()))
            .sum();
        let most = p.peak.saturating_add(p.spare);
        while let Some(over) = p.in_use.saturating_add(idle).checked_sub(most)
            && over > 0
            && let Some(i) = (0..p.idle.len())
                .filter(|&i| large(&p.idle[i]))
                .min_by_key(|&i| {
                    let b = bytes(p.idle[i].capacity());
                    (b < over, b.abs_diff(over))
                })
        {
            idle -= bytes(p.idle.remove(i).capacity());
        }
        None
    })
    .flatten();
    if let Some(v) = kept {
        return Ok(v);
    }
    let mut v = Vec::new();
    if v.try_reserve_exact(room).is_err()
        && let Err(e) = v.try_reserve_exact(n)
    {
        T::with_pool(|p| p.in_use = p.in_use.saturating_sub(bytes(room)));
        return Err(e);
    }
    Ok(v)
}

/// `n` zeros: a kept buffer that fits (the smallest), or a new one. A new one that cannot
/// be allocated is an error, not an abort.
pub(crate) fn zeroed<T: Pooled>(n: usize) -> Result<Vec<T>, TryReserveError> {
    let mut v = take(n, n, n, |v: &Vec<T>| v.capacity())?;
    v.clear();
    v.resize(n, T::default());
    Ok(v)
}

/// `n` elements whose contents are unspecified: a kept buffer that fits (the one nearest in
/// length), as it was left, or new zeros. For a buffer each user writes before it reads, as upstream's
/// `malloc`ed output buffers are: the compressed buffer of a chunk, whose bound
/// (`exr_compress_max_buffer_size`, with the Huffman coder's spare bytes) is far larger than
/// what a codec writes. Heavy-tier builds fill it with a pattern instead, so that any read of
/// an element not written first would change an output the checks against Core and the wheel
/// compare.
pub(crate) fn reused<T: Pooled>(n: usize) -> Result<Vec<T>, TryReserveError> {
    reused_of(n, n)
}

/// [`reused`], for a size that differs from chunk to chunk up to `bound`: a larger buffer, of up
/// to that, serves it.
pub(crate) fn reused_of<T: Pooled>(n: usize, bound: usize) -> Result<Vec<T>, TryReserveError> {
    // the nearest in length: a shorter one is written up to `n`, and a longer one is cut to it,
    // which the next user of its old length pays for
    // (and room for a chunk that packs a little worse than this one)
    let room = n.saturating_add(n / 8);
    let mut v = take(n, bound, room, |v: &Vec<T>| {
        (v.len().abs_diff(n), v.capacity())
    })?;
    if v.len() >= n {
        v.truncate(n);
    } else {
        v.resize(n, T::default());
    }
    if cfg!(feature = "heavy") {
        v.fill(T::PATTERN);
    }
    Ok(v)
}

/// Keeps `v` for a later [`zeroed`] or [`reused`], within the thread's limits, in place of the
/// smallest buffer kept when there are [`MAX_BUFFERS`] and that one is smaller; otherwise
/// frees it.
pub(crate) fn give_back<T: Pooled>(v: Vec<T>) {
    let bytes = v.capacity() * size_of::<T>();
    T::with_pool(move |p| {
        if bytes > SMALL_ROOM {
            p.in_use = p.in_use.saturating_sub(bytes);
        }
        let p = &mut p.idle;
        let kept: usize = p.iter().map(|b| b.capacity() * size_of::<T>()).sum();
        if bytes == 0 || kept.saturating_add(bytes) > MAX_BYTES {
            return;
        }
        if p.len() < MAX_BUFFERS {
            p.push(v);
        } else if let Some(i) = (0..p.len()).min_by_key(|&i| p[i].capacity())
            && p[i].capacity() < v.capacity()
        {
            p.remove(i);
            p.push(v);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A buffer given back comes again as zeros, of the length asked, whatever it held.
    #[test]
    fn a_kept_buffer_comes_back_zeroed() {
        let mut v = zeroed::<u8>(1000).unwrap();
        v.fill(0xAB);
        give_back(v);
        let w = zeroed::<u8>(600).unwrap();
        assert_eq!(w.len(), 600);
        assert!(w.iter().all(|&b| b == 0));
        let mut x = zeroed::<u16>(10).unwrap();
        x.fill(7);
        give_back(x);
        assert_eq!(zeroed::<u16>(10).unwrap(), vec![0u16; 10]);
    }

    /// A [`Kept`] buffer goes back to the pool when dropped and comes again as zeros.
    #[test]
    fn a_kept_guard_gives_its_buffer_back() {
        let mut k = Kept::<u32>::zeroed(5000);
        k.fill(9);
        let cap = k.capacity();
        drop(k);
        let k = Kept::<u32>::zeroed(4000);
        assert_eq!(k.capacity(), cap);
        assert!(k.iter().all(|&v| v == 0));
    }

    /// Whatever sizes chunks ask for, in whatever order, what the thread holds stays within
    /// what the requests held at once may hold.
    #[test]
    fn a_thread_holds_no_more_than_its_requests_may() {
        // each chunk's requests: (the most it asks for, whether it says so)
        let kinds = [
            (300_000usize, true),
            (300_000, false),
            (310_000, false),
            (90_000, false),
            (2_000, false),
        ];
        let small = MAX_BUFFERS * SMALL_ROOM;
        let largest = held(310_000) as usize;
        let most: usize = kinds
            .iter()
            .map(|&(n, says)| if says { held(n as u64) as usize } else { 2 * n }.min(largest))
            .sum();
        let mut r = 1u64;
        for chunk in 0..20_000 {
            let mut live = Vec::new();
            for &(n, says) in &kinds {
                r = r
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                // full chunks, then ends of rows, then anything
                let n = match (chunk / 1000) % 3 {
                    0 if !says => n,
                    1 if chunk % 7 == 6 => n / 3,
                    _ => 1 + (r >> 33) as usize % n,
                };
                live.push(match says {
                    true => reused_of::<i32>(n / 4 + 1, 75_000).unwrap(),
                    false => reused::<i32>(n / 4 + 1).unwrap(),
                });
                let kept = i32::with_pool(|p| p.idle.iter().map(Vec::capacity).sum::<usize>());
                let held = live.iter().map(Vec::capacity).sum::<usize>() + kept.unwrap();
                assert!(4 * held <= most + small + 64, "{} {most} {small}", 4 * held);
            }
            // (some at once, some one after another)
            live.drain(..).for_each(give_back);
        }
    }

    /// A pipeline dropped without `decoding_destroy` or `encoding_destroy` gives its buffers back
    /// too: they do not stay counted in use, and the next pipeline takes them again.
    #[test]
    fn a_dropped_pipelines_buffers_come_back() {
        // (a thread of its own: its pool starts empty)
        std::thread::spawn(|| {
            let n = 1 << 20;
            let in_use = || u8::with_pool(|p| p.in_use).unwrap();
            let mut decode = crate::decoding::DecodePipeline::default();
            decode.packed_buffer = Some(reused(n).unwrap());
            decode.scratch_buffer_1 = Some(reused(n).unwrap());
            assert!(in_use() >= 2 * n);
            drop(decode);
            assert_eq!(in_use(), 0);
            let mut encode = crate::encoding::EncodePipeline::default();
            encode.packed_buffer = Some(reused(n).unwrap());
            encode.scratch_buffer_1 = Some(reused(n).unwrap());
            assert_eq!(u8::with_pool(|p| p.idle.len()), Some(0));
            drop(encode);
            assert_eq!(in_use(), 0);
            assert_eq!(u8::with_pool(|p| p.idle.len()), Some(2));
        })
        .join()
        .unwrap();
    }

    /// Room for a small buffer is made by freeing a small one, not the large one kept beside it.
    #[test]
    fn a_small_request_leaves_the_large_buffer() {
        std::thread::spawn(|| {
            let (large, small) = (
                reused::<u8>(8 << 20).unwrap(),
                reused::<u8>(1 << 20).unwrap(),
            );
            give_back(large);
            give_back(small);
            // (the small one kept is more than twice this)
            let v = reused::<u8>(400 << 10).unwrap();
            let kept = u8::with_pool(|p| p.idle.iter().map(Vec::capacity).collect::<Vec<_>>());
            assert_eq!(kept, Some(vec![(8 << 20) + (1 << 20)]));
            give_back(v);
        })
        .join()
        .unwrap();
    }
}
