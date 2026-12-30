// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! How fast a viewer gets a frame: a few channels of a file in memory, as halves side by side
//! (or each in a plane of its own: the file whose name says so), read by one thread, by all of
//! them, and by many readers at once (a player filling its cache), each with its own copy of the
//! file and one thread. The files are made here, so the numbers of two versions of the library
//! compare.
//!
//!   cargo run --release -p openexr-rs --example viewer_bench -- \
//!       [threads] [width] [height] [only] [readers] [routes]
//!
//! `only` is a part of a file's name, to measure those alone; `readers` is how many read at
//! once, `1,16,24` say; `routes` is how the library gets the bytes: `at` (`open_read_at`, with a
//! `ReadAt` of the caller's over memory it holds), `bytes` (`open_bytes`), or `at,bytes`.

use std::hint::black_box;
use std::io::{self, Cursor};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use openexr::{
    Box2i, Channel, Compression, FrameBuffer, Header, PixelType, ReadAt, ReadOptions, Result,
    Threads, V2, WriteOptions,
};

/// A viewer's own store of files: the library asks it for the bytes.
struct Frame(Arc<[u8]>);

impl ReadAt for Frame {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let from = usize::try_from(offset).map_or(self.0.len(), |o| o.min(self.0.len()));
        let n = buf.len().min(self.0.len() - from);
        buf[..n].copy_from_slice(&self.0[from..from + n]);
        Ok(n)
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.0.len() as u64)
    }

    // (0.1.2 on)
    fn bytes_at(&self, offset: u64, len: usize) -> Option<&[u8]> {
        let from = usize::try_from(offset).ok()?;
        self.0.get(from..from.checked_add(len)?)
    }
}

/// How the library gets a file's bytes.
#[derive(Clone, Copy, PartialEq)]
enum Route {
    At,
    Bytes,
}

/// A plane like a render's: soft shapes, grain in half of it, black in a corner; or, `grainy`,
/// like a plate from a fast film stock: heavy grain in all of it, dark and light, so that nearly
/// every value differs from the last, and a chunk has tens of thousands of them.
fn plane(w: usize, h: usize, seed: usize, grainy: bool) -> Vec<u16> {
    let mut noise = 0x9E37_79B9u32.wrapping_mul(seed as u32 + 1) | 1;
    let mut out = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            noise ^= noise << 13;
            noise ^= noise >> 17;
            noise ^= noise << 5;
            let (u, v) = (x as f32 / 97.0 + seed as f32, y as f32 / 61.0);
            let grain = if x * 2 > w {
                noise as f32 / 4.3e10
            } else {
                0.0
            };
            let black = x * 4 < w && y * 3 < h;
            let p = if grainy {
                // (from nine stops under to three over; the grain of its light, and the sensor's)
                let light = (6.0 * (u * 0.31).sin() * (v * 0.23).cos() - 3.0).exp2();
                let (a, b) = (noise as u16 as f32, (noise >> 16) as f32);
                light * (0.6 + a / 8.2e4) + (b / 65535.0 - 0.5) * 0.02
            } else if black {
                0.0
            } else {
                0.4 + 0.3 * (u.sin() * v.cos()) + grain
            };
            out.push(openexr::half::from_f32(p));
        }
    }
    out
}

fn file(names: &[String], comp: Compression, window: Box2i, grainy: bool) -> Result<Arc<[u8]>> {
    let (w, h) = (window.width() as usize, window.height() as usize);
    let planes: Vec<Vec<u16>> = (0..8).map(|s| plane(w, h, s, grainy)).collect();
    let mut header = Header::new(window);
    header.set_compression(comp);
    let mut fb = FrameBuffer::new();
    for (i, n) in names.iter().enumerate() {
        header.insert_channel(Channel::new(n.as_str(), PixelType::Half));
        fb.insert_plane(n.as_str(), &planes[i % 8], window)?;
    }
    let memory = Cursor::new(Vec::new());
    let mut out =
        WriteOptions::new()
            .threads(Threads::Auto)
            .create_writer("m", memory, &[header])?;
    out.part(0)?.write_pixels(&fb, h as i32)?;
    Ok(out.finish()?.into_inner().into())
}

fn read(
    bytes: &Arc<[u8]>,
    route: Route,
    names: &[&str],
    planes: bool,
    out: &mut [u16],
    threads: Threads,
) -> Result<()> {
    let options = ReadOptions::new().threads(threads);
    let file = match route {
        Route::At => options.open_read_at("m", Frame(bytes.clone()))?,
        Route::Bytes => options.open_bytes("m", bytes.clone())?,
    };
    let window = file.part(0)?.header().data_window();
    let mut fb = FrameBuffer::new();
    if planes {
        let size = out.len() / names.len();
        for (name, plane) in names.iter().zip(out.chunks_exact_mut(size)) {
            fb.insert_plane(name, plane, window)?;
        }
    } else {
        fb.insert_interleaved(names, out, window)?;
    }
    file.part(0)?
        .read_pixels(&mut fb, window.min.y, window.max.y)
}

/// The middle of some timings, in milliseconds.
fn time(reps: usize, mut f: impl FnMut() -> Result<()>) -> Result<f64> {
    let mut t = Vec::new();
    for _ in 0..reps {
        let start = Instant::now();
        f()?;
        t.push(start.elapsed().as_secs_f64() * 1e3);
    }
    t.sort_by(f64::total_cmp);
    Ok(t[reps / 2])
}

fn main() -> Result<()> {
    let arg = |i: usize, or: usize| {
        std::env::args()
            .nth(i)
            .and_then(|a| a.parse().ok())
            .unwrap_or(or)
    };
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let (n, w, h) = (arg(1, cpus), arg(2, 3072), arg(3, 1728));
    let max = V2 {
        x: w as i32 - 1,
        y: h as i32 - 1,
    };
    let window = Box2i {
        min: V2 { x: 0, y: 0 },
        max,
    };
    let rgba = |layer: &str| ["R", "G", "B", "A"].map(|c| format!("{layer}{c}")).to_vec();
    let mut keyed = rgba("");
    keyed.extend((0..60).map(|i| format!("key{i:02}.red")));
    let mut layers = rgba("");
    layers.extend((0..20).flat_map(|i| ["R", "G", "B"].map(|c| format!("layer{i:02}.{c}"))));

    let list = |i: usize, or: &str| std::env::args().nth(i).unwrap_or_else(|| or.to_string());
    let only = list(4, "");
    let readers: Vec<usize> = (list(5, "1,8,12,16,24").split(','))
        .filter_map(|n| n.parse().ok())
        .collect();
    let routes: Vec<Route> = (list(6, "at,bytes").split(','))
        .map(|r| if r == "at" { Route::At } else { Route::Bytes })
        .collect();

    let main = ["R", "G", "B", "A"];
    let last = ["layer19.R", "layer19.G", "layer19.B"];
    println!("{w}x{h}");
    print!("| file | read | route | MB | 1 thread, ms | {n} threads, ms |");
    for r in &readers {
        print!(" {r} readers, frames/s |");
    }
    println!(
        "\n|---|---|---|---:|---:|---:|{}",
        "---:|".repeat(readers.len())
    );
    let show = |name: &str, bytes: &Arc<[u8]>, wanted: &[&str]| -> Result<()> {
        let planes = name.contains("planes");
        let len = w * h * wanted.len();
        let most = readers.iter().copied().max().unwrap_or(0);
        // (every reader's own: a player's readers do not share a file, or what the caches hold)
        let own: Vec<Arc<[u8]>> = (0..most).map(|_| Arc::from(&bytes[..])).collect();
        for &route in &routes {
            let mut out = vec![0u16; len];
            let one = time(7, || {
                read(bytes, route, wanted, planes, &mut out, Threads::Serial)
            })?;
            let all = time(9, || {
                read(bytes, route, wanted, planes, &mut out, Threads::Count(n))
            })?;
            black_box(&out);
            let mb = bytes.len() as f64 / 1e6;
            print!(
                "| {name} | {} | {} | {mb:.0} | {one:.1} | {all:.1} |",
                wanted.join(" "),
                if route == Route::At {
                    "read_at"
                } else {
                    "bytes"
                }
            );
            for &r in &readers {
                print!(
                    " {:.1} |",
                    many(r, one, len, |i, out| {
                        read(&own[i], route, wanted, planes, out, Threads::Serial)
                            .expect("a frame");
                    })
                );
            }
            println!();
        }
        Ok(())
    };
    for (name, comp, grainy) in [
        ("RGBA, NONE", Compression::None, false),
        ("RGBA, NONE, planes", Compression::None, false),
        ("RGBA, RLE", Compression::Rle, false),
        ("RGBA, ZIPS", Compression::Zips, false),
        ("RGBA, ZIP", Compression::Zip, false),
        ("RGBA, PIZ", Compression::Piz, false),
        ("RGBA, PIZ, grainy", Compression::Piz, true),
        ("RGBA, PXR24", Compression::Pxr24, false),
        ("RGBA, B44", Compression::B44, false),
        ("RGBA, B44A", Compression::B44a, false),
        ("RGBA, DWAA", Compression::Dwaa, false),
        ("RGBA, DWAB", Compression::Dwab, false),
        ("RGBA, HTJ2K256", Compression::Htj2k256, false),
        ("RGBA, HTJ2K32", Compression::Htj2k32, false),
        ("RGBA, LJ2K", Compression::Lj2k, false),
        ("RGBA, ZSTD", Compression::Zstd, false),
    ] {
        if name.contains(&only) {
            show(name, &file(&rgba(""), comp, window, grainy)?, &main)?;
        }
    }
    for (name, comp) in [
        ("64 channels, HTJ2K256", Compression::Htj2k256),
        ("64 channels, HTJ2K32", Compression::Htj2k32),
        ("64 channels, LJ2K", Compression::Lj2k),
    ] {
        if name.contains(&only) {
            show(name, &file(&keyed, comp, window, false)?, &main)?;
        }
    }
    if !"64 channels, 21 color layers, DWAB".contains(&only) {
        return Ok(());
    }
    let bytes = file(&keyed, Compression::Dwab, window, false)?;
    show("64 channels, DWAB", &bytes, &main)?;
    show("64 channels, DWAB", &bytes, &["key00.red"])?;
    let bytes = file(&layers, Compression::Dwab, window, false)?;
    show("21 color layers, DWAB", &bytes, &main)?;
    show("21 color layers, DWAB", &bytes, &last)
}

/// Frames a second of `n` readers at once, each reading its own (`read`, by its number) again
/// and again into its own buffer of `len` values, for about a second and a half; `one` is what a
/// frame takes alone, in milliseconds.
fn many(n: usize, one: f64, len: usize, read: impl Fn(usize, &mut [u16]) + Sync) -> f64 {
    let frames = ((1e3 * n as f64 / one) as usize).max(3 * n);
    let next = AtomicUsize::new(0);
    let gate = std::sync::Barrier::new(n + 1);
    std::thread::scope(|s| {
        for i in 0..n {
            let (read, next, gate) = (&read, &next, &gate);
            s.spawn(move || {
                let mut out = vec![1u16; len];
                gate.wait();
                while next.fetch_add(1, Ordering::Relaxed) < frames {
                    read(i, &mut out);
                }
                gate.wait();
            });
        }
        gate.wait();
        let start = Instant::now();
        gate.wait();
        frames as f64 / start.elapsed().as_secs_f64()
    })
}
