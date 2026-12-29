//! Several inputs without `-map`, and encodes of the first of several
//! inputs, against the pinned FFmpeg.
#![cfg(all(feature = "native-h264", any(target_os = "linux", target_os = "macos")))]
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const SENTINEL: &[u8] = b"preserve the complete destination";
const COPY: [&str; 2] = ["-c", "copy"];
const ENCODE: [&str; 6] = ["-c:v", "libx264", "-c:a", "aac", "-threads", "1"];

struct Inputs(PathBuf);

impl Drop for Inputs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn policy() -> Vec<&'static str> {
    include_str!("../../../scripts/oracle-audio-args.txt")
        .split_whitespace()
        .collect()
}

fn oracle(args: &[&str]) {
    let output = Command::new(test_oracle::require().ffmpeg())
        .args(["-nostdin", "-v", "error", "-y"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
}

impl Inputs {
    fn new(name: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("inputs-{name}-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn path(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_owned()
    }

    /// One H.264 track per size and one AAC track per channel count, with
    /// their dispositions, and a title unless the name starts with "bare".
    fn make(&self, name: &str, sizes: &[&str], channels: &[&str], extra: &[&str]) {
        let mut args: Vec<String> = Vec::new();
        let sources = sizes
            .iter()
            .map(|size| format!("testsrc2=size={size}:rate=25:duration=0.4"))
            .chain(channels.iter().enumerate().map(|(i, _)| {
                format!(
                    "sine=frequency={}:sample_rate=48000:duration=0.4",
                    400 + 100 * i + 7 * name.len()
                )
            }));
        for source in sources {
            args.extend(["-f", "lavfi"].map(str::to_owned));
            args.extend(policy().iter().map(|arg| (*arg).to_owned()));
            args.extend(["-i".to_owned(), source]);
        }
        for index in 0..sizes.len() + channels.len() {
            args.extend(["-map".to_owned(), index.to_string()]);
        }
        for (index, count) in channels.iter().enumerate() {
            args.extend([format!("-ac:a:{index}"), (*count).to_owned()]);
        }
        let title = if name.starts_with("bare") {
            "title=".to_owned()
        } else {
            format!("title={name}")
        };
        let fixed = [
            "-c:v",
            "libx264",
            "-threads:v",
            "1",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-movie_timescale",
            "1000",
            "-metadata",
            &title,
        ];
        args.extend(fixed.iter().chain(extra).map(|arg| (*arg).to_owned()));
        args.push(self.path(name));
        oracle(&args.iter().map(String::as_str).collect::<Vec<_>>());
    }

    /// A video with audio that starts `delay` seconds later.
    fn make_late(&self, name: &str, rate: &str, delay: &str) {
        let mut args = vec!["-f", "lavfi"];
        args.extend(policy());
        args.extend(["-i", "testsrc2=size=160x96:rate=25:duration=0.8"]);
        args.extend(["-itsoffset", delay, "-f", "lavfi"]);
        args.extend(policy());
        let tone = format!("sine=frequency=700:sample_rate={rate}:duration=0.6");
        args.extend(["-i", &tone, "-c:v", "libx264", "-threads:v", "1"]);
        args.extend(["-pix_fmt", "yuv420p", "-bf", "2", "-c:a", "aac"]);
        let path = self.path(name);
        args.extend(["-movie_timescale", "1000", &path]);
        oracle(&args);
    }

    /// Writes the track headers' enabled flags of `name`, in track order.
    fn enable(&self, name: &str, enabled: &[u8]) {
        let mut bytes = std::fs::read(self.path(name)).unwrap();
        let tracks: Vec<usize> = (0..bytes.len() - 4)
            .filter(|at| &bytes[*at..at + 4] == b"tkhd")
            .collect();
        assert_eq!(tracks.len(), enabled.len());
        for (at, enabled) in tracks.into_iter().zip(enabled) {
            bytes[at + 7] = bytes[at + 7] & !1 | enabled;
        }
        std::fs::write(self.path(name), bytes).unwrap();
    }

    fn oracle(&self, inputs: &[&str], options: &[&str], output: &str) -> Vec<u8> {
        let output = self.path(output);
        let paths: Vec<String> = inputs.iter().map(|name| self.path(name)).collect();
        let mut args = Vec::new();
        for path in &paths {
            args.extend(policy());
            args.extend(["-i", path]);
        }
        args.extend(options);
        args.extend(["-fflags", "+bitexact", &output]);
        oracle(&args);
        std::fs::read(output).unwrap()
    }

    fn native(&self, inputs: &[&str], options: &[&str], output: &str) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_coreav"));
        command.args(["ffmpeg", "-y"]);
        for name in inputs {
            command.args(["-i", &self.path(name)]);
        }
        command
            .args(options)
            .arg(self.path(output))
            .env("COREAV_FFMPEG", test_oracle::require().ffmpeg())
            .env("COREAV_FALLBACK", "/nonexistent/no-whole-command-fallback")
            .env_remove("COREAV_FALLBACK_ACTIVE")
            .env_remove("COREAV_STRICT_SAFE")
            .output()
            .unwrap()
    }

    fn written(&self, inputs: &[&str], options: &[&str], output: &str) -> Vec<u8> {
        let result = self.native(inputs, options, output);
        assert!(
            result.status.success(),
            "{inputs:?} {options:?}: {result:?}"
        );
        std::fs::read(self.path(output)).unwrap()
    }

    fn refused(&self, inputs: &[&str], options: &[&str], why: &str) {
        let output = self.path("refused.mp4");
        std::fs::write(&output, SENTINEL).unwrap();
        let result = self.native(inputs, options, "refused.mp4");
        assert_eq!(result.status.code(), Some(4), "{inputs:?} {options:?}");
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains(why), "{inputs:?} {options:?}: {stderr}");
        assert_eq!(std::fs::read(output).unwrap(), SENTINEL);
    }

    /// The stream of every packet, in file order.
    fn order(&self, name: &str) -> Vec<Value> {
        let document: Value = serde_json::from_str(&self.listing(name)).unwrap();
        let packets = document["packets"].as_array().unwrap().iter();
        packets
            .map(|packet| packet["stream_index"].clone())
            .collect()
    }

    /// Every packet in file order, with its stream, times, size and hash, and
    /// what the file says of its streams and title.
    fn listing(&self, name: &str) -> String {
        let path = self.path(name);
        let listing = Command::new(test_oracle::require().ffprobe())
            .args(["-v", "error"])
            .args(policy())
            .args([
                "-show_entries",
                "packet=stream_index,pts,dts,duration,size,flags,data_hash:\
                 stream=codec_name,width,height,channels,start_pts,duration_ts,nb_frames,\
                 time_base:stream_disposition=default:stream_tags=language:format_tags=title",
                "-show_data_hash",
                "md5",
                "-of",
                "json",
                &path,
            ])
            .output()
            .unwrap();
        assert!(listing.status.success());
        String::from_utf8(listing.stdout).unwrap()
    }
}

#[test]
fn automatic_copies_take_the_streams_the_oracle_takes() {
    let inputs = Inputs::new("copies");
    inputs.make("small.mp4", &["64x48"], &["1"], &[]);
    inputs.make("same.mp4", &["48x64"], &["1"], &[]);
    inputs.make("large.mp4", &["128x96"], &["1"], &[]);
    inputs.make("stereo.mp4", &["64x48"], &["2"], &[]);
    inputs.make("video.mp4", &["96x64"], &[], &[]);
    inputs.make("audio.mp4", &[], &["1"], &[]);
    inputs.make(
        "default.mp4",
        &["128x96", "32x32"],
        &["2", "1"],
        &[
            "-disposition:v:0",
            "0",
            "-disposition:v:1",
            "default",
            "-disposition:a:0",
            "0",
            "-disposition:a:1",
            "default",
        ],
    );
    inputs.make("both.mp4", &["128x96"], &["2"], &[]);
    let clock = ["-movie_timescale", "90000"];
    inputs.make("fine.mp4", &["64x48"], &["1"], &clock);
    for (names, options) in [
        (&["small.mp4", "same.mp4"][..], &COPY[..]),
        (&["fine.mp4", "stereo.mp4"], &COPY),
        (&["fine.mp4", "large.mp4"], &COPY),
        (&["small.mp4", "both.mp4"], &COPY),
        (&["small.mp4", "large.mp4"], &COPY),
        (&["large.mp4", "small.mp4"], &COPY),
        (&["small.mp4", "stereo.mp4"], &COPY),
        (&["video.mp4", "audio.mp4"], &COPY),
        (&["audio.mp4", "video.mp4"], &COPY),
        (&["default.mp4", "small.mp4"], &COPY),
        (&["small.mp4", "default.mp4"], &COPY),
        (&["small.mp4", "same.mp4", "large.mp4"], &COPY),
        (&["small.mp4", "large.mp4"], &["-an", "-c", "copy"]),
        (&["small.mp4", "stereo.mp4"], &["-vn", "-c", "copy"]),
    ] {
        inputs.written(names, options, "native.mp4");
        inputs.oracle(names, options, "oracle.mp4");
        assert_eq!(
            inputs.listing("native.mp4"),
            inputs.listing("oracle.mp4"),
            "{names:?} {options:?}"
        );
    }
}

/// Packets are ordered by decode times moved back by the most negative
/// composition offset of the movie box, in a table of either version.
/// Offsets of fragments do not count, nor are their samples moved.
#[test]
fn copies_with_negative_composition_offsets_keep_the_oracle_packet_order() {
    let inputs = Inputs::new("negative");
    inputs.make("small.mp4", &["64x48"], &["1"], &[]);
    let negative = ["-bf", "2", "-movflags", "negative_cts_offsets"];
    inputs.make("edited.mp4", &["160x96"], &["2"], &negative);
    let negative = [&negative[..], &["-use_editlist", "0"]].concat();
    inputs.make("signed.mp4", &["160x96"], &["2"], &negative);
    let mut bytes = std::fs::read(inputs.path("signed.mp4")).unwrap();
    let table = bytes.windows(4).position(|kind| kind == b"ctts").unwrap();
    assert_eq!(bytes[table + 4], 1);
    bytes[table + 4] = 0;
    std::fs::write(inputs.path("unsigned.mp4"), &bytes).unwrap();
    // The last two entries do not count. They are counted as stored: the
    // third from last holds the same offset as the next one.
    bytes[table + 4] = 1;
    let word = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
    let entries = usize::try_from(word(table + 8)).unwrap();
    let rows = table + 12;
    let samples: u32 = (0..entries).map(|row| word(rows + 8 * row)).sum();
    assert!(entries >= 7);
    for row in 0..entries {
        let count = match row {
            0 => samples + 1 - u32::try_from(entries).unwrap(),
            _ => 1,
        };
        let offset = match entries - row {
            4 => 512i32,
            2 | 3 => -512,
            _ => 0,
        };
        let at = rows + 8 * row;
        bytes[at..at + 4].copy_from_slice(&count.to_be_bytes());
        bytes[at + 4..at + 8].copy_from_slice(&offset.to_be_bytes());
    }
    std::fs::write(inputs.path("equal.mp4"), &bytes).unwrap();
    // Entries of no samples count as entries, here the last two, but their
    // offsets do not, here the third.
    let end = rows + 8 * entries;
    let last = [0u32, 0, 0, 0].map(u32::to_be_bytes).concat();
    let kept = u32::from_be_bytes(bytes[end - 16..end - 12].try_into().unwrap())
        + u32::from_be_bytes(bytes[end - 8..end - 4].try_into().unwrap());
    let first = u32::from_be_bytes(bytes[rows..rows + 4].try_into().unwrap()) + kept;
    bytes[rows..rows + 4].copy_from_slice(&first.to_be_bytes());
    bytes[end - 16..end].copy_from_slice(&last);
    let third = rows + 16;
    assert_eq!(bytes[third..third + 4], 1u32.to_be_bytes());
    bytes[third..third + 4].fill(0);
    bytes[third + 4..third + 8].copy_from_slice(&(-4096i32).to_be_bytes());
    bytes[rows..rows + 4].copy_from_slice(&(first + 1).to_be_bytes());
    std::fs::write(inputs.path("empty.mp4"), bytes).unwrap();
    // All samples in fragments, and the first ones in the movie box.
    for (name, flags) in [
        (
            "fragments.mp4",
            "negative_cts_offsets+frag_keyframe+empty_moov",
        ),
        ("hybrid.mp4", "negative_cts_offsets+frag_keyframe"),
        ("cmaf.mp4", "cmaf"),
        ("dash.mp4", "dash+negative_cts_offsets"),
    ] {
        let options = ["-bf", "2", "-g", "8", "-movflags", flags];
        inputs.make(name, &["160x96"], &["2"], &options);
    }
    let audio_first = ["-map", "0:a", "-map", "0:v", "-c", "copy"];
    let front = ["-c", "copy", "-movflags", "+faststart"];
    for name in [
        "signed.mp4",
        "equal.mp4",
        "empty.mp4",
        "fragments.mp4",
        "hybrid.mp4",
        "cmaf.mp4",
        "dash.mp4",
    ] {
        for (names, options) in [
            (&[name][..], &COPY[..]),
            (&[name], &audio_first),
            (&[name], &front),
            (&[name, "small.mp4"], &COPY),
        ] {
            inputs.written(names, options, "native.mp4");
            inputs.oracle(names, options, "oracle.mp4");
            assert_eq!(
                inputs.order("native.mp4"),
                inputs.order("oracle.mp4"),
                "{names:?} {options:?}"
            );
        }
    }

    let mapped = ["-map", "0:v", "-map", "1:a", "-c", "copy"];
    for name in ["edited.mp4", "signed.mp4", "unsigned.mp4"] {
        for (names, options) in [
            (&[name][..], &COPY[..]),
            (&[name], &audio_first),
            (&[name, "small.mp4"], &mapped),
            (&[name, "small.mp4"], &COPY),
            (&["small.mp4", name], &COPY),
        ] {
            inputs.written(names, options, "native.mp4");
            inputs.oracle(names, options, "oracle.mp4");
            assert_eq!(
                inputs.listing("native.mp4"),
                inputs.listing("oracle.mp4"),
                "{names:?} {options:?}"
            );
        }
    }
}

/// Each file of a join is moved by its own offsets, as FFmpeg moves it.
/// Joins of primed AAC, and joins of a file without samples in the movie box
/// and one with them, are ordered by the stored times.
#[test]
fn joins_with_negative_composition_offsets_move_each_file_by_its_own() {
    let inputs = Inputs::new("joins");
    let negative = ["-bf", "2", "-movflags", "negative_cts_offsets"];
    inputs.make("aac.mp4", &["160x96"], &["2"], &negative);
    let flac = ["-c:a", "flac", "-strict", "-2"];
    let moved = [&negative[..], &flac].concat();
    inputs.make("flac.mp4", &["160x96"], &["2"], &moved);
    let still = [&negative[..2], &flac].concat();
    inputs.make("still.mp4", &["160x96"], &["2"], &still);
    // Offsets half as negative.
    let mut bytes = std::fs::read(inputs.path("flac.mp4")).unwrap();
    let table = bytes.windows(4).position(|kind| kind == b"ctts").unwrap();
    let entries = u32::from_be_bytes(bytes[table + 8..table + 12].try_into().unwrap());
    for entry in 0..usize::try_from(entries).unwrap() {
        let at = table + 16 + 8 * entry;
        let offset = i32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
        if offset < 0 {
            bytes[at..at + 4].copy_from_slice(&(offset / 2).to_be_bytes());
        }
    }
    std::fs::write(inputs.path("half.mp4"), bytes).unwrap();
    // The first samples in the movie box, the others in fragments.
    let flags = ["-movflags", "negative_cts_offsets+frag_keyframe"];
    let hybrid = [&still[..], &["-g", "8"], &flags].concat();
    inputs.make("hybrid.mp4", &["160x96"], &["2"], &hybrid);
    let flags = ["-movflags", "negative_cts_offsets+frag_keyframe+empty_moov"];
    let fragments = [&still[..], &["-g", "8"], &flags].concat();
    inputs.make("fragments.mp4", &["160x96"], &["2"], &fragments);
    let list = inputs.path("list.txt");
    let join = ["-f", "concat", "-safe", "0", "-i", &list, "-c", "copy"];
    let native = inputs.path("native.mp4");
    // The streams of five packets from an index, or the order of FFmpeg.
    for (names, part) in [
        (["flac.mp4", "flac.mp4"], None),
        (["still.mp4", "still.mp4"], None),
        (["still.mp4", "flac.mp4"], None),
        (["half.mp4", "flac.mp4"], None),
        (["hybrid.mp4", "hybrid.mp4"], None),
        (["hybrid.mp4", "flac.mp4"], None),
        (["fragments.mp4", "fragments.mp4"], None),
        (["fragments.mp4", "flac.mp4"], Some((25, [1, 0, 1, 1, 0]))),
        (["aac.mp4", "aac.mp4"], Some((0, [0, 1, 1, 0, 1]))),
    ] {
        let lines = names.map(|name| format!("file '{name}'\n")).concat();
        std::fs::write(&list, lines).unwrap();
        let result = Command::new(env!("CARGO_BIN_EXE_coreav"))
            .args(["ffmpeg", "-y"])
            .args(join)
            .arg(&native)
            .env("COREAV_FALLBACK", "/nonexistent/no-whole-command-fallback")
            .env_remove("COREAV_FALLBACK_ACTIVE")
            .output()
            .unwrap();
        assert!(result.status.success(), "{names:?}: {result:?}");
        let order = inputs.order("native.mp4");
        if let Some((at, streams)) = part {
            assert_eq!(order[at..at + 5], streams, "{names:?}");
        } else {
            oracle(&[&join[..], &[inputs.path("oracle.mp4").as_str()]].concat());
            assert_eq!(order, inputs.order("oracle.mp4"), "{names:?}");
        }
    }
}

/// A video of 12,000,000 one-byte samples, whose output tables pass the
/// writer's limit, in place of the tables of `source`.
fn many_samples(source: &[u8]) -> Vec<u8> {
    const SAMPLES: u32 = 12_000_000;
    let mut file = source.to_vec();
    let mut table = |kind: &[u8; 4], words: &[u32]| {
        let at = file.windows(4).position(|name| name == kind).unwrap() + 4;
        let size = u32::from_be_bytes(file[at - 8..at - 4].try_into().unwrap());
        assert!(usize::try_from(size).unwrap() >= 12 + 4 * words.len());
        for (index, word) in words.iter().enumerate() {
            let at = at + 4 + 4 * index;
            file[at..at + 4].copy_from_slice(&word.to_be_bytes());
        }
    };
    let start = u32::try_from(source.len()).unwrap() + 8;
    table(b"stts", &[1, SAMPLES, 1]);
    table(b"stsz", &[1, SAMPLES]);
    table(b"stsc", &[1, 1, SAMPLES, 1]);
    table(b"stco", &[1, start]);
    file.extend((SAMPLES + 8).to_be_bytes());
    file.extend(b"mdat");
    file.resize(file.len() + usize::try_from(SAMPLES).unwrap(), 0);
    file
}

#[test]
fn an_automatic_copy_above_a_limit_goes_to_the_fallback() {
    let inputs = Inputs::new("limit");
    inputs.make("small.mp4", &["64x48"], &["1"], &[]);
    let options = ["-bf", "0", "-use_editlist", "0"];
    inputs.make("large.mp4", &["160x96"], &["2"], &options);
    let large = many_samples(&std::fs::read(inputs.path("large.mp4")).unwrap());
    std::fs::write(inputs.path("large.mp4"), large).unwrap();
    inputs.refused(&["small.mp4", "large.mp4"], &COPY, "above a limit");
    // Here both streams are of the first input.
    inputs.refused(&["large.mp4", "small.mp4"], &COPY, "above a limit");
    // A copy of one input, which had no other way out, fails.
    let result = inputs.native(&["large.mp4"], &COPY, "failed.mp4");
    assert_eq!(result.status.code(), Some(1), "{result:?}");
}

#[test]
fn copies_mapped_from_one_later_input_keep_the_oracle_packet_order() {
    let inputs = Inputs::new("later");
    inputs.make("first.mp4", &["64x48"], &["1"], &[]);
    inputs.make("later.mp4", &["160x96"], &["2"], &["-bf", "2"]);
    inputs.make("two.mp4", &["160x96"], &["1", "2"], &["-bf", "2"]);
    inputs.make_late("late.mp4", "44100", "0.121");
    inputs.make_late("tick.mp4", "48000", "0.25");
    for (names, maps) in [
        (&["first.mp4", "later.mp4"][..], &["1:v", "1:a"][..]),
        // The audio starts between two of its ticks, and on one.
        (&["first.mp4", "late.mp4"], &["1:v", "1:a"]),
        (&["first.mp4", "first.mp4", "late.mp4"], &["2:a", "2:v"]),
        (&["first.mp4", "tick.mp4"], &["1:v", "1:a"]),
        (&["first.mp4", "later.mp4"], &["1:a", "1:v"]),
        (&["first.mp4", "later.mp4"], &["1:v", "1:v", "1:a"]),
        (&["first.mp4", "later.mp4", "first.mp4"], &["1"]),
        (&["later.mp4", "first.mp4", "two.mp4"], &["2"]),
    ] {
        for flags in [&[][..], &["-movflags", "+faststart"]] {
            let mut options: Vec<&str> = maps.iter().flat_map(|map| ["-map", map]).collect();
            options.extend(["-c", "copy"]);
            options.extend(flags);
            inputs.written(names, &options, "native.mp4");
            inputs.oracle(names, &options, "oracle.mp4");
            assert_eq!(
                inputs.listing("native.mp4"),
                inputs.listing("oracle.mp4"),
                "{names:?} {options:?}"
            );
        }
    }
}

#[test]
fn a_copy_too_large_to_order_is_still_written() {
    let inputs = Inputs::new("unordered");
    inputs.make("small.mp4", &["64x48"], &["1"], &[]);
    let options = ["-bf", "0", "-use_editlist", "0"];
    inputs.make("large.mp4", &["160x96"], &["2"], &options);
    let large = many_samples(&std::fs::read(inputs.path("large.mp4")).unwrap());
    std::fs::write(inputs.path("large.mp4"), large).unwrap();
    let mapped = ["-map", "1:v", "-map", "1:a", "-c", "copy"];
    let written = inputs.written(&["small.mp4", "large.mp4"], &mapped, "native.mp4");
    let at = written.windows(4).position(|name| name == b"stsz").unwrap();
    assert_eq!(written[at + 12..at + 16], 12_000_000u32.to_be_bytes());
}

#[test]
fn encodes_of_the_first_input_match_the_command_with_it_alone() {
    let inputs = Inputs::new("encodes");
    inputs.make("first.mp4", &["64x48"], &["2"], &[]);
    inputs.make("second.mp4", &["48x64"], &["1"], &[]);
    inputs.make("bare.mp4", &["64x48"], &["2"], &[]);
    let mapped = ["-map", "0:v:0", "-map", "0:a:0"];
    for options in [
        vec!["-threads", "1"],
        ENCODE.to_vec(),
        [&ENCODE[..], &mapped].concat(),
        [&ENCODE[..], &["-crf", "30", "-t", "0.2"]].concat(),
        [&ENCODE[..], &["-frames:v", "3"]].concat(),
        vec!["-c:v", "libx264", "-threads", "1", "-c:a", "copy"],
        vec!["-c:v", "libx264", "-threads", "1", "-c:a", "libmp3lame"],
        vec!["-vn", "-c:a", "libmp3lame", "-b:a", "96k"],
        vec!["-an", "-threads", "1"],
        vec!["-vn", "-c:a", "aac", "-b:a", "96k"],
    ] {
        // An audio-only encode of a file with a title is not native.
        let first = if options.contains(&"-vn") {
            "bare.mp4"
        } else {
            "first.mp4"
        };
        let one = [first];
        for several in [
            &[first, "second.mp4"][..],
            &[first, "second.mp4", "second.mp4"],
        ] {
            assert_eq!(
                inputs.oracle(&one, &options, "oracle-one.mp4"),
                inputs.oracle(several, &options, "oracle-several.mp4"),
                "pinned {options:?}"
            );
            assert_eq!(
                inputs.written(&one, &options, "native-one.mp4"),
                inputs.written(several, &options, "native-several.mp4"),
                "native {options:?}"
            );
        }
    }
}

/// An output without an enabled track of a type gets its first one enabled.
#[test]
fn outputs_enable_the_tracks_the_oracle_enables() {
    let inputs = Inputs::new("enabled");
    let sizes = ["96x64", "64x48"];
    for (name, enabled) in [
        ("none.mp4", [0, 0, 0, 0]),
        ("first.mp4", [1, 0, 1, 0]),
        ("last.mp4", [0, 1, 0, 1]),
        ("mixed.mp4", [0, 1, 1, 0]),
    ] {
        inputs.make(name, &sizes, &["1", "2"], &[]);
        inputs.enable(name, &enabled);
    }
    inputs.make("small.mp4", &["48x32"], &["1"], &[]);
    let enabled = |name: &str| -> Vec<Value> {
        let document: Value = serde_json::from_str(&inputs.listing(name)).unwrap();
        let streams = document["streams"].as_array().unwrap().iter();
        streams
            .map(|stream| stream["disposition"]["default"].clone())
            .collect()
    };
    let maps = |maps: &[&'static str], codecs: &[&'static str]| -> Vec<&'static str> {
        let maps = maps.iter().flat_map(|map| ["-map", *map]);
        maps.chain(codecs.iter().copied()).collect()
    };
    for name in ["none.mp4", "first.mp4", "last.mp4", "mixed.mp4"] {
        for (names, options) in [
            (&[name][..], COPY.to_vec()),
            (&[name], maps(&["0"], &COPY)),
            (&[name], maps(&["0:v:0", "0:a:0"], &COPY)),
            (&[name], maps(&["0:a:1", "0:a:0", "0:v:1"], &COPY)),
            (&[name], maps(&["0:v:0", "0:v:0"], &COPY)),
            (&[name, "small.mp4"], COPY.to_vec()),
            (&["small.mp4", name], COPY.to_vec()),
            (&[name, "small.mp4"], maps(&["0:v", "0:a", "1:a"], &COPY)),
            (
                &["small.mp4", name],
                maps(&["1:v:0", "1:v:1", "1:a:0"], &COPY),
            ),
            (
                &["small.mp4", name],
                maps(&["1:v", "0:v", "1:a", "0:a"], &COPY),
            ),
            (&[name], maps(&["0:v:0", "0:a:0"], &ENCODE)),
            (&[name, "small.mp4"], maps(&["0:v:0", "0:a:0"], &ENCODE)),
            (
                &[name],
                maps(&["0:v:0", "0:a:0"], &["-c:v", "copy", "-c:a", "aac"]),
            ),
        ] {
            inputs.written(names, &options, "native.mp4");
            inputs.oracle(names, &options, "oracle.mp4");
            assert_eq!(
                enabled("native.mp4"),
                enabled("oracle.mp4"),
                "{names:?} {options:?}"
            );
            if options == COPY {
                assert_eq!(
                    inputs.listing("native.mp4"),
                    inputs.listing("oracle.mp4"),
                    "{names:?} {options:?}"
                );
            }
        }
    }
}

/// Only `coreav ffmpeg` enables a track, and it keeps the other flags.
#[test]
fn remux_and_transcode_keep_the_flags_of_the_source() {
    let inputs = Inputs::new("kept-flags");
    inputs.make("off.mp4", &["64x48"], &["1"], &[]);
    inputs.enable("off.mp4", &[0, 0]);
    let flags = |bytes: &[u8]| -> Vec<u8> {
        let headers = bytes.windows(8).filter(|w| w.starts_with(b"tkhd"));
        headers.map(|w| w[7]).collect()
    };
    let mut source = std::fs::read(inputs.path("off.mp4")).unwrap();
    for at in 0..source.len() - 8 {
        if source[at..].starts_with(b"tkhd") {
            source[at + 7] |= 4;
        }
    }
    assert_eq!(flags(&source), [6, 6]);
    std::fs::write(inputs.path("off.mp4"), source).unwrap();
    for command in ["remux", "transcode"] {
        let output = inputs.path(&format!("{command}.mp4"));
        let result = Command::new(env!("CARGO_BIN_EXE_coreav"))
            .args([command, &inputs.path("off.mp4"), &output])
            .env("COREAV_FFMPEG", test_oracle::require().ffmpeg())
            .env_remove("COREAV_STRICT_SAFE")
            .output()
            .unwrap();
        assert!(result.status.success(), "{command}: {result:?}");
        assert_eq!(flags(&std::fs::read(output).unwrap()), [6, 6], "{command}");
    }
    let copied = inputs.written(&["off.mp4"], &COPY, "copy.mp4");
    assert_eq!(flags(&copied), [7, 7]);
}

#[test]
fn several_inputs_refuse_what_would_differ() {
    let inputs = Inputs::new("refusals");
    inputs.make("small.mp4", &["64x48"], &["1"], &[]);
    inputs.make("large.mp4", &["128x96"], &["1"], &[]);
    let chapters = inputs.path("chapters.txt");
    std::fs::write(
        &chapters,
        ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=300\ntitle=one\n",
    )
    .unwrap();
    oracle(&[
        "-i",
        &inputs.path("small.mp4"),
        "-i",
        &chapters,
        "-map",
        "0",
        "-map_chapters",
        "1",
        "-c",
        "copy",
        &inputs.path("chapters.mp4"),
    ]);

    inputs.refused(
        &["small.mp4", "large.mp4"],
        &["-c:v", "libx264", "-c:a", "copy"],
        "another input than the first",
    );
    inputs.refused(
        &["small.mp4", "chapters.mp4"],
        &ENCODE,
        "chapters with several inputs",
    );
    // Edits that end before the media does.
    inputs.make("trimmed.mp4", &["160x96"], &["2"], &[]);
    let mut bytes = std::fs::read(inputs.path("trimmed.mp4")).unwrap();
    let edits: Vec<usize> = (0..bytes.len() - 4)
        .filter(|at| &bytes[*at..at + 4] == b"elst")
        .collect();
    assert_eq!(edits.len(), 2);
    for at in edits {
        assert_eq!(bytes[at + 4..at + 12], [0, 0, 0, 0, 0, 0, 0, 1]);
        bytes[at + 12..at + 16].copy_from_slice(&200u32.to_be_bytes());
    }
    std::fs::write(inputs.path("trimmed.mp4"), bytes).unwrap();
    for names in [["small.mp4", "trimmed.mp4"], ["trimmed.mp4", "small.mp4"]] {
        for options in [&COPY[..], &["-vn", "-c", "copy"], &["-an", "-c", "copy"]] {
            inputs.refused(&names, options, "presentation end");
        }
    }

    let before = std::fs::read(inputs.path("large.mp4")).unwrap();
    for options in [&COPY[..], &["-map", "0", "-c:v", "libx264", "-c:a", "aac"]] {
        let result = inputs.native(&["small.mp4", "large.mp4"], options, "large.mp4");
        assert_eq!(result.status.code(), Some(2), "{result:?}");
        assert_eq!(std::fs::read(inputs.path("large.mp4")).unwrap(), before);
    }
}

#[test]
fn copies_from_several_inputs_keep_the_chapters_of_the_first_with_any() {
    let inputs = Inputs::new("chapters");
    inputs.make("none.mp4", &["320x192"], &["2"], &[]);
    let list = |titles: &[(u32, u32, &str)]| {
        let of = |(start, end, title): &(u32, u32, &str)| {
            format!("[CHAPTER]\nTIMEBASE=1/1000\nSTART={start}\nEND={end}\ntitle={title}\n")
        };
        format!(
            ";FFMETADATA1\n{}",
            titles.iter().map(of).collect::<String>()
        )
    };
    let many: Vec<(u32, u32, &str)> = (0..10_001).map(|n| (n, n + 1, "x")).collect();
    for (name, chapters) in [
        ("a.mp4", &[(0, 150, "A1"), (150, 400, "A2")][..]),
        ("b.mp4", &[(0, 250, "B1"), (250, 333, "B2")]),
        ("empty.mp4", &[(0, 0, "zero")]),
        ("many.mp4", &many),
        ("late.mp4", &[(0, 150, "L1"), (150, 400, "L2")]),
    ] {
        let path = inputs.path("chapters.txt");
        std::fs::write(&path, list(chapters)).unwrap();
        let (source, output) = (inputs.path("none.mp4"), inputs.path(name));
        let maps = ["-map", "0", "-map_chapters", "1", "-c", "copy"];
        let maps = [&maps[..], &["-movie_timescale", "1000"]].concat();
        let track_only = ["-movflags", "disable_chpl", &output];
        let late = ["-itsoffset", "0.1", "-i", &source, "-i", &path];
        let written = if name == "late.mp4" {
            // With a Nero list, whose times have to move too.
            [&late, &maps[..], &["-copyts", &output]].concat()
        } else {
            [&["-i", &source, "-i", &path], &maps[..], &track_only].concat()
        };
        oracle(&written);
    }
    let chapters = |name: &str| {
        let shown = Command::new(test_oracle::require().ffprobe())
            .args(["-v", "error", "-show_chapters", "-of", "csv=p=0"])
            .arg(inputs.path(name))
            .output()
            .unwrap();
        assert!(shown.status.success());
        String::from_utf8(shown.stdout).unwrap()
    };
    let nero_list = |name: &str| {
        let bytes = std::fs::read(inputs.path(name)).unwrap();
        let at = bytes.windows(4).position(|w| w == b"chpl")?;
        let size = u32::from_be_bytes(bytes[at - 4..at].try_into().unwrap());
        Some(bytes[at..at + size as usize - 4].to_vec())
    };
    let every = ["-map", "0", "-map", "1", "-c", "copy"];
    let later = ["-map", "1:v", "-map", "1:a", "-c", "copy"];
    let mixed = ["-map", "0:v", "-map", "1:a", "-c", "copy"];
    let first = ["-map", "0:v", "-map", "0:a", "-c", "copy"];
    for (names, titles) in [
        (["none.mp4", "a.mp4"], ["A1", "A2"]),
        (["a.mp4", "none.mp4"], ["A1", "A2"]),
        (["a.mp4", "b.mp4"], ["A1", "A2"]),
        (["b.mp4", "a.mp4"], ["B1", "B2"]),
        (["late.mp4", "none.mp4"], ["L1", "L2"]),
        (["none.mp4", "late.mp4"], ["L1", "L2"]),
    ] {
        for options in [&every[..], &later, &mixed, &first, &COPY] {
            // FFmpeg keeps titles of both chapter tracks.
            if options == every && !names.contains(&"none.mp4") {
                inputs.refused(&names, options, "");
                continue;
            }
            inputs.oracle(&names, options, "theirs.mp4");
            inputs.written(&names, options, "mine.mp4");
            let mine = chapters("mine.mp4");
            assert_eq!(mine, chapters("theirs.mp4"), "{names:?} {options:?}");
            // The list of a first input that starts at 0 is copied as it is.
            if names[0] == "none.mp4" || names[0] == "late.mp4" {
                let list = nero_list("mine.mp4");
                assert!(list.is_some(), "{names:?} {options:?}");
                assert_eq!(list, nero_list("theirs.mp4"), "{names:?} {options:?}");
            }
            for title in titles {
                assert!(mine.contains(title), "{names:?} {options:?}: {mine}");
            }
        }
    }
    // The chapters of the first input that CoreAV does not write are not
    // replaced with those of the second.
    for name in ["empty.mp4", "many.mp4"] {
        inputs.written(&[name, "a.mp4"], &mixed, "mine.mp4");
        assert_eq!(chapters("mine.mp4"), "", "{name}");
    }
}

/// A pipe can be read once, so it is left to the fallback unread.
#[test]
fn several_inputs_leave_a_pipe_to_the_fallback() {
    let inputs = Inputs::new("pipe");
    inputs.make("small.mp4", &["64x48"], &["1"], &[]);
    inputs.make(
        "large.mp4",
        &["128x96"],
        &["1"],
        &["-movflags", "+faststart"],
    );
    let made = Command::new("mkfifo")
        .arg(inputs.path("pipe.mp4"))
        .status()
        .unwrap();
    assert!(made.success());
    let bytes = std::fs::read(inputs.path("large.mp4")).unwrap();
    for (names, files) in [
        (["small.mp4", "pipe.mp4"], ["small.mp4", "large.mp4"]),
        (["pipe.mp4", "small.mp4"], ["large.mp4", "small.mp4"]),
    ] {
        inputs.oracle(&files, &COPY, "oracle.mp4");
        let expected = inputs.listing("oracle.mp4");
        let (pipe, bytes) = (inputs.path("pipe.mp4"), bytes.clone());
        let writer = std::thread::spawn(move || std::fs::write(pipe, bytes));
        let result = Command::new(env!("CARGO_BIN_EXE_coreav"))
            .args(["ffmpeg", "-nostdin", "-y"])
            .args(["-i", &inputs.path(names[0]), "-i", &inputs.path(names[1])])
            .args(COPY)
            .arg(inputs.path("output.mp4"))
            .env("COREAV_FALLBACK", test_oracle::require().ffmpeg())
            .env_remove("COREAV_FALLBACK_ACTIVE")
            .env_remove("COREAV_STRICT_SAFE")
            .output()
            .unwrap();
        assert!(result.status.success(), "{names:?}: {result:?}");
        writer.join().unwrap().unwrap();
        assert_eq!(inputs.listing("output.mp4"), expected, "{names:?}");
    }
}
