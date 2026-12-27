// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! What a read that reports each chunk (`read_pixels_report`) costs beside one that ends at
//! the first bad chunk (`read_pixels`): a picture written in memory in each compression, read
//! whole both ways by turns, the best of each in milliseconds.
//!
//!   cargo run --release -p openexr-rs --example report_bench -- [threads] [rounds] [channels]

use std::io::Cursor;
use std::time::Instant;

use openexr::{
    Box2i, Channel, Compression, FrameBuffer, Header, PixelType, ReadOptions, Threads, V2,
    WriteOptions, half,
};

fn main() -> openexr::Result<()> {
    let arg = |i: usize, d: usize| {
        let a = std::env::args().nth(i);
        a.map_or(d, |a| a.parse().expect("a number"))
    };
    let (threads, rounds, channels) = (arg(1, 1), arg(2, 9), arg(3, 4));
    let (w, h) = (1920, 1080);
    let window = Box2i {
        min: V2 { x: 0, y: 0 },
        max: V2 { x: w - 1, y: h - 1 },
    };
    let names: Vec<String> = (0..channels).map(|c| format!("c{c:02}")).collect();
    let mut noise = 1u32;
    let pixels: Vec<u16> = (0..w * h * channels as i32)
        .map(|i| {
            noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let x = (i / channels as i32) % w;
            half::from_f32(0.2 + x as f32 / 700.0 + (noise >> 24) as f32 / 9000.0)
        })
        .collect();
    println!("compression  read_pixels  read_pixels_report  ratio   ({threads} threads)");
    for v in 0..14 {
        let c = Compression::from_value(v);
        let mut header = Header::new(window);
        for n in &names {
            header.insert_channel(Channel::new(n, PixelType::Half));
        }
        header.set_compression(c);
        let mut fb = FrameBuffer::new();
        fb.insert_interleaved(&names, &pixels, window)?;
        let mut out = WriteOptions::new().threads(Threads::Auto).create_writer(
            "m",
            Cursor::new(Vec::new()),
            &[header],
        )?;
        out.part(0)?.write_pixels(&fb, h)?;
        let bytes = out.finish()?.into_inner();
        let file = ReadOptions::new()
            .threads(Threads::Count(threads))
            .open_bytes("m", bytes)?;
        let mut into = vec![0u16; pixels.len()];
        let mut best = [f64::MAX; 2];
        for i in 0..2 * rounds {
            let mut fb = FrameBuffer::new();
            fb.insert_interleaved(&names, &mut into, window)?;
            let start = Instant::now();
            if i % 2 == 0 {
                file.part(0)?.read_pixels(&mut fb, 0, h - 1)?;
            } else {
                assert!(
                    file.part(0)?
                        .read_pixels_report(&mut fb, 0, h - 1)?
                        .is_complete()
                );
            }
            best[i % 2] = best[i % 2].min(start.elapsed().as_secs_f64() * 1000.0);
        }
        let name = format!("{c:?}");
        println!(
            "{name:<11} {:>12.2} {:>19.2} {:>6.2}",
            best[0],
            best[1],
            best[1] / best[0]
        );
    }
    Ok(())
}
