// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! A file read at any place by several threads at once (the port's own).

use std::fs::File;
use std::io;
use std::sync::Arc;

/// Where a file's bytes come from, for [`crate::ReadOptions::open_read_at`]: a read says where
/// it starts, so that several threads read at once, with nothing between them. (A `Read + Seek`
/// has one place, and [`crate::ReadOptions::open_reader`] lets one thread read at a time.)
pub trait ReadAt: Send + Sync {
    /// Reads bytes from `offset` on into `buf`: how many, 0 only at the end of the file (or for
    /// an empty `buf`). Fewer than asked is no error: the rest is asked for again. Called from
    /// several threads at once.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize>;

    /// The file's size in bytes: asked for once, when it is opened.
    fn size(&self) -> io::Result<u64>;

    /// The `len` bytes of the file at `offset`, when all of them are in memory already, in one
    /// piece: a compressed chunk is then decoded from there, not copied by [`ReadAt::read_at`]
    /// first. They must be the bytes `read_at` gives. `None`, which is always right, when any of
    /// them is not (and by default): `read_at` is asked for them, and its result and its error
    /// are the read's. Called from several threads at once; not called for everything a read
    /// takes.
    fn bytes_at(&self, offset: u64, len: usize) -> Option<&[u8]> {
        let _ = (offset, len);
        None
    }
}

impl ReadAt for File {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        #[cfg(windows)]
        return std::os::windows::fs::FileExt::seek_read(self, buf, offset);
        #[cfg(unix)]
        return std::os::unix::fs::FileExt::read_at(self, buf, offset);
        #[cfg(not(any(windows, unix)))]
        return Err(io::Error::from(io::ErrorKind::Unsupported));
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }
}

impl ReadAt for Vec<u8> {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let from = usize::try_from(offset).map_or(self.len(), |o| o.min(self.len()));
        let n = buf.len().min(self.len() - from);
        buf[..n].copy_from_slice(&self[from..from + n]);
        Ok(n)
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.len() as u64)
    }

    fn bytes_at(&self, offset: u64, len: usize) -> Option<&[u8]> {
        held(self, offset, len)
    }
}

impl<T: ReadAt + ?Sized> ReadAt for Arc<T> {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        (**self).read_at(buf, offset)
    }

    fn size(&self) -> io::Result<u64> {
        (**self).size()
    }

    fn bytes_at(&self, offset: u64, len: usize) -> Option<&[u8]> {
        (**self).bytes_at(offset, len)
    }
}

impl<T: ReadAt + ?Sized> ReadAt for Box<T> {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        (**self).read_at(buf, offset)
    }

    fn size(&self) -> io::Result<u64> {
        (**self).size()
    }

    fn bytes_at(&self, offset: u64, len: usize) -> Option<&[u8]> {
        (**self).bytes_at(offset, len)
    }
}

/// `len` bytes of `all` at `offset`, if they are there.
pub(crate) fn held(all: &[u8], offset: u64, len: usize) -> Option<&[u8]> {
    all.get(usize::try_from(offset).ok()?..)?.get(..len)
}
