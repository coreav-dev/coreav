//! ISO format timing from audio/video and ancillary stream spans.
#![allow(clippy::indexing_slicing, clippy::unwrap_used, clippy::panic)]

#[path = "../../coreav-isobmff/tests/common/text_movie.rs"]
mod common;

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

fn movie(delay: u32, durations: &[u32], subtitle: bool, video: bool) -> Vec<u8> {
    let mut tracks = Vec::new();
    if video {
        let mut track = common::TrackSpec::video(1, &[40; 50]);
        for (sample, _) in &mut track.samples {
            sample[..6].copy_from_slice(&[0, 0, 0, 96, 0x65, 0x88]);
        }
        if delay > 0 {
            track.elst = Some(vec![(delay, -1), (2000, 0)]);
        }
        tracks.push(track);
    }
    for (index, duration) in durations.iter().enumerate() {
        let id = index as u32 + 2;
        if subtitle {
            tracks.push(common::TrackSpec::tx3g(
                id,
                vec![(common::text_sample(b"x", &[]), *duration)],
            ));
        } else {
            let mut entry = vec![0; 26];
            entry[7] = 1;
            entry[16..20].copy_from_slice(&1000u32.to_be_bytes());
            entry[20..24].copy_from_slice(&40u32.to_be_bytes());
            entry[24] = 25;
            tracks.push(common::TrackSpec {
                handler: *b"tmcd",
                entry: common::bx(b"tmcd", &entry),
                ..common::TrackSpec::qt_text(id, vec![(vec![0; 4], *duration)])
            });
        }
    }
    common::movie(&tracks)
}

fn run(path: &Path, writer: &str, entries: &str) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args([
            "ffprobe",
            "-v",
            "error",
            "-of",
            writer,
            "-show_entries",
            entries,
        ])
        .arg(path)
        .env("COREAV_STRICT_SAFE", "1")
        .output()
        .unwrap()
}

struct FixtureDir(PathBuf);

impl FixtureDir {
    fn new(name: &str) -> Self {
        let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("format-span-{name}-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for FixtureDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn ancillary_timing_reaches_duration_writers_and_format_bit_rate() {
    let dir = FixtureDir::new("writers");
    for (case, delay, duration, expected) in [
        ("near", 0, 2500, 2_500_000),
        ("boundary", 0, 3000, 2_000_000),
        ("early", 500, 2000, 2_500_000),
        ("early-far", 500, 4000, 2_500_000),
    ] {
        for subtitle in [false, true] {
            let bytes = movie(delay, &[duration], subtitle, true);
            let path = dir.0.join(format!("{case}-{subtitle}.mov"));
            std::fs::write(&path, &bytes).unwrap();
            let text = format!("{}.{:06}", expected / 1_000_000, expected % 1_000_000);
            let output = run(&path, "json", "format=start_time,duration,bit_rate");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let doc: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(doc["format"]["start_time"], "0.000000", "{case}");
            assert_eq!(doc["format"]["duration"], text, "{case} {subtitle}");
            let rate = bytes.len() as u128 * 8 * 1_000_000 / expected as u128;
            assert_eq!(doc["format"]["bit_rate"], rate.to_string(), "{case}");
            for writer in ["default=noprint_wrappers=1:nokey=1", "csv=p=0"] {
                let output = run(&path, writer, "format=duration");
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(
                    output.stdout,
                    format!("{text}\n").as_bytes(),
                    "{writer} {case}"
                );
            }
        }
    }
}

#[test]
fn ancillary_cutoff_is_aggregate_and_order_independent() {
    let dir = FixtureDir::new("aggregate");
    for (index, durations) in [[2900, 3800], [3800, 2900]].into_iter().enumerate() {
        let path = dir.0.join(format!("{index}.mov"));
        std::fs::write(&path, movie(0, &durations, false, true)).unwrap();
        let output = run(&path, "csv=p=0", "format=duration");
        assert!(output.status.success());
        assert_eq!(output.stdout, b"2.000000\n");
    }
}

#[test]
fn secondary_only_movies_keep_their_known_span() {
    let dir = FixtureDir::new("secondary-only");
    let path = dir.0.join("input.mov");
    std::fs::write(&path, movie(0, &[2500, 4000], false, false)).unwrap();
    let output = run(&path, "csv=p=0", "format=duration");
    assert!(output.status.success());
    assert_eq!(output.stdout, b"4.000000\n");
}

#[test]
fn output_span_does_not_change_copy_planning_or_trimmed_bytes() {
    let dir = FixtureDir::new("copy");
    let input = dir.0.join("input.mov");
    let output = dir.0.join("output.mp4");
    let bytes = movie(500, &[4000], false, true);
    std::fs::write(&input, &bytes).unwrap();
    let mut source = coreav_isobmff::SliceSource::new(&bytes);
    let probed = coreav_cli::ffprobe::probe(&mut source, bytes.len() as u64, "input.mov", None)
        .unwrap_or_else(|error| panic!("{}", error.to_json()));
    for (key, expected) in [("start_time", 0.5), ("duration", 2.0)] {
        assert!(probed.report.format.iter().any(|(name, value)| {
            *name == key
                && matches!(value, coreav_cli::ffprobe::model::Value::Time(time) if *time == expected)
        }));
    }
    let printed = run(&input, "csv=p=0", "format=start_time,duration");
    assert!(printed.status.success());
    assert_eq!(printed.stdout, b"0.000000,2.500000\n");
    let copied = Command::new(env!("CARGO_BIN_EXE_coreav"))
        .args(["ffmpeg", "-v", "error", "-i"])
        .arg(&input)
        .args(["-ss", "0", "-t", "1", "-map", "0:v", "-c", "copy"])
        .arg(&output)
        .env("COREAV_STRICT_SAFE", "1")
        .output()
        .unwrap();
    assert!(
        copied.status.success(),
        "{}",
        String::from_utf8_lossy(&copied.stderr)
    );
    assert_eq!(
        format!("{:x}", Sha256::digest(std::fs::read(&output).unwrap())),
        "96f5bcbbf7749cc5a8cda54ca58beccaf2951aa069b66dec6f2c4822df58dfb8"
    );
    std::fs::remove_file(&output).unwrap();
    let pin = test_oracle::require().ffmpeg().to_path_buf();
    for existing in [false, true] {
        if existing {
            std::fs::write(&output, b"existing output").unwrap();
        }
        let args = ["-y", "-v", "error", "-ss", "0", "-i"];
        let tail = ["-t", "1", "-map", "0:v", "-c", "copy"];
        let entries = std::fs::read_dir(&dir.0).unwrap().count();
        let refused = Command::new(env!("CARGO_BIN_EXE_coreav"))
            .args(["--strict-safe", "ffmpeg"])
            .args(args)
            .arg(&input)
            .args(tail)
            .arg(&output)
            .output()
            .unwrap();
        assert_eq!(refused.status.code(), Some(4));
        assert!(refused.stdout.is_empty());
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), entries);
        if existing {
            assert_eq!(std::fs::read(&output).unwrap(), b"existing output");
        } else {
            assert!(!output.exists());
        }
        let expected = Command::new(&pin)
            .args(["-nostdin", "-hide_banner"])
            .args(args)
            .arg(&input)
            .args(tail)
            .arg(&output)
            .output()
            .unwrap();
        assert!(expected.status.success());
        let bytes = std::fs::read(&output).unwrap();
        if existing {
            std::fs::write(&output, b"existing output").unwrap();
        } else {
            std::fs::remove_file(&output).unwrap();
        }
        let fallback = Command::new(env!("CARGO_BIN_EXE_coreav"))
            .arg("ffmpeg")
            .args(args)
            .arg(&input)
            .args(tail)
            .arg(&output)
            .env("COREAV_FALLBACK", &pin)
            .env_remove("COREAV_STRICT_SAFE")
            .env_remove("COREAV_FALLBACK_ACTIVE")
            .output()
            .unwrap();
        assert_eq!(fallback.status.code(), expected.status.code());
        assert_eq!(fallback.stdout, expected.stdout);
        assert_eq!(std::fs::read(&output).unwrap(), bytes);

        if output.exists() {
            std::fs::remove_file(&output).unwrap();
        }
    }
}

#[test]
fn format_output_counts_all_cover_picture_streams() {
    let dir = FixtureDir::new("covers");
    let png = [
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 0,
        0, 0, 0, 58, 126, 155, 85, 0, 0, 0, 10, 73, 68, 65, 84, 120, 156, 99, 96, 0, 0, 0, 2, 0, 1,
        72, 175, 164, 113, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    for (index, video, count) in [(0, false, 1), (1, true, 2)] {
        let mut bytes = movie(0, &[2500], !video, video);
        let data = common::bx(
            b"data",
            &[14u32.to_be_bytes().as_slice(), &[0; 4], &png].concat(),
        );
        let pictures = common::bx(b"covr", &data.repeat(count));
        let handler = common::full(b"hdlr", 0, 0, b"\0\0\0\0mdirappl\0\0\0\0\0\0\0\0\0");
        let meta = common::full(
            b"meta",
            0,
            0,
            &[handler, common::bx(b"ilst", &pictures)].concat(),
        );
        let moov = bytes.windows(4).position(|w| w == b"moov").unwrap() - 4;
        bytes.extend_from_slice(&common::bx(b"udta", &meta));
        let size = (bytes.len() - moov) as u32;
        bytes[moov..moov + 4].copy_from_slice(&size.to_be_bytes());
        let path = dir.0.join(format!("{index}.mov"));
        std::fs::write(&path, bytes).unwrap();
        let expected = if video { 2 } else { 1 } + count;
        let output = run(&path, "json", "format=nb_streams,duration:stream=index");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let doc: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(doc["streams"].as_array().unwrap().len(), expected);
        assert_eq!(doc["format"]["nb_streams"], expected);
        assert_eq!(doc["format"]["duration"], "2.500000");
        for writer in ["json", "csv=p=0", "default=noprint_wrappers=1:nokey=1"] {
            let output = run(&path, writer, "format=nb_streams");
            assert!(output.status.success());
            let oracle = test_oracle::require().ffprobe().to_path_buf();
            let reference = Command::new(oracle)
                .args([
                    "-v",
                    "error",
                    "-of",
                    writer,
                    "-show_entries",
                    "format=nb_streams",
                ])
                .arg(&path)
                .output()
                .unwrap();
            assert!(reference.status.success());
            assert_eq!(output.stdout, reference.stdout);
        }
    }
}

#[test]
fn summaries_refuse_a_separate_format_output_span() {
    for (duration, reason) in [
        (2000, "some ISO metadata cannot be summarized natively"),
        (
            2500,
            "ISO decoder properties or timing do not have a qualified summary model",
        ),
    ] {
        let mut bytes = movie(0, &[duration], false, true);
        let video = bytes.windows(4).position(|word| word == b"avc1").unwrap();
        bytes[video..video + 4].copy_from_slice(b"vp09");
        let header = bytes.windows(4).position(|word| word == b"mvhd").unwrap();
        bytes[header + 20..header + 24].copy_from_slice(&2000u32.to_be_bytes());
        let mut source = coreav_isobmff::SliceSource::new(&bytes);
        let probed = coreav_cli::ffprobe::probe(&mut source, bytes.len() as u64, "span.mov", None)
            .unwrap_or_else(|failure| panic!("{}", failure.to_json()));
        assert!(
            matches!(
                probed.report.summary,
                coreav_cli::ffprobe::SummaryEvidence::Unsupported(actual) if actual == reason
            ),
            "{duration}: {:?}",
            probed.report.summary
        );
    }
}

/// Cuts of `input` into fragments, which an edit list starts inside a frame.
fn fragmented_cut(dir: &Path, input: &str, [start, length, flags]: [&str; 3]) -> PathBuf {
    let cut = dir.join(format!("{start}-{length}-{flags}-{input}"));
    let made = Command::new(test_oracle::require().ffmpeg())
        .args(["-nostdin", "-v", "error", "-y", "-ss", start, "-i"])
        .arg(dir.join(input))
        .args(["-t", length, "-map", "0", "-c", "copy", "-movflags", flags])
        .arg(&cut)
        .output()
        .unwrap();
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
    cut
}

fn long_clip(dir: &Path, name: &str, video: &[&str], audio: &str) {
    let made = Command::new(test_oracle::require().ffmpeg())
        .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i"])
        .args(["testsrc2=size=64x48:rate=25:duration=5", "-f", "lavfi"])
        .args(["-i", "sine=d=5:r=48000", "-c:v", "libx264"])
        .args(video)
        .args(["-c:a", audio, "-video_track_timescale", "12800"])
        .arg(dir.join(name))
        .output()
        .unwrap();
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
}

#[test]
fn fragmented_cuts_print_the_pinned_start_and_duration() {
    let dir = FixtureDir::new("cuts");
    let straight = ["-g", "12", "-bf", "0", "-x264-params", "scenecut=0"];
    let open = "open-gop=1:keyint=12:min-keyint=12:scenecut=0:b-adapt=0:bframes=3";
    long_clip(&dir.0, "straight.mp4", &straight, "aac");
    long_clip(&dir.0, "open.mp4", &["-x264-params", open], "ac3");
    let whole = ["delay_moov", "frag_keyframe+delay_moov"];
    let indexed = ["dash+delay_moov", "dash+delay_moov+global_sidx"];
    let entries = "stream=codec_type,start_pts,start_time,duration_ts,duration\
                   :format=start_time,duration,bit_rate";
    let mut early = 0;
    for (input, flags) in [
        ("straight.mp4", [whole, indexed].concat()),
        ("open.mp4", whole.to_vec()),
    ] {
        for flags in flags {
            // 0.52 s and 0.88 s end around the 21 packets read of an index.
            for (start, length) in [
                ("0", "0.6"),
                ("0.017", "0.4"),
                ("0.017", "0.52"),
                ("0.21", "0.88"),
                ("0.5", "3"),
            ] {
                let cut = fragmented_cut(&dir.0, input, [start, length, flags]);
                let pinned = Command::new(test_oracle::require().ffprobe())
                    .args(["-v", "error", "-of", "json", "-show_entries", entries])
                    .arg(&cut)
                    .output()
                    .unwrap();
                assert!(pinned.status.success());
                let printed = run(&cut, "json", entries);
                assert!(printed.status.success(), "{}", cut.display());
                assert_eq!(
                    String::from_utf8_lossy(&printed.stdout),
                    String::from_utf8_lossy(&pinned.stdout),
                    "{}",
                    cut.display()
                );
                early += usize::from(String::from_utf8_lossy(&pinned.stdout).contains("\"-0."));
            }
        }
    }
    assert!(early > 20, "{early} cuts start before 0");
}

/// With reordered frames the last index of the video ends before its last
/// fragment does. `ffprobe` reads that fragment when it comes before the last
/// index of the sound, or to list or count the packets.
#[test]
fn tracks_in_separate_fragments_print_the_pinned_duration() {
    let dir = FixtureDir::new("separate");
    let video = ["-g", "12", "-x264-params", "scenecut=0:b-adapt=0:bframes=2"];
    long_clip(&dir.0, "reordered.mp4", &video, "aac");
    for (flags, read, ticks) in [
        ("dash+delay_moov", &[][..], "26112\n2.040000\n"),
        ("dash+delay_moov", &["-count_packets"], "26624\n2.040000\n"),
        ("dash+delay_moov+separate_moof", &[], "26624\n2.080000\n"),
    ] {
        let cut = dir.0.join("cut.mp4");
        let made = Command::new(test_oracle::require().ffmpeg())
            .args(["-nostdin", "-v", "error", "-y", "-i"])
            .arg(dir.0.join("reordered.mp4"))
            .args(["-t", "2", "-c", "copy", "-frag_duration", "120000"])
            .args(["-movflags", flags])
            .arg(&cut)
            .output()
            .unwrap();
        assert!(made.status.success());
        let printed = |program: &mut Command| {
            let output = program
                .args(["-v", "error", "-of", "csv=p=0", "-select_streams", "v"])
                .args(["-show_entries", "stream=duration_ts:format=duration"])
                .args(read)
                .arg(&cut)
                .env("COREAV_FALLBACK", dir.0.join("must-not-run"))
                .output()
                .unwrap();
            String::from_utf8(output.stdout).unwrap()
        };
        let pinned = printed(&mut Command::new(test_oracle::require().ffprobe()));
        assert_eq!(pinned, ticks, "{flags} {read:?}");
        let coreav = printed(Command::new(env!("CARGO_BIN_EXE_coreav")).arg("ffprobe"));
        assert_eq!(coreav, ticks, "{flags} {read:?}");
    }
}

/// The start and length of these files follow further rules of each kind of
/// track, so they keep what their edit lists say.
#[test]
fn cuts_with_sound_as_pcm_or_a_time_code_keep_the_pinned_duration() {
    let dir = FixtureDir::new("others");
    let sound = ["-f", "lavfi", "-i", "sine=d=5:r=48000", "-bf", "0"];
    let pcm = [&sound[..], &["-g", "12", "-c:a", "pcm_s16le"]].concat();
    let g711 = [&sound[..], &["-g", "12", "-c:a", "pcm_alaw"]].concat();
    let code = ["-g", "30", "-bf", "2", "-timecode", "01:00:00:00"];
    let clock = ["-video_track_timescale", "90000"];
    let code = [&code[..], &clock].concat();
    for (name, rate, options, length, flags, video) in [
        ("pcm.mov", 25, pcm, "1.5", "dash+delay_moov", true),
        ("g711.mov", 25, g711, "1.5", "dash+delay_moov", true),
        (
            "code.mov",
            60,
            code,
            "0.3",
            "frag_keyframe+delay_moov",
            false,
        ),
    ] {
        let made = Command::new(test_oracle::require().ffmpeg())
            .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i"])
            .arg(format!("testsrc2=size=64x48:rate={rate}:duration=5"))
            .args(options)
            .args(["-c:v", "libx264"])
            .arg(dir.0.join(name))
            .output()
            .unwrap();
        assert!(made.status.success());
        let cut = dir.0.join(format!("cut-{name}"));
        let made = Command::new(test_oracle::require().ffmpeg())
            .args(["-nostdin", "-v", "error", "-ss", "1.02", "-i"])
            .arg(dir.0.join(name))
            .args(["-t", length, "-c", "copy", "-movflags", flags])
            .arg(&cut)
            .output()
            .unwrap();
        assert!(made.status.success());
        let entries = match video {
            true => "stream=duration_ts:format=duration,bit_rate",
            false => "format=duration,bit_rate",
        };
        let pinned = Command::new(test_oracle::require().ffprobe())
            .args(["-v", "error", "-of", "json", "-show_entries", entries])
            .arg(&cut)
            .output()
            .unwrap();
        let printed = run(&cut, "json", entries);
        assert_eq!(
            String::from_utf8_lossy(&printed.stdout),
            String::from_utf8_lossy(&pinned.stdout),
            "{name}"
        );
    }
}

/// Turns the segment indexes of `file` but the first two into free space.
fn without_later_indexes(file: &Path) {
    let mut bytes = std::fs::read(file).unwrap();
    let mut at = 0;
    let mut indexes = 0;
    while let Some(size) = bytes.get(at..at + 4) {
        let size = u32::from_be_bytes(size.try_into().unwrap()) as usize;
        if &bytes[at + 4..at + 8] == b"sidx" {
            indexes += 1;
            if indexes > 2 {
                bytes[at + 4..at + 8].copy_from_slice(b"free");
            }
        }
        at += size;
    }
    assert!(indexes > 4);
    std::fs::write(file, bytes).unwrap();
}

#[test]
fn an_index_that_ends_early_does_not_shorten_a_fragmented_cut() {
    let dir = FixtureDir::new("early");
    let video = ["-g", "12", "-bf", "0", "-x264-params", "scenecut=0"];
    long_clip(&dir.0, "straight.mp4", &video, "aac");
    let cut = fragmented_cut(&dir.0, "straight.mp4", ["0.017", "2", "dash+delay_moov"]);
    let entries = "stream=start_pts,duration_ts:format=start_time,duration";
    let durations = || {
        let pinned = Command::new(test_oracle::require().ffprobe())
            .args(["-v", "error", "-of", "csv=p=0", "-show_entries", entries])
            .arg(&cut)
            .output()
            .unwrap();
        let printed = run(&cut, "csv=p=0", entries);
        assert_eq!(printed.stdout, pinned.stdout);
        printed.stdout
    };
    let indexed = durations();
    without_later_indexes(&cut);
    assert_ne!(durations(), indexed);
}

/// Only the printed times follow a later index, so one that can't be read
/// leaves those of the edit list and doesn't make the file unreadable.
#[test]
fn an_unreadable_index_stops_neither_ffprobe_nor_a_copy() {
    let dir = FixtureDir::new("unreadable");
    let video = ["-g", "12", "-bf", "0", "-x264-params", "scenecut=0"];
    long_clip(&dir.0, "straight.mp4", &video, "aac");
    let cut = fragmented_cut(&dir.0, "straight.mp4", ["0.017", "2", "dash+delay_moov"]);
    let whole = std::fs::read(&cut).unwrap();
    // Larger than a box may be, and without a time scale.
    for (length, timescale) in [(32 + (1 << 20), 1), (32, 0)] {
        let mut index = vec![0; length];
        let size = u32::try_from(length).unwrap();
        let kind = u32::from_be_bytes(*b"sidx");
        for (at, word) in [(0, size), (4, kind), (12, 1), (16, timescale)] {
            index[at..at + 4].copy_from_slice(&word.to_be_bytes());
        }
        std::fs::write(&cut, [&whole[..], &index].concat()).unwrap();
        let printed = run(&cut, "csv=p=0", "format=start_time");
        assert_eq!(printed.stdout, b"0.000000\n", "{length}");
        let copied = Command::new(env!("CARGO_BIN_EXE_coreav"))
            .args(["ffmpeg", "-v", "error", "-y", "-i"])
            .arg(&cut)
            .args(["-c", "copy"])
            .arg(dir.0.join("copy.mp4"))
            .env("COREAV_FALLBACK", dir.0.join("must-not-run"))
            .output()
            .unwrap();
        let message = String::from_utf8_lossy(&copied.stderr);
        assert!(copied.status.success(), "{length}: {message}");
    }
}

/// `ffprobe` ends these past every sample (`KD-FF9-FIXTURE-SIDX-DURATION`).
#[test]
fn an_index_past_the_samples_does_not_lengthen_a_fragmented_cut() {
    let dir = FixtureDir::new("index");
    let video = [
        "-g",
        "12",
        "-bf",
        "2",
        "-x264-params",
        "scenecut=0:b-adapt=0",
    ];
    long_clip(&dir.0, "reordered.mp4", &video, "aac");
    let cut = ["0.017", "2", "dash+delay_moov"];
    let cut = fragmented_cut(&dir.0, "reordered.mp4", cut);
    let mut bytes = coreav_isobmff::FileSource::open(&cut).unwrap();
    let limits = coreav_isobmff::Limits::default();
    let allowed = coreav_isobmff::Allowlist::listing();
    let mut movie = coreav_isobmff::probe(&mut bytes, &limits, &allowed).unwrap();
    movie.scan_fragments(&mut bytes, &limits).unwrap();
    let printed = run(&cut, "csv=p=0", "stream=duration_ts");
    let printed = String::from_utf8(printed.stdout).unwrap();
    let video: u64 = printed.lines().next().unwrap().parse().unwrap();
    assert_eq!(video, movie.tracks[0].sample_duration);
}

/// `ffprobe` moves the presentation times of this file (ISO/IEC 14496-12
/// 8.6.1.3 doesn't), so that its first packet is not before 0 there.
#[test]
fn negative_composition_offsets_keep_the_start_of_the_edit_list() {
    let dir = FixtureDir::new("offsets");
    let video = [
        "-g",
        "12",
        "-bf",
        "2",
        "-x264-params",
        "scenecut=0:b-adapt=0",
    ];
    long_clip(&dir.0, "reordered.mp4", &video, "aac");
    let flags = "frag_keyframe+delay_moov+negative_cts_offsets";
    let cut = fragmented_cut(&dir.0, "reordered.mp4", ["0.017", "2", flags]);
    let printed = run(&cut, "csv=p=0", "stream=start_pts");
    assert_eq!(printed.stdout, b"0\n0\n");
}

#[test]
fn a_printed_start_before_zero_does_not_change_copy_planning() {
    let dir = FixtureDir::new("plan");
    let video = ["-g", "12", "-bf", "0", "-x264-params", "scenecut=0"];
    long_clip(&dir.0, "input.mp4", &video, "aac");
    let cut = fragmented_cut(&dir.0, "input.mp4", ["0.017", "2", "delay_moov"]);
    let bytes = std::fs::read(&cut).unwrap();
    let mut source = coreav_isobmff::SliceSource::new(&bytes);
    let probed = coreav_cli::ffprobe::probe(&mut source, bytes.len() as u64, "cut.mp4", None)
        .unwrap_or_else(|error| panic!("{}", error.to_json()));
    assert!(probed.report.format.iter().any(|(name, value)| {
        *name == "start_time"
            && matches!(value, coreav_cli::ffprobe::model::Value::Time(time) if *time == 0.0)
    }));
    let printed = run(&cut, "csv=p=0", "format=start_time");
    assert_eq!(printed.stdout, b"-0.017031\n");
}
