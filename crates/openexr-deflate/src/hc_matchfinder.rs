// SPDX-License-Identifier: MIT
// Copyright 2016 Eric Biggers

//! Port of `hc_matchfinder.h` (external/deflate/lib/hc_matchfinder.h:1-401 @ libdeflate
//! v1.26): Lempel-Ziv matchfinding with a hash table of linked lists, for the greedy and lazy
//! compressors, for x86-64 (`UNALIGNED_ACCESS_IS_FAST`).
//!
//! The struct's three tables are one array, as upstream's struct is one block of memory that
//! `matchfinder_rebase` slides at once. Upstream leaves `next_tab` uninitialized; here it
//! starts zeroed, and as upstream, no entry is read before it is written.

use crate::matchfinder_common::{
    MATCHFINDER_WINDOW_SIZE, load_u32, loaded_u32_to_u24, lz_extend, lz_hash,
};

/// A position, as upstream's `mf_pos_t` plus 32768: counted from a window before the base, so
/// that it is never negative and indexes the bytes a search reads. 0 is `MATCHFINDER_INITVAL`.
type Node = u16;

/// Port of `HC_MATCHFINDER_HASH3_ORDER` (external/deflate/lib/hc_matchfinder.h:112
/// @ libdeflate v1.26).
const HC_MATCHFINDER_HASH3_ORDER: u32 = 15;
/// Port of `HC_MATCHFINDER_HASH4_ORDER` (external/deflate/lib/hc_matchfinder.h:113
/// @ libdeflate v1.26).
const HC_MATCHFINDER_HASH4_ORDER: u32 = 16;

const HASH3_SIZE: usize = 1 << HC_MATCHFINDER_HASH3_ORDER;
const HASH4_SIZE: usize = 1 << HC_MATCHFINDER_HASH4_ORDER;
const WINDOW: usize = MATCHFINDER_WINDOW_SIZE as usize;
/// Where `hash4_tab` and `next_tab` start in the array.
const HASH4_AT: usize = HASH3_SIZE;
const NEXT_AT: usize = HASH3_SIZE + HASH4_SIZE;

/// Port of `struct hc_matchfinder` (external/deflate/lib/hc_matchfinder.h:118-131 @ libdeflate
/// v1.26): `hash3_tab`, the hash table for finding length 3 matches; `hash4_tab`, the first
/// nodes of the linked lists of length 4 matches; and `next_tab`, the "next node" of each
/// position in the window.
pub(crate) struct HcMatchfinder {
    tabs: Box<[Node; TABS]>,
}

/// The three tables' length.
const TABS: usize = NEXT_AT + WINDOW;

// Indices into the tables, masked to their sizes: the masks change no index (a hash code is
// below its table's size, `lz_hash`; a position is below the window's), but let the
// compiler see each access is in bounds.
#[inline]
fn h3(hash3: usize) -> usize {
    hash3 & (HASH3_SIZE - 1)
}
#[inline]
fn h4(hash4: usize) -> usize {
    HASH4_AT + (hash4 & (HASH4_SIZE - 1))
}
#[inline]
fn nx(pos: usize) -> usize {
    NEXT_AT + (pos & (WINDOW - 1))
}

/// Upstream's `next_hashes`: the next string's two hash codes; and what their buckets hold.
///
/// Upstream prefetches the buckets (`prefetchw`, external/deflate/lib/hc_matchfinder.h:238-239,
/// 395-396 @ libdeflate v1.26). Here they are read, right after the last string is inserted and
/// so as the next search would find them, which brings their cache lines in ahead of use too.
#[derive(Clone, Copy)]
pub(crate) struct NextString {
    hash3: u32,
    hash4: u32,
    node3: u32,
    node4: u32,
}

impl NextString {
    /// Before the first string: hash codes 0, whose buckets are empty.
    pub(crate) const FIRST: NextString = NextString {
        hash3: 0,
        hash4: 0,
        node3: 0,
        node4: 0,
    };
}

/// Upstream's `in_base`, the matchfinder's base; with the bytes a search can reach from it: from
/// the window before the base on (from the first base's own start on: nothing is before it).
pub(crate) struct Base<'a> {
    data: &'a [u8],
    base: usize,
    bytes: &'a [u8],
    /// What makes a node's 16 bits an index into `bytes`.
    mask: u32,
}

impl<'a> Base<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Base<'a> {
        Base {
            data,
            base: 0,
            bytes: data,
            mask: 0x7FFF,
        }
    }

    /// Moves the base a window ahead.
    #[inline]
    fn slide(&mut self) {
        self.bytes = &self.data[self.base..];
        self.base += WINDOW;
        self.mask = 0xFFFF;
    }
}

/// Port of `matchfinder_rebase` (external/deflate/lib/matchfinder_common.h:136-158 @ libdeflate
/// v1.26) for one entry: slid back by a window, or empty when it leaves it.
#[inline(always)]
fn rebased(d: u32) -> u32 {
    d.saturating_sub(MATCHFINDER_WINDOW_SIZE)
}

impl HcMatchfinder {
    pub(crate) fn new() -> HcMatchfinder {
        HcMatchfinder {
            tabs: vec![0; TABS].into_boxed_slice().try_into().unwrap(),
        }
    }

    /// Port of `hc_matchfinder_init` (external/deflate/lib/hc_matchfinder.h:134-141
    /// @ libdeflate v1.26): prepares the matchfinder for a new input buffer.
    pub(crate) fn init(&mut self) {
        self.tabs[..NEXT_AT].fill(0);
    }

    /// Port of `hc_matchfinder_slide_window` (external/deflate/lib/hc_matchfinder.h:143-149
    /// @ libdeflate v1.26).
    fn slide_window(&mut self) {
        for d in self.tabs.iter_mut() {
            *d = d.saturating_sub(MATCHFINDER_WINDOW_SIZE as Node);
        }
    }

    /// The string that starts with the 4 bytes `seq`, the next one to insert.
    #[inline(always)]
    fn next_string(&self, seq: u32) -> NextString {
        let hash3 = lz_hash(loaded_u32_to_u24(seq), HC_MATCHFINDER_HASH3_ORDER);
        let hash4 = lz_hash(seq, HC_MATCHFINDER_HASH4_ORDER);
        NextString {
            hash3,
            hash4,
            node3: u32::from(self.tabs[h3(hash3 as usize)]),
            node4: u32::from(self.tabs[h4(hash4 as usize)]),
        }
    }

    #[inline]
    fn next(&self, node: u32) -> u32 {
        u32::from(self.tabs[nx(node as usize)])
    }

    /// Port of `hc_matchfinder_longest_match` (external/deflate/lib/hc_matchfinder.h:182-338
    /// @ libdeflate v1.26): the longest match for the string at `in_next` that is
    /// longer than `best_len`, searching at most `max_search_depth` candidates, stopping at
    /// `nice_len`; inserts the string. `base` is the matchfinder's base (it slides a
    /// window when `in_next` reaches it), and `next` the string's hash codes, replaced by the
    /// next one's. Returns the length, with the offset in `offset_ret`; a length not
    /// above the given `best_len` means no match was found.
    #[allow(clippy::too_many_arguments)]
    #[inline(always)] // forceinline upstream
    pub(crate) fn longest_match(
        &mut self,
        base: &mut Base<'_>,
        in_next: usize,
        mut best_len: u32,
        max_len: u32,
        nice_len: u32,
        max_search_depth: u32,
        next: &mut NextString,
        offset_ret: &mut u32,
    ) -> u32 {
        let mut depth_remaining = max_search_depth;
        let mut cur_pos = (in_next - base.base) as u32;

        if cur_pos == MATCHFINDER_WINDOW_SIZE {
            self.slide_window();
            base.slide();
            cur_pos = 0;
            next.node3 = rebased(next.node3);
            next.node4 = rebased(next.node4);
        }

        let cutoff = cur_pos;
        let cur_node = cur_pos + MATCHFINDER_WINDOW_SIZE;

        // (a node is an index of 16 bits, which one compare finds in bounds)
        let (win, mask) = (base.bytes, base.mask);
        let at = |node: u32| (node & mask) as usize;
        let cur = at(cur_node);
        let mut best_match = cur;

        'out: {
            if max_len < 5 {
                // can we read 4 bytes from 'in_next + 1'?
                break 'out;
            }

            // Get the precomputed hash codes.
            let hash3 = next.hash3 as usize;
            let hash4 = next.hash4 as usize;

            // From the hash buckets, get the first node of each linked list.
            let cur_node3 = next.node3;
            let mut cur_node4 = next.node4;

            // Update for length 3 matches. This replaces the singleton node in the 'hash3'
            // bucket with the node for the current sequence.
            self.tabs[h3(hash3)] = cur_node as Node;

            // Update for length 4 matches. This prepends the node for the current sequence to
            // the linked list in the 'hash4' bucket.
            self.tabs[h4(hash4)] = cur_node as Node;
            self.tabs[nx(cur_pos as usize)] = cur_node4 as Node;

            // Compute the next hash codes.
            *next = self.next_string(load_u32(win, cur + 1));

            let seq4 = load_u32(win, cur);
            if best_len < 4 {
                // No match of length >= 4 found yet?

                // Check for a length 3 match if needed.
                if cur_node3 <= cutoff {
                    break 'out;
                }

                if best_len < 3 {
                    let matchptr = at(cur_node3);
                    if loaded_u32_to_u24(load_u32(win, matchptr) ^ seq4) == 0 {
                        best_len = 3;
                        best_match = matchptr;
                    }
                }

                // Check for a length 4 match.
                if cur_node4 <= cutoff {
                    break 'out;
                }

                let mut matchptr;
                loop {
                    // No length 4 match found yet. Check the first 4 bytes.
                    matchptr = at(cur_node4);

                    if load_u32(win, matchptr) == seq4 {
                        break;
                    }

                    // The first 4 bytes did not match. Keep trying.
                    depth_remaining = depth_remaining.wrapping_sub(1);
                    if depth_remaining == 0 {
                        break 'out;
                    }
                    cur_node4 = self.next(cur_node4);
                    if cur_node4 <= cutoff {
                        break 'out;
                    }
                }

                // Found a match of length >= 4. Extend it to its full length.
                best_match = matchptr;
                best_len = lz_extend(win, cur, best_match, 4, max_len);
                if best_len >= nice_len {
                    break 'out;
                }
                cur_node4 = self.next(cur_node4);
                depth_remaining = depth_remaining.wrapping_sub(1);
                if cur_node4 <= cutoff || depth_remaining == 0 {
                    break 'out;
                }
            } else if cur_node4 <= cutoff || best_len >= nice_len {
                break 'out;
            }

            // Check for matches of length >= 5.
            loop {
                // (each candidate's last 4 bytes, from the start of its first)
                let tails = &win[best_len as usize - 3..];
                let tail4 = load_u32(tails, cur);
                let mut matchptr;
                loop {
                    matchptr = at(cur_node4);

                    // Already found a length 4 match. Try for a longer match; start by
                    // checking either the last 4 bytes and the first 4 bytes, or the last
                    // byte. (The last byte, the one which would extend the match length by
                    // 1, is the most important.)
                    if load_u32(tails, matchptr) == tail4 && load_u32(win, matchptr) == seq4 {
                        break;
                    }

                    // Continue to the next node in the list.
                    depth_remaining = depth_remaining.wrapping_sub(1);
                    if depth_remaining == 0 {
                        break 'out;
                    }
                    cur_node4 = self.next(cur_node4);
                    if cur_node4 <= cutoff {
                        break 'out;
                    }
                }

                let len = lz_extend(win, cur, matchptr, 4, max_len);
                if len > best_len {
                    // This is the new longest match.
                    best_len = len;
                    best_match = matchptr;
                    if best_len >= nice_len {
                        break 'out;
                    }
                }

                // Continue to the next node in the list.
                cur_node4 = self.next(cur_node4);
                depth_remaining = depth_remaining.wrapping_sub(1);
                if cur_node4 <= cutoff || depth_remaining == 0 {
                    break 'out;
                }
            }
        }
        *offset_ret = (cur - best_match) as u32;
        best_len
    }

    /// Port of `hc_matchfinder_skip_bytes` (external/deflate/lib/hc_matchfinder.h:360-399
    /// @ libdeflate v1.26): advances the matchfinder past `count` strings from `in_next` of
    /// the data (whose end is `in_end`), inserting each without searching; nothing is done when
    /// fewer than `count + 5` bytes remain.
    #[inline(always)] // forceinline upstream
    pub(crate) fn skip_bytes(
        &mut self,
        base: &mut Base<'_>,
        in_next: usize,
        in_end: usize,
        count: u32,
        next: &mut NextString,
    ) {
        if (count as usize) + 5 > in_end - in_next {
            return;
        }

        let mut cur_pos = (in_next - base.base) as u32;
        let mut hash3 = next.hash3 as usize;
        let mut hash4 = next.hash4 as usize;
        let mut next_hashseq = 0;
        for seq in base.data[in_next + 1..][..count as usize + 3].windows(4) {
            if cur_pos == MATCHFINDER_WINDOW_SIZE {
                self.slide_window();
                base.slide();
                cur_pos = 0;
            }
            let node = (cur_pos + MATCHFINDER_WINDOW_SIZE) as Node;
            self.tabs[h3(hash3)] = node;
            self.tabs[nx(cur_pos as usize)] = self.tabs[h4(hash4)];
            self.tabs[h4(hash4)] = node;

            next_hashseq = load_u32(seq, 0);
            hash3 = lz_hash(loaded_u32_to_u24(next_hashseq), HC_MATCHFINDER_HASH3_ORDER) as usize;
            hash4 = lz_hash(next_hashseq, HC_MATCHFINDER_HASH4_ORDER) as usize;
            cur_pos += 1;
        }
        *next = self.next_string(next_hashseq);
    }
}
