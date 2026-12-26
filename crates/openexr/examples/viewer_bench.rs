// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! How fast a viewer gets a frame: a few channels of a file in memory, as halves side by side,
//! read by one thread, by all of them, and by many readers at once (a player filling its
//! cache). The files are made here, so the numbers of two versions of the library compare.
//!
//!   cargo run --release -p openexr-rs --example viewer_bench -- [threads] [width] [height] [only]

use std::hint::black_box;
use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use openexr::{
    Box2i, Channel, Compression, FrameBuffer, Header, PixelType, ReadOptions, Result, Threads, V2,
    WriteOptions,
};

/// A plane like a render's: soft shapes, grain in half of it, black in a corner.
fn plane(w: usize, h: usize, seed: usize) -> Vec<u16> {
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
            let p = if black {
                0.0
            } else {
                0.4 + 0.3 * (u.sin() * v.cos()) + grain
            };
            out.push(openexr::half::from_f32(p));
        }
    }
    out
}

fn file(names: &[String], comp: Compression, window: Box2i) -> Result<Arc<[u8]>> {
    let (w, h) = (window.width() as usize, window.height() as usize);
    let planes: Vec<Vec<u16>> = (0..8).map(|s| plane(w, h, s)).collect();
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

fn read(bytes: &Arc<[u8]>, names: &[&str], out: &mut [u16], threads: Threads) -> Result<()> {
    let options = ReadOptions::new().threads(threads);
    let file = options.open_bytes("m", bytes.clone())?;
    let window = file.part(0)?.header().data_window();
    let mut fb = FrameBuffer::new();
    fb.insert_interleaved(names, out, window)?;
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

    let main = ["R", "G", "B", "A"];
    let last = ["layer19.R", "layer19.G", "layer19.B"];
    println!("{w}x{h}, {n} threads");
    println!("| file | read | MB | 1 thread, ms | {n} threads, ms | {n} readers, frames/s |");
    println!("|---|---|---:|---:|---:|---:|");
    let show = |name: &str, bytes: &Arc<[u8]>, wanted: &[&str]| -> Result<()> {
        let len = w * h * wanted.len();
        let mut out = vec![0u16; len];
        let one = time(5, || read(bytes, wanted, &mut out, Threads::Serial))?;
        let all = time(9, || read(bytes, wanted, &mut out, Threads::Count(n)))?;
        black_box(&out);
        // about a second and a half of frames
        let frames = ((1.5e3 * n as f64 / one / 1.5) as usize).max(2 * n);
        let next = AtomicUsize::new(0);
        let gate = std::sync::Barrier::new(n + 1);
        let fps = std::thread::scope(|s| {
            for _ in 0..n {
                s.spawn(|| {
                    let mut out = vec![1u16; len];
                    gate.wait();
                    while next.fetch_add(1, Ordering::Relaxed) < frames {
                        read(bytes, wanted, &mut out, Threads::Serial).expect("a frame");
                    }
                    gate.wait();
                });
            }
            gate.wait();
            let start = Instant::now();
            gate.wait();
            frames as f64 / start.elapsed().as_secs_f64()
        });
        let mb = bytes.len() as f64 / 1e6;
        println!(
            "| {name} | {} | {mb:.0} | {one:.1} | {all:.1} | {fps:.1} |",
            wanted.join(" ")
        );
        Ok(())
    };
    // `only`: a part of a name, to measure those files alone
    let only = std::env::args().nth(4).unwrap_or_default();
    for (name, comp) in [
        ("RGBA, DWAB", Compression::Dwab),
        ("RGBA, DWAA", Compression::Dwaa),
        ("RGBA, ZIP", Compression::Zip),
        ("RGBA, PIZ", Compression::Piz),
        ("RGBA, B44A", Compression::B44a),
    ] {
        if name.contains(&only) {
            show(name, &file(&rgba(""), comp, window)?, &main)?;
        }
    }
    if !"64 channels, 21 color layers, DWAB".contains(&only) {
        return Ok(());
    }
    let bytes = file(&keyed, Compression::Dwab, window)?;
    show("64 channels, DWAB", &bytes, &main)?;
    show("64 channels, DWAB", &bytes, &["key00.red"])?;
    let bytes = file(&layers, Compression::Dwab, window)?;
    show("21 color layers, DWAB", &bytes, &main)?;
    show("21 color layers, DWAB", &bytes, &last)
}
