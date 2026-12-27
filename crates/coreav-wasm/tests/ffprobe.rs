//! `probe` stays the native document, and `ffprobe` prints what
//! `coreav ffprobe -of json -show_format -show_streams` prints, on small
//! hand-built files of each container.

#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

#[path = "../../coreav-isobmff/tests/common/mod.rs"]
mod common;
#[path = "../../coreav-mkv/tests/common/mod.rs"]
mod mkv;
#[path = "../../coreav-cli/tests/common/standalone_audio.rs"]
mod standalone_audio;
#[path = "../../coreav-isobmff/tests/common/text_movie.rs"]
mod text_movie;
#[path = "../../coreav-mpegts/tests/common/mod.rs"]
mod ts;

use common::fragments::{Fragmented, Track};
use coreav_cli::{ffprobe, native};
use coreav_isobmff::{BufferedSource, SliceSource, Source};
use coreav_wasm::ops::{self, Failure, Operation, edge_limits};
use serde_json::Value;

const COMMAND: [&str; 5] = ["-of", "json", "-show_format", "-show_streams", "input"];

fn movie() -> Vec<u8> {
    common::av_movie_with(common::aac_entry(), false)
}

/// A fragmented movie whose edit list starts 256 ticks into its first frame.
fn fragmented_cut() -> Vec<u8> {
    let mut source = Fragmented::new(&[Track::H264], 3);
    let mut bytes = vec![0; usize::try_from(source.len().unwrap()).unwrap()];
    source.read_exact_at(0, &mut bytes).unwrap();
    let edit = common::u32s(&[1, 0, 256, 0x0001_0000]);
    let edit = common::bx(b"edts", &common::full(b"elst", 0, 0, &edit));
    let find = |kind: &[u8]| bytes.windows(4).position(|w| w == kind).unwrap() - 4;
    let (moov, trak) = (find(b"moov"), find(b"trak"));
    for at in [moov, trak] {
        let size = u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
        let size = size + u32::try_from(edit.len()).unwrap();
        bytes[at..at + 4].copy_from_slice(&size.to_be_bytes());
    }
    bytes.splice(trak + 8..trak + 8, edit);
    bytes
}

fn transport_stream() -> Vec<u8> {
    let mut mux = ts::Mux::default();
    mux.pat(&[(1, 0x1000)]);
    mux.pmt(0x1000, 1, &[(0x0F, 0x101), (0x0F, 0x102)]);
    for n in 0..12u64 {
        let pid = 0x101 + (n % 2) as u16;
        mux.pes(pid, 0xC0, 90_000 + n * 1920, &ts::adts(100), true);
    }
    mux.out
}

fn files() -> [(&'static str, Vec<u8>); 3] {
    [
        ("mp4", movie()),
        ("webm", mkv::small_webm()),
        ("ts", transport_stream()),
    ]
}

fn document(operation: &str, bytes: &[u8], options: &str) -> Result<String, Failure> {
    ops::run_document(operation, SliceSource::new(bytes), options)
}

fn usage(result: Result<String, Failure>) -> String {
    match result {
        Err(Failure::Usage(message)) => message,
        other => panic!("expected a usage error, got {other:?}"),
    }
}

fn error_kind(result: Result<String, Failure>) -> String {
    match result {
        Err(Failure::Error(error)) => error["kind"].as_str().unwrap().to_owned(),
        other => panic!("expected an error object, got {other:?}"),
    }
}

/// What `coreav ffprobe -of json -show_format -show_streams NAME` prints:
/// the command line parsed, the file probed under the library's limits and
/// the sections emitted.
fn command_stdout(bytes: &[u8], name: &str) -> String {
    command(bytes, name).ok().unwrap()
}

fn command(bytes: &[u8], name: &str) -> Result<String, Failure> {
    let command = COMMAND.map(str::to_owned);
    let options = ffprobe::args::parse(&command).unwrap();
    let mut source = BufferedSource::new(SliceSource::new(bytes));
    let mut probed =
        ffprobe::probe_limited(&mut source, bytes.len() as u64, name, None, &edge_limits())?;
    let mut out = Vec::new();
    ffprobe::emit(&options, &mut probed, &mut out)?;
    Ok(String::from_utf8(out).unwrap())
}

#[test]
fn ffprobe_prints_what_the_command_prints() {
    for (kind, bytes) in files() {
        let name = format!("movie.{kind}");
        let options = format!(r#"{{"filename": "{name}"}}"#);
        let got = document("ffprobe", &bytes, &options).ok().unwrap();
        assert_eq!(got, command_stdout(&bytes, &name), "{kind}");
        let value: Value = got.parse().unwrap();
        assert_eq!(value["format"]["filename"], name.as_str(), "{kind}");
        assert!(!value["streams"].as_array().unwrap().is_empty(), "{kind}");
    }
}

#[test]
fn ffprobe_prints_the_start_of_a_fragmented_cut() {
    let bytes = fragmented_cut();
    let got = document("ffprobe", &bytes, "").ok().unwrap();
    assert_eq!(got, command_stdout(&bytes, "-"));
    let value: Value = got.parse().unwrap();
    assert_eq!(value["streams"][0]["start_pts"], -256);
    assert_eq!(value["format"]["start_time"], "-0.020000");
}

#[test]
fn ffprobe_ends_as_the_command_on_damaged_files() {
    let audio = [
        ("wav", standalone_audio::wave()),
        ("flac", standalone_audio::flac()),
    ];
    let (mut documents, mut errors) = (0, 0);
    for (kind, bytes) in files().into_iter().chain(audio) {
        let step = bytes.len() / 200 + 1;
        for at in (0..=bytes.len()).step_by(step) {
            let cut = bytes[..at].to_vec();
            let mut changed = bytes.clone();
            if let Some(byte) = changed.get_mut(at) {
                *byte ^= 0x55;
            }
            for damaged in [cut, changed] {
                let got = document("ffprobe", &damaged, "{}");
                assert_eq!(got, command(&damaged, "-"), "{kind} at {at}");
                *if got.is_ok() {
                    &mut documents
                } else {
                    &mut errors
                } += 1;
            }
        }
    }
    assert!(documents > 100 && errors > 100, "{documents} {errors}");
}

#[test]
fn ffprobe_shows_one_size_of_a_picture_that_the_file_states_twice() {
    // A parameter set of 320x240 (Rec. ITU-T H.264 7.3.2.1).
    let config = [
        1, 66, 0, 30, 255, 225, 0, 8, 103, 66, 0, 30, 244, 10, 15, 200, 1, 0, 4, 104, 206, 60, 128,
    ];
    let video = common::visual_entry(b"avc1", &common::bx(b"avcC", &config));
    let same = common::av_movie_of(video, common::aac_entry(), false);
    let mut other = same.clone();
    let entry = other.windows(4).position(|kind| kind == b"stsd").unwrap() + 16;
    assert_eq!(other[entry..entry + 4], *b"avc1");
    other[entry + 28..entry + 32].copy_from_slice(&[0x13, 0x57, 0x14, 0x23]);
    let keys = |text: &str| {
        let document: Value = serde_json::from_str(text).unwrap();
        let video = document["streams"][0].as_object().unwrap().clone();
        video.keys().cloned().collect::<Vec<_>>()
    };
    let [same, other] = [same, other].map(|file| document("ffprobe", &file, "").unwrap());
    let document: Value = serde_json::from_str(&other).unwrap();
    assert_eq!(document["streams"][0]["width"], 320);
    assert_eq!(keys(&other), keys(&same));
    for stated in ["other_sizes", "4951", "5155"] {
        assert!(!other.contains(stated), "{stated} in {other}");
    }
}

#[test]
fn ffprobe_names_the_input_dash_by_default() {
    for (kind, bytes) in files() {
        let got = document("ffprobe", &bytes, "").ok().unwrap();
        assert_eq!(got, command_stdout(&bytes, "-"), "{kind}");
        let value: Value = got.parse().unwrap();
        assert_eq!(value["format"]["filename"], "-", "{kind}");
    }
}

#[test]
fn ffprobe_lists_the_streams_of_the_movie() {
    let value: Value = document("ffprobe", &movie(), "{}")
        .ok()
        .unwrap()
        .parse()
        .unwrap();
    let streams = value["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 2);
    assert_eq!(streams[0]["index"], 0);
    assert_eq!(streams[1]["codec_name"], "aac");
    assert!(value["format"]["format_name"].is_string());
}

#[test]
fn ffprobe_refuses_a_chapter_track_over_the_callers_limit() {
    let chapters =
        text_movie::TrackSpec::qt_text(2, vec![(text_movie::text_sample(&[b'a'; 200], &[]), 1000)]);
    let video = text_movie::TrackSpec {
        chap: vec![chapters.id],
        ..text_movie::TrackSpec::video(1, &[1000, 1000])
    };
    let bytes = text_movie::movie(&[video, chapters]);
    assert!(document("ffprobe", &bytes, "{}").is_ok());
    assert_eq!(
        error_kind(document(
            "ffprobe",
            &bytes,
            r#"{"limits":{"maxPacketBytes":100}}"#,
        )),
        "limit"
    );
}

#[test]
fn native_probe_is_unchanged() {
    let bytes = movie();
    let allowlist = coreav_cli::probe::allowlist(None, false).unwrap();
    let mut source = SliceSource::new(&bytes);
    let probed = coreav_cli::probe::run_source_limited(
        &mut source,
        bytes.len() as u64,
        &allowlist,
        false,
        false,
        &edge_limits(),
    )
    .ok()
    .unwrap();
    let expected = native::document(&probed).to_string();
    assert_eq!(document("probe", &bytes, "{}").ok().unwrap(), expected);
    assert_eq!(document("probe", &bytes, "").ok().unwrap(), expected);
    let value: Value = expected.parse().unwrap();
    assert_eq!(value["schema"], "coreav.probe/1");

    let webm = mkv::small_webm();
    let value: Value = document("probe", &webm, "{}")
        .ok()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(value["schema"], "coreav.probe-matroska/1");
}

#[test]
fn native_probe_keeps_its_options() {
    let bytes = movie();
    let options = r#"{"allow": ["h264", "aac"], "strict": true, "scanFragments": true, "scanFrameSizes": true, "limits": {"maxTableBytes": 4096}}"#;
    assert!(document("probe", &bytes, options).is_ok());
    assert!(document("probe", &bytes, r#"{"scanFragments": false}"#).is_ok());
    assert!(
        usage(document("probe", &bytes, r#"{"allow": ["nope"]}"#)).contains("nope"),
        "unknown codec"
    );
    assert_eq!(
        error_kind(document(
            "probe",
            &bytes,
            r#"{"allow": ["vp9"], "strict": true}"#
        )),
        "codec_not_allowed"
    );
    assert_eq!(
        error_kind(document("probe", &bytes, r#"{"limits": {"maxTracks": 1}}"#)),
        "limit"
    );
    let webm = mkv::small_webm();
    assert!(document("probe", &webm, r#"{"limits": {"maxTracks": 1}}"#).is_ok());
}

#[test]
fn native_probe_refuses_the_ffprobe_options() {
    let bytes = movie();
    for options in [
        r#"{"format": "ffprobe-compat"}"#,
        r#"{"format": "native"}"#,
        r#"{"format": "json"}"#,
        r#"{"filename": "movie.mp4"}"#,
    ] {
        let message = usage(document("probe", &bytes, options));
        assert!(message.contains("unknown field"), "{options}: {message}");
    }
}

#[test]
fn ffprobe_takes_only_a_filename_and_limits() {
    let empty = SliceSource::new(b"");
    for (options, field) in [
        (r#"{"bogus": 1}"#, "bogus"),
        (r#"{"format": "ffprobe-compat"}"#, "format"),
        (r#"{"allow": ["h264"]}"#, "allow"),
        (r#"{"strict": true}"#, "strict"),
        (r#"{"scanFragments": true}"#, "scanFragments"),
        (r#"{"scanFrameSizes": true}"#, "scanFrameSizes"),
        (r#"{"limits": {"bogus": 1}}"#, "bogus"),
        (r#"{"filename": 1}"#, "invalid type"),
    ] {
        let message = usage(ops::run_document("ffprobe", empty, options));
        assert!(message.contains(field), "{options}: {message}");
    }
}

#[test]
fn ffprobe_writes_no_output_stream() {
    let mut out = Vec::new();
    let result = ops::run_stream("ffprobe", SliceSource::new(b""), "{}", &mut out);
    assert!(usage(result).contains("no output"));
    assert!(out.is_empty());
    assert!(!Operation::Ffprobe.writes_output());
    assert_eq!(Operation::from_name("ffprobe"), Some(Operation::Ffprobe));
}

#[test]
fn ffprobe_limits_bound_every_container() {
    for (kind, bytes) in files() {
        assert!(document("ffprobe", &bytes, "{}").is_ok(), "{kind}");
        let tracks = document("ffprobe", &bytes, r#"{"limits": {"maxTracks": 1}}"#);
        assert_eq!(error_kind(tracks), "limit", "{kind}");
    }
}

#[test]
fn ffprobe_refuses_a_first_packets_scan_over_the_callers_limit() {
    let bytes = movie();
    assert!(document("ffprobe", &bytes, "{}").is_ok());
    assert_eq!(
        error_kind(document(
            "ffprobe",
            &bytes,
            r#"{"limits": {"maxPacketBytes": 50}}"#
        )),
        "limit"
    );
}

#[test]
fn ffprobe_limits_start_from_the_edge_limits() {
    let bytes = movie();
    let tables = format!(
        r#"{{"limits": {{"maxTableBytes": {}}}}}"#,
        ops::EDGE_TABLE_BYTES + 1
    );
    assert!(document("ffprobe", &bytes, &tables).is_ok());
    assert_eq!(
        error_kind(document(
            "ffprobe",
            &bytes,
            r#"{"limits": {"maxTableBytes": 1}}"#
        )),
        "limit"
    );
}

#[test]
fn ffprobe_rejections_are_error_objects() {
    let not_a_movie = b"RIFF\x24\x00\x00\x00AVI LIST";
    assert_eq!(
        error_kind(document("ffprobe", not_a_movie, "{}")),
        "unsupported_container"
    );
    assert_eq!(
        error_kind(document("ffprobe", b"", "{}")),
        "unsupported_container"
    );
}
