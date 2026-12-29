// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! Read and write OpenEXR files, safely, over an exact Rust port of OpenEXRCore 3.5.5
//! (`openexr-rs-core`).
//!
//! Every pixel and byte comes from the Core port, which matches the official OpenEXR 3.5.5
//! byte for byte; the files this crate writes are the C++ library's, byte for byte. The names
//! follow the C++ library's (`Header`, `MultiPartInputFile`, `FrameBuffer`, `Slice`, ...) in
//! Rust's case. There is no `unsafe` in the crate.
//!
//! # A whole file at once
//!
//! [`Image::read`] gives every part's header and channels as owned planes, as the Python
//! binding's `OpenEXR.File` does; [`Image::write`] writes them back.
//!
//! ```
//! use openexr::{Channel, Compression, FrameBuffer, Header, Image, OutputFile, PixelType};
//! # use std::io::Cursor;
//! # let window = openexr::Box2i { min: openexr::V2 { x: 0, y: 0 }, max: openexr::V2 { x: 3, y: 1 } };
//! # let mut h = Header::new(window);
//! # h.insert_channel(Channel::new("Y", PixelType::Float));
//! # let mut fb = FrameBuffer::new();
//! # let y = [0.5f32; 8];
//! # fb.insert_plane("Y", &y, window)?;
//! # let mut out = openexr::WriteOptions::new().create_writer("m", Cursor::new(Vec::new()), &[h])?;
//! # out.part(0)?.write_pixels(&fb, 2)?;
//! # let bytes = out.finish()?.into_inner();
//! # let file = openexr::ReadOptions::new().open_bytes("image.exr", bytes)?;
//! // let image = Image::read("image.exr")?;
//! let image = Image::from_file(&file)?;
//! for part in &image.parts {
//!     let dw = part.header.data_window();
//!     for ch in &part.channels {
//!         println!("{}: {} by {}, {:?}", String::from_utf8_lossy(&ch.name), ch.width, ch.height,
//!                  ch.pixels.pixel_type());
//!     }
//! #   assert_eq!((dw.width(), dw.height()), (4, 2));
//! }
//! # assert_eq!(image.parts[0].channels[0].pixels, openexr::Pixels::Float(vec![0.5; 8]));
//! # Ok::<(), openexr::Error>(())
//! ```
//!
//! # Into and out of your own buffers
//!
//! A [`FrameBuffer`] maps channel names to [`Slice`]s of your buffers (`&mut [f32]`,
//! `&mut [u16]` halves, `&mut [u32]`, or bytes; `&` ones to write from), with any strides:
//! planes, interleaved pixels, subsampled channels. Every slice is checked to fit its buffer
//! before Core is called; a channel the file lacks gets its slice's fill value; a read may ask
//! for another pixel type than the file's, which Core converts.
//!
//! ```
//! use openexr::{Box2i, Channel, Compression, FrameBuffer, Header, PixelType, ReadOptions, V2,
//!               WriteOptions};
//! use std::io::Cursor;
//!
//! let window = Box2i { min: V2 { x: 0, y: 0 }, max: V2 { x: 63, y: 31 } };
//! let rgb = vec![0.25f32; 64 * 32 * 3];
//!
//! // write three interleaved float channels as a ZIP-compressed scanline file
//! let mut header = Header::new(window);
//! for c in ["R", "G", "B"] {
//!     header.insert_channel(Channel::new(c, PixelType::Float));
//! }
//! header.set_compression(Compression::Zip);
//! let mut fb = FrameBuffer::new();
//! fb.insert_interleaved(&["R", "G", "B"], &rgb, window)?;
//! let mut out = WriteOptions::new().create_writer("rgb.exr", Cursor::new(Vec::new()),
//!                                                 &[header])?;
//! out.part(0)?.write_pixels(&fb, 32)?;
//! let bytes = out.finish()?.into_inner();
//!
//! // read the green channel back as halves, and lines 8 to 15 only
//! let file = ReadOptions::new().open_bytes("rgb.exr", bytes)?;
//! let mut green = vec![0u16; 64 * 32];
//! let mut fb = FrameBuffer::new();
//! fb.insert_plane("G", &mut green, window)?;
//! file.part(0)?.read_pixels(&mut fb, 8, 15)?;
//! drop(fb);
//! assert_eq!(openexr::half::to_f32(green[8 * 64]), 0.25);
//! assert_eq!(green[0], 0); // line 0 was not read
//! # Ok::<(), openexr::Error>(())
//! ```
//!
//! Tiled parts are read and written by tile ([`InputPart::read_tiles`],
//! [`OutputPart::write_tiles`]) at any level, or by line; deep parts through a
//! [`DeepFrameBuffer`]: their sample counts first, then the samples, into one buffer per
//! channel sized from the counts.
//!
//! # Speed
//!
//! - To read one file after another, keep an [`Image`] and call [`Image::read_from`]: it reuses
//!   the image's memory.
//! - [`WriteOptions::fast_zip`] writes ZIP and ZIPS parts about 3 times as fast on one thread,
//!   into files a few percent larger. Any EXR reader takes them, but their bytes are not the
//!   C++ library's.
//!
//! # Threads
//!
//! Reads and writes run on the calling thread unless a file asks for more
//! ([`ReadOptions::threads`], [`WriteOptions::threads`]): then a read decodes its chunks in
//! parallel straight into your buffers, and a write compresses its chunks in parallel; the
//! bytes are the same. [`Threads::Auto`] uses the current `rayon` pool, your own when called
//! from inside its `install`. Without the default `rayon` feature, every request runs
//! single-threaded.
//!
//! # Errors
//!
//! Every call returns a [`Result`]; an [`Error`] carries Core's error code and Core's message,
//! word for word.
//!
//! [`InputPart::read_pixels`] and [`InputPart::read_tiles`] end at the first chunk that cannot be
//! read, as the C++ library does, and then their buffers hold nothing to rely on. For a file
//! that may be damaged or is still being written, [`InputPart::read_pixels_report`] and
//! [`InputPart::read_tiles_report`] go on: they decode every chunk that can be decoded, put the
//! slices' fill values where one cannot, and say what became of each ([`ReadReport`]).
//!
//! ```
//! # use openexr::{Box2i, Channel, Compression, FrameBuffer, Header, PixelType, ReadOptions, V2, WriteOptions};
//! # let window = Box2i { min: V2 { x: 0, y: 0 }, max: V2 { x: 15, y: 47 } };
//! # let mut h = Header::new(window);
//! # h.insert_channel(Channel::new("Y", PixelType::Half));
//! # h.set_compression(Compression::Zip);
//! # let ones = [0x3c00u16; 16 * 48];
//! # let mut fb = FrameBuffer::new();
//! # fb.insert_plane("Y", &ones, window)?;
//! # let mut out = WriteOptions::new().create_writer("m", std::io::Cursor::new(Vec::new()), &[h])?;
//! # out.part(0)?.write_pixels(&fb, 48)?;
//! # let mut bytes = out.finish()?.into_inner();
//! use openexr::ChunkState;
//! bytes.truncate(bytes.len() - 5); // a file still being copied
//! let file = ReadOptions::new().open_bytes("copying.exr", bytes)?;
//! let mut luma = vec![0u16; 16 * 48];
//! let mut fb = FrameBuffer::new();
//! fb.insert_plane("Y", &mut luma, window)?.fill_value = 0.5;
//! let report = file.part(0)?.read_pixels_report(&mut fb, 0, 47)?;
//! drop(fb);
//! let failed: Vec<_> = report.failed().collect();
//! assert_eq!(failed.len(), 1);
//! assert_eq!(failed[0].state, ChunkState::Missing);
//! assert_eq!(failed[0].window.min.y, 32); // the last chunk's 16 lines
//! assert_eq!((luma[0], luma[32 * 16]), (0x3c00, 0x3800)); // 1.0, and the fill value
//! # Ok::<(), openexr::Error>(())
//! ```
//!
//! A caller that fetches a file's bytes itself, ahead of the reads, gives them through a
//! [`ReadAt`] ([`ReadOptions::open_read_at`]), which several threads call at once, and asks where
//! they are: [`InputPart::chunks`] says where each chunk starts, for one read of the chunk table;
//! [`InputPart::read_pixels_ranges`] and [`InputPart::read_tiles_ranges`] say exactly which bytes a
//! read of some channels takes, for a read of each chunk's first bytes.
//! [`InputPart::read_pixels_memory`] says, from the header alone, the most memory a read will hold
//! on so many threads.
//!
//! # Files you do not trust
//!
//! A file's header sizes the buffers a read makes. Nothing a file holds makes the crate panic
//! or abort (a fuzzer of every read and write path runs on every full check), and a buffer
//! too large to allocate is an [`ErrorCode::OutOfMemory`] error; but a header may ask for a
//! window large enough to be allocated and still be far more than you meant to spend. Set
//! [`ReadOptions::max_image_size`] and [`ReadOptions::max_tile_size`] for files from sources
//! you do not trust.

#![forbid(unsafe_code)]

pub mod attribute;
mod chunks;
mod deep;
mod error;
mod frame_buffer;
pub mod half;
mod header;
mod image;
mod input;
mod memory;
mod output;
mod parallel;
mod read;
mod read_at;
mod report;

pub use attribute::{
    Attribute, Box2, Box2f, Box2i, Channel, Chromaticities, Compression, DeepImageState, Envmap,
    KeyCode, LevelMode, LineOrder, PixelType, Preview, Rational, RoundingMode, Storage,
    TileDescription, TimeCode, V2, V2d, V2f, V2i, V3, V3d, V3f, V3i,
};
pub use chunks::{ChunkFound, ChunkPlace, ChunkRanges};
pub use deep::{DeepFrameBuffer, DeepSlice};
pub use error::{Error, ErrorCode, Result};
pub use frame_buffer::{FrameBuffer, Sample, SampleData, Slice};
pub use header::Header;
pub use image::{Image, ImageChannel, ImagePart, Pixels};
pub use input::{InputFile, MultiPartInputFile, ReadOptions};
pub use memory::ReadMemory;
pub use output::{MultiPartOutputFile, OutputFile, OutputPart, WriteOptions};
pub use parallel::Threads;
pub use read::InputPart;
pub use read_at::ReadAt;
pub use report::{ChunkOutcome, ChunkState, ReadReport};
