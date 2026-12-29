// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! Heavy tier: every damaged file of every compression, on disk, read ahead, against its bytes
//! in memory (some of them in the fast tier, `files.rs`).

mod common;

use common::damage::{ALL, damages, wholes};
use common::files::{Dir, same_reads};

#[test]
fn every_damaged_file_reads_as_its_bytes() {
    let one = |c| {
        let dir = Dir::new(&format!("heavy-{c:?}"));
        let path = dir.path("f.exr");
        let (mut good, mut refused) = (0, 0);
        for w in wholes(c) {
            for d in damages(&w) {
                std::fs::write(&path, &d.bytes).unwrap();
                let (g, r) = same_reads(&d.name, &path, &d.bytes);
                (good, refused) = (good + g, refused + r);
            }
        }
        assert!(good > 100 && refused > 100, "{c:?}: {good} {refused}");
    };
    std::thread::scope(|s| {
        for c in ALL {
            s.spawn(move || one(c));
        }
    });
}
