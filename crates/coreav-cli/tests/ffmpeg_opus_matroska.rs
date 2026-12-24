//! Opus alone in WebM and Matroska has the pinned FFmpeg's packets, timing,
//! tags and stream fields, to a file and to standard output.
#![cfg(all(
    feature = "aac",
    feature = "libopus",
    any(target_os = "linux", target_os = "macos")
))]
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;

const NO_FALLBACK: &str = "/nonexistent/no-whole-command-fallback";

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

fn oracle(dir: &Path, args: &[&str]) -> Vec<u8> {
    success(
        Command::new(test_oracle::require().ffmpeg())
            .args(["-nostdin", "-v", "error", "-y"])
            .args(include_str!("../../../scripts/oracle-audio-args.txt").split_whitespace())
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap(),
    )
}

fn coreav(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args(["ffmpeg", "-y"])
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .env("COREAV_FFMPEG", NO_FALLBACK)
        .env("COREAV_FALLBACK", NO_FALLBACK)
        .env_remove("COREAV_FALLBACK_ACTIVE")
        .env_remove("COREAV_STRICT_SAFE")
        .output()
        .unwrap()
}

const TAGS: [&str; 20] = [
    "-metadata",
    "title=Name",
    "-metadata",
    "comment=Words",
    "-metadata",
    "track=3/9",
    "-metadata",
    "performer=Player",
    "-metadata",
    "two words=a=b",
    "-metadata",
    "creation_time=2020-01-02T03:04:05Z",
    "-metadata:s:a:0",
    "language=fra",
    "-metadata:s:a:0",
    "title=Voice",
    "-metadata:s:a:0",
    "handler_name=Handler",
    "-metadata:s:a:0",
    "creation_time=2020-01-02T03:04:05Z",
];

/// Two tones with a picture as MP4 with AAC, and alone as Matroska with
/// FLAC, under file and stream tags.
fn fixture(name: &str) -> Fixture {
    let dir = std::env::temp_dir().join(format!("coreav-opus-mkv-{name}-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let fixture = Fixture(dir);
    let dir = &fixture.0;
    let tone = "aevalsrc=0.3*sin(880*PI*t)|0.2*sin(1320*PI*t):s=48000:d=2.5";
    let audio = ["-f", "lavfi", "-i", tone];
    oracle(
        dir,
        &[&audio, &TAGS[..], &["-c:a", "flac", "in.mkv"]].concat(),
    );
    let video = ["-f", "lavfi", "-i", "color=s=64x64:r=25:d=2.5"];
    let codecs = ["-c:v", "mpeg4", "-c:a", "aac", "in.mp4"];
    oracle(dir, &[&video, &audio, &TAGS[..], &codecs].concat());
    fixture
}

/// The pinned ffprobe's format, streams and packets, without the writer's
/// name, the sizes and the positions.
fn probe(dir: &Path, file: &str) -> Value {
    let show = ["-show_format", "-show_streams", "-show_packets"];
    let text = success(
        Command::new(test_oracle::require().ffprobe())
            .args(["-v", "error", "-of", "json"])
            .args(show)
            .arg(file)
            .current_dir(dir)
            .output()
            .unwrap(),
    );
    let mut value: Value = serde_json::from_slice(&text).unwrap();
    let format = value["format"].as_object_mut().unwrap();
    for own in ["filename", "size", "bit_rate"] {
        format.remove(own);
    }
    if let Some(tags) = format.get_mut("tags").and_then(Value::as_object_mut) {
        tags.retain(|key, _| !key.eq_ignore_ascii_case("encoder"));
        if tags.is_empty() {
            format.remove("tags");
        }
    }
    let encoder = value["streams"][0]["tags"]["ENCODER"].take();
    assert!(encoder.as_str().unwrap().ends_with(" libopus"));
    for packet in value["packets"].as_array_mut().unwrap() {
        for own in ["pos", "size"] {
            packet.as_object_mut().unwrap().remove(own);
        }
    }
    value
}

fn samples(dir: &Path, file: &str) -> usize {
    oracle(dir, &["-i", file, "-f", "s16le", "-"]).len()
}

/// Runs one command both ways and compares what the pinned tools read.
fn compare(dir: &Path, args: &[&str], output: &str) -> Value {
    let (mine, theirs) = (format!("mine.{output}"), format!("theirs.{output}"));
    success(coreav(dir, &[args, &[&mine]].concat()));
    oracle(dir, &[args, &[&theirs]].concat());
    let case = format!("{args:?} {output}");
    let read = probe(dir, &mine);
    assert_eq!(read, probe(dir, &theirs), "{case}");
    assert_eq!(samples(dir, &mine), samples(dir, &theirs), "{case}");
    read
}

#[test]
fn opus_alone_in_webm_and_matroska_matches_the_oracle() {
    let fixture = fixture("files");
    let dir = &fixture.0;
    let read = compare(dir, &["-i", "in.mkv"], "webm");
    assert_eq!(read["format"]["tags"]["title"], "Name");
    assert_eq!(read["format"]["tags"]["track"], "3/9");
    assert_eq!(read["format"]["tags"]["TWO_WORDS"], "a=b");
    assert_eq!(read["streams"][0]["tags"]["title"], "Voice");
    assert_eq!(read["streams"][0]["tags"]["language"], "fra");
    assert_eq!(read["packets"].as_array().unwrap().len(), 126);
    let opus = ["-c:a", "libopus"];
    compare(dir, &[&["-i", "in.mp4", "-vn"], &opus[..]].concat(), "mkv");
    compare(dir, &[&["-i", "in.mp4"], &opus[..]].concat(), "mka");
    for options in [
        &["-vn", "-b:a", "32k"][..],
        &["-map", "0:a:0", "-map_metadata", "-1"],
    ] {
        compare(dir, &[&["-i", "in.mp4"], options].concat(), "webm");
    }
    for format in ["webm", "matroska"] {
        let args = ["-i", "in.mp4", "-vn", "-c:a", "libopus", "-f", format];
        compare(dir, &args, "bin");
    }
}

/// Matroska tag names are upper case, so a track's language can arrive as a
/// `LANGUAGE` tag, which takes the place of its Language element.
#[test]
fn a_language_tag_in_capitals_is_the_stream_language() {
    let fixture = fixture("capitals");
    let dir = &fixture.0;
    for (value, native) in [("deu", true), ("und", true), ("DEU", false), ("de", false)] {
        let tag = format!("LXNGUAGE={value}");
        let copy = ["-i", "in.mkv", "-c", "copy", "-metadata:s:a:0", &tag];
        oracle(
            dir,
            &[&copy[..], &["-write_crc32", "0", "tag.mkv"]].concat(),
        );
        let mut data = std::fs::read(dir.join("tag.mkv")).unwrap();
        let at = data.windows(8).position(|w| w == b"LXNGUAGE").unwrap();
        data[at + 1] = b'A';
        std::fs::write(dir.join("tag.mkv"), data).unwrap();
        let args = ["-i", "tag.mkv"];
        if native {
            let read = compare(dir, &args, "webm");
            let language = &read["streams"][0]["tags"]["language"];
            assert_eq!(language.as_str(), (value != "und").then_some(value));
        } else {
            let run = coreav(dir, &[&args[..], &["out.webm"]].concat());
            assert_eq!(run.status.code(), Some(4), "{value}: {run:?}");
        }
    }
}

/// `length` samples of both tones as `short.mkv`.
fn short(dir: &Path, length: usize) {
    let trim = format!("atrim=end_sample={length}");
    let args = ["-i", "in.mkv", "-af", &trim, "-c:a", "flac", "short.mkv"];
    oracle(dir, &args);
}

/// 648 samples after the 312 of pre-skip fill the first packet.
#[test]
fn last_packets_of_every_length_match_the_oracle() {
    let fixture = fixture("lengths");
    let dir = &fixture.0;
    for length in [648, 680, 1_608] {
        short(dir, length);
        compare(dir, &["-i", "short.mkv"], "webm");
        assert_eq!(samples(dir, "mine.webm"), length * 4);
    }
}

/// The pinned FFmpeg plays 648 samples of its own file of less, because its
/// reader leaves out the DiscardPadding of a packet that CodecDelay trims.
#[test]
fn audio_shorter_than_a_packet_keeps_its_length_and_start() {
    let fixture = fixture("one-packet");
    let dir = &fixture.0;
    for length in [20, 647] {
        short(dir, length);
        let late = [
            "-i",
            "in.mp4",
            "-itsoffset",
            "3",
            "-i",
            "short.mkv",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-c",
            "copy",
            "late.mkv",
        ];
        oracle(dir, &late);
        for (source, start) in [("short.mkv", "0.000000"), ("late.mkv", "3.001000")] {
            for output in ["out.webm", "out.mka"] {
                success(coreav(
                    dir,
                    &["-i", source, "-vn", "-c:a", "libopus", output],
                ));
                let case = format!("{length} {source} {output}");
                assert_eq!(samples(dir, output), length * 4, "{case}");
                assert_eq!(probe(dir, output)["format"]["start_time"], start, "{case}");
            }
        }
    }
}

/// 10 samples in the last packet are less than half a millisecond. The
/// pinned FFmpeg leaves out the BlockDuration that RFC 9559 5.1.3.5.3 asks
/// for, and counts the whole packet in the duration.
#[test]
fn a_last_packet_of_less_than_half_a_tick_adds_no_time() {
    let fixture = fixture("sub-tick");
    let dir = &fixture.0;
    short(dir, 658);
    success(coreav(dir, &["-i", "short.mkv", "out.webm"]));
    assert_eq!(samples(dir, "out.webm"), 658 * 4);
    let read = probe(dir, "out.webm");
    assert_eq!(read["format"]["duration"], "0.021000");
    assert_eq!(read["packets"].as_array().unwrap().len(), 2);
}

/// The readers skip a tag of over 1 MiB, so the output would lose it. They
/// skip a cover picture of that size too, which this output has no place for.
#[test]
fn a_tag_too_large_to_read_is_refused_before_any_output() {
    let fixture = fixture("large-tag");
    let dir = &fixture.0;
    let comment = "x".repeat((1 << 20) + 1);
    let list = format!(";FFMETADATA1\ncomment={comment}\n");
    std::fs::write(dir.join("list"), list).unwrap();
    for (source, large) in [("in.mkv", "large.mkv"), ("in.mp4", "large.mp4")] {
        let list = ["-f", "ffmetadata", "-i", "list", "-map", "0:a"];
        let copy = ["-map_metadata", "1", "-c", "copy", large];
        oracle(dir, &[&["-i", source], &list[..], &copy].concat());
        std::fs::write(dir.join("out.webm"), "before").unwrap();
        for output in ["out.webm", "-"] {
            let run = coreav(dir, &["-i", large, "-f", "webm", output]);
            assert_eq!(run.status.code(), Some(4), "{large} {output}: {run:?}");
            assert!(run.stdout.is_empty(), "{large} {output}");
        }
        assert_eq!(std::fs::read(dir.join("out.webm")).unwrap(), b"before");
        let strip = ["-i", large, "-map_metadata", "-1", "out.webm"];
        success(coreav(dir, &strip));
    }
    let noise = "nullsrc=s=1200x1200,geq=random(1)*255:128:128";
    let picture = ["-f", "lavfi", "-i", noise, "-frames:v", "1", "cover.png"];
    oracle(dir, &picture);
    assert!(std::fs::metadata(dir.join("cover.png")).unwrap().len() > 1 << 20);
    let inputs = [
        "-i",
        "in.mp4",
        "-i",
        "cover.png",
        "-map",
        "0:a",
        "-map",
        "1",
    ];
    let cover = ["-c", "copy", "-disposition:v", "attached_pic", "cover.m4a"];
    oracle(dir, &[&inputs[..], &cover].concat());
    compare(dir, &["-i", "cover.m4a", "-vn"], "webm");
}

/// ISO/IEC 14496-12 8.6.1.2: without an edit list the sample durations give
/// the length.
#[test]
fn a_short_last_packet_ends_webm_output_where_it_declares() {
    let fixture = fixture("short-last");
    let dir = &fixture.0;
    let tone = "sine=440:r=48000,atrim=end_sample=50368";
    let encode = ["-c:a", "aac", "-use_editlist", "0", "last.mp4"];
    oracle(dir, &[&["-f", "lavfi", "-i", tone], &encode[..]].concat());
    compare(dir, &["-i", "last.mp4", "-c:a", "libopus"], "webm");
    assert_eq!(samples(dir, "mine.webm"), 51_392 * 2);
}

#[test]
fn late_audio_keeps_its_start_in_webm() {
    let fixture = fixture("late");
    let dir = &fixture.0;
    let inputs = ["-i", "in.mp4", "-itsoffset", "0.6789", "-i", "in.mkv"];
    let maps = ["-map", "0:v", "-map", "1:a", "-c", "copy", "late.mkv"];
    oracle(dir, &[&inputs[..], &maps].concat());
    let read = compare(dir, &["-i", "late.mkv", "-vn"], "webm");
    assert_eq!(read["packets"][0]["pts"], 673);
}

/// The oracle cannot go back to write the encoded duration into a pipe.
#[test]
fn webm_goes_to_standard_output_whole() {
    let fixture = fixture("pipe");
    let dir = &fixture.0;
    success(coreav(dir, &["-i", "in.mkv", "file.webm"]));
    let file = std::fs::read(dir.join("file.webm")).unwrap();
    for name in ["-", "pipe:1"] {
        let args = ["-i", "in.mkv", "-f", "webm", name];
        assert!(success(coreav(dir, &args)) == file, "{name}");
    }
}

#[test]
fn matroska_audio_output_refuses_what_it_does_not_write() {
    let fixture = fixture("refused");
    let dir = &fixture.0;
    let suffixed = [
        "-i",
        "in.mkv",
        "-c",
        "copy",
        "-metadata",
        "x-eng=y",
        "tag.mkv",
    ];
    oracle(dir, &suffixed);
    for args in [
        &["-i", "in.mp4", "out.webm"][..],
        &["-i", "in.mkv", "out.mka"],
        &["-i", "tag.mkv", "out.webm"],
        &["-i", "in.mp4", "-c:v", "copy", "out.webm"],
        &["-i", "in.mp4", "-vn", "-c:a", "aac", "out.mka"],
        &["-i", "in.mkv", "-t", "1", "out.webm"],
        &["-i", "in.mkv", "-ar", "24000", "out.webm"],
        &["-i", "in.mkv", "-c", "copy", "-f", "matroska", "-"],
        &["-i", "in.mp4", "-c:a", "libopus", "-f", "matroska", "-"],
    ] {
        let run = coreav(dir, args);
        assert_eq!(run.status.code(), Some(4), "{args:?}: {run:?}");
        assert!(run.stdout.is_empty(), "{args:?}");
        for name in ["out.webm", "out.mka", "-"] {
            assert!(!dir.join(name).exists(), "{args:?}");
        }
    }
}
