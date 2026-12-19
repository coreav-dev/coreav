//! `-frames:v` and `-t` on an encoded MP4 output end the video and the
//! encoded audio where the pinned FFmpeg ends them.
#![cfg(all(feature = "native-h264", any(target_os = "linux", target_os = "macos")))]
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn success(result: Output) -> Vec<u8> {
    assert!(result.status.success(), "{result:?}");
    result.stdout
}

fn policy() -> impl Iterator<Item = &'static str> {
    include_str!("../../../scripts/oracle-audio-args.txt").split_whitespace()
}

fn ffmpeg(args: &[&str], dir: &Path) {
    success(
        Command::new(test_oracle::require().ffmpeg())
            .args(["-nostdin", "-v", "error", "-y"])
            .args(policy())
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap(),
    );
}

/// Sources whose audio frames line up with the video's end at different
/// points, 10 and 30 frames a second beside 48 and 44.1 kHz AAC, and a copy
/// whose first presented video frame starts before its presentation.
fn fixture(name: &str) -> Fixture {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("encode-limits-{name}-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    for (file, rate, hz) in [("ten.mp4", 10, 48_000), ("thirty.mp4", 30, 44_100)] {
        ffmpeg(
            &[
                "-f",
                "lavfi",
                "-i",
                &format!("testsrc2=size=64x48:rate={rate}:duration=2"),
                "-f",
                "lavfi",
                "-i",
                &format!("sine=frequency=440:sample_rate={hz}:duration=2"),
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-aac_pns",
                "0",
                file,
            ],
            &dir,
        );
    }
    ffmpeg(
        &["-ss", "0.55", "-i", "ten.mp4", "-c", "copy", "shifted.mp4"],
        &dir,
    );
    Fixture(dir)
}

/// CoreAV with the pinned FFmpeg's libx264 as its H.264 encoder program,
/// the encoder the compared outputs come from: the x264 program's MB-tree
/// can code a short stream's frames differently.
fn native(dir: &Path, source: &str, options: &[&str], output: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args(["ffmpeg", "-y", "-i", source])
        .args(options)
        .arg(output)
        .current_dir(dir)
        .env("COREAV_FFMPEG", test_oracle::require().ffmpeg())
        .env("COREAV_X264", dir.join("no-x264-program"))
        .env("COREAV_FALLBACK", dir.join("no-whole-command-fallback"))
        .env_remove("COREAV_FALLBACK_ACTIVE")
        .env_remove("COREAV_STRICT_SAFE")
        .output()
        .unwrap()
}

fn probe(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(success(
        Command::new(test_oracle::require().ffprobe())
            .args(["-v", "error"])
            .args(policy())
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap(),
    ))
    .unwrap()
}

/// What the comparison sees of an output: every stream's declared counts
/// and durations, the decoded video frames with their times, and the audio
/// packets' times. The audio samples themselves are left out because the
/// encoder's input is CoreAV's AAC decode, which is not bit-exact with
/// FFmpeg's.
fn observed(dir: &Path, output: &str) -> (String, String, String) {
    let streams = probe(
        dir,
        &[
            "-show_entries",
            "stream=index,codec_type,codec_name,nb_frames,start_pts,duration_ts:format=duration",
            "-of",
            "json",
            output,
        ],
    );
    let packets = probe(
        dir,
        &[
            "-select_streams",
            "a",
            "-show_entries",
            "packet=pts,dts,duration",
            "-of",
            "csv=p=0",
            output,
        ],
    );
    let decoded = success(
        Command::new(test_oracle::require().ffmpeg())
            .args(["-nostdin", "-v", "error"])
            .args(policy())
            .args(["-i", output, "-map", "0:v", "-f", "framemd5", "-"])
            .current_dir(dir)
            .output()
            .unwrap(),
    );
    let video = String::from_utf8(decoded)
        .unwrap()
        .lines()
        .filter(|line| !line.starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    (streams, video, packets)
}

#[test]
fn frame_and_time_limits_match_the_pinned_ffmpeg() {
    let fixture = fixture("match");
    let dir = &fixture.0;
    let cases: &[(&str, &[&str])] = &[
        ("ten.mp4", &["-frames:v", "3"]),
        ("ten.mp4", &["-frames:v", "1"]),
        ("ten.mp4", &["-frames:v", "19"]),
        ("ten.mp4", &["-frames:v", "20"]),
        ("ten.mp4", &["-vframes", "100"]),
        ("ten.mp4", &["-t", "1"]),
        ("ten.mp4", &["-t", "0.33"]),
        ("ten.mp4", &["-t", "0.123456"]),
        ("ten.mp4", &["-t", "3"]),
        ("ten.mp4", &["-an", "-frames:v", "3"]),
        ("ten.mp4", &["-an", "-t", "0.5"]),
        ("thirty.mp4", &["-frames:v", "2"]),
        ("thirty.mp4", &["-frames:v", "13"]),
        ("thirty.mp4", &["-t", "0.05"]),
        ("thirty.mp4", &["-t", "0.33"]),
    ];
    for (index, (source, options)) in cases.iter().enumerate() {
        let (mine, theirs) = (format!("native-{index}.mp4"), format!("oracle-{index}.mp4"));
        let result = native(dir, source, options, &mine);
        assert!(result.status.success(), "{source} {options:?}: {result:?}");
        ffmpeg(
            &[&["-i", source], *options, &[theirs.as_str()]].concat(),
            dir,
        );
        assert_eq!(
            observed(dir, &mine),
            observed(dir, &theirs),
            "{source} {options:?}"
        );
    }
}

#[test]
fn unmatched_limits_refuse_without_touching_the_destination() {
    let fixture = fixture("refuse");
    let dir = &fixture.0;
    let cases: &[(&str, &[&str])] = &[
        ("ten.mp4", &["-c:a", "copy", "-t", "1"]),
        ("ten.mp4", &["-c:a", "copy", "-frames:v", "3"]),
        ("ten.mp4", &["-c", "copy", "-frames:v", "3"]),
        ("ten.mp4", &["-vn", "-frames:v", "3"]),
        ("ten.mp4", &["-frames:v", "3", "-t", "1"]),
        ("ten.mp4", &["-ss", "0.5", "-t", "1"]),
        ("ten.mp4", &["-t", "1", "-to", "1.5"]),
        ("ten.mp4", &["-frames:v", "0"]),
        ("ten.mp4", &["-fps_mode", "passthrough", "-t", "1"]),
        ("shifted.mp4", &["-frames:v", "1"]),
        ("shifted.mp4", &["-t", "0.7"]),
    ];
    for (source, options) in cases {
        let output = dir.join("kept.mp4");
        std::fs::write(&output, b"kept").unwrap();
        let result = native(dir, source, options, "kept.mp4");
        assert_eq!(
            result.status.code(),
            Some(4),
            "{source} {options:?}: {result:?}"
        );
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("not supported by coreav ffmpeg"),
            "{source} {options:?}: {result:?}"
        );
        assert_eq!(
            std::fs::read(&output).unwrap(),
            b"kept",
            "{source} {options:?}"
        );
    }
}
