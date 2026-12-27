// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! Why a read came up short, kept beside Core's error codes (no upstream counterpart).
//!
//! Core gives one code, `EXR_ERR_READ_IO`, to a file that ends too soon and to a storage that
//! failed, and `EXR_ERR_BAD_CHUNK_LEADER` both to a damaged leader and to a chunk the file ends
//! inside of. A caller that reports each chunk's fate (the safe crate's `ReadReport`) needs
//! them apart. The places that know note it here, for the thread they run on; the codes and
//! messages stay upstream's. Nothing is written while reads succeed.

use std::cell::RefCell;

/// What kept bytes from being read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadTrouble {
    /// The storage failed: the read function returned an error, and reported this message
    /// (empty if it reported none).
    Storage(Vec<u8>),
    /// The bytes are past the end of the file.
    PastEnd,
}

#[derive(Default)]
struct Notes {
    trouble: Option<ReadTrouble>,
    /// The last message a read function reported, not yet claimed by the read that failed.
    message: Option<Vec<u8>>,
}

thread_local! {
    static NOTES: RefCell<Notes> = const { RefCell::new(Notes { trouble: None, message: None }) };
}

fn with<R>(f: impl FnOnce(&mut Notes) -> R) -> Option<R> {
    // (None once the thread's storage is gone, at its exit)
    NOTES.try_with(|n| f(&mut n.borrow_mut())).ok()
}

/// This thread's trouble since the last call, which forgets it. A storage failure stays over
/// a later short read.
pub fn take() -> Option<ReadTrouble> {
    with(std::mem::take).and_then(|n| n.trouble)
}

/// The bytes wanted are past the end of the file.
pub(crate) fn note_past_end() {
    with(|n| {
        n.trouble.get_or_insert(ReadTrouble::PastEnd);
    });
}

/// The storage failed, with `message`.
pub(crate) fn note_storage(message: Vec<u8>) {
    with(|n| {
        if !matches!(n.trouble, Some(ReadTrouble::Storage(_))) {
            n.trouble = Some(ReadTrouble::Storage(message));
        }
    });
}

/// The message a read function reports, before it returns its failure.
pub(crate) fn note_message(message: &[u8]) {
    with(|n| n.message = Some(message.to_vec()));
}

/// A read of `asked` bytes returned `got`.
pub(crate) fn note_read(asked: i64, got: i64) {
    if got < 0 {
        let message = with(|n| n.message.take()).flatten();
        note_storage(message.unwrap_or_default());
    } else if got < asked {
        note_past_end();
    }
}
