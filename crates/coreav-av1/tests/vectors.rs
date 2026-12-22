//! The test vectors of `tests/data/vectors.json` (`docs/design/av1-decoder.md`,
//! gates G1 and G2): every OBU of every temporal unit parses to its end,
//! the tiles of every intra frame (by its `frame_type`) decode through
//! their exit process and no inter frame's tiles are reported decoded, the
//! frames the stream outputs, with their sizes, are the entries of the
//! vector's published MD5 list, and each output frame whose samples the
//! decoder gives out has its entry's MD5 (gate G3). The tiles, intra frames
//! and output frames compared are counted.
//!
//! The vectors are not committed. `COREAV_AV1_VECTORS` names a directory
//! holding each vector and its `.md5` file, checked against the manifest's
//! SHA-256 values before the test runs (`.github/workflows/av1-conformance.yml`).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::HashSet;
use std::path::PathBuf;

use coreav_av1::{FrameSamples, Limits, Obu, Parser, Picture, Row, TileData};
use md5::{Digest, Md5};
mod common;
use common::{ivf_packets, manifest, webm_packets};

#[test]
fn the_manifest_names_each_vector_once_in_order() {
    let names: Vec<String> = manifest().into_iter().map(|(name, _)| name).collect();
    assert_eq!(names.len(), 244);
    assert!(names.windows(2).all(|w| w[0] < w[1]));
    for name in &names {
        assert!(
            name.starts_with("av1-1-b8-") || name.starts_with("av1-1-b10-"),
            "{name}"
        );
        assert!(name.ends_with(".ivf") || name.ends_with(".mkv"), "{name}");
    }
    let hashes: HashSet<String> = manifest().into_iter().map(|(_, sha)| sha).collect();
    assert_eq!(hashes.len(), names.len());
    assert!(
        hashes
            .iter()
            .all(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
    );
}

/// The size an entry of an MD5 list names (`...-352x288-0001.i420`).
fn entry_size(entry: &str) -> (u32, u32) {
    let stem = entry.rsplit_once('-').unwrap().0;
    let size = stem.rsplit_once('-').unwrap().1;
    let (width, height) = size.split_once('x').unwrap();
    (width.parse().unwrap(), height.parse().unwrap())
}

/// The largest frames the specification allows.
const SPEC_LIMITS: Limits = Limits {
    max_width: 1 << 16,
    max_height: 1 << 16,
    max_pixels: 1 << 32,
};

/// What reading a stream gave.
#[derive(Default)]
struct Read {
    /// The size of the frame each temporal unit outputs: the last one it
    /// shows, which is the highest spatial layer of the operating point.
    sizes: Vec<(u32, u32)>,
    /// The MD5 of each output frame whose samples the decoder reported
    /// final, by output number: `None` when it then gave out no picture.
    md5s: Vec<(usize, Option<String>)>,
    /// The tiles decoded.
    tiles: usize,
    /// The intra frames whose tiles were decoded.
    intra_frames: usize,
}

fn read(units: &[&[u8]]) -> Result<Read, String> {
    let mut parser = Parser::new(SPEC_LIMITS);
    let mut read = Read::default();
    for unit in units {
        let mut rest = *unit;
        let mut last = None;
        let mut last_md5 = None;
        while !rest.is_empty() {
            let (obu, used) = parser.read_obu(rest).map_err(|e| format!("{e:?}"))?;
            if let Obu::FrameHeader { shown: Some(f) } | Obu::TileGroup { shown: Some(f), .. } = obu
            {
                last = Some((f.width, f.height));
                last_md5 = match obu {
                    Obu::TileGroup {
                        samples: Some(FrameSamples::Final),
                        ..
                    } => Some(parser.picture().map(md5_hex)),
                    _ => None,
                };
            }
            if let Obu::TileGroup {
                tg_start,
                tg_end,
                frame_complete,
                tile_data,
                ..
            } = obu
            {
                let intra = parser.frame_header().unwrap().frame_type.is_intra();
                match (intra, tile_data) {
                    (true, TileData::Decoded) => {
                        read.tiles += (tg_end - tg_start + 1) as usize;
                        read.intra_frames += usize::from(frame_complete);
                    }
                    (false, TileData::InterFrame) => {}
                    (true, data) => return Err(format!("an intra frame's tiles: {data:?}")),
                    (false, data) => return Err(format!("an inter frame's tiles: {data:?}")),
                }
            }
            rest = &rest[used..];
        }
        if let (Some(_), Some(md5)) = (last, last_md5) {
            read.md5s.push((read.sizes.len(), md5));
        }
        read.sizes.extend(last);
    }
    Ok(read)
}

/// The MD5 of a picture's planes, row by row, two bytes per sample above
/// 8 bits, least significant first. The published lists hash a monochrome
/// frame as 4:2:0 whose two chroma planes hold the middle value, `1 <<
/// (BitDepth - 1)`.
fn md5_hex(picture: &Picture) -> String {
    let mut md5 = Md5::new();
    for plane in 0..picture.planes() {
        for y in 0..picture.size(plane).unwrap().1 {
            match picture.row(plane, y).unwrap() {
                Row::Eight(row) => md5.update(row),
                Row::High(row) => row.iter().for_each(|s| md5.update(s.to_le_bytes())),
            }
        }
    }
    if picture.planes() == 1 {
        let (width, height) = picture.size(0).unwrap();
        let samples = 2 * width.div_ceil(2) * height.div_ceil(2);
        let middle = 1u16 << (picture.bit_depth() - 1);
        for _ in 0..samples {
            if picture.bit_depth() == 8 {
                md5.update([middle as u8]);
            } else {
                md5.update(middle.to_le_bytes());
            }
        }
    }
    format!("{:x}", md5.finalize())
}

#[expect(
    clippy::disallowed_methods,
    reason = "the reader reads no environment; the harness finds its vectors there"
)]
fn vectors_dir() -> PathBuf {
    std::env::var_os("COREAV_AV1_VECTORS")
        .expect("COREAV_AV1_VECTORS")
        .into()
}

#[test]
#[ignore = "needs the test vectors in COREAV_AV1_VECTORS"]
fn every_vector_parses_and_outputs_its_published_frames() {
    let dir = vectors_dir();
    let mut failures = Vec::new();
    let mut frames = 0;
    let mut tiles = 0;
    let mut intra_frames = 0;
    let mut pictures = 0;
    let vectors = manifest();
    for (name, _) in &vectors {
        let data = std::fs::read(dir.join(name)).unwrap();
        let list = std::fs::read_to_string(dir.join(format!("{name}.md5"))).unwrap();
        let entries: Vec<&str> = list.lines().filter(|l| !l.trim().is_empty()).collect();
        let expected: Vec<(u32, u32)> = entries
            .iter()
            .map(|l| entry_size(l.split_whitespace().nth(1).unwrap()))
            .collect();
        let units = if name.ends_with(".mkv") {
            webm_packets(&data)
        } else {
            ivf_packets(&data)
        };
        let result = read(&units).map(|r| {
            tiles += r.tiles;
            intra_frames += r.intra_frames;
            for (output, md5) in &r.md5s {
                let listed = entries
                    .get(*output)
                    .and_then(|l| l.split_whitespace().next());
                let Some(md5) = md5 else {
                    failures.push(format!(
                        "{name}: output frame {output} has final samples but no picture"
                    ));
                    continue;
                };
                if listed == Some(md5.as_str()) {
                    pictures += 1;
                } else {
                    failures.push(format!(
                        "{name}: output frame {output} has MD5 {md5}, the list {listed:?}"
                    ));
                }
            }
            r.sizes
        });
        match result {
            Ok(sizes) if sizes == expected => frames += sizes.len(),
            Ok(sizes) => failures.push(format!(
                "{name}: {} frames output, {} listed; first difference at {}",
                sizes.len(),
                expected.len(),
                sizes
                    .iter()
                    .zip(&expected)
                    .position(|(a, b)| a != b)
                    .unwrap_or(sizes.len().min(expected.len()))
            )),
            Err(e) => failures.push(format!("{name}: {e}")),
        }
    }
    println!(
        "{} of {} vectors agree: {frames} frames",
        vectors.len() - failures.len(),
        vectors.len()
    );
    println!("tiles: {tiles} decoded in {intra_frames} intra frames");
    println!("samples: {pictures} output frames equal their published MD5");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(tiles > 0, "no tile was decoded");
    assert!(pictures > 0, "no output frame's samples were compared");
}
