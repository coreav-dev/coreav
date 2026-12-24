//! Ogg Opus output has the pinned FFmpeg's headers, tags, pages, timing and
//! stream fields, to a file and to standard output.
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

fn coreav(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_coreav"));
    command
        .args(["ffmpeg", "-y"])
        .args(args)
        .current_dir(dir)
        .env("COREAV_FFMPEG", NO_FALLBACK)
        .env("COREAV_FALLBACK", NO_FALLBACK)
        .env_remove("COREAV_FALLBACK_ACTIVE")
        .env_remove("COREAV_STRICT_SAFE");
    command
}

fn native(dir: &Path, args: &[&str]) -> Vec<u8> {
    success(coreav(dir, args).output().unwrap())
}

/// One second of two tones and a picture, as Matroska with FLAC and as MP4
/// with AAC, under file and stream tags.
fn fixture(name: &str) -> Fixture {
    let dir = std::env::temp_dir().join(format!("coreav-ogg-{name}-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let fixture = Fixture(dir);
    let dir = &fixture.0;
    let tone = "aevalsrc=0.3*sin(880*PI*t)|0.2*sin(1320*PI*t):s=48000:d=2.5";
    let tags = [
        "-metadata",
        "title=Name",
        "-metadata",
        "comment=Words",
        "-metadata",
        "track=3/9",
        "-metadata",
        "disc=1",
        "-metadata",
        "album_artist=Band",
        "-metadata",
        "performer=Player",
        "-metadata",
        "creation_time=2020-01-02T03:04:05Z",
        "-metadata:s:a:0",
        "language=fra",
    ];
    let audio = ["-f", "lavfi", "-i", tone];
    oracle(
        dir,
        &[&audio, &tags[..], &["-c:a", "flac", "in.mkv"]].concat(),
    );
    let video = ["-f", "lavfi", "-i", "color=s=64x64:r=25:d=2.5"];
    let codecs = ["-c:v", "mpeg4", "-c:a", "aac", "in.mp4"];
    oracle(dir, &[&video, &audio, &tags[..], &codecs].concat());
    let mono = "sine=440:r=44100:d=1.7";
    oracle(
        dir,
        &["-f", "lavfi", "-i", mono, "-c:a", "flac", "mono.mkv"],
    );
    fixture
}

#[derive(Debug, PartialEq)]
struct Ogg {
    head: Vec<u8>,
    tags: Vec<String>,
    /// Flags and granule position of each page.
    pages: Vec<(u8, u64)>,
    packets: usize,
}

fn read(bytes: &[u8]) -> Ogg {
    let word = |at: &[u8]| u32::from_le_bytes(at[..4].try_into().unwrap()) as usize;
    let (mut pages, mut packets, mut packet) = (Vec::new(), Vec::new(), Vec::new());
    let mut at = 0;
    while at < bytes.len() {
        let page = &bytes[at..];
        assert_eq!(&page[..5], b"OggS\0");
        assert_eq!(page[14..18], bytes[14..18], "one logical stream");
        assert_eq!(word(&page[18..]), pages.len(), "page sequence");
        pages.push((page[5], u64::from_le_bytes(page[6..14].try_into().unwrap())));
        let count = usize::from(page[26]);
        let mut body = 27 + count;
        for lace in &page[27..27 + count] {
            packet.extend_from_slice(&page[body..body + usize::from(*lace)]);
            body += usize::from(*lace);
            if *lace < 255 {
                packets.push(std::mem::take(&mut packet));
            }
        }
        at += body;
    }
    assert!(packet.is_empty(), "the last packet is whole");
    let comments = packets[1].strip_prefix(b"OpusTags").unwrap();
    let mut rest = &comments[4 + word(comments)..];
    let mut tags = Vec::new();
    let count = word(rest);
    rest = &rest[4..];
    for _ in 0..count {
        let (tag, after) = rest[4..].split_at(word(rest));
        tags.push(String::from_utf8(tag.to_vec()).unwrap());
        rest = after;
    }
    assert!(rest.is_empty());
    assert!(tags.remove(0).starts_with("encoder="));
    Ogg {
        head: packets[0].clone(),
        tags,
        pages,
        packets: packets.len(),
    }
}

/// The stream's fields and the format's, as the pinned ffprobe reads them,
/// without the writer's name and the sizes that follow from it.
fn probe(dir: &Path, file: &str) -> String {
    let text = success(
        Command::new(test_oracle::require().ffprobe())
            .args(["-v", "error", "-show_streams", "-show_format", file])
            .current_dir(dir)
            .output()
            .unwrap(),
    );
    String::from_utf8(text)
        .unwrap()
        .lines()
        .filter(|line| {
            !["filename=", "size=", "bit_rate=", "TAG:encoder="]
                .iter()
                .any(|own| line.starts_with(own))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Runs one command both ways and compares the complete files' structure.
/// The bit rates keep a second of audio within one page: at higher ones the
/// packet sizes, which differ between builds of libopus, decide its end.
fn compare(dir: &Path, args: &[&str], output: &str) -> Ogg {
    let (mine, theirs) = (format!("mine.{output}"), format!("theirs.{output}"));
    native(dir, &[args, &[&mine]].concat());
    oracle(dir, &[args, &[&theirs]].concat());
    let case = format!("{args:?} {output}");
    let ogg = read(&std::fs::read(dir.join(&mine)).unwrap());
    assert_eq!(
        ogg,
        read(&std::fs::read(dir.join(&theirs)).unwrap()),
        "{case}"
    );
    assert_eq!(probe(dir, &mine), probe(dir, &theirs), "{case}");
    let decode = Command::new(test_oracle::require().ffmpeg())
        .args(["-v", "warning", "-i", &mine, "-f", "null", "-"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        decode.status.success() && decode.stderr.is_empty(),
        "{case}: {decode:?}"
    );
    ogg
}

#[test]
fn ogg_opus_files_have_the_oracles_structure() {
    let fixture = fixture("files");
    let dir = &fixture.0;
    let opus = ["-c:a", "libopus"];
    let ogg = compare(dir, &[&["-i", "in.mkv"], &opus[..]].concat(), "opus");
    assert_eq!(
        ogg.pages,
        [(2, 0), (0, 0), (0, 48_000), (0, 96_000), (4, 120_312)]
    );
    for tag in ["TRACKNUMBER=3/9", "DESCRIPTION=Words", "ALBUMARTIST=Band"] {
        assert!(ogg.tags.iter().any(|t| t == tag), "{tag}: {:?}", ogg.tags);
    }
    compare(dir, &["-i", "in.mkv", "-b:a", "48k"], "opus");
    compare(dir, &["-i", "in.mp4"], "opus");
    compare(dir, &["-i", "mono.mkv", "-c:a", "libopus"], "ogg");
    for options in [
        &["-vn"][..],
        &["-map", "0:a:0", "-b:a", "160k"],
        &["-vn", "-map_metadata", "-1", "-ar", "48000", "-ac", "2"],
    ] {
        compare(
            dir,
            &[&["-i", "in.mp4"], &opus[..], options].concat(),
            "ogg",
        );
    }
    for format in ["ogg", "opus"] {
        let args = ["-i", "in.mp4", "-vn", "-c:a", "libopus", "-f", format];
        compare(dir, &args, "bin");
    }
}

#[test]
fn ogg_opus_goes_to_standard_output() {
    let fixture = fixture("pipe");
    let dir = &fixture.0;
    let args = ["-i", "in.mkv", "-c:a", "libopus"];
    native(dir, &[&args[..], &["file.ogg"]].concat());
    let file = std::fs::read(dir.join("file.ogg")).unwrap();
    let serial_and_sum = |bytes: &[u8]| (read(bytes), bytes.len());
    for (format, name) in [("ogg", "-"), ("opus", "pipe:1"), ("ogg", "pipe:")] {
        let piped = native(dir, &[&args[..], &["-f", format, name]].concat());
        assert!(serial_and_sum(&piped) == serial_and_sum(&file), "{name}");
    }
}

#[test]
fn a_closed_reader_of_ogg_output_ends_it_quietly() {
    const NAME: &str = "a_closed_reader_of_ogg_output_ends_it_quietly";
    const PROBE: &str = "COREAV_OGG_CLOSED_READER_PROBE";
    // A process another test starts meanwhile could inherit the pipe's
    // reading end, so the check runs in a test process of its own.
    if std::env::var_os(PROBE).is_none() {
        let args = ["--exact", NAME, "--color", "never", "--test-threads=1"];
        let result = Command::new(std::env::current_exe().unwrap())
            .args(args)
            .env(PROBE, "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&result.stdout).into_owned();
        assert!(
            result.status.success() && text.contains("1 passed"),
            "{result:?}"
        );
        return;
    }
    let fixture = fixture("closed");
    let args = ["-i", "in.mkv", "-c:a", "libopus", "-f", "ogg", "-"];
    let mut closed = coreav(&fixture.0, &args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(closed.stdout.take());
    let closed = closed.wait_with_output().unwrap();
    assert_eq!(closed.status.code(), Some(141), "{closed:?}");
    assert!(closed.stderr.is_empty(), "{closed:?}");
}

#[test]
fn late_audio_keeps_its_start_in_ogg() {
    let fixture = fixture("late");
    let dir = &fixture.0;
    let late = [
        "-i",
        "in.mp4",
        "-itsoffset",
        "3",
        "-i",
        "in.mkv",
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-c",
        "copy",
        "late.mkv",
    ];
    oracle(dir, &late);
    let ogg = compare(dir, &["-i", "late.mkv", "-vn", "-c:a", "libopus"], "ogg");
    assert_eq!(ogg.pages[2], (0, 144_000 + 48_000));
}

/// The samples per channel and the start, in seconds, that the pinned FFmpeg
/// reads from a file of one audio channel.
fn presented(dir: &Path, file: &str) -> (usize, String) {
    let pcm = oracle(dir, &["-i", file, "-f", "s16le", "-c:a", "pcm_s16le", "-"]);
    let start = success(
        Command::new(test_oracle::require().ffprobe())
            .args(["-v", "error", "-show_entries", "stream=start_time"])
            .args(["-of", "csv=p=0", file])
            .current_dir(dir)
            .output()
            .unwrap(),
    );
    let start = String::from_utf8(start).unwrap().trim().to_owned();
    (pcm.len() / 2, start)
}

/// Late audio that FFmpeg puts on one page, whose start RFC 7845 section 4.5
/// then does not give, keeps its start and its length.
#[test]
fn short_late_audio_keeps_its_start_and_length_in_ogg() {
    let fixture = fixture("short-late");
    let dir = &fixture.0;
    let opus = ["-vn", "-c:a", "libopus"];
    for (samples, pre_skip, pages) in [
        (48, 1272, [144_960, 145_320]),
        (648, 1272, [144_960, 145_920]),
        (649, 312, [144_960, 144_961]),
        (20_000, 312, [164_160, 164_312]),
    ] {
        let tone = format!("sine=440:r=48000,atrim=end_sample={samples}");
        oracle(
            dir,
            &["-f", "lavfi", "-i", &tone, "-c:a", "flac", "short.mkv"],
        );
        let late = ["-i", "in.mp4", "-itsoffset", "3", "-i", "short.mkv"];
        let copy = ["-map", "0:v", "-map", "1:a", "-c", "copy", "late.mkv"];
        oracle(dir, &[&late[..], &copy].concat());
        native(
            dir,
            &[&["-i", "late.mkv"], &opus[..], &["late.ogg"]].concat(),
        );
        assert_eq!(presented(dir, "late.ogg"), (samples, "3.000000".into()));
        let ogg = read(&std::fs::read(dir.join("late.ogg")).unwrap());
        assert_eq!(ogg.pages[2..], [(0, pages[0]), (4, pages[1])], "{samples}");
        assert_eq!(ogg.head[10..12], u16::to_le_bytes(pre_skip), "{samples}");
        native(dir, &["-i", "short.mkv", "-c:a", "libopus", "soon.ogg"]);
        assert_eq!(presented(dir, "soon.ogg").0, samples);
        let soon = read(&std::fs::read(dir.join("soon.ogg")).unwrap());
        assert_eq!((soon.pages.len(), soon.pages[2].0), (3, 4), "{samples}");
    }
}

/// ISO/IEC 14496-12 8.6.1.2: without an edit list the sample durations give
/// the length.
#[test]
fn a_short_last_packet_ends_ogg_output_where_it_declares() {
    let fixture = fixture("short-last");
    let dir = &fixture.0;
    let tone = "sine=440:r=48000,atrim=end_sample=50368";
    for codec in ["aac", "libmp3lame"] {
        let encode = ["-c:a", codec, "-use_editlist", "0", "last.mp4"];
        oracle(dir, &[&["-f", "lavfi", "-i", tone], &encode[..]].concat());
        compare(dir, &["-i", "last.mp4", "-c:a", "libopus"], "ogg");
        assert_eq!(
            presented(dir, "mine.ogg").0,
            presented(dir, "last.mp4").0,
            "{codec}"
        );
    }
}

#[test]
fn ogg_output_refuses_what_it_does_not_write() {
    let fixture = fixture("refused");
    let dir = &fixture.0;
    for args in [
        &["-i", "in.mp4", "-c:a", "libopus", "out.ogg"][..],
        &["-i", "in.mkv", "out.ogg"],
        &["-i", "in.mkv", "-c", "copy", "out.ogg"],
        &["-i", "in.mp4", "-vn", "-c", "copy", "out.opus"],
        &["-i", "in.mkv", "-c:a", "aac", "out.opus"],
        &["-i", "in.mp4", "-map", "0", "out.opus"],
        &["-i", "in.mp4", "-map", "0:a", "-map", "0:a", "out.opus"],
        &["-i", "in.mp4", "-an", "-c:v", "libx264", "out.ogg"],
        &["-i", "in.mp4", "-an", "-c:v", "ffv1", "out.ogg"],
        &["-i", "in.mkv", "-ar", "24000", "out.opus"],
        &["-i", "in.mkv", "-ac", "1", "out.opus"],
        &["-i", "in.mkv", "-t", "1", "out.opus"],
        &["-i", "in.mkv", "-c:a", "libopus", "-f", "ogg", "pipe:2"],
        &["-i", "-", "-c:a", "libopus", "-f", "ogg", "out.ogg"],
    ] {
        let run = coreav(dir, args).stdin(Stdio::null()).output().unwrap();
        assert_eq!(run.status.code(), Some(4), "{args:?}: {run:?}");
        assert!(run.stdout.is_empty(), "{args:?}");
        for name in ["out.ogg", "out.opus"] {
            assert!(!dir.join(name).exists(), "{args:?}");
        }
    }
}
