//! Bar C1 on the oracle's frames through the decode boundary
//! (`docs/design/av1-decoder.md`, "Bars"): each stream's temporal units go
//! through `coreav_decode::open` and the native backend, and the frames it
//! returns are, in number and order, those of the oracle's `framemd5` list
//! of the stream, each with its MD5 and with the size and pixel format the
//! oracle's frame list gives it (an identity matrix as FFmpeg's `gbrp`
//! formats); with keyframes only, each frame it returns is its unit's frame
//! of the full decode.
//!
//! `COREAV_AV1_STREAMS` lists directories of IVF and Matroska streams and
//! `COREAV_AV1_ORACLE` the directory `scripts/av1_headers.py oracle` wrote
//! for them (`.github/workflows/av1-conformance.yml`).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::path::PathBuf;

use coreav_decode::{Codec, StreamConfig};
use coreav_frame::{Chroma, Frame, PixelFormat};
use sha2::{Digest, Sha256};

#[allow(dead_code, unused_imports, reason = "each test uses part of it")]
mod support;
use support::{decode, md5_hex, units};

fn env(name: &str) -> std::ffi::OsString {
    std::env::var_os(name).unwrap_or_else(|| panic!("{name}"))
}

/// The oracle's file name stem for a stream: the first 16 hex digits of
/// its SHA-256 (`stream_key` in `scripts/av1_headers.py`).
fn key(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()[..16]
        .to_owned()
}

/// The size and FFmpeg pixel format name of `frame`.
fn shape(frame: &Frame) -> (u32, u32, String) {
    let PixelFormat::Yuv { chroma, depth } = frame.format() else {
        panic!("a native AV1 frame is planar Y'CbCr");
    };
    let name = match chroma {
        Chroma::Mono => "gray",
        Chroma::Cs444 if frame.color.matrix == Some(0) => "gbrp",
        Chroma::Cs444 => "yuv444p",
        Chroma::Cs422 => "yuv422p",
        Chroma::Cs420 => "yuv420p",
    };
    let depth = if depth == 8 {
        String::new()
    } else {
        format!("{depth}le")
    };
    (frame.width(), frame.height(), format!("{name}{depth}"))
}

/// The size and pixel format of each frame of the oracle's frame list.
fn oracle_shapes(json: &[u8]) -> Vec<(u32, u32, String)> {
    let list: serde_json::Value = serde_json::from_slice(json).unwrap();
    list["frames"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|f| {
            (
                f["width"].as_u64().unwrap() as u32,
                f["height"].as_u64().unwrap() as u32,
                f["pix_fmt"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[test]
#[ignore = "needs streams in COREAV_AV1_STREAMS and their oracle records in COREAV_AV1_ORACLE"]
fn every_stream_through_the_boundary_outputs_the_oracles_frames() {
    let oracle = PathBuf::from(env("COREAV_AV1_ORACLE"));
    let mut streams: Vec<PathBuf> = std::env::split_paths(&env("COREAV_AV1_STREAMS"))
        .flat_map(|dir| std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()))
        .filter(|p| p.extension().is_some_and(|e| e == "ivf" || e == "mkv"))
        .collect();
    streams.sort();
    let mut failures = Vec::new();
    let mut frames = 0;
    let mut key_frames = 0;
    for path in &streams {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let data = std::fs::read(path).unwrap();
        let list =
            std::fs::read_to_string(oracle.join(format!("{}.framemd5", key(&data)))).unwrap();
        let theirs: Vec<&str> = list
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
            .map(|l| l.rsplit(',').next().unwrap().trim())
            .collect();
        let shapes = oracle_shapes(
            &std::fs::read(oracle.join(format!("{}.frames.json", key(&data)))).unwrap(),
        );
        let units = units(&name, &data);
        let stream = StreamConfig::new(Codec::Av1);
        match decode(&units, false, &stream) {
            Ok(all) => {
                let mine: Vec<String> = all.iter().map(|(_, f)| md5_hex(f)).collect();
                let my_shapes: Vec<_> = all.iter().map(|(_, f)| shape(f)).collect();
                if let Some(at) = my_shapes.iter().zip(&shapes).position(|(a, b)| a != b) {
                    failures.push(format!(
                        "{name}: frame {at} is {:?}, the oracle's {:?}",
                        my_shapes[at], shapes[at]
                    ));
                } else if my_shapes.len() != shapes.len() {
                    failures.push(format!(
                        "{name}: {} frames, the oracle's frame list {}",
                        my_shapes.len(),
                        shapes.len()
                    ));
                }
                match decode(&units, true, &stream) {
                    Ok(keys) => {
                        let differ = keys.iter().any(|(pts, f)| {
                            all.iter().find(|(p, _)| p == pts).map(|(_, g)| md5_hex(g))
                                != Some(md5_hex(f))
                        });
                        if differ {
                            failures.push(format!("{name}: a keyframes-only frame differs"));
                        }
                        key_frames += keys.len();
                    }
                    Err(e) => failures.push(format!("{name}: keyframes only: {e}")),
                }
                if mine == theirs {
                    frames += mine.len();
                } else {
                    let at = mine.iter().zip(&theirs).position(|(a, b)| a != b);
                    failures.push(format!(
                        "{name}: {} frames, the oracle {}, first difference at {at:?}",
                        mine.len(),
                        theirs.len()
                    ));
                }
            }
            Err(e) => failures.push(format!("{name}: {e}")),
        }
    }
    println!(
        "{} of {} streams agree with the oracle through the boundary: {frames} frames",
        streams.len() - failures.len(),
        streams.len()
    );
    println!("keyframes only: {key_frames} frames, each its unit's frame of the full decode");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(frames > 0, "no frame was compared");
}
