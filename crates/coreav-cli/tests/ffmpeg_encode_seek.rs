//! `-ss` on an encoded MP4 output, before or after `-i`, starts the video
//! and the encoded audio where the pinned FFmpeg starts them.
#![cfg(all(
    feature = "native-h264",
    feature = "aac",
    any(target_os = "linux", target_os = "macos")
))]
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

#[path = "support/bounded.rs"]
mod bounded;

mod encoded_mp4;

use std::path::Path;

use encoded_mp4::{Fixture, ffmpeg, native, observed, probe};

/// One source of `seconds` of video at `rate` frames a second beside
/// `audio` seconds of a tone at `hz`, coded with `options`.
fn source(dir: &Path, file: &str, rate: &str, hz: u32, audio: &str, options: &[&str]) {
    let video = format!("testsrc2=size=64x48:rate={rate}:duration=2");
    let tone = format!("sine=frequency=440:sample_rate={hz}:duration={audio}");
    let inputs = ["-f", "lavfi", "-i", &video, "-f", "lavfi", "-i", &tone];
    let coded = ["-c:v", "libx264", "-pix_fmt", "yuv420p"];
    ffmpeg(&[&inputs, &coded[..], options, &[file]].concat(), dir);
}

const AAC: [&str; 4] = ["-c:a", "aac", "-aac_pns", "0"];
const FLAC: [&str; 6] = ["-c:a", "flac", "-strict", "-2", "-sample_fmt", "s16"];

fn sources(name: &str) -> Fixture {
    let fixture = Fixture::new(&format!("encode-seek-{name}"));
    let dir = &fixture.0;
    source(dir, "ten.mp4", "10", 48_000, "2", &AAC);
    source(dir, "flac.mp4", "10", 48_000, "2", &FLAC);
    source(dir, "thirty.mp4", "30", 44_100, "2", &AAC);
    source(dir, "ntsc.mp4", "30000/1001", 48_000, "2", &AAC);
    source(dir, "short.mp4", "10", 48_000, "0.5", &AAC);
    source(dir, "longer.mp4", "10", 48_000, "3", &AAC);
    let open = "open-gop=1:keyint=6:bframes=3:scenecut=0";
    source(
        dir,
        "open.mp4",
        "10",
        48_000,
        "2",
        &[&AAC[..], &["-x264-params", open]].concat(),
    );
    // Every fifth frame starts an open GOP: only the first is an IDR picture.
    let open = "open-gop=1:keyint=5:min-keyint=5:bframes=3:scenecut=0";
    source(
        dir,
        "leading.mp4",
        "30000/1001",
        48_000,
        "2",
        &[&AAC[..], &["-x264-params", open]].concat(),
    );
    fixture
}

/// The audio packets' sizes and hashes.
fn audio(dir: &Path, file: &str) -> String {
    let entries = ["-show_entries", "packet=size,data_hash"];
    let options = ["-select_streams", "a", "-show_data_hash", "md5"];
    probe(
        dir,
        &[&options[..], &entries, &["-of", "csv", file]].concat(),
    )
}

/// The seek times are on a frame, nearer the next frame, halfway to it and
/// nearer the frame before; just below and at the times that round to the
/// next video tick and audio sample; and less than a tick from halfway,
/// where FFmpeg places the frame differently before and after `-i`. The
/// `-t` times end just before and after a frame, which FFmpeg cuts to a
/// tick only when the first frame starts at time 0.
#[test]
fn seeks_match_the_pinned_ffmpeg() {
    let fixture = sources("match");
    let dir = &fixture.0;
    let cases: &[(&str, &str, &[&str])] = &[
        ("ten.mp4", "0.2", &["-frames:v", "3"]),
        ("ten.mp4", "0.2", &["-frames:v", "3", "-q:v", "2"]),
        ("ten.mp4", "0.2", &["-t", "1"]),
        ("ten.mp4", "0.2", &[]),
        ("ten.mp4", "0", &[]),
        ("ten.mp4", "0", &["-t", "1"]),
        ("ten.mp4", "0.24", &[]),
        ("ten.mp4", "0.24", &["-frames:v", "1"]),
        ("ten.mp4", "0.24", &["-t", "0.3"]),
        ("ten.mp4", "0.24", &["-t", "1"]),
        ("ten.mp4", "0.24", &["-an", "-t", "0.100001"]),
        ("ten.mp4", "0.24", &["-t", "0.2"]),
        ("ten.mp4", "0.24", &["-t", "0.200001"]),
        ("ten.mp4", "0.2", &["-t", "0.200048"]),
        ("ten.mp4", "0.2", &["-t", "0.200049"]),
        ("ten.mp4", "0.26", &["-t", "0.200048"]),
        ("ten.mp4", "0.26", &["-t", "0.200049"]),
        ("ten.mp4", "0.25", &["-frames:v", "3"]),
        ("ten.mp4", "0.249999", &["-frames:v", "3"]),
        ("ten.mp4", "0.250001", &["-frames:v", "3"]),
        ("ten.mp4", "0.25005", &["-frames:v", "3"]),
        ("ten.mp4", "0.26", &["-frames:v", "3"]),
        ("ten.mp4", "0.26", &["-t", "0.32"]),
        ("ten.mp4", "0.26", &["-an", "-t", "0.32"]),
        ("ten.mp4", "0.200048", &[]),
        ("ten.mp4", "0.200049", &[]),
        ("ten.mp4", "1.8", &["-frames:v", "5"]),
        ("flac.mp4", "0.24", &["-t", "1"]),
        ("flac.mp4", "0.200010", &[]),
        ("flac.mp4", "0.200011", &[]),
        ("flac.mp4", "0.2000109", &[]),
        ("flac.mp4", "1.1", &["-frames:v", "4"]),
        ("flac.mp4", "0.24", &["-c:a", "libmp3lame", "-t", "1"]),
        ("flac.mp4", "1.1", &["-c:a", "libmp3lame", "-q", "2"]),
        ("ten.mp4", "0.26", &["-c:a", "libmp3lame", "-t", "0.32"]),
        ("short.mp4", "0.6", &["-c:a", "libmp3lame"]),
        ("thirty.mp4", "0.200011", &[]),
        ("thirty.mp4", "0.200012", &[]),
        ("thirty.mp4", "0.21", &["-frames:v", "3"]),
        ("ntsc.mp4", "0.2", &["-frames:v", "3"]),
        ("ntsc.mp4", "1", &["-t", "0.5"]),
        ("ntsc.mp4", "0.24", &["-t", "0.066733"]),
        ("ntsc.mp4", "0.24", &["-t", "0.066734"]),
        ("ntsc.mp4", "0.05005", &["-frames:v", "2"]),
        ("ntsc.mp4", "0.06674", &["-frames:v", "2"]),
        ("ntsc.mp4", "0.06675", &["-frames:v", "2"]),
        ("thirty.mp4", "0.205", &[]),
        ("short.mp4", "0.3", &["-frames:v", "3"]),
        // After the audio's end.
        ("short.mp4", "0.6", &[]),
        ("longer.mp4", "1.5", &[]),
        ("open.mp4", "0.65", &["-frames:v", "5"]),
        ("open.mp4", "1.15", &[]),
        ("leading.mp4", "0.25", &[]),
        ("leading.mp4", "0.25", &["-an"]),
        ("leading.mp4", "0.51", &["-frames:v", "3"]),
        ("leading.mp4", "1.3", &["-t", "0.4"]),
    ];
    for (file, start, options) in cases {
        let seek = ["-ss", start];
        for (input, output) in [(&seek[..], &[][..]), (&[], &seek)] {
            let options = [output, options].concat();
            let result = native(dir, input, file, &options, "native.mp4");
            assert!(
                result.status.success(),
                "{input:?} {file} {options:?}: {result:?}"
            );
            ffmpeg(
                &[input, &["-i", file], &options, &["oracle.mp4"]].concat(),
                dir,
            );
            assert_eq!(
                observed(dir, "native.mp4"),
                observed(dir, "oracle.mp4"),
                "{input:?} {file} {options:?}"
            );
            // CoreAV's AAC decode is not bit-exact with FFmpeg's, so the
            // encoder's input is the same only from a lossless source.
            if *file == "flac.mp4" {
                assert_eq!(
                    audio(dir, "native.mp4"),
                    audio(dir, "oracle.mp4"),
                    "{input:?} {file} {options:?}"
                );
            }
        }
    }
}

/// `-t` before `-i` counts the video from its first kept frame, also when
/// that frame starts late: at 0.24 the first frame, at 0.1 s, and `-t 0.3`
/// keep three frames, where an output `-t 0.3` keeps two.
#[test]
fn input_time_limits_match_the_pinned_ffmpeg() {
    let fixture = sources("input-limit");
    let dir = &fixture.0;
    let mp3: &[&str] = &["-c:a", "libmp3lame", "-q", "2"];
    let cases: &[(&str, &[&str], &[&str])] = &[
        ("flac.mp4", &["-t", "1"], &[]),
        ("flac.mp4", &["-t", "1"], mp3),
        ("flac.mp4", &["-t", "9"], mp3),
        ("flac.mp4", &["-t", "2", "-t", "0.33"], &[]),
        ("flac.mp4", &["-ss", "0.2", "-t", "1"], &[]),
        ("flac.mp4", &["-ss", "0.2", "-t", "1"], mp3),
        ("flac.mp4", &["-ss", "0.24", "-t", "0.3"], &[]),
        ("flac.mp4", &["-ss", "0.24", "-t", "0.3"], mp3),
        ("flac.mp4", &["-ss", "0.24", "-t", "0.05"], mp3),
        ("flac.mp4", &["-ss", "0.26", "-t", "0.200048"], mp3),
        ("flac.mp4", &["-ss", "0.26", "-t", "0.200049"], mp3),
        ("ten.mp4", &["-ss", "0.24", "-t", "0.3"], &["-an"]),
        ("ten.mp4", &["-ss", "0.24", "-t", "0.100001"], &["-an"]),
        // Cut to whole microseconds, which round to the tick before.
        ("ten.mp4", &["-ss", "0.2", "-t", "0.2000489"], &["-an"]),
        ("ten.mp4", &["-ss", "1.8", "-t", "5"], mp3),
        ("thirty.mp4", &["-ss", "0.205", "-t", "0.5"], mp3),
        ("ntsc.mp4", &["-ss", "0.24", "-t", "0.066733"], &[]),
        ("ntsc.mp4", &["-ss", "0.24", "-t", "0.066734"], &[]),
        ("open.mp4", &["-ss", "0.65", "-t", "0.5"], &[]),
        ("leading.mp4", &["-ss", "1.3", "-t", "0.4"], mp3),
    ];
    for (file, input, options) in cases {
        let result = native(dir, input, file, options, "native.mp4");
        assert!(
            result.status.success(),
            "{input:?} {file} {options:?}: {result:?}"
        );
        ffmpeg(
            &[*input, &["-i", file], options, &["oracle.mp4"]].concat(),
            dir,
        );
        assert_eq!(
            observed(dir, "native.mp4"),
            observed(dir, "oracle.mp4"),
            "{input:?} {file} {options:?}"
        );
        if *file == "flac.mp4" {
            assert_eq!(
                audio(dir, "native.mp4"),
                audio(dir, "oracle.mp4"),
                "{input:?} {file} {options:?}"
            );
        }
    }
}

/// `file` as `broken.mp4`, with the video packet at `index` damaged.
fn break_packet(dir: &Path, file: &str, index: usize) {
    let mut bytes = std::fs::read(dir.join(file)).unwrap();
    let place = ["-select_streams", "v", "-show_entries", "packet=pos,size"];
    let packets = probe(dir, &[&place[..], &["-of", "csv=p=0", file]].concat());
    let (size, at) = packets.lines().nth(index).unwrap().split_once(',').unwrap();
    let (size, at): (usize, usize) = (size.parse().unwrap(), at.parse().unwrap());
    bytes[at + 5..at + size].fill(0xff);
    std::fs::write(dir.join("broken.mp4"), bytes).unwrap();
}

/// Damage after the last packet the kept frames need leaves the output as it
/// is, on every run, and damage in that packet refuses on every run.
#[test]
fn a_limit_reads_no_packet_its_frames_do_not_need() {
    let fixture = sources("limit-reads");
    let dir = &fixture.0;
    source(dir, "plain.mp4", "10", 48_000, "2", &["-an", "-bf", "0"]);
    let cases: &[(&str, &[&str], &[&str], f64)] = &[
        ("ten.mp4", &["-t", "0.5"], &[], 0.4),
        ("ten.mp4", &[], &["-t", "0.5"], 0.4),
        ("ten.mp4", &[], &["-an", "-frames:v", "3"], 0.2),
        ("ten.mp4", &["-ss", "0.3"], &["-t", "0.4"], 0.6),
        ("plain.mp4", &[], &["-t", "0.5"], 0.4),
        ("plain.mp4", &["-ss", "0.3"], &["-frames:v", "2"], 0.4),
    ];
    for (file, input, options, last) in cases {
        let case = format!("{file} {input:?} {options:?}");
        let whole = native(dir, input, file, options, "whole.mp4");
        assert!(whole.status.success(), "{case}: {whole:?}");
        let times = ["-select_streams", "v", "-show_entries", "packet=pts_time"];
        let times = probe(dir, &[&times[..], &["-of", "csv=p=0", file]].concat());
        let times: Vec<f64> = times
            .lines()
            .map(|time| time.trim_end_matches(',').parse().unwrap())
            .collect();
        let needed = times.iter().rposition(|time| *time < last + 0.05).unwrap();
        for (index, kept) in [
            (needed, false),
            (needed + 1, true),
            (needed + 2, true),
            (needed + 4, true),
            (times.len() - 1, true),
        ] {
            break_packet(dir, file, index);
            for _ in 0..4 {
                let _ = std::fs::remove_file(dir.join("mine.mp4"));
                let result = native(dir, input, "broken.mp4", options, "mine.mp4");
                if kept {
                    assert!(result.status.success(), "{case}, {index}: {result:?}");
                    assert!(
                        std::fs::read(dir.join("mine.mp4")).unwrap()
                            == std::fs::read(dir.join("whole.mp4")).unwrap(),
                        "{case}, {index}"
                    );
                } else {
                    assert_eq!(result.status.code(), Some(4), "{case}, {index}: {result:?}");
                }
            }
        }
    }
}

/// Writes `cut.mp4`: the first two thirds of `ten.mp4` with its index first.
fn cut(dir: &Path) {
    let fast = [
        "-i",
        "ten.mp4",
        "-c",
        "copy",
        "-movflags",
        "+faststart",
        "cut.mp4",
    ];
    ffmpeg(&fast, dir);
    let bytes = std::fs::read(dir.join("cut.mp4")).unwrap();
    std::fs::write(dir.join("cut.mp4"), &bytes[..bytes.len() * 2 / 3]).unwrap();
}

/// An encode that fails on the source is refused, with or without a limit,
/// and leaves the destination alone: FFmpeg can still write the file.
#[test]
fn an_encode_of_a_source_that_fails_to_decode_refuses() {
    let fixture = sources("broken-whole");
    let dir = &fixture.0;
    break_packet(dir, "ten.mp4", 8);
    cut(dir);
    let mp3 = ["-c:a", "libmp3lame", "-q:a", "2"];
    let cases: &[&[&str]] = &[&[], &["-an"], &["-q:v", "2"], &["-q", "2"], &mp3];
    for file in ["broken.mp4", "cut.mp4"] {
        for options in cases {
            std::fs::write(dir.join("kept.mp4"), b"kept").unwrap();
            let result = native(dir, &[], file, options, "kept.mp4");
            assert_eq!(
                result.status.code(),
                Some(4),
                "{file} {options:?}: {result:?}"
            );
            assert_eq!(std::fs::read(dir.join("kept.mp4")).unwrap(), b"kept");
            ffmpeg(&[&["-i", file], *options, &["oracle.mp4"]].concat(), dir);
        }
    }
}

/// Only a command that encodes video, or audio beside video, is refused; a copy
/// and an audio-only encode still fail. The streams of the cut file are not
/// known, so an option that names one by its number does not count there.
#[test]
fn a_cut_source_refuses_only_encodes_with_video() {
    let fixture = sources("cut-shapes");
    let dir = &fixture.0;
    break_packet(dir, "ten.mp4", 8);
    cut(dir);
    for (file, line, code) in [
        ("cut.mp4", "-c copy", 1),
        ("cut.mp4", "-an -c:0 copy", 1),
        ("cut.mp4", "-an -c:v libx264 -c copy", 1),
        ("cut.mp4", "-c:v libx264 -c:a aac -c copy", 1),
        ("cut.mp4", "-vn", 1),
        ("cut.mp4", "-map 0:a:0 -c:a aac", 1),
        ("cut.mp4", "-map 0:0", 1),
        ("cut.mp4", "-map 0 -map -0:v", 1),
        ("cut.mp4", "-map 0:a -map 0:v", 4),
        ("cut.mp4", "-map 0:v:0", 4),
        ("cut.mp4", "-c:v copy -c:a aac", 4),
        ("cut.mp4", "-c copy -c:v libx264", 4),
        ("broken.mp4", "-map 0:0", 4),
        ("broken.mp4", "-c:1 copy", 4),
    ] {
        let options: Vec<&str> = line.split(' ').collect();
        std::fs::write(dir.join("kept.mp4"), b"kept").unwrap();
        let result = native(dir, &[], file, &options, "kept.mp4");
        assert_eq!(
            result.status.code(),
            Some(code),
            "{file} {line}: {result:?}"
        );
        assert_eq!(std::fs::read(dir.join("kept.mp4")).unwrap(), b"kept");
    }
}

/// FFmpeg would write over the source, which it recognizes only by the name.
#[cfg(unix)]
#[test]
fn a_damaged_source_is_never_the_output() {
    let fixture = sources("damaged-self");
    let dir = &fixture.0;
    break_packet(dir, "ten.mp4", 8);
    cut(dir);
    for file in ["cut.mp4", "broken.mp4"] {
        let before = std::fs::read(dir.join(file)).unwrap();
        std::os::unix::fs::symlink(file, dir.join("link.mp4")).unwrap();
        std::fs::hard_link(dir.join(file), dir.join("hard.mp4")).unwrap();
        for output in [file, &format!("./{file}"), "link.mp4", "hard.mp4"] {
            let result = native(dir, &["-y"], file, &[], output);
            assert_eq!(result.status.code(), Some(2), "{output}: {result:?}");
            assert!(std::fs::read(dir.join(file)).unwrap() == before);
        }
        std::fs::remove_file(dir.join("link.mp4")).unwrap();
        std::fs::remove_file(dir.join("hard.mp4")).unwrap();
    }
}

/// The same with a limit and no seek: the damaged frame is one it keeps.
#[test]
fn a_limit_in_a_source_that_fails_to_decode_refuses() {
    let fixture = sources("broken-limit");
    let dir = &fixture.0;
    break_packet(dir, "ten.mp4", 8);
    let mp3 = ["-c:a", "libmp3lame", "-t", "1"];
    let cases: &[(&[&str], &[&str])] = &[
        (&["-t", "1"], &[]),
        (&["-t", "1"], &["-an"]),
        (&[], &["-t", "1"]),
        (&[], &mp3),
        (&[], &["-frames:v", "10"]),
    ];
    for (input, options) in cases {
        std::fs::write(dir.join("kept.mp4"), b"kept").unwrap();
        let result = native(dir, input, "broken.mp4", options, "kept.mp4");
        assert_eq!(
            result.status.code(),
            Some(4),
            "{input:?} {options:?}: {result:?}"
        );
        assert_eq!(std::fs::read(dir.join("kept.mp4")).unwrap(), b"kept");
        ffmpeg(
            &[*input, &["-i", "broken.mp4"], options, &["oracle.mp4"]].concat(),
            dir,
        );
    }
}

/// FFmpeg conceals a frame it cannot decode and writes the file, so a seek
/// that fails on one is refused, and reaches fallback, instead of failing.
#[test]
fn a_seek_in_a_source_that_fails_to_decode_refuses() {
    let fixture = sources("broken");
    let dir = &fixture.0;
    break_packet(dir, "ten.mp4", 12);
    let seek: &[&str] = &["-ss", "0.24"];
    for (input, output) in [(seek, &[][..]), (&[], seek)] {
        std::fs::write(dir.join("kept.mp4"), b"kept").unwrap();
        let options = [&["-an"], output].concat();
        let result = native(dir, input, "broken.mp4", &options, "kept.mp4");
        assert_eq!(result.status.code(), Some(4), "{result:?}");
        assert_eq!(std::fs::read(dir.join("kept.mp4")).unwrap(), b"kept");
        ffmpeg(
            &[input, &["-i", "broken.mp4"], &options, &["oracle.mp4"]].concat(),
            dir,
        );
    }
}

#[test]
fn unmatched_seeks_refuse_without_touching_the_destination() {
    let fixture = sources("refuse");
    let dir = &fixture.0;
    let late = ["-itsoffset", "0.5", "-i", "ten.mp4"];
    let both = ["-map", "0:v", "-map", "1:a", "-c", "copy", "late.mp4"];
    ffmpeg(&[&["-i", "ten.mp4"], &late[..], &both].concat(), dir);
    ffmpeg(
        &["-ss", "0.55", "-i", "ten.mp4", "-c", "copy", "shifted.mp4"],
        dir,
    );
    ffmpeg(&["-i", "ten.mp4", "-c", "copy", "ten.mkv"], dir);
    let uneven = ["-vf", "select='not(eq(n,4))'", "-fps_mode", "vfr"];
    ffmpeg(
        &[&["-i", "ten.mp4"], &uneven[..], &["uneven.mp4"]].concat(),
        dir,
    );
    let stream = ["-c:v", "copy", "-an", "-f", "h264", "ten.h264"];
    ffmpeg(&[&["-i", "ten.mp4"], &stream[..]].concat(), dir);
    ffmpeg(
        &["-r", "10", "-i", "ten.h264", "-c", "copy", "untimed.mp4"],
        dir,
    );
    let long = "testsrc2=size=32x32:rate=100:duration=31";
    let open = "open-gop=1:keyint=50:min-keyint=50:bframes=3:b-adapt=0:scenecut=0";
    let coded = ["-preset", "ultrafast", "-x264-params", open, "long.mp4"];
    ffmpeg(&[&["-f", "lavfi", "-i", long], &coded[..]].concat(), dir);
    let seek: &[&str] = &["-ss", "0.24"];
    let cases: &[(&[&str], &str, &[&str])] = &[
        // Nothing of the video is left.
        (&["-ss", "3"], "ten.mp4", &[]),
        (&["-ss", "1.95"], "ten.mp4", &["-frames:v", "1"]),
        (&["-ss", "2.5"], "longer.mp4", &[]),
        (seek, "ten.mp4", &["-t", "0.05"]),
        // Times the encode does not combine.
        (seek, "ten.mp4", &["-ss", "0.2"]),
        (seek, "ten.mp4", &["-to", "1"]),
        (seek, "ten.mp4", &["-frames:v", "3", "-t", "1"]),
        (&["-ss", "0.24", "-t", "1"], "ten.mp4", &["-t", "0.5"]),
        (&["-ss", "0.24", "-t", "1"], "ten.mp4", &["-frames:v", "3"]),
        (&["-t", "1"], "ten.mp4", &["-ss", "0.24"]),
        (&["-t", "0"], "ten.mp4", &[]),
        (&["-ss", "0.24", "-to", "1"], "ten.mp4", &[]),
        (seek, "ten.mp4", &["-fps_mode", "passthrough"]),
        // Other audio beside the video, and other containers.
        (seek, "ten.mp4", &["-c:v", "libx264", "-c:a", "copy"]),
        (seek, "ten.mp4", &["-c:a", "libmp3lame", "-frames:v", "3"]),
        (seek, "ten.mp4", &["-c:a", "pcm_s16le"]),
        (seek, "ten.mkv", &[]),
        // Sources whose frames' or samples' times FFmpeg changes.
        (seek, "late.mp4", &[]),
        (seek, "shifted.mp4", &[]),
        (seek, "uneven.mp4", &[]),
        (seek, "untimed.mp4", &[]),
        // More frames to decode first than FFmpeg, which starts at any keyframe.
        (&["-ss", "30.5"], "long.mp4", &["-an"]),
    ];
    for (input, file, options) in cases {
        let output = dir.join("kept.mp4");
        std::fs::write(&output, b"kept").unwrap();
        let result = native(dir, input, file, options, "kept.mp4");
        assert_eq!(
            result.status.code(),
            Some(4),
            "{input:?} {file} {options:?}: {result:?}"
        );
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("not supported by coreav ffmpeg"),
            "{input:?} {file} {options:?}: {result:?}"
        );
        assert_eq!(
            std::fs::read(&output).unwrap(),
            b"kept",
            "{input:?} {file} {options:?}"
        );
    }
}
