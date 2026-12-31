//! Ogg Opus output has the pinned FFmpeg's headers, tags, pages, timing and
//! stream fields, to a file and to standard output. Opus in MP4 keeps its time.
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

/// Runs one command both ways and compares the complete files' structure,
/// without the source's `DURATION` tag, which only FFmpeg keeps.
/// The bit rates keep a second of audio within one page: at higher ones the
/// packet sizes, which differ between builds of libopus, decide its end.
fn compare(dir: &Path, args: &[&str], output: &str) -> Ogg {
    let (mine, theirs) = (format!("mine.{output}"), format!("theirs.{output}"));
    native(dir, &[args, &[&mine]].concat());
    oracle(dir, &[args, &[&theirs]].concat());
    let case = format!("{args:?} {output}");
    let ogg = read(&std::fs::read(dir.join(&mine)).unwrap());
    let mut expected = read(&std::fs::read(dir.join(&theirs)).unwrap());
    expected.tags.retain(|tag| !tag.starts_with("DURATION="));
    assert_eq!(ogg, expected, "{case}");
    let expected = probe(dir, &theirs);
    let expected = expected.lines().filter(|l| !l.starts_with("TAG:DURATION="));
    let expected = expected.collect::<Vec<_>>().join("\n");
    assert_eq!(probe(dir, &mine), expected, "{case}");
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
        for options in [
            &["-ar", "8000"][..],
            &["-ar", "16000", "-frame_duration", "60"],
            &["-frame_duration", "2.5"],
        ] {
            let args = [&["-i", "late.mkv"], &opus[..], options, &["option.ogg"]];
            native(dir, &args.concat());
            // A lower rate counts in its own samples, six at 8 kHz.
            let (length, start) = presented(dir, "option.ogg");
            assert_eq!(start, "3.000000", "{options:?}");
            assert!(length.abs_diff(samples) < 6, "{options:?}: {length}");
        }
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
        &["-i", "in.mkv", "-ar", "44100", "out.opus"],
        &["-i", "in.mkv", "-ac", "3", "out.opus"],
        &["-i", "in.mkv", "-vbr", "cbr", "out.opus"],
        &["-i", "in.mkv", "-application", "2050", "out.opus"],
        &["-i", "in.mkv", "-frame_duration", "30", "out.opus"],
        &["-i", "in.mkv", "-compression_level", "high", "out.opus"],
        &["-i", "in.mkv", "-cutoff", "wide", "out.opus"],
        &["-i", "in.mkv", "-fec", "2", "out.opus"],
        &["-i", "in.mkv", "-packet_loss", "101", "out.opus"],
        &["-i", "in.mkv", "-b:a", "513k", "out.opus"],
        &["-i", "in.mkv", "-ac", "1", "-b:a", "257k", "out.opus"],
        &["-i", "in.mkv", "-vbr", "on", "-vbr", "cbr", "out.opus"],
        &["-i", "in.mkv", "-vbr", "2.4", "out.opus"],
        &["-i", "in.mkv", "-frame_duration", "19.99", "out.opus"],
        &["-i", "in.mkv", "-packet_loss", "nan", "out.opus"],
        &["-i", "in.mkv", "-cutoff", "2147483648", "out.opus"],
        &[
            "-i",
            "in.mkv",
            "-compression_level",
            "2147483648",
            "out.opus",
        ],
        &["-i", "in.mkv", "-c:a", "aac", "-vbr", "off", "out.m4a"],
        &["-i", "in.mkv", "-t", "1", "out.opus"],
        &["-i", "in.mkv", "-c:a", "libopus", "-f", "ogg", "pipe:2"],
        &["-i", "-", "-c:a", "libopus", "-f", "ogg", "out.ogg"],
    ] {
        let run = coreav(dir, args).stdin(Stdio::null()).output().unwrap();
        assert_eq!(run.status.code(), Some(4), "{args:?}: {run:?}");
        assert!(run.stdout.is_empty(), "{args:?}");
        for name in ["out.ogg", "out.opus", "out.m4a"] {
            assert!(!dir.join(name).exists(), "{args:?}");
        }
    }
}

#[test]
fn opus_options_match_the_oracle() {
    let fixture = fixture("options");
    let dir = &fixture.0;
    for options in [
        "-vbr off",
        "-vbr 2",
        "-vbr on -vbr constrained",
        "-application voip",
        "-application lowdelay",
        "-frame_duration 2.5",
        "-frame_duration 5 -application voip",
        "-frame_duration 10",
        "-frame_duration 40 -application 2051",
        "-frame_duration 60",
        "-frame_duration 80",
        "-frame_duration 100.0",
        "-frame_duration 120",
        "-compression_level 0",
        "-compression_level 11",
        "-cutoff 8000",
        "-cutoff 9000",
        "-fec 1 -packet_loss 10 -b:a 24k",
        "-ar 8000",
        "-ar 12000 -ac 1",
        "-ar 16000 -frame_duration 2.5",
        "-ar 24000 -frame_duration 60 -vbr off -b:a 32k",
        "-ar 48000 -ac 2",
        "-fec on -packet_loss 1.5",
        "-fec Disabled -packet_loss 1000 -packet_loss 5",
        "-vbr garbage -vbr 1.0",
        "-application 2047 -application 2048.4",
        "-frame_duration 2.50000001",
        "-frame_duration 20.02",
        "-compression_level 1e1",
        "-compression_level -2147483648",
        "-cutoff 8k",
        "-cutoff 1e30 -cutoff 7999.6",
    ] {
        let options: Vec<&str> = options.split(' ').collect();
        compare(dir, &[&["-i", "in.mkv"], &options[..]].concat(), "opus");
    }
}

/// At 2.5 ms and a low bit rate the sound is kept, alone and beside video.
#[test]
fn short_packets_at_a_low_bit_rate_are_not_silent() {
    let fixture = fixture("low-rate");
    let dir = &fixture.0;
    let inputs = ["-i", "in.mp4", "-i", "in.mkv", "-map", "0:v", "-map", "1:a"];
    let codecs = ["-c:v", "libx264", "-c:a", "copy", "both.mkv"];
    oracle(dir, &[&inputs[..], &codecs].concat());
    let level = |file: &str| {
        let pcm = ["-i", file, "-f", "f32le", "-c:a", "pcm_f32le", "pipe:1"];
        let bytes = oracle(dir, &pcm);
        let squares = bytes
            .chunks_exact(4)
            .map(|b| f64::from(f32::from_le_bytes(b.try_into().unwrap())).powi(2));
        (squares.sum::<f64>() / (bytes.len() / 4) as f64).sqrt()
    };
    for vbr in ["on", "constrained"] {
        for (source, video, mine, theirs) in [
            ("in.mkv", &["-vn"][..], "mine.opus", "theirs.opus"),
            ("both.mkv", &["-c:v", "libx264"], "mine.mp4", "theirs.mp4"),
            ("both.mkv", &["-c:v", "libx264"], "mine.mkv", "theirs.mkv"),
        ] {
            let options = ["-c:a", "libopus", "-frame_duration", "2.5", "-b:a", "6k"];
            let args = [&["-i", source], video, &options, &["-vbr", vbr]].concat();
            let run = coreav(dir, &[&args[..], &[mine]].concat())
                .env("COREAV_FFMPEG", test_oracle::require().ffmpeg())
                .output();
            success(run.unwrap());
            oracle(dir, &[&args[..], &[theirs]].concat());
            let (mine, theirs) = (level(mine), level(theirs));
            assert!(theirs > 0.01, "{vbr} {source}: {theirs}");
            assert!(
                (mine / theirs - 1.0).abs() < 0.5,
                "{vbr} {source}: {mine} {theirs}"
            );
        }
    }
}

/// Without `-vbr off` the size of a packet depends on the build of libopus,
/// and so does the rounding of a rate that is not whole bytes a packet.
#[test]
fn opus_options_beside_an_encoded_video_match_the_oracle() {
    let fixture = fixture("options-video");
    let dir = &fixture.0;
    let inputs = ["-i", "in.mp4", "-i", "in.mkv", "-map", "0:v", "-map", "1:a"];
    let codecs = ["-c:v", "libx264", "-c:a", "copy", "both.mkv"];
    oracle(dir, &[&inputs[..], &codecs].concat());
    let packets = |file: &str| {
        let probe = Command::new(test_oracle::require().ffprobe())
            .args(["-v", "error", "-select_streams", "a", "-of", "default=nw=1"])
            .args(["-show_entries", "packet=pts_time,size:stream=channels"])
            .arg(file)
            .current_dir(dir)
            .output();
        success(probe.unwrap())
    };
    for options in [
        "-ar 12000 -vbr off -frame_duration 2.5 -b:a 32k",
        "-ac 1 -vbr off -frame_duration 60",
        "-vbr off -application lowdelay -b:a 64k",
    ] {
        let mut args = vec!["-i", "both.mkv", "-c:v", "libx264", "-c:a", "libopus"];
        args.extend(options.split(' '));
        for extension in ["mp4", "mkv"] {
            let files = ["mine", "theirs"].map(|name| format!("{name}.{extension}"));
            let run = coreav(dir, &[&args[..], &[&files[0]]].concat())
                .env("COREAV_FFMPEG", test_oracle::require().ffmpeg())
                .output();
            success(run.unwrap());
            oracle(dir, &[&args[..], &[&files[1]]].concat());
            let [mine, theirs] = files.map(|file| String::from_utf8(packets(&file)).unwrap());
            assert_eq!(mine, theirs, "{options} {extension}");
        }
    }
}

#[test]
fn the_encoder_rate_is_the_oracles() {
    let fixture = fixture("rates");
    let dir = &fixture.0;
    for (source, encoder) in [
        (8_000u32, 8_000u32),
        (11_025, 12_000),
        (16_000, 16_000),
        (20_000, 24_000),
        (22_050, 24_000),
        (32_000, 24_000),
        (36_000, 48_000),
        (44_100, 48_000),
        (96_000, 48_000),
    ] {
        let tone = format!("sine=440:r={source}:d=1.3");
        let make = ["-f", "lavfi", "-i", &tone, "-c:a", "flac", "rate.mkv"];
        oracle(dir, &make);
        let ogg = compare(dir, &["-i", "rate.mkv"], "opus");
        assert_eq!(ogg.head[12..16], encoder.to_le_bytes(), "{source}");
    }
}

#[test]
fn a_32_khz_source_beside_an_encoded_video_is_encoded_at_24_khz() {
    let fixture = fixture("rate-video");
    let dir = &fixture.0;
    let inputs = ["-i", "in.mp4", "-f", "lavfi", "-i", "sine=440:r=32000:d=1"];
    let codecs = ["-map", "0:v", "-map", "1:a", "-c:v", "libx264", "-c:a"];
    oracle(dir, &[&inputs[..], &codecs, &["flac", "both.mkv"]].concat());
    let codecs = ["-c:v", "libx264", "-c:a", "libopus", "out.mkv"];
    let run = coreav(dir, &[&["-i", "both.mkv"], &codecs[..]].concat())
        .env("COREAV_FFMPEG", test_oracle::require().ffmpeg())
        .output();
    success(run.unwrap());
    let theirs = [&["-i", "both.mkv"], &codecs[..4], &["theirs.mkv"]].concat();
    oracle(dir, &theirs);
    let rate = |file: &str| {
        let bytes = std::fs::read(dir.join(file)).unwrap();
        let at = bytes.windows(8).position(|w| w == b"OpusHead").unwrap();
        u32::from_le_bytes(bytes[at + 12..at + 16].try_into().unwrap())
    };
    assert_eq!((rate("out.mkv"), rate("theirs.mkv")), (24_000, 24_000));
}

/// `channels` of `file` decoded, and how strong the tone of each source
/// channel ([`tones`]) is in each of them.
fn strengths(dir: &Path, file: &str, channels: usize, tones: usize) -> Vec<Vec<f64>> {
    let bytes = oracle(
        dir,
        &["-i", file, "-f", "f32le", "-c:a", "pcm_f32le", "pipe:1"],
    );
    let samples: Vec<f64> = bytes
        .chunks_exact(4)
        .map(|b| f64::from(f32::from_le_bytes(b.try_into().unwrap())))
        .collect();
    (0..channels)
        .map(|channel| {
            // Half a second holds whole periods of every tone.
            let part: Vec<f64> = samples[channel..]
                .iter()
                .step_by(channels)
                .skip(9_600)
                .take(24_000)
                .copied()
                .collect();
            (1..=tones)
                .map(|tone| {
                    let (mut sin, mut cos) = (0.0, 0.0);
                    for (n, value) in part.iter().enumerate() {
                        let at = std::f64::consts::TAU * 40.0 * (tone * n) as f64 / 48_000.0;
                        sin += value * at.sin();
                        cos += value * at.cos();
                    }
                    2.0 * sin.hypot(cos) / part.len() as f64 / 0.1
                })
                .collect()
        })
        .collect()
}

/// A second of `layout` with another low tone in each channel, which even
/// the narrow-band low-frequency channel carries.
fn tones(dir: &Path, layout: &str, channels: usize, format: &str) {
    let each: Vec<String> = (1..=channels)
        .map(|k| format!("0.1*sin(2*PI*{}*t)", 40 * k))
        .collect();
    let source = format!("aevalsrc={}:s=48000:d=1:c={layout}", each.join("|"));
    let codec = ["-c:a", "flac", "-sample_fmt", format, "tones.mkv"];
    oracle(dir, &[&["-f", "lavfi", "-i", &source], &codec[..]].concat());
}

#[test]
fn surround_has_the_oracles_structure_and_its_own_channels() {
    let fixture = fixture("surround");
    let dir = &fixture.0;
    for (layout, channels) in [
        ("3.0", 3),
        ("quad", 4),
        ("5.0", 5),
        ("5.1", 6),
        ("6.1", 7),
        ("7.1", 8),
    ] {
        tones(dir, layout, channels, "s16");
        // Low enough that a page holds a second in every build of libopus.
        let ogg = compare(dir, &["-i", "tones.mkv", "-b:a", "160k"], "opus");
        assert_eq!(ogg.head[18], 1, "{layout}: channel mapping family");
        // RFC 7845 section 5.1.1.2: each channel plays where it was. The
        // pinned FFmpeg moves the centre and others of 5.0 and 6.1.
        for (channel, found) in strengths(dir, "mine.opus", channels, channels)
            .iter()
            .enumerate()
        {
            for (tone, strength) in found.iter().enumerate() {
                let expected = f64::from(u8::from(tone == channel));
                assert!(
                    (strength - expected).abs() < 0.15,
                    "{layout}: tone {tone} in channel {channel}: {strength}"
                );
            }
        }
    }
}

/// FFmpeg names the speakers of a layout FLAC does not define in a comment.
/// The channel count alone would play the low-frequency channel of 2.1 from
/// the centre and the back centre of 4.0 from one side.
#[test]
fn flac_layouts_opus_does_not_define_are_refused_before_any_output() {
    let fixture = fixture("flac-layouts");
    let dir = &fixture.0;
    for (layout, channels) in [("2.1", 3), ("4.0", 4), ("7.1(wide)", 8)] {
        tones(dir, layout, channels, "s16");
        for options in [&[][..], &["-ac", "2"], &["-ac", "1"]] {
            for output in ["out.opus", "-"] {
                let args = ["-i", "tones.mkv", "-c:a", "libopus"];
                let args = [&args[..], options, &["-f", "opus", output]].concat();
                let run = coreav(dir, &args).output().unwrap();
                assert_eq!(run.status.code(), Some(4), "{layout} {args:?}: {run:?}");
                assert!(run.stdout.is_empty(), "{layout} {args:?}");
                assert!(!dir.join("out.opus").exists(), "{layout} {args:?}");
            }
        }
    }
}

/// The speakers a FLAC states count, not its channel count: 5.1 with side
/// channels is not Opus's 5.1, and 6.1's speakers are not those of six
/// channels.
#[test]
fn flac_speakers_other_than_the_channel_counts_are_refused() {
    let fixture = fixture("flac-speakers");
    let dir = &fixture.0;
    tones(dir, "6.0", 6, "s16");
    let file = std::fs::read(dir.join("tones.mkv")).unwrap();
    let stated = b"WAVEFORMATEXTENSIBLE_CHANNEL_MASK=0x707";
    let at = file.windows(stated.len()).position(|w| w == stated);
    let at = at.unwrap() + stated.len() - 3;
    for (mask, code) in [(b"60f", 4), (b"70f", 4), (b"03f", 0)] {
        let mut file = file.clone();
        file[at..at + 3].copy_from_slice(mask);
        std::fs::write(dir.join("x.mkv"), file).unwrap();
        let args = ["-i", "x.mkv", "-c:a", "libopus", "out.opus"];
        let run = coreav(dir, &args).output().unwrap();
        assert_eq!(run.status.code(), Some(code), "{mask:?}: {run:?}");
        assert_eq!(dir.join("out.opus").exists(), code == 0, "{mask:?}");
        let reason = String::from_utf8_lossy(&run.stderr);
        let undefined = reason.contains("a channel layout with libopus that Opus does not define");
        assert_eq!(undefined, code != 0, "{mask:?}: {reason}");
    }
}

/// Five and six channels that state no speakers are encoded as 5.0 and 5.1,
/// where FFmpeg takes them as side channels and stops, in Matroska only.
#[test]
fn flac_that_states_no_speakers_is_still_encoded() {
    let fixture = fixture("flac-unstated");
    let dir = &fixture.0;
    for (layout, channels) in [("5.0(side)", 5), ("5.1(side)", 6)] {
        tones(dir, layout, channels, "s16");
        let args = ["-y", "-i", "tones.mkv", "-c:a", "libopus", "out.opus"];
        success(coreav(dir, &args).output().unwrap());
        // From MP4 both stop.
        oracle(dir, &["-i", "tones.mkv", "-c", "copy", "tones.mp4"]);
        let args = ["-y", "-i", "tones.mp4", "-c:a", "libopus", "out.opus"];
        let run = coreav(dir, &args).output().unwrap();
        assert_eq!(run.status.code(), Some(4), "{layout}: {run:?}");
    }
}

/// Opus in MP4 keeps the channels and speakers that its mapping family names.
#[test]
fn surround_opus_in_mp4_keeps_its_speakers() {
    let fixture = fixture("opus-named");
    let dir = &fixture.0;
    for (layout, channels) in [("3.0", 3), ("quad", 4), ("5.0", 5), ("5.1", 6)] {
        tones(dir, layout, channels, "s16");
        oracle(dir, &["-i", "tones.mkv", "-c:a", "libopus", "in.mp4"]);
        let args = ["-y", "-i", "in.mp4", "-c:a", "libopus", "-b:a", "256k"];
        let args = [&args[..], &["out.opus"]].concat();
        success(coreav(dir, &args).output().unwrap());
        let file = std::fs::read(dir.join("out.opus")).unwrap();
        let head = file.windows(8).position(|w| w == b"OpusHead").unwrap();
        let stated = (usize::from(file[head + 9]), file[head + 18]);
        assert_eq!(stated, (channels, 1), "{layout}");
        let (from, to) = ["in.mp4", "out.opus"]
            .map(|file| strengths(dir, file, channels, channels).concat())
            .into();
        for (i, (from, to)) in from.iter().zip(&to).enumerate() {
            assert!((from - to).abs() < 0.15, "{layout}: {i}: {from} {to}");
        }
    }
}

/// Opus in MP4 whose mapping family names no speakers (RFC 7845 5.1.1.3, RFC
/// 8486) is mixed to mono natively.
#[test]
fn opus_that_names_no_speakers_is_mixed_to_mono() {
    let fixture = fixture("opus-unnamed");
    let dir = &fixture.0;
    for (layout, channels) in [("5.0", 5), ("5.1", 6), ("7.1", 8)] {
        tones(dir, layout, channels, "s16");
        let codec = ["-c:a", "libopus", "-mapping_family", "255", "in.mp4"];
        oracle(dir, &[&["-i", "tones.mkv"], &codec[..]].concat());
        let file = std::fs::read(dir.join("in.mp4")).unwrap();
        let family = file.windows(4).position(|w| w == b"dOps").unwrap() + 14;
        assert_eq!(file[family], 255);
        // Family 2 allows six channels, but neither five nor eight.
        let families: &[u8] = if channels == 6 { &[255, 2] } else { &[255] };
        for &stated in families {
            let mut file = file.clone();
            file[family] = stated;
            std::fs::write(dir.join("x.mp4"), file).unwrap();
            let args = ["-y", "-i", "x.mp4", "-ac", "1", "-c:a", "libopus"];
            let args = [&args[..], &["out.opus"]].concat();
            success(coreav(dir, &args).output().unwrap());
            oracle(dir, &["-i", "out.opus", "-f", "s16le", "out.raw"]);
            let size = std::fs::metadata(dir.join("out.raw")).unwrap().len();
            assert_eq!(size, 48_000 * 2, "{layout}, family {stated}");
        }
    }
}

#[test]
fn surround_beside_an_encoded_video_keeps_its_channels() {
    let fixture = fixture("surround-video");
    let dir = &fixture.0;
    tones(dir, "5.1", 6, "s16");
    let inputs = ["-i", "in.mp4", "-i", "tones.mkv", "-map", "0:v", "-map"];
    let codecs = ["1:a", "-c:v", "libx264", "-c:a", "copy", "both.mkv"];
    oracle(dir, &[&inputs[..], &codecs].concat());
    for file in ["out.mp4", "out.mkv"] {
        let codecs = ["-c:v", "libx264", "-c:a", "libopus", "-b:a", "256k"];
        let run = coreav(dir, &[&["-i", "both.mkv"], &codecs[..], &[file]].concat())
            .env("COREAV_FFMPEG", test_oracle::require().ffmpeg())
            .output();
        success(run.unwrap());
        for (channel, found) in strengths(dir, file, 6, 6).iter().enumerate() {
            for (tone, strength) in found.iter().enumerate() {
                let expected = f64::from(u8::from(tone == channel));
                assert!(
                    (strength - expected).abs() < 0.15,
                    "{file}: tone {tone} in channel {channel}: {strength}"
                );
            }
        }
    }
}

#[test]
fn downmixes_have_the_oracles_level() {
    let fixture = fixture("downmix");
    let dir = &fixture.0;
    // 16-bit audio is mixed within full scale and other audio is not.
    for format in ["s16", "s32"] {
        for (layout, channels) in [("mono", 1), ("stereo", 2), ("5.1", 6), ("7.1", 8)] {
            tones(dir, layout, channels, format);
            for asked in 1..=2 {
                let count = asked.to_string();
                let args = ["-i", "tones.mkv", "-b:a", "128k", "-ac", &count];
                compare(dir, &args, "opus");
                let mine = strengths(dir, "mine.opus", asked, channels);
                let theirs = strengths(dir, "theirs.opus", asked, channels);
                for (a, b) in mine.iter().flatten().zip(theirs.iter().flatten()) {
                    assert!(
                        (a - b).abs() < 0.05,
                        "{format} {layout} to {asked}: {mine:?} {theirs:?}"
                    );
                }
            }
        }
    }
}

/// Opus in ISOBMFF 4.4: the edit list states where the sound ends inside the
/// last packet. The pinned FFmpeg's copy plays that packet to its end.
#[test]
fn a_copy_of_encoded_opus_ends_where_its_edit_list_does() {
    let fixture = fixture("copy");
    let dir = &fixture.0;
    let inputs = ["-i", "in.mp4", "-i", "in.mkv", "-map", "0:v", "-map", "1:a"];
    let codecs = ["-c:v", "libx264", "-c:a", "copy", "both.mkv"];
    oracle(dir, &[&inputs[..], &codecs].concat());
    let samples = |file: &str| oracle(dir, &["-i", file, "-map", "0:a", "-f", "f32le", "-"]);
    let packets = |file: &str| {
        let probe = Command::new(test_oracle::require().ffprobe())
            .args(["-v", "error", "-select_streams", "a", "-show_packets"])
            .args(["-show_data_hash", "md5", "-of", "csv"])
            .args(["-show_entries", "packet=pts,dts,duration,flags,data_hash"])
            .arg(file)
            .current_dir(dir)
            .output();
        String::from_utf8(success(probe.unwrap())).unwrap()
    };
    for (source, video) in [
        ("in.mkv", &["-vn"][..]),
        ("both.mkv", &["-c:v", "libx264"][..]),
    ] {
        let encode = [&["-i", source], video, &["-c:a", "libopus", "own.mp4"]].concat();
        let run = coreav(dir, &encode)
            .env("COREAV_FFMPEG", test_oracle::require().ffmpeg())
            .output();
        success(run.unwrap());
        let (sound, stored) = (samples("own.mp4"), packets("own.mp4"));
        assert_eq!(sound.len(), 120_000 * 8, "{source}");
        for options in [
            &["-c", "copy"][..],
            &["-map", "0", "-c", "copy"],
            &["-vn", "-c:a", "copy"],
            &["-c", "copy", "-movflags", "+faststart"],
        ] {
            let case = format!("{source} {options:?}");
            let args = [&["-i", "own.mp4"], options].concat();
            native(dir, &[&args[..], &["mine.mp4"]].concat());
            assert!(samples("mine.mp4") == sound, "{case}");
            assert_eq!(packets("mine.mp4"), stored, "{case}");
            native(dir, &["-i", "mine.mp4", "-c", "copy", "again.mp4"]);
            assert!(samples("again.mp4") == sound, "{case}");
            oracle(dir, &[&args[..], &["theirs.mp4"]].concat());
            let theirs = samples("theirs.mp4");
            assert_eq!(theirs.len(), sound.len() + 648 * 8, "{case}");
            assert!(theirs.starts_with(&sound), "{case}");
        }
    }
}

#[test]
fn a_lower_rate_keeps_the_time_in_mp4() {
    let fixture = fixture("time");
    let dir = &fixture.0;
    let plain = ["-i", "mono.mkv", "-c:a", "libopus"];
    native(dir, &[&plain[..], &["full.mp4"]].concat());
    for rate in ["8000", "16000", "24000"] {
        native(dir, &[&plain[..], &["-ar", rate, "low.mp4"]].concat());
        // The pre-skip counts at 48 kHz (RFC 7845 section 4.2), so the edit
        // that leaves it out is the same.
        let list = |file: &str| {
            let bytes = std::fs::read(dir.join(file)).unwrap();
            let at = bytes.windows(4).position(|w| w == b"elst").unwrap();
            bytes[at..at + 24].to_vec()
        };
        assert_eq!(list("low.mp4"), list("full.mp4"), "{rate}");
    }
}
