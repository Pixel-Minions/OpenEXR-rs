// SPDX-License-Identifier: BSD-3-Clause
// Copyright Contributors to the OpenEXR Project.

//! DWA and PIZ decoded straight into the caller's buffers (docs/improvements.md, I-37 and I-44),
//! and only the wanted channels of HTJ2K and LJ2K (I-52), against the port of upstream's stages, which a pipeline whose decompress stage is not the default one takes:
//! the same bytes for any channels, types, layouts and lines, and the same refusals.

use std::sync::{Arc, Mutex};

use openexr_core::Error;
use openexr_core::chunk_info::ChunkInfo;
use openexr_core::coding::{BufferRef, CodingChannelInfo};
use openexr_core::compression::uncompress_chunk;
use openexr_core::context::{Context, DefaultWriteMode, Initializer};
use openexr_core::decoding::DecodePipeline;
use openexr_core::openexr_attr::{
    Box2i, Compression, PerceptualTreatment, PixelType, Storage, TileLevelMode, TileRoundMode, V2i,
};
use openexr_testkit::probe::Rng;

type Memory = Arc<Mutex<Vec<u8>>>;

fn below(rng: &mut Rng, n: usize) -> usize {
    (rng.next_u64() % n as u64) as usize
}

fn quiet() -> Initializer {
    Initializer {
        error_handler: Some(Arc::new(|_| {})),
        ..Initializer::default()
    }
}

/// A chunk's planar buffers, a channel each, named in `channels`.
fn planar(channels: &mut [CodingChannelInfo]) -> Vec<Vec<u8>> {
    let mut bufs = Vec::new();
    for (c, ch) in channels.iter_mut().enumerate() {
        let bpe = i32::from(ch.bytes_per_element);
        ch.data = Some(BufferRef {
            buffer: c,
            offset: 0,
        });
        ch.user_bytes_per_element = ch.bytes_per_element.into();
        ch.user_data_type = ch.data_type;
        ch.user_pixel_stride = bpe;
        ch.user_line_stride = ch.width * bpe;
        bufs.push(vec![0u8; (ch.width * bpe * ch.height) as usize]);
    }
    bufs
}

/// Samples as renders have them: smooth, noisy, constant; now and then a special value.
fn paint(rng: &mut Rng, ch: &CodingChannelInfo, out: &mut [u8]) {
    let kind = below(rng, 5);
    let (a, b) = (rng.next_u32() as f32 / 4e9, rng.next_u32() as f32 / 4e10);
    let w = ch.width.max(1) as usize;
    let bpe = ch.bytes_per_element as usize;
    for (i, s) in out.chunks_exact_mut(bpe).enumerate() {
        let (x, y) = ((i % w) as f32, (i / w) as f32);
        let noise = rng.next_u32() as f32 / 4.3e9;
        let mut v = match kind {
            0 => a + b * x + 0.01 * (y * 0.3).sin(),
            1 => a * noise * 3.0,
            2 => a,
            3 if (i / w) % 24 < 12 => 1.0,
            3 => a * noise,
            _ => 0.0,
        };
        if kind == 1 && below(rng, 400) == 0 {
            v = [f32::NAN, f32::INFINITY, -7.0, 6e4, 1e-7][below(rng, 5)];
        }
        if ch.data_type == PixelType::HALF.0 as u16 {
            let h = openexr_core::imath_half::imath_float_to_half(v);
            s.copy_from_slice(&h.to_ne_bytes());
        } else if ch.data_type == PixelType::FLOAT.0 as u16 {
            s.copy_from_slice(&v.to_ne_bytes());
        } else {
            s.copy_from_slice(&(rng.next_u32() >> (4 * kind)).to_ne_bytes());
        }
    }
}

/// A file in memory and what writes to it.
fn memory_writer(dwa_quality: f32) -> (Memory, Initializer) {
    let mem: Memory = Arc::default();
    let to = mem.clone();
    let init = Initializer {
        write_fn: Some(Box::new(move |_, data, at| {
            let mut m = to.lock().unwrap();
            let end = at as usize + data.len();
            if m.len() < end {
                m.resize(end, 0);
            }
            m[at as usize..end].copy_from_slice(data);
            data.len() as i64
        })),
        dwa_quality,
        ..quiet()
    };
    (mem, init)
}

const DWA: [Compression; 2] = [Compression::DWAA, Compression::DWAB];
const PIZ: [Compression; 2] = [Compression::PIZ; 2];
/// (not straight to the caller's buffers, but only the channels wanted)
const HT: [[Compression; 2]; 2] = [
    [Compression::HTJ2K256, Compression::HTJ2K32],
    [Compression::LJ2K; 2],
];

/// A file of one of two compressions, of random size, window, channels and pixels.
fn random_file(rng: &mut Rng, comps: [Compression; 2]) -> Vec<u8> {
    let (mem, init) = memory_writer([45.0, 0.0, 300.0][below(rng, 3)]);
    let mut f = Context::start_write(
        Some("memory"),
        DefaultWriteMode::WriteFileDirectly,
        Some(init),
    )
    .unwrap();
    let tiled = below(rng, 4) == 0;
    let storage = if tiled {
        Storage::TILED
    } else {
        Storage::SCANLINE
    };
    f.add_part(Some("p"), storage).unwrap();
    let comp = comps[below(rng, 2)];
    let (w, h) = (1 + below(rng, 90) as i32, 1 + below(rng, 90) as i32);
    f.initialize_required_attr_simple(0, w, h, comp).unwrap();
    let sampled = !tiled && below(rng, 4) == 0;
    // (even corners for the sampled channels)
    let at = V2i {
        x: 2 * (below(rng, 20) as i32 - 10),
        y: 2 * (below(rng, 20) as i32 - 10),
    };
    let (w, h) = if sampled {
        (w + w % 2, h + h % 2)
    } else {
        (w, h)
    };
    let max = V2i {
        x: at.x + w - 1,
        y: at.y + h - 1,
    };
    f.set_data_window(0, Some(&Box2i { min: at, max })).unwrap();
    if tiled {
        let size = |rng: &mut Rng| 1 + below(rng, 70) as u32;
        let (tx, ty) = (size(rng), size(rng));
        f.set_tile_descriptor(
            0,
            tx,
            ty,
            TileLevelMode::ONE_LEVEL,
            TileRoundMode::ROUND_DOWN,
        )
        .unwrap();
    }
    let mut names: Vec<(String, PixelType, bool, i32)> = Vec::new();
    for layer in ["", "diffuse.", "spec.", "zz."] {
        if below(rng, 2) == 0 && !(layer == "zz." && names.is_empty()) {
            continue;
        }
        let t = [PixelType::HALF, PixelType::HALF, PixelType::FLOAT][below(rng, 3)];
        for c in ["R", "G", "B", "A"] {
            if below(rng, 12) > 0 {
                let t = if below(rng, 12) == 0 {
                    PixelType::FLOAT
                } else {
                    t
                };
                names.push((format!("{layer}{c}"), t, false, 1));
            }
        }
    }
    for (name, t) in [
        ("Y", PixelType::HALF),
        ("Z", PixelType::FLOAT),
        ("id", PixelType::UINT),
        ("key.red", PixelType::HALF),
        ("key.R", PixelType::UINT),
        ("m.Y", PixelType::HALF),
    ] {
        if below(rng, 3) == 0 {
            names.push((name.into(), t, below(rng, 2) == 0, 1));
        }
    }
    if sampled {
        names.push(("c.RY".into(), PixelType::HALF, false, 2));
        names.push(("c.other".into(), PixelType::FLOAT, false, 2));
    }
    for (name, t, linear, sampling) in &names {
        let linear = if *linear {
            PerceptualTreatment::LINEAR
        } else {
            PerceptualTreatment::LOGARITHMIC
        };
        f.add_channel(0, Some(name), *t, linear, *sampling, *sampling)
            .unwrap();
    }
    f.write_header().unwrap();
    let mut write = |f: &mut Context, cinfo: ChunkInfo| {
        let mut enc = f.encoding_initialize(0, &cinfo).unwrap();
        let mut bufs = planar(&mut enc.channels);
        for (ch, b) in enc.channels.iter().zip(&mut bufs) {
            paint(rng, ch, b);
        }
        f.encoding_choose_default_routines(0, &mut enc).unwrap();
        let ins: Vec<&[u8]> = bufs.iter().map(|b| &b[..]).collect();
        f.encoding_run(0, &mut enc, &ins).unwrap();
    };
    if tiled {
        let (nx, ny) = f.get_tile_counts(0, 0, 0).unwrap();
        for (x, y) in (0..ny).flat_map(|y| (0..nx).map(move |x| (x, y))) {
            let cinfo = f.write_tile_chunk_info(0, x, y, 0, 0).unwrap();
            write(&mut f, cinfo);
        }
    } else {
        for y in (at.y..=max.y).step_by(f.get_scanlines_per_chunk(0).unwrap() as usize) {
            let cinfo = f.write_scanline_chunk_info(0, y).unwrap();
            write(&mut f, cinfo);
        }
    }
    f.finish().unwrap();
    std::mem::take(&mut *mem.lock().unwrap())
}

fn open(file: Vec<u8>) -> Result<Context, Error> {
    let size = file.len() as i64;
    let init = Initializer {
        read_fn: Some(Box::new(move |_, buf, at| {
            let from = (at as usize).min(file.len());
            let n = buf.len().min(file.len() - from);
            buf[..n].copy_from_slice(&file[from..from + n]);
            n as i64
        })),
        size_fn: Some(Box::new(move || size)),
        ..quiet()
    };
    Context::start_read(Some("memory"), Some(init))
}

fn chunks(f: &Context) -> Vec<ChunkInfo> {
    if f.get_storage(0).unwrap() == Storage::TILED {
        let (nx, ny) = f.get_tile_counts(0, 0, 0).unwrap();
        return (0..ny)
            .flat_map(|y| (0..nx).map(move |x| (x, y)))
            .filter_map(|(x, y)| f.read_tile_chunk_info(0, x, y, 0, 0).ok())
            .collect();
    }
    let dw = f.get_data_window(0).unwrap();
    (dw.min.y..=dw.max.y)
        .step_by(f.get_scanlines_per_chunk(0).unwrap() as usize)
        .filter_map(|y| f.read_scanline_chunk_info(0, y).ok())
        .collect()
}

/// Which channels go where: an index into the channels, and what `CodingChannelInfo` says.
#[derive(Clone, Debug)]
struct Layout {
    channels: Vec<Option<(BufferRef, u16, i32, i32)>>,
    sizes: Vec<usize>,
    skip: i32,
    ignore: i32,
    /// Two channels are in one place.
    clash: bool,
}

/// A random layout: any channels, side by side in one buffer or a buffer each, any types,
/// room between pixels and lines, lines up or down, the first and last lines left out.
fn layout(rng: &mut Rng, cinfo: &ChunkInfo, chans: &[CodingChannelInfo]) -> Layout {
    let half = PixelType::HALF.0 as u16;
    let types = [half, PixelType::FLOAT.0 as u16, PixelType::UINT.0 as u16];
    let named = |n: &str| chans.iter().position(|c| c.channel_name == n.as_bytes());
    let layer = ["", "diffuse.", "spec.", "zz."][below(rng, 4)];
    let mut order: Vec<usize> = match below(rng, 6) {
        0 => (0..chans.len()).collect(),
        1 | 2 => ["R", "G", "B", "A"]
            .iter()
            .filter_map(|c| named(&format!("{layer}{c}")))
            .collect(),
        3 => ["R", "G", "B"]
            .iter()
            .filter_map(|c| named(&format!("{layer}{c}")))
            .collect(),
        4 => vec![below(rng, chans.len())],
        _ => (0..chans.len()).filter(|_| below(rng, 2) == 0).collect(),
    };
    if below(rng, 6) == 0 {
        order.reverse();
    }
    let one_type = types[[0, 0, 0, 1, 1, 2][below(rng, 6)]];
    let mixed = below(rng, 5) == 0;
    let (h, w) = (cinfo.height, cinfo.width);
    let some_lines = below(rng, 3) == 0;
    let skip = if some_lines {
        below(rng, h as usize) as i32
    } else {
        0
    };
    let ignore = if some_lines {
        below(rng, (h - skip) as usize) as i32
    } else {
        0
    };
    let mut l = Layout {
        channels: vec![None; chans.len()],
        sizes: Vec::new(),
        skip,
        ignore,
        clash: false,
    };
    let interleaved = below(rng, 3) > 0;
    let pad = [0, 0, 2, 8][below(rng, 4)];
    let down = below(rng, 6) == 0;
    let mut kinds = Vec::new();
    for _ in &order {
        let t = if mixed {
            types[below(rng, 3)]
        } else {
            one_type
        };
        kinds.push((t, if t == half { 2 } else { 4 }));
    }
    let pixel: i32 = kinds.iter().map(|k| k.1).sum::<i32>() + pad;
    let mut inside = 0;
    for (&c, &(t, size)) in order.iter().zip(&kinds) {
        let step = if interleaved { pixel } else { size + pad };
        let line = step * w + [0, 6][usize::from(pad == 2)];
        let bytes = (line * h) as usize;
        let first = if down { line * (h - 1) } else { 0 };
        let line = if down { -line } else { line };
        if !interleaved || l.sizes.is_empty() {
            l.sizes.push(bytes);
        }
        let at = BufferRef {
            buffer: l.sizes.len() - 1,
            offset: (first + if interleaved { inside } else { 0 }) as usize,
        };
        l.channels[c] = Some((at, t, step, line));
        inside += size;
    }
    if below(rng, 25) == 0 && l.channels.iter().flatten().count() > 1 {
        // two channels in one place
        let c = l.channels.iter().position(Option::is_some).unwrap();
        let last = l.channels.iter().rposition(Option::is_some).unwrap();
        l.channels[c] = l.channels[last];
        l.clash = true;
    }
    l
}

/// Upstream's stages: a decompress stage that is not the default one, but does the same.
fn stages(d: &mut DecodePipeline<'_>, outs: &mut [&mut [u8]]) -> Result<(), Error> {
    assert!(!outs.is_empty() || d.channel_count >= 0);
    uncompress_chunk(d, outs)
}

/// The chunk decoded, by the default pipeline or by upstream's stages: the buffers, and whether
/// it went straight to them.
fn decode(
    f: &Context,
    cinfo: &ChunkInfo,
    l: &Layout,
    staged: bool,
) -> (Result<bool, Error>, Vec<Vec<u8>>) {
    let mut d = f.decoding_initialize(0, cinfo).unwrap();
    d.user_line_begin_skip = l.skip;
    d.user_line_end_ignore = l.ignore;
    for (ch, to) in d.channels.iter_mut().zip(&l.channels) {
        let Some((at, t, step, line)) = *to else {
            continue;
        };
        ch.data = Some(at);
        ch.user_data_type = t;
        ch.user_bytes_per_element = if t == PixelType::HALF.0 as u16 { 2 } else { 4 };
        ch.user_pixel_stride = step;
        ch.user_line_stride = line;
    }
    let mut bufs: Vec<Vec<u8>> = l.sizes.iter().map(|&n| vec![0xCD; n]).collect();
    f.decoding_choose_default_routines(0, &mut d).unwrap();
    if staged {
        d.decompress_fn = Some(stages);
    }
    let mut outs: Vec<&mut [u8]> = bufs.iter_mut().map(|b| &mut b[..]).collect();
    let r = f.decoding_run(0, &mut d, &mut outs);
    (r.map(|()| d.unpacked_is_null()), bufs)
}

/// Every chunk of random files, in random layouts: the bytes of upstream's stages, and most of
/// them straight to the buffers.
fn any_layout(comps: [Compression; 2], seed: u64, files: usize) {
    let mut rng = Rng::new(seed);
    let (mut direct, mut all) = (0, 0);
    for n in 0..files {
        let f = open(random_file(&mut rng, comps)).unwrap();
        for cinfo in chunks(&f) {
            let chans = f.decoding_initialize(0, &cinfo).unwrap().channels.clone();
            for _ in 0..6 {
                let l = layout(&mut rng, &cinfo, &chans);
                if l.sizes.is_empty() {
                    continue;
                }
                let (want, staged) = decode(&f, &cinfo, &l, true);
                let (got, bytes) = decode(&f, &cinfo, &l, false);
                let what = || {
                    let names: Vec<_> = chans
                        .iter()
                        .map(|c| (String::from_utf8_lossy(&c.channel_name), c.data_type))
                        .collect();
                    format!("file {n}, {cinfo:?}, {names:?}, {l:?}")
                };
                assert!(!want.unwrap(), "{}", what());
                assert!(bytes == staged, "{}", what());
                // sampled channels (any in the file, for PIZ), one place for two and chunks
                // stored raw take the stages
                let ours = !HT.contains(&comps)
                    && cinfo.packed_size != cinfo.unpacked_size
                    && !l.clash
                    && chans
                        .iter()
                        .zip(&l.channels)
                        .all(|(c, to)| (to.is_none() && comps == DWA) || c.x_samples == 1);
                assert_eq!(got.unwrap(), ours, "{}", what());
                all += 1;
                direct += u32::from(ours);
            }
        }
    }
    assert!(
        direct > 1000 || (direct == 0 && all > 1000 && HT.contains(&comps)),
        "{direct} of {all} went straight to the buffers"
    );
}

#[test]
fn any_layout_decodes_as_the_stages_do() {
    any_layout(DWA, 0x6477_6120_0001, 150);
}

#[test]
fn any_layout_of_piz_decodes_as_the_stages_do() {
    // (more files: small noisy chunks are stored raw)
    any_layout(PIZ, 0x7069_7a20_0001, 300);
}

/// Damaged chunks: the error of upstream's stages, or their bytes; how many were refused, and
/// how many refusals went unseen because no wanted channel needs what is damaged.
fn damage(comps: [Compression; 2], seed: u64, files: usize) -> (u32, u32) {
    let mut rng = Rng::new(seed);
    let (mut refused, mut unseen) = (0, 0);
    for _ in 0..files {
        let file = random_file(&mut rng, comps);
        let whole = open(file.clone()).unwrap();
        for cinfo in chunks(&whole) {
            for _ in 0..12 {
                let mut bad = file.clone();
                let at = cinfo.data_offset as usize;
                let size = cinfo.packed_size as usize;
                let near = [88.min(size), 400.min(size), size][below(&mut rng, 3)];
                for _ in 0..1 + below(&mut rng, 3) {
                    bad[at + below(&mut rng, near)] = rng.next_u32() as u8;
                }
                let Ok(f) = open(bad) else { continue };
                let chans = f.decoding_initialize(0, &cinfo).unwrap().channels.clone();
                let l = layout(&mut rng, &cinfo, &chans);
                if l.sizes.is_empty() {
                    continue;
                }
                let every = l.channels.iter().all(Option::is_some);
                let (want, staged) = decode(&f, &cinfo, &l, true);
                let (got, bytes) = decode(&f, &cinfo, &l, false);
                match (want, got) {
                    (Ok(_), Ok(_)) => assert!(bytes == staged, "{cinfo:?} {l:?}"),
                    (Err(a), Err(b)) => {
                        assert_eq!((a.code, a.message), (b.code, b.message));
                        assert!(comps == DWA || bytes == staged, "{cinfo:?} {l:?}");
                        refused += 1;
                    }
                    (Err(e), Ok(_)) => {
                        assert!(!every, "{e:?} went unseen: {l:?}");
                        unseen += 1;
                    }
                    (Ok(_), Err(e)) => panic!("{e:?}, where the stages decode: {l:?}"),
                }
            }
        }
    }
    (refused, unseen)
}

/// The same refusals always when every channel is wanted. Without it, damage only unwanted
/// channels have goes unseen (docs/deviations.md, D-24).
#[test]
fn damage_is_refused_as_the_stages_refuse_it() {
    let (refused, unseen) = damage(DWA, 0x6477_6120_0002, 60);
    assert!(refused > 100, "{refused} refused, {unseen} unseen");
}

/// Whichever channels are wanted, and with nothing written to the caller's buffers.
#[test]
fn damage_to_piz_is_refused_as_the_stages_refuse_it() {
    let (refused, unseen) = damage(PIZ, 0x7069_7a20_0002, 200);
    assert!(
        refused > 100 && unseen == 0,
        "{refused} refused, {unseen} unseen"
    );
}

#[test]
fn the_wanted_channels_of_htj2k_decode_as_the_stages_do() {
    any_layout(HT[0], 0x6874_6a32_0001, 120);
    any_layout(HT[1], 0x6c6a_326b_0001, 120);
}

/// The same refusals always when every channel is wanted; without it, damage to the code blocks
/// of unwanted channels goes unseen (docs/deviations.md, D-37).
#[test]
fn damage_to_htj2k_is_refused_as_the_stages_refuse_it() {
    for (comps, seed) in HT.into_iter().zip([0x6874_6a32_0002, 0x6c6a_326b_0002]) {
        let (refused, unseen) = damage(comps, seed, 60);
        assert!(
            refused > 100 && unseen > 0,
            "{refused} refused, {unseen} unseen"
        );
    }
}

/// A DWAB file of `n` channels no rule names, noise in each, and a color set.
fn unknown_file(rng: &mut Rng, n: usize) -> Vec<u8> {
    let (mem, init) = memory_writer(45.0);
    let mut f = Context::start_write(
        Some("memory"),
        DefaultWriteMode::WriteFileDirectly,
        Some(init),
    )
    .unwrap();
    f.add_part(Some("p"), Storage::SCANLINE).unwrap();
    f.initialize_required_attr_simple(0, 300, 40, Compression::DWAB)
        .unwrap();
    let named = (0..n).map(|i| format!("key{i:02}.red"));
    for name in named.chain(["R".into(), "G".into(), "B".into()]) {
        f.add_channel(
            0,
            Some(&name),
            PixelType::HALF,
            PerceptualTreatment::LOGARITHMIC,
            1,
            1,
        )
        .unwrap();
    }
    f.write_header().unwrap();
    let cinfo = f.write_scanline_chunk_info(0, 0).unwrap();
    let mut enc = f.encoding_initialize(0, &cinfo).unwrap();
    let mut bufs = planar(&mut enc.channels);
    for b in &mut bufs {
        for s in b.as_chunks_mut::<2>().0 {
            // (few values, for the stream to be of matches as well as literals)
            *s = (0x3800 + (rng.next_u32() & 0x3f) as u16).to_ne_bytes();
        }
    }
    f.encoding_choose_default_routines(0, &mut enc).unwrap();
    let ins: Vec<&[u8]> = bufs.iter().map(|b| &b[..]).collect();
    f.encoding_run(0, &mut enc, &ins).unwrap();
    f.finish().unwrap();
    std::mem::take(&mut *mem.lock().unwrap())
}

/// The channels no rule names share one deflate stream: damage anywhere in it is refused as
/// upstream's stages refuse it, whichever of them are wanted; and not looked at when none is.
#[test]
fn damage_to_another_unknown_channel_is_refused() {
    let mut rng = Rng::new(0x6477_6120_0004);
    let file = unknown_file(&mut rng, 24);
    let whole = open(file.clone()).unwrap();
    let cinfo = chunks(&whole)[0];
    let chans = whole
        .decoding_initialize(0, &cinfo)
        .unwrap()
        .channels
        .clone();
    // the wanted channels, a buffer each
    let layout_of = |wanted: &dyn Fn(&str) -> bool| {
        let mut l = Layout {
            channels: vec![None; chans.len()],
            sizes: Vec::new(),
            skip: 0,
            ignore: 0,
            clash: false,
        };
        for (c, ch) in chans.iter().enumerate() {
            if wanted(std::str::from_utf8(&ch.channel_name).unwrap()) {
                let at = BufferRef {
                    buffer: l.sizes.len(),
                    offset: 0,
                };
                l.channels[c] = Some((at, ch.data_type, 2, 2 * ch.width));
                l.sizes.push((2 * ch.width * ch.height) as usize);
            }
        }
        l
    };
    let first = layout_of(&|n| n == "key00.red");
    let some = layout_of(&|n| ["key03.red", "key04.red", "key20.red", "G"].contains(&n));
    let colors = layout_of(&|n| ["R", "G", "B"].contains(&n));
    for l in [&first, &some, &colors] {
        let (want, staged) = decode(&whole, &cinfo, l, true);
        let (got, bytes) = decode(&whole, &cinfo, l, false);
        assert!(!want.unwrap() && got.unwrap() && bytes == staged);
    }

    // the stream follows the counters and the channel rules; its size is the first counter's
    // third (version, unknown uncompressed, unknown compressed)
    let at = cinfo.data_offset as usize;
    let word = |i: usize| u64::from_le_bytes(file[at + 8 * i..at + 8 * i + 8].try_into().unwrap());
    let size = word(2) as usize;
    let rules = usize::from(u16::from_le_bytes([file[at + 88], file[at + 89]]));
    let stream = at + 88 + rules;
    assert_eq!(word(1) as usize, 24 * 2 * 300 * 40);
    let (mut refused, mut decoded) = (0, 0);
    for i in 0..200 {
        let mut bad = file.clone();
        // its last bytes are the checksum
        let place = if i < 4 {
            size - 1 - i
        } else {
            2 + below(&mut rng, size - 2)
        };
        bad[stream + place] ^= 1 << below(&mut rng, 8);
        let f = open(bad).unwrap();
        for l in [&first, &some] {
            let (want, staged) = decode(&f, &cinfo, l, true);
            let (got, bytes) = decode(&f, &cinfo, l, false);
            match (want, got) {
                (Err(a), Err(b)) => {
                    assert_eq!((a.code, a.message), (b.code, b.message));
                    refused += 1;
                }
                // (bits of the stream that mean nothing)
                (Ok(_), Ok(_)) => {
                    assert!(bytes == staged);
                    decoded += 1;
                }
                (a, b) => panic!("byte {place}: {a:?}, {b:?}"),
            }
        }
        let (got, bytes) = decode(&f, &cinfo, &colors, false);
        assert!(got.unwrap(), "byte {place}");
        assert!(bytes == decode(&whole, &cinfo, &colors, false).1);
    }
    assert!(refused > 390, "{refused} refused, {decoded} decoded");
}
