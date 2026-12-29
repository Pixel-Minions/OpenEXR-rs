// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! Heavy tier (PLAN.md §8): files written with `WriteOptions::fast_zip` (D-34), which are not
//! the official library's byte for byte, are read by it, and give it the pixels of the file
//! each was made from.
//!
//! Every image the wheel's writer makes, the corpus and the deep images are read whole and
//! written again the fast way, as ZIP or ZIPS; `oracle/dump_pixels.py` dumps the wheel's pixels
//! of the original and of the copies, which must be the same.

mod common;

use std::path::{Path, PathBuf};

use common::{COMPRESSIONS, deep_images, exr_files, oracle, root, wheel_pixels, write_list};
use openexr::{Compression, Image, LevelMode, ReadOptions, Threads, WriteOptions};

/// `image` written again at `to` the fast way, with parts of `compression` (a deep part takes
/// ZIPS only), its level 0 only; `false` for a file that is refused.
fn rewrite(image: &Path, to: &Path, compression: Compression) -> bool {
    let four = ReadOptions::new().threads(Threads::Count(4));
    let Ok(file) = four.open(image) else {
        return false;
    };
    let Ok(mut img) = Image::from_file(&file) else {
        return false;
    };
    for part in &mut img.parts {
        let deep = part.header.storage().is_deep();
        let c = if deep { Compression::Zips } else { compression };
        part.header.set_compression(c);
        // (an image holds level 0 alone)
        if let Some(mut t) = part.header.tiles().copied() {
            t.level_mode = LevelMode::One;
            part.header.set_tiles(t);
        }
    }
    let out = std::fs::File::create(to).unwrap();
    let options = WriteOptions::new().fast_zip(true);
    img.write_to("fast", out, &options.threads(Threads::Count(4)))
        .unwrap_or_else(|e| panic!("{}: {e}", image.display()));
    true
}

/// The fast copies of `images`, as the wheel reads them, against the originals: one copy of
/// each, ZIP and ZIPS in turn, or `both`. Returns how many copies it compared.
fn check(scratch: &Path, images: &[PathBuf], both: bool) -> usize {
    // Each original and its copies, one after another
    let fast = scratch.join("fast");
    std::fs::create_dir_all(&fast).unwrap();
    let mut files: Vec<(PathBuf, Option<usize>)> = Vec::new();
    for (n, image) in images.iter().enumerate() {
        let original = files.len();
        files.push((image.clone(), None));
        for (i, c) in [Compression::Zip, Compression::Zips].iter().enumerate() {
            let to = fast.join(format!("{n}.{i}.exr"));
            if (both || n % 2 == i) && rewrite(image, &to, *c) {
                files.push((to, Some(original)));
            }
        }
        if files.len() == original + 1 {
            files.pop();
        }
    }

    let list = scratch.join("images.txt");
    let paths: Vec<PathBuf> = files.iter().map(|(p, _)| p.clone()).collect();
    write_list(&list, &paths);
    let out = scratch.join("pixels");
    std::fs::create_dir_all(&out).unwrap();
    let script = root().join("oracle/dump_pixels.py");
    oracle(&[
        script.as_os_str(),
        "--many".as_ref(),
        list.as_os_str(),
        out.as_os_str(),
    ]);

    let mut compared = 0;
    for (n, (_, original)) in files.iter().enumerate() {
        let Some(o) = *original else {
            continue;
        };
        let name = files[o].0.display();
        let Ok(original) = wheel_pixels(&out.join(o.to_string())) else {
            continue; // the wheel refuses the original
        };
        let copy = wheel_pixels(&out.join(n.to_string()))
            .unwrap_or_else(|e| panic!("{name}: the wheel refuses the copy: {e}"));
        assert_eq!(original.len(), copy.len(), "{name}: channels");
        for (a, b) in original.iter().zip(&copy) {
            assert_eq!((a.part, &a.name), (b.part, &b.name), "{name}");
            assert!(
                a.data == b.data && a.counts == b.counts,
                "{name}: part {} {}",
                a.part,
                String::from_utf8_lossy(&a.name)
            );
        }
        compared += 1;
    }
    eprintln!("{compared} fast ZIP files, as the wheel reads the originals");
    let _ = std::fs::remove_dir_all(scratch);
    compared
}

fn scratch(name: &str) -> PathBuf {
    let dir = format!("openexr_rs_heavy_fast_zip_{name}_{}", std::process::id());
    std::env::temp_dir().join(dir)
}

#[test]
fn the_wheel_reads_fast_zip_layouts() {
    let scratch = scratch("layouts");
    let written = scratch.join("written");
    let script = root().join("oracle/write_images.py");
    let mut args = vec![script.as_os_str(), written.as_os_str()];
    args.extend(COMPRESSIONS.iter().map(std::ffi::OsStr::new));
    oracle(&args);
    let mut images = Vec::new();
    exr_files(&written, &mut images);
    images.extend(deep_images(&scratch));
    assert!(check(&scratch, &images, true) > 100);
}

/// The `k`-th of three parts of the corpus, so that the three run side by side.
fn corpus(k: usize) {
    if std::env::var_os("OPENEXR_RS_SDE").is_some() {
        return; // the smaller image set (scripts/sde.sh)
    }
    let mut images = Vec::new();
    exr_files(&root().join("corpus/openexr-images"), &mut images);
    let images: Vec<PathBuf> = images.into_iter().skip(k).step_by(3).collect();
    assert!(check(&scratch(&format!("corpus{k}")), &images, false) > 10);
}

#[test]
fn the_wheel_reads_a_fast_zip_corpus_0() {
    corpus(0);
}

#[test]
fn the_wheel_reads_a_fast_zip_corpus_1() {
    corpus(1);
}

#[test]
fn the_wheel_reads_a_fast_zip_corpus_2() {
    corpus(2);
}
