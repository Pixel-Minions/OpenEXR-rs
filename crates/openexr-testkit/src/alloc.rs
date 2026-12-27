// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! An allocator that counts the bytes a program holds, over the system's: for the tests that
//! check what a read costs in memory against what it was said to cost.
//!
//! ```
//! use openexr_testkit::alloc::{Counting, peak_of};
//!
//! #[global_allocator]
//! static ALLOCATOR: Counting = Counting;
//! # let _ = peak_of(|| ());
//! ```

#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

static HELD: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

/// The system's allocator, counted: by what is asked of it, not what it rounds that up to.
#[derive(Debug)]
pub struct Counting;

impl Counting {
    fn add(n: usize) {
        let held = HELD.fetch_add(n, Ordering::SeqCst) + n;
        PEAK.fetch_max(held, Ordering::SeqCst);
    }
}

// SAFETY: every call goes to `System` with the arguments it came with, and its answer comes back
// as it is; the counters are atomics, which allocate nothing.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        Counting::add(layout.size());
        // SAFETY: the caller's contract is `System`'s.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        Counting::add(layout.size());
        // SAFETY: the caller's contract is `System`'s.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller's contract is `System`'s, which gave `ptr` with this layout.
        unsafe { System.dealloc(ptr, layout) };
        HELD.fetch_sub(layout.size(), Ordering::SeqCst);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // (both at once, as when the bytes have to move)
        Counting::add(size);
        // SAFETY: the caller's contract is `System`'s, which gave `ptr` with this layout.
        let new = unsafe { System.realloc(ptr, layout, size) };
        HELD.fetch_sub(layout.size(), Ordering::SeqCst);
        new
    }
}

/// The most bytes held at any moment of `f`, on any thread, beyond those held before it; and
/// `f`'s result. (One at a time: other threads' allocations count too.)
pub fn peak_of<R>(f: impl FnOnce() -> R) -> (usize, R) {
    let before = HELD.load(Ordering::SeqCst);
    PEAK.store(before, Ordering::SeqCst);
    let r = f();
    (PEAK.load(Ordering::SeqCst).saturating_sub(before), r)
}
