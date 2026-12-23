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

mod encoded_mp4;

use encoded_mp4::{Fixture, ffmpeg, movie_timing, native, observed};

/// Sources whose audio frames line up with the video's end at different
/// points: 10 and 30 frames a second beside 48 and 44.1 kHz AAC, audio
/// longer than the video, audio that ends just before, at and just after
/// the third frame's end, 60 frames a second, and a copy whose first
/// presented video frame starts before its presentation, and one frame a
/// second on a clock whose two-frame reorder delay passes 32 bits.
fn fixture(name: &str) -> Fixture {
    let fixture = Fixture::new(&format!("encode-limits-{name}"));
    let dir = &fixture.0;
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
            dir,
        );
    }
    ffmpeg(
        &["-ss", "0.55", "-i", "ten.mp4", "-c", "copy", "shifted.mp4"],
        dir,
    );
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1",
            "tone.wav",
        ],
        dir,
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
        dir,
    );
    fixture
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
        let result = native(dir, &[], source, options, &mine);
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
        ("ten.mp4", &["-ss", "0.5", "-to", "1"]),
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
        let result = native(dir, &[], source, options, "kept.mp4");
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

/// A source whose edit ends inside its last frame: limits past its end keep
/// that end, as an encode without a limit does.
#[test]
fn limits_past_the_end_keep_the_end_of_the_source_edit() {
    let fixture = fixture("edit");
    let dir = &fixture.0;
    let mut source = std::fs::read(dir.join("ten.mp4")).unwrap();
    let elst = source.windows(4).position(|kind| kind == b"elst").unwrap();
    let duration = &mut source[elst + 12..elst + 16];
    assert_eq!(*duration, 96_000u32.to_be_bytes());
    duration.copy_from_slice(&93_600u32.to_be_bytes());
    std::fs::write(dir.join("edit.mp4"), source).unwrap();
    let limits: [&[&str]; 4] = [
        &[],
        &["-frames:v", "20"],
        &["-frames:v", "100"],
        &["-t", "4"],
    ];
    for options in limits {
        let options = [&["-an"], options].concat();
        let result = native(dir, &[], "edit.mp4", &options, "out.mp4");
        assert!(result.status.success(), "{options:?}: {result:?}");
        assert_eq!(
            movie_timing(&dir.join("out.mp4")),
            ["movie 39/20", "track 39/20", "edit 39/20 from 1/5"],
            "{options:?}"
        );
    }
}

#[test]
fn unlimited_encodes_keep_their_decode_times() {
    let fixture = fixture("unlimited");
    let dir = &fixture.0;
    let result = native(dir, &[], "slow.mp4", &["-an"], "out.mp4");
    assert!(result.status.success(), "{result:?}");
}
