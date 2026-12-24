//! The speakers of audio with more than two channels: what `coreav ffprobe`
//! names and what WAV and FLAC output state, against the pinned FFmpeg.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fixture(name: &str) -> Fixture {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("speakers-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    Fixture(dir)
}

fn success(output: Output) -> Vec<u8> {
    assert!(output.status.success(), "{output:?}");
    output.stdout
}

fn oracle(dir: &Path, args: &[&str]) -> Vec<u8> {
    let mut command = Command::new(test_oracle::require().ffmpeg());
    command.args(["-nostdin", "-v", "error", "-y"]).args(args);
    success(command.current_dir(dir).output().unwrap())
}

fn coreav(dir: &Path, args: &[&str]) -> Vec<u8> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_coreav"));
    command.arg("--strict-safe").args(args);
    success(command.current_dir(dir).output().unwrap())
}

fn encode(dir: &Path, layout: &str, codec: &str, file: &str) {
    let source =
        format!("anoisesrc=d=0.1:r=48000:a=0.3:seed=7,aformat=s16:channel_layouts={layout}");
    let codec = ["-c:a", codec, "-strict", "-2", file];
    oracle(dir, &[&["-f", "lavfi", "-i", &source], &codec[..]].concat());
}

const ENTRIES: [&str; 6] = [
    "-v",
    "error",
    "-show_entries",
    "stream=channels,channel_layout",
    "-of",
    "csv=p=0",
];

fn layout(dir: &Path, file: &str) -> String {
    let mut command = Command::new(test_oracle::require().ffprobe());
    command.args(ENTRIES).arg(file).current_dir(dir);
    let found = success(command.output().unwrap());
    String::from_utf8(found).unwrap().trim().to_owned()
}

/// The layout `ffprobe` names, which `coreav ffprobe` must name too.
fn same_layout(dir: &Path, file: &str) -> String {
    let expected = layout(dir, file);
    let found = coreav(dir, &[&["ffprobe"], &ENTRIES[..], &[file]].concat());
    let found = String::from_utf8(found).unwrap();
    assert_eq!(found.trim(), expected, "{file}");
    expected
}

fn samples(dir: &Path, file: &str) -> Vec<u8> {
    oracle(dir, &["-i", file, "-f", "s16le", "-"])
}

fn same_output(dir: &Path, file: &str) {
    for kind in ["wav", "flac"] {
        let (mine, theirs) = (format!("mine.{kind}"), format!("theirs.{kind}"));
        coreav(dir, &["ffmpeg", "-v", "error", "-y", "-i", file, &mine]);
        oracle(dir, &["-i", file, &theirs]);
        assert_eq!(layout(dir, &mine), layout(dir, &theirs), "{file} to {kind}");
        assert_eq!(
            samples(dir, &mine),
            samples(dir, &theirs),
            "{file} to {kind}"
        );
    }
}

/// `file` with `extra` added at the end of the box at `path`, whose `skip`
/// bytes come before its children.
fn grow(file: &[u8], path: &[(&[u8; 4], usize)], extra: &[u8]) -> Vec<u8> {
    let size = |at: usize| u32::from_be_bytes(file[at..at + 4].try_into().unwrap()) as usize;
    let (mut at, mut boxes) = (0, Vec::new());
    for (kind, skip) in path {
        while file[at + 4..at + 8] != kind[..] {
            at += size(at);
        }
        boxes.push(at);
        at += 8 + skip;
    }
    let last = *boxes.last().unwrap();
    let mut grown = file.to_vec();
    let end = last + size(last);
    grown.splice(end..end, extra.iter().copied());
    for at in boxes {
        let size = u32::try_from(size(at) + extra.len()).unwrap();
        grown[at..at + 4].copy_from_slice(&size.to_be_bytes());
    }
    grown
}

/// FFmpeg states every layout but the default of the channel count in a
/// comment, which Matroska keeps and MP4 loses.
#[test]
fn flac_names_and_writes_the_oracles_layouts() {
    let fixture = fixture("flac");
    let dir = &fixture.0;
    for name in [
        "2.1",
        "3.0",
        "3.0(back)",
        "FL+FR+LFE+BC",
        "4.0",
        "quad",
        "3.1",
        "5.0",
        "5.0(side)",
        "5.1",
        "5.1(side)",
        "hexagonal",
        "6.1",
        "6.1(back)",
        "7.1",
        "7.1(wide)",
        "cube",
    ] {
        encode(dir, name, "flac", "in.mkv");
        let found = same_layout(dir, "in.mkv");
        assert!(found.contains(name), "{name}: {found}");
        same_output(dir, "in.mkv");
        oracle(dir, &["-i", "in.mkv", "-c", "copy", "in.mp4"]);
        same_layout(dir, "in.mp4");
        same_output(dir, "in.mp4");
    }
}

/// `file`, a FLAC MP4, with `mask` stated in a comment block of its `dfLa` box.
fn state(file: &[u8], mask: &str) -> Vec<u8> {
    let field = format!("WAVEFORMATEXTENSIBLE_CHANNEL_MASK={mask}");
    let mut comments = [0u32, 1, field.len() as u32].map(u32::to_le_bytes).concat();
    comments.extend(field.as_bytes());
    let mut block = (0x8400_0000 | comments.len() as u32).to_be_bytes().to_vec();
    block.extend(comments);
    let path = [
        (b"moov", 0),
        (b"trak", 0),
        (b"mdia", 0),
        (b"minf", 0),
        (b"stbl", 0),
        (b"stsd", 8),
        (b"fLaC", 28),
        (b"dfLa", 0),
    ];
    let mut stated = grow(file, &path, &block);
    // STREAMINFO is no longer the last metadata block.
    let at = stated.windows(4).position(|w| w == b"dfLa").unwrap() + 8;
    stated[at] &= 0x7F;
    stated
}

/// The speakers that MP4 states count (RFC 9639 8.6.2), where FFmpeg takes
/// the default ones of the channel count: a known divergence.
#[test]
fn speakers_stated_in_mp4_count() {
    let fixture = fixture("mp4");
    let dir = &fixture.0;
    for (default, mask, bits, expected) in [
        ("3.0", "0xb", 0xB_u32, "3,2.1"),
        ("3.0", "0x103", 0x103, "3,3.0(back)"),
        ("quad", "0x107", 0x107, "4,4.0"),
        ("5.0(side)", "0x37", 0x37, "5,5.0"),
        ("7.1", "0xff", 0xFF, "8,7.1(wide)"),
    ] {
        encode(dir, default, "flac", "plain.mp4");
        let plain = std::fs::read(dir.join("plain.mp4")).unwrap();
        std::fs::write(dir.join("in.mp4"), state(&plain, mask)).unwrap();
        let count = &expected[..2];
        assert_eq!(layout(dir, "in.mp4"), format!("{count}{default}"), "{mask}");
        let found = coreav(dir, &[&["ffprobe"], &ENTRIES[..], &["in.mp4"]].concat());
        assert_eq!(String::from_utf8(found).unwrap().trim(), expected);
        for out in ["out.wav", "out.flac"] {
            coreav(dir, &["ffmpeg", "-v", "error", "-y", "-i", "in.mp4", out]);
            assert_eq!(layout(dir, out), expected, "{mask} to {out}");
            assert_eq!(samples(dir, out), samples(dir, "in.mp4"), "{mask} to {out}");
        }
        let wav = std::fs::read(dir.join("out.wav")).unwrap();
        let format = wav.windows(4).position(|w| w == b"fmt ").unwrap() + 8;
        assert_eq!(wav[format + 20..format + 24], bits.to_le_bytes(), "{mask}");
    }
    encode(dir, "3.0", "flac", "plain.mp4");
    let plain = std::fs::read(dir.join("plain.mp4")).unwrap();
    for mask in ["0xf", "0x40003", "0x0", "none"] {
        std::fs::write(dir.join("in.mp4"), state(&plain, mask)).unwrap();
        assert_eq!(same_layout(dir, "in.mp4"), "3,3.0", "{mask}");
        same_output(dir, "in.mp4");
    }
}

/// A comment that is no mask, that names another number of speakers or ones
/// WAV does not define leaves the default.
#[test]
fn an_unusable_mask_leaves_the_default() {
    let fixture = fixture("unusable");
    let dir = &fixture.0;
    encode(dir, "cube", "flac", "cube.mkv");
    let file = std::fs::read(dir.join("cube.mkv")).unwrap();
    let at = file.windows(8).position(|w| w == b"=0x2d033").unwrap() + 1;
    for (value, expected) in [
        (b"0x2d033", "8,cube"),
        (b"0x000ff", "8,7.1(wide)"),
        (b"0x0ffff", "8,7.1"),
        (b"0x4007f", "8,7.1"),
        (b"0x00000", "8,7.1"),
        (b"unknown", "8,7.1"),
    ] {
        let mut file = file.clone();
        file[at..at + 7].copy_from_slice(value);
        std::fs::write(dir.join("x.mkv"), file).unwrap();
        assert_eq!(same_layout(dir, "x.mkv"), expected, "{value:?}");
        same_output(dir, "x.mkv");
    }
}

/// Samples without a header do not depend on the speakers, so two channels
/// that are not left and right are still written natively.
#[test]
fn raw_samples_of_two_other_speakers_stay_native() {
    let fixture = fixture("pair");
    let dir = &fixture.0;
    encode(dir, "FC+LFE", "flac", "in.mkv");
    encode(dir, "stereo", "flac", "plain.mp4");
    let plain = std::fs::read(dir.join("plain.mp4")).unwrap();
    std::fs::write(dir.join("in.mp4"), state(&plain, "0xc")).unwrap();
    for file in ["in.mkv", "in.mp4"] {
        let raw = ["-f", "s16le", "-"];
        let mine = coreav(
            dir,
            &[&["ffmpeg", "-v", "error", "-i", file], &raw[..]].concat(),
        );
        assert!(!mine.is_empty());
        assert_eq!(mine, samples(dir, file), "{file}");
    }
}

#[test]
fn alac_and_opus_name_the_oracles_layouts() {
    let fixture = fixture("counts");
    let dir = &fixture.0;
    for (codec, names) in [
        (
            "alac",
            &["3.0", "4.0", "5.0", "5.1", "6.1(back)", "7.1(wide)"][..],
        ),
        ("libopus", &["3.0", "quad", "5.0", "5.1", "6.1", "7.1"]),
    ] {
        for (name, channels) in names.iter().zip(3..) {
            for file in ["in.mp4", "in.mkv"] {
                encode(dir, name, codec, file);
                let expected = format!("{channels},{name}");
                assert_eq!(same_layout(dir, file), expected, "{codec} in {file}");
            }
        }
    }
}
