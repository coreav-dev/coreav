//! Bar C1 on the published test vectors through the decode boundary
//! (`docs/design/av1-decoder.md`, "Bars"): each vector's temporal units
//! go through `coreav_decode::open` and the native backend, and the frames
//! it returns, in order, have the sizes and MD5s of the vector's published
//! list. With keyframes only, each frame returned is its unit's entry,
//! fewer frames come out of a vector with inter frames, and none of one
//! with spatial layers.
//!
//! The vectors are not committed. `COREAV_AV1_VECTORS` names a directory
//! holding each vector and its `.md5` file
//! (`.github/workflows/av1-conformance.yml`).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::path::PathBuf;

use coreav_av1::{Limits, Obu, Parser};
use coreav_decode::{Codec, StreamConfig};
use coreav_frame::{Chroma, Frame, PixelFormat};
use md5::{Digest, Md5};

#[allow(dead_code, unused_imports, reason = "each test uses part of it")]
mod support;
use support::{decode, hash_planes, manifest, units};

/// The MD5 of a frame as the published lists hash it: a monochrome frame
/// as 4:2:0 whose chroma planes hold the middle value.
fn md5_hex(frame: &Frame) -> String {
    let mut md5 = Md5::new();
    hash_planes(frame, &mut md5);
    let picture = frame.to_cpu().unwrap();
    if let PixelFormat::Yuv {
        chroma: Chroma::Mono,
        depth,
    } = picture.format()
    {
        let samples = 2 * picture.width().div_ceil(2) * picture.height().div_ceil(2);
        let middle = 1u16 << (depth - 1);
        for _ in 0..samples {
            if depth == 8 {
                md5.update([middle as u8]);
            } else {
                md5.update(middle.to_le_bytes());
            }
        }
    }
    format!("{:x}", md5.finalize())
}

/// The MD5 and size each entry of a published list names
/// (`MD5  ...-352x288-0001.i420`).
fn entries(list: &str) -> Vec<(String, (u32, u32))> {
    list.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let mut fields = l.split_whitespace();
            let md5 = fields.next().unwrap().to_owned();
            let name = fields.next().unwrap();
            let stem = name.rsplit_once('-').unwrap().0;
            let (width, height) = stem.rsplit_once('-').unwrap().1.split_once('x').unwrap();
            (md5, (width.parse().unwrap(), height.parse().unwrap()))
        })
        .collect()
}

/// Whether a frame of the stream is shown in a spatial layer above 0.
fn spatial_layers(units: &[&[u8]]) -> bool {
    let mut parser = Parser::new(Limits::default()).with_keyframes_only();
    for unit in units {
        let mut rest = *unit;
        while !rest.is_empty() {
            let (obu, used) = parser.read_obu(rest).unwrap();
            if let Obu::FrameHeader { shown: Some(f) } | Obu::TileGroup { shown: Some(f), .. } = obu
                && f.spatial_id > 0
            {
                return true;
            }
            rest = &rest[used..];
        }
    }
    false
}

fn size(frame: &Frame) -> (u32, u32) {
    let picture = frame.to_cpu().unwrap();
    (picture.width(), picture.height())
}

fn vectors_dir() -> PathBuf {
    std::env::var_os("COREAV_AV1_VECTORS")
        .expect("COREAV_AV1_VECTORS")
        .into()
}

#[test]
#[ignore = "needs the test vectors in COREAV_AV1_VECTORS"]
fn every_vector_through_the_boundary_outputs_its_published_frames() {
    let dir = vectors_dir();
    let mut failures = Vec::new();
    let (mut frames, mut key_frames, mut fewer, mut layered) = (0, 0, 0, 0);
    let vectors = manifest();
    for (name, _) in &vectors {
        let data = std::fs::read(dir.join(name)).unwrap();
        let list = entries(&std::fs::read_to_string(dir.join(format!("{name}.md5"))).unwrap());
        let units = units(name, &data);
        let all = match decode(&units, false, &StreamConfig::new(Codec::Av1)) {
            Ok(all) => all,
            Err(e) => {
                failures.push(format!("{name}: {e}"));
                continue;
            }
        };
        let got: Vec<(String, (u32, u32))> =
            all.iter().map(|(_, f)| (md5_hex(f), size(f))).collect();
        if got != list {
            let at = got.iter().zip(&list).position(|(a, b)| a != b);
            failures.push(format!(
                "{name}: {} frames, {} listed, first difference at {at:?}",
                got.len(),
                list.len()
            ));
            continue;
        }
        frames += got.len();
        // The vectors give out one frame per unit, so a unit's index is its
        // entry's.
        let by_unit: Vec<i64> = all.iter().map(|(pts, _)| *pts).collect();
        if by_unit != (0..all.len() as i64).collect::<Vec<_>>() {
            failures.push(format!(
                "{name}: frames do not carry their units' timestamps"
            ));
            continue;
        }
        match decode(&units, true, &StreamConfig::new(Codec::Av1)) {
            Ok(keys) => {
                // In a stream with spatial layers the frame a unit gives out
                // is of its highest layer, which predicts from the key
                // frame below it, so keyframes only gives out none.
                if keys.is_empty() != spatial_layers(&units) {
                    failures.push(format!("{name}: {} frames with keyframes only", keys.len()));
                }
                layered += usize::from(keys.is_empty());
                for (pts, frame) in &keys {
                    if list.get(*pts as usize) != Some(&(md5_hex(frame), size(frame))) {
                        failures.push(format!(
                            "{name}: keyframes-only frame of unit {pts} differs"
                        ));
                    }
                }
                key_frames += keys.len();
                fewer += usize::from(keys.len() < all.len());
            }
            Err(e) => failures.push(format!("{name}: keyframes only: {e}")),
        }
    }
    println!(
        "{} of {} vectors agree through the boundary: {frames} frames",
        vectors.len() - failures.len(),
        vectors.len()
    );
    println!(
        "keyframes only: {key_frames} frames, fewer than all in {fewer} vectors, none in {layered} with spatial layers"
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(frames > 0 && fewer > 0);
}
