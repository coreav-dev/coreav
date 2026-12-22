//! The test vectors of `tests/data/vectors.json` (`docs/design/av1-decoder.md`,
//! milestone 1, gate G1): every OBU of every temporal unit parses to its
//! end, and the frames the stream outputs, with their sizes, are the
//! entries of the vector's published MD5 list.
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

use coreav_av1::{Limits, Obu, Parser};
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

/// The size of the frame each temporal unit outputs: the last one it shows,
/// which is the highest spatial layer of the operating point.
fn output_sizes(units: &[&[u8]]) -> Result<Vec<(u32, u32)>, coreav_av1::Error> {
    let mut parser = Parser::new(SPEC_LIMITS);
    let mut sizes = Vec::new();
    for unit in units {
        let mut rest = *unit;
        let mut last = None;
        while !rest.is_empty() {
            let (obu, used) = parser.read_obu(rest)?;
            if let Obu::FrameHeader { shown: Some(f) } | Obu::TileGroup { shown: Some(f), .. } = obu
            {
                last = Some((f.width, f.height));
            }
            rest = &rest[used..];
        }
        sizes.extend(last);
    }
    Ok(sizes)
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
    let vectors = manifest();
    for (name, _) in &vectors {
        let data = std::fs::read(dir.join(name)).unwrap();
        let list = std::fs::read_to_string(dir.join(format!("{name}.md5"))).unwrap();
        let expected: Vec<(u32, u32)> = list
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| entry_size(l.split_whitespace().nth(1).unwrap()))
            .collect();
        let units = if name.ends_with(".mkv") {
            webm_packets(&data)
        } else {
            ivf_packets(&data)
        };
        match output_sizes(&units) {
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
            Err(e) => failures.push(format!("{name}: {e:?}")),
        }
    }
    println!(
        "{} of {} vectors agree: {frames} frames",
        vectors.len() - failures.len(),
        vectors.len()
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
