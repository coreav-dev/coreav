//! `-frames:v` and `-t` on an encoded MP4 output end the video and the
//! encoded audio where the pinned FFmpeg ends them.
#![cfg(all(
    feature = "native-h264",
    feature = "aac",
    any(target_os = "linux", target_os = "macos")
))]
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
/// points: 10 and 30 frames a second beside 48 and 44.1 kHz AAC, audio
/// longer than the video, audio that ends just before, at and just after
/// the third frame's end, 60 frames a second, and a copy whose first
/// presented video frame starts before its presentation, and one frame a
/// second on a clock whose two-frame reorder delay passes 32 bits.
fn fixture(name: &str) -> Fixture {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("encode-limits-{name}-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let sources = [
        ("ten.mp4", 10, "2", 48_000, "2"),
        ("thirty.mp4", 30, "2", 44_100, "2"),
        ("longer.mp4", 10, "1", 48_000, "2"),
        ("before.mp4", 10, "2", 48_000, "0.299"),
        ("at.mp4", 10, "2", 48_000, "0.3"),
        ("after.mp4", 10, "2", 48_000, "0.301"),
        ("sixty.mp4", 60, "1", 48_000, "1"),
    ];
    for (file, rate, video, hz, audio) in sources {
        ffmpeg(
            &[
                "-f",
                "lavfi",
                "-i",
                &format!("testsrc2=size=64x48:rate={rate}:duration={video}"),
                "-f",
                "lavfi",
                "-i",
                &format!("sine=frequency=440:sample_rate={hz}:duration={audio}"),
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
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1",
            "tone.wav",
        ],
        &dir,
    );
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x48:rate=1:duration=3",
            "-c:v",
            "libx264",
            "-bf",
            "0",
            "-video_track_timescale",
            "1500000000",
            "slow.mp4",
        ],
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

/// The movie's timing as stated in its boxes: the movie and track
/// durations and every edit, in seconds (exact fractions), and each edit's
/// media time in seconds of its track's media.
fn movie_timing(path: &Path) -> Vec<String> {
    fn boxes(mut bytes: &[u8]) -> Vec<([u8; 4], &[u8])> {
        let mut found = Vec::new();
        while bytes.len() >= 8 {
            let size = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
            assert!(size >= 8 && size <= bytes.len());
            found.push((bytes[4..8].try_into().unwrap(), &bytes[8..size]));
            bytes = &bytes[size..];
        }
        found
    }
    fn child<'a>(bytes: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
        boxes(bytes)
            .into_iter()
            .find(|(k, _)| k == kind)
            .map(|(_, b)| b)
    }
    fn word(bytes: &[u8], at: usize) -> u64 {
        u64::from(u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()))
    }
    fn fraction(num: i64, den: u64) -> String {
        let (mut a, mut b) = (num.unsigned_abs(), den);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        let g = a.max(1);
        format!("{}/{}", num / g as i64, den / g)
    }
    let file = std::fs::read(path).unwrap();
    let moov = child(&file, b"moov").unwrap();
    let mvhd = child(moov, b"mvhd").unwrap();
    assert_eq!(mvhd[0], 0);
    let scale = word(mvhd, 12);
    let mut timing = vec![format!("movie {}", fraction(word(mvhd, 16) as i64, scale))];
    for (kind, trak) in boxes(moov) {
        if &kind != b"trak" {
            continue;
        }
        let tkhd = child(trak, b"tkhd").unwrap();
        let mdhd = child(child(trak, b"mdia").unwrap(), b"mdhd").unwrap();
        assert_eq!((tkhd[0], mdhd[0]), (0, 0));
        let media = word(mdhd, 12);
        timing.push(format!("track {}", fraction(word(tkhd, 20) as i64, scale)));
        if let Some(elst) = child(trak, b"edts").and_then(|e| child(e, b"elst")) {
            assert_eq!(elst[0], 0);
            for entry in 0..word(elst, 4) as usize {
                let at = 8 + 12 * entry;
                let start = i64::from(word(elst, at + 4) as u32 as i32);
                timing.push(format!(
                    "edit {} from {}",
                    fraction(word(elst, at) as i64, scale),
                    if start < 0 {
                        "empty".into()
                    } else {
                        fraction(start, media)
                    }
                ));
            }
        }
    }
    timing
}

/// What the comparison sees of an output: every stream's declared counts
/// and durations, the movie's stated timing, the decoded video frames with
/// their times, and every stream's packet times in order (not how the
/// streams interleave in the file). The audio samples themselves are
/// left out because the encoder's input is CoreAV's AAC decode, which is
/// not bit-exact with FFmpeg's.
fn observed(dir: &Path, output: &str) -> (String, Vec<String>, String, String) {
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
            "-show_entries",
            "packet=stream_index,pts,dts,duration",
            "-of",
            "csv=p=0",
            output,
        ],
    );
    let mut packets: Vec<&str> = packets.lines().collect();
    packets.sort_by_key(|line| line.split(',').next().unwrap_or_default().to_owned());
    let packets = packets.join("\n");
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
    (streams, movie_timing(&dir.join(output)), video, packets)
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
        ("longer.mp4", &["-frames:v", "5"]),
        ("longer.mp4", &["-frames:v", "10"]),
        ("longer.mp4", &["-frames:v", "11"]),
        ("longer.mp4", &["-t", "1.5"]),
        ("before.mp4", &["-frames:v", "3"]),
        ("at.mp4", &["-frames:v", "3"]),
        ("after.mp4", &["-frames:v", "3"]),
        ("ten.mp4", &["-t", "0.100001"]),
        ("ten.mp4", &["-t", "0.100048"]),
        ("ten.mp4", &["-t", "0.100049"]),
        ("ten.mp4", &["-t", "0.1000499"]),
        ("ten.mp4", &["-an", "-frames:v", "1"]),
        ("ten.mp4", &["-an", "-frames:v", "2"]),
        ("ten.mp4", &["-an", "-frames:v", "4"]),
        (
            "ten.mp4",
            &["-c:v", "copy", "-c:v", "libx264", "-frames:v", "3"],
        ),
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
        ("sixty.mp4", &["-frames:v", "1"]),
        ("slow.mp4", &["-an", "-frames:v", "3"]),
        (
            "ten.mp4",
            &["-c:v", "libx264", "-c:v", "copy", "-frames:v", "3"],
        ),
        (
            "ten.mp4",
            &[
                "-i",
                "thirty.mp4",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-c",
                "copy",
                "-frames:v",
                "3",
            ],
        ),
        ("tone.wav", &["-frames:v", "3"]),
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

#[test]
fn unlimited_encodes_keep_their_decode_times() {
    let fixture = fixture("unlimited");
    let dir = &fixture.0;
    let result = native(dir, "slow.mp4", &["-an"], "out.mp4");
    assert!(result.status.success(), "{result:?}");
}
