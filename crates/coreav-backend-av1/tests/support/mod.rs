//! Decoding a stream's temporal units through the decode boundary, for
//! the tests.

use coreav_backend_av1::{NativeAv1, NativeOptions};
use coreav_decode::{Limits, Packet, Policy, StreamConfig};
use coreav_frame::Frame;
use md5::{Digest, Md5};

#[path = "../../../coreav-av1/tests/common/mod.rs"]
mod common;
pub(crate) use common::{ivf_packets, manifest, webm_packets};

/// The temporal units of an IVF or Matroska file.
pub(crate) fn units<'a>(name: &str, data: &'a [u8]) -> Vec<&'a [u8]> {
    if name.ends_with(".mkv") {
        webm_packets(data)
    } else {
        ivf_packets(data)
    }
}

/// The MD5 of a frame's planes, packed without padding, as `framemd5`
/// hashes them, fed to `md5`.
pub(crate) fn hash_planes(frame: &Frame, md5: &mut Md5) {
    for plane in frame.to_cpu().unwrap().planes() {
        md5.update(plane.data());
    }
}

/// The MD5 of a frame's planes, packed.
pub(crate) fn md5_hex(frame: &Frame) -> String {
    let mut md5 = Md5::new();
    hash_planes(frame, &mut md5);
    format!("{:x}", md5.finalize())
}

/// The frames returned for `units`, each with the index of the unit
/// whose packet it came from.
pub(crate) fn decode(
    units: &[&[u8]],
    keyframes_only: bool,
    stream: &StreamConfig,
) -> Result<Vec<(i64, Frame)>, String> {
    let backend = NativeAv1::with_options(NativeOptions {
        keyframes_only,
        ..NativeOptions::default()
    });
    let limits = Limits {
        max_decoded_bytes: u64::MAX,
        ..Limits::default()
    };
    let mut decoder = coreav_decode::open(stream, &Policy::default(), &limits, &[&backend])
        .map_err(|e| e.to_string())?
        .decoder;
    let mut frames = Vec::new();
    for (pts, unit) in units.iter().enumerate() {
        decoder
            .send_packet(&Packet {
                data: unit,
                pts: Some(pts as i64),
                dts: None,
                keyframe: false,
                discard: false,
            })
            .map_err(|e| format!("unit {pts}: {e}"))?;
        while let Some(frame) = decoder.receive_frame().map_err(|e| e.to_string())? {
            frames.push((frame.pts.unwrap(), frame));
        }
    }
    decoder.send_eof().map_err(|e| e.to_string())?;
    while let Some(frame) = decoder.receive_frame().map_err(|e| e.to_string())? {
        frames.push((frame.pts.unwrap(), frame));
    }
    Ok(frames)
}
