//! Files with cover pictures, and what FFmpeg says of them.

use serde_json::Value;
use std::path::Path;
use std::process::{Command, Output};

pub fn run(command: &mut Command) -> Vec<u8> {
    let Output {
        status,
        stdout,
        stderr,
    } = command.output().unwrap();
    assert!(
        status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&stderr)
    );
    stdout
}

/// A PNG of `size` bytes, most of them in a private chunk.
pub fn png(small: &[u8], size: usize) -> Vec<u8> {
    let data = vec![7; size - small.len() - 12];
    let mut chunk = b"prVt".to_vec();
    chunk.extend(data);
    let mut crc = u32::MAX;
    for byte in &chunk {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = crc >> 1 ^ 0xEDB8_8320 & (crc & 1).wrapping_neg();
        }
    }
    let length = u32::try_from(size - small.len() - 12).unwrap();
    [
        &small[..33],
        &length.to_be_bytes(),
        &chunk,
        &(!crc).to_be_bytes(),
        &small[33..],
    ]
    .concat()
}

/// An M4A, or an MP4 with a picture without B-frames, that has these covers.
pub fn covered(ffmpeg: &Path, output: &Path, covers: &[&Path]) {
    let mut command = Command::new(ffmpeg);
    command.args(["-v", "error", "-f", "lavfi", "-i", "sine=d=1"]);
    let video = output.extension().is_some_and(|name| name == "mp4");
    if video {
        command.args(["-f", "lavfi", "-i", "testsrc2=s=64x48:r=25:d=1"]);
    }
    for cover in covers {
        command.arg("-i").arg(cover);
    }
    let inputs = 1 + usize::from(video) + covers.len();
    for input in 0..inputs {
        command.args(["-map", &input.to_string()]);
    }
    command.args(["-c", "copy", "-c:a", "aac"]);
    if video {
        command.args(["-c:v:0", "libx264", "-bf", "0"]);
    }
    for index in 0..covers.len() {
        let stream = index + usize::from(video);
        command.args([&format!("-disposition:v:{stream}"), "attached_pic"]);
    }
    run(command.arg("-y").arg(output));
}

/// Every stream with its flags and tags, and every packet with its data.
pub fn streams_and_data(ffprobe: &Path, path: &Path) -> (Value, Vec<Value>) {
    let entries = "stream=index,codec_name,width,height,pix_fmt,sample_aspect_ratio,\
                   color_range,color_space,color_transfer,color_primaries,start_time,\
                   r_frame_rate,avg_frame_rate,extradata_size:stream_disposition:\
                   stream_tags=DURATION:packet=stream_index,pts_time,flags,data_hash";
    let shown = run(Command::new(ffprobe)
        .args(["-v", "error", "-show_data_hash", "md5", "-of", "json"])
        .args(["-show_entries", &entries.replace(' ', "")])
        .arg(path));
    let mut shown: Value = serde_json::from_slice(&shown).unwrap();
    let Value::Array(mut packets) = shown["packets"].take() else {
        panic!("{shown}");
    };
    packets.sort_by_key(|packet| packet["stream_index"].as_u64());
    (shown["streams"].take(), packets)
}
