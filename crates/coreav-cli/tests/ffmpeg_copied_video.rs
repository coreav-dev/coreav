//! One video stream, copied or encoded, beside one audio stream encoded with aac,
//! against the pinned FFmpeg. The audio sources are lossless, so both
//! programs hand their encoder the same samples.
#![cfg(all(feature = "native-h264", any(target_os = "linux", target_os = "macos")))]
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const SENTINEL: &[u8] = b"preserve the complete destination";
const SHAPE: [&str; 4] = ["-c:v", "copy", "-c:a", "aac"];

struct Files(PathBuf);

impl Drop for Files {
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

/// What a file holds, less the names of the programs that wrote it.
#[derive(Debug, PartialEq)]
struct Listing {
    streams: Vec<Value>,
    format: Value,
    packets: Vec<Value>,
}

impl Files {
    fn new(name: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("copied-video-{name}-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn path(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_owned()
    }

    /// H.264 video with B-frames and FLAC audio, each starting at its delay.
    fn make(&self, name: &str, size: &str, rate: &str, delays: [&str; 2], extra: &[&str]) {
        let video = format!("testsrc2=size={size}:rate=25:duration=0.8");
        let audio = format!("sine=frequency=523:sample_rate={rate}:duration=0.7");
        let path = self.path(name);
        let mut args = Vec::new();
        for (delay, source) in delays.iter().zip([&video, &audio]) {
            args.extend(["-itsoffset", delay, "-f", "lavfi"]);
            args.extend(policy());
            args.extend(["-i", source]);
        }
        args.extend(["-map", "0", "-map", "1", "-c:v", "libx264"]);
        args.extend(["-threads:v", "1", "-pix_fmt", "yuv420p", "-bf", "2"]);
        args.extend(["-c:a", "flac", "-strict", "-2"]);
        args.extend(["-movie_timescale", "1000"]);
        args.extend(extra);
        args.push(&path);
        oracle(&args);
    }

    /// `source` with a cover picture beside its streams.
    fn cover(&self, name: &str, source: &str) {
        let picture = self.path("cover.png");
        let source = self.path(source);
        let path = self.path(name);
        oracle(&[
            "-f",
            "lavfi",
            "-i",
            "color=s=16x16",
            "-frames:v",
            "1",
            &picture,
        ]);
        let mut args = vec!["-i", &source, "-i", &picture, "-map", "0", "-map", "1"];
        args.extend(["-c", "copy", "-strict", "-2"]);
        args.extend(["-disposition:v:1", "attached_pic", &path]);
        oracle(&args);
    }

    /// Copies `source`, with a sample inside a track past the
    /// file's end.
    fn break_track(&self, name: &str, source: &str, track: usize) {
        let mut bytes = std::fs::read(self.path(source)).unwrap();
        let sizes: Vec<usize> = (0..bytes.len() - 4)
            .filter(|at| &bytes[*at..at + 4] == b"stsz")
            .collect();
        assert_eq!(sizes.len(), 2);
        let entries = sizes[track] + 16;
        let count = u32::from_be_bytes(bytes[entries - 4..entries].try_into().unwrap());
        let sample = entries + 4 * (count as usize * 2 / 5);
        bytes[sample..sample + 4].copy_from_slice(&0x0010_0000_u32.to_be_bytes());
        std::fs::write(self.path(name), bytes).unwrap();
    }

    /// Copies `source`, with zeros in place of the first video sample's
    /// coded slice.
    fn blank_picture(&self, name: &str, source: &str) {
        let mut bytes = std::fs::read(self.path(source)).unwrap();
        let table = |kind: &[u8; 4], at: usize| {
            let at = bytes.windows(4).position(|name| name == kind).unwrap() + at;
            u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize
        };
        let (mut unit, end) = (table(b"stco", 12), table(b"stco", 12) + table(b"stsz", 16));
        loop {
            let size = u32::from_be_bytes(bytes[unit..unit + 4].try_into().unwrap()) as usize;
            let next = unit + 4 + size;
            if bytes[unit + 4] & 31 == 5 {
                bytes[unit + 5..next].fill(0);
                break;
            }
            assert!(next < end);
            unit = next;
        }
        std::fs::write(self.path(name), bytes).unwrap();
    }

    /// Copies `source`, with its first edit `ticks` shorter.
    fn shorten_edit(&self, name: &str, source: &str, ticks: u32) {
        let mut bytes = std::fs::read(self.path(source)).unwrap();
        let edit = bytes.windows(4).position(|kind| kind == b"elst").unwrap() + 12;
        let length = u32::from_be_bytes(bytes[edit..edit + 4].try_into().unwrap());
        bytes[edit..edit + 4].copy_from_slice(&(length - ticks).to_be_bytes());
        std::fs::write(self.path(name), bytes).unwrap();
    }

    fn command(&self, inputs: &[&str], options: &[&str], output: &str) -> Command {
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
            .env_remove("COREAV_STRICT_SAFE");
        command
    }

    fn native(&self, inputs: &[&str], options: &[&str], output: &str) -> Output {
        self.command(inputs, options, output).output().unwrap()
    }

    fn listing(&self, name: &str) -> Listing {
        let output = Command::new(test_oracle::require().ffprobe())
            .args(["-v", "error"])
            .args(policy())
            .args(["-show_streams", "-show_format", "-show_packets"])
            .args(["-show_data_hash", "md5", "-of", "json", &self.path(name)])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let mut document: Value = serde_json::from_slice(&output.stdout).unwrap();
        let clean = |object: &mut Value, names: &[&str]| {
            for name in names {
                object.as_object_mut().unwrap().remove(*name);
            }
            if let Some(tags) = object.get_mut("tags").and_then(Value::as_object_mut) {
                tags.remove("encoder");
            }
        };
        let list = |document: &mut Value, name: &str| -> Vec<Value> {
            std::mem::take(document[name].as_array_mut().unwrap())
        };
        let mut streams = list(&mut document, "streams");
        for stream in &mut streams {
            clean(stream, &["bit_rate"]);
        }
        let mut packets = list(&mut document, "packets");
        for packet in &mut packets {
            clean(packet, &["pos"]);
        }
        let mut format = document["format"].take();
        clean(&mut format, &["filename", "size", "bit_rate"]);
        Listing {
            streams,
            format,
            packets,
        }
    }

    /// Both programs' outputs of one command.
    fn both(&self, inputs: &[&str], options: &[&str]) -> [Listing; 2] {
        let result = self.native(inputs, options, "native.mp4");
        assert!(
            result.status.success(),
            "{inputs:?} {options:?}: {result:?}"
        );
        let paths: Vec<String> = inputs.iter().map(|name| self.path(name)).collect();
        let output = self.path("oracle.mp4");
        let mut args = Vec::new();
        for path in &paths {
            args.extend(policy());
            args.extend(["-i", path]);
        }
        args.extend(options);
        args.push(&output);
        oracle(&args);
        [self.listing("native.mp4"), self.listing("oracle.mp4")]
    }

    fn refused(&self, inputs: &[&str], options: &[&str], why: &str) {
        let output = self.path("refused.mp4");
        std::fs::write(&output, SENTINEL).unwrap();
        let before = self.names();
        let result = self.native(inputs, options, "refused.mp4");
        assert_eq!(result.status.code(), Some(4), "{inputs:?} {options:?}");
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains(why), "{inputs:?} {options:?}: {stderr}");
        assert_eq!(std::fs::read(output).unwrap(), SENTINEL);
        assert_eq!(self.names(), before);
    }

    fn names(&self) -> Vec<std::ffi::OsString> {
        let mut names: Vec<_> = std::fs::read_dir(&self.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    }
}

/// `file` with the tag `kind` as QuickTime text in its last track, whose media
/// data comes before `moov`.
fn track_text(file: Vec<u8>, kind: &[u8; 4], text: &str) -> Vec<u8> {
    let length = u16::try_from(text.len()).unwrap().to_be_bytes();
    let text = [&length[..], &[0x55, 0xC4], text.as_bytes()].concat();
    let added = boxed(b"udta", &boxed(kind, &text));
    in_last(file, &[b"moov", b"trak"], &added)
}

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let size = u32::try_from(8 + body.len()).unwrap().to_be_bytes();
    [&size, &kind[..], body].concat()
}

/// `file` with the box `added` at the end of the last of its boxes `parents`,
/// each in the one before it.
fn in_last(mut file: Vec<u8>, parents: &[&[u8; 4]], added: &[u8]) -> Vec<u8> {
    let mut end = 0;
    for parent in parents {
        let at = file.windows(4).rposition(|kind| kind == *parent).unwrap() - 4;
        let size = u32::from_be_bytes(file[at..at + 4].try_into().unwrap());
        end = at + size as usize;
        let grown = size + u32::try_from(added.len()).unwrap();
        file[at..at + 4].copy_from_slice(&grown.to_be_bytes());
    }
    file.splice(end..end, added.iter().copied());
    file
}

fn with<'a>(before: &[&'a str], after: &[&'a str]) -> Vec<&'a str> {
    [before, &SHAPE[..], after].concat()
}

#[test]
fn copied_video_beside_encoded_audio_matches_the_oracle() {
    let files = Files::new("matches");
    let tags = ["-metadata", "title=First", "-metadata:s:a", "language=kor"];
    files.make("first.mp4", "64x48", "48000", ["0", "0"], &tags);
    files.make("second.mp4", "96x64", "44100", ["0", "0"], &[]);
    files.make("late-video.mp4", "64x48", "48000", ["0.4", "0"], &[]);
    files.make(
        "timecode.mp4",
        "64x48",
        "22050",
        ["0", "0"],
        &["-timecode", "01:00:00:00"],
    );
    files.cover("cover.mp4", "first.mp4");
    files.make("moved.mp4", "96x64", "48000", ["0.5", "0.5"], &[]);
    // Audio that ends between two ticks of the first input's movie clock.
    let uneven = ["-af", "atrim=end_sample=30003"];
    files.make("uneven.mp4", "64x48", "44100", ["0", "0"], &uneven);
    let coarse = ["-movie_timescale", "25", "-af", "atrim=end_sample=528"];
    files.make("coarse.mp4", "96x64", "48000", ["0", "0"], &coarse);
    let first = std::fs::read(files.path("first.mp4")).unwrap();
    let album = track_text(first, b"\xa9alb", "Of the audio");
    std::fs::write(files.path("album.mp4"), album).unwrap();
    let clock = ["-movie_timescale", "600"];
    files.make("clock.mp4", "96x64", "48000", ["0", "0"], &clock);
    let whole = files.path("uneven.mp4");
    let mut audio = vec!["-i", &whole, "-vn", "-c", "copy", "-strict", "-2"];
    let fragments = files.path("fragments.m4a");
    audio.extend(["-movflags", "empty_moov+default_base_moof"]);
    audio.extend(["-frag_duration", "170000", "-f", "mp4", &fragments]);
    oracle(&audio);
    let named = ["-metadata:s:a", "handler_name=Commentary"];
    let named = [&named[..], &["-metadata", "title=Film"]].concat();
    files.make("named.mp4", "64x48", "48000", ["0", "0"], &named);
    let one = ["-map", "0:v:0", "-map", "0:a:0"];
    for (inputs, options) in [
        (&["first.mp4"][..], with(&[], &[])),
        (&["first.mp4"], vec!["-c:v", "copy"]),
        (&["first.mp4"], vec!["-c", "copy", "-c:a", "aac"]),
        (
            &["first.mp4"],
            with(&one, &["-b:a", "96k", "-movflags", "+faststart"]),
        ),
        (&["first.mp4"], with(&["-map", "0:a", "-map", "0:v"], &[])),
        (&["named.mp4"], with(&[], &[])),
        (
            &["first.mp4", "named.mp4"],
            with(&["-map", "0:v", "-map", "1:a"], &[]),
        ),
        // MP4 has no place for the album of one track.
        (&["album.mp4"], with(&[], &[])),
        (&["second.mp4"], with(&[], &["-ar", "44100", "-ac", "1"])),
        (&["late-video.mp4"], with(&[], &[])),
        (&["timecode.mp4"], with(&[], &[])),
        (
            &["timecode.mp4"],
            with(&["-map", "0:a", "-map", "0:v"], &[]),
        ),
        // Each input's own start is taken off its streams.
        (&["moved.mp4"], with(&[], &[])),
        (
            &["first.mp4", "moved.mp4"],
            with(&["-map", "1:v", "-map", "0:a"], &[]),
        ),
        (
            &["first.mp4", "moved.mp4"],
            with(&["-map", "1:v", "-map", "1:a"], &[]),
        ),
        (&["cover.mp4"], with(&[], &[])),
        (&["uneven.mp4"], with(&[], &[])),
        (&["coarse.mp4"], with(&[], &[])),
        (
            &["coarse.mp4", "uneven.mp4"],
            with(&["-map", "0:v", "-map", "1:a"], &[]),
        ),
        (
            &["uneven.mp4", "first.mp4"],
            with(&["-map", "1:v", "-map", "0:a"], &[]),
        ),
        // The audio of a later input can be in fragments.
        (
            &["first.mp4", "fragments.m4a"],
            with(&["-map", "0:v", "-map", "1:a"], &[]),
        ),
        (&["first.mp4", "first.mp4"], with(&[], &[])),
        // Neither movie clock is a multiple of the other.
        (&["first.mp4", "clock.mp4"], with(&[], &[])),
        (
            &["clock.mp4", "first.mp4"],
            with(&["-map", "1:v", "-map", "0:a"], &[]),
        ),
        // The larger video is the second input's, the audio the first's.
        (&["first.mp4", "second.mp4"], with(&[], &[])),
        (&["first.mp4", "second.mp4"], with(&one, &[])),
        (
            &["first.mp4", "second.mp4"],
            with(&["-map", "0:v:0", "-map", "1:a:0"], &[]),
        ),
        (
            &["second.mp4", "late-video.mp4", "first.mp4"],
            with(&["-map", "1:v:0", "-map", "2:a:0"], &["-b:a", "64k"]),
        ),
    ] {
        let [native, pinned] = files.both(inputs, &options);
        assert_eq!(native, pinned, "{inputs:?} {options:?}");
    }
}

/// Without the first video packet's bytes, where the encoder names its options,
/// and the parameter sets: the two programs do not give it the same options.
fn without_encoder_options(mut listing: Listing) -> Listing {
    let video = |stream: &Value| stream["codec_type"] == "video";
    let index = listing.streams.iter().position(video).unwrap();
    let stream = listing.streams[index].as_object_mut().unwrap();
    for name in [
        "extradata_size",
        "extradata_hash",
        "level",
        "mime_codec_string",
    ] {
        stream.remove(name);
    }
    let first = listing
        .packets
        .iter_mut()
        .find(|packet| packet["stream_index"] == index)
        .unwrap();
    first["size"].take();
    first["data_hash"].take();
    listing
}

#[test]
fn encoded_video_beside_the_audio_of_another_input_matches_the_oracle() {
    let files = Files::new("encodes");
    let tags = ["-metadata", "title=First", "-metadata:s:a", "language=kor"];
    files.make("first.mp4", "64x48", "48000", ["0", "0"], &tags);
    let tags = ["-metadata", "title=Second", "-metadata:s:v", "language=fra"];
    files.make("second.mp4", "128x96", "44100", ["0", "0"], &tags);
    let clock = ["-movie_timescale", "600"];
    files.make("clock.mp4", "128x96", "48000", ["0", "0"], &clock);
    files.make("moved.mp4", "64x48", "48000", ["0.48", "0.48"], &[]);
    files.cover("cover.mp4", "second.mp4");
    let timecode = ["-timecode", "01:00:00:00"];
    files.make("timecode.mp4", "64x48", "48000", ["0", "0"], &timecode);
    let (second, turned) = (files.path("second.mp4"), files.path("turned.mp4"));
    let turn = ["-map", "0:a", "-map", "0:v", "-c", "copy", "-strict", "-2"];
    oracle(&[&["-i", second.as_str()], &turn[..], &[turned.as_str()]].concat());
    let first = std::fs::read(files.path("first.mp4")).unwrap();
    let album = track_text(first, b"\xa9alb", "Of the audio");
    std::fs::write(files.path("album.mp4"), album).unwrap();
    let encode = ["-c:v", "libx264", "-c:a", "aac", "-threads", "1"];
    let maps = |maps: [&'static str; 2], options: &[&'static str]| {
        [&["-map", maps[0], "-map", maps[1]], &encode[..], options].concat()
    };
    for (inputs, options) in [
        // The larger video is the second input's, the audio the first's.
        (&["first.mp4", "second.mp4"][..], vec!["-threads", "1"]),
        (&["first.mp4", "second.mp4"], encode.to_vec()),
        (&["first.mp4", "second.mp4"], maps(["0:v", "1:a"], &[])),
        (&["first.mp4", "second.mp4"], maps(["1:a", "0:v"], &[])),
        (&["first.mp4", "second.mp4"], maps(["1:v", "1:a"], &[])),
        (&["first.mp4", "clock.mp4"], maps(["1:v", "0:a"], &[])),
        (&["clock.mp4", "second.mp4"], maps(["0:v", "1:a"], &[])),
        (&["first.mp4", "cover.mp4"], maps(["1:v:0", "0:a"], &[])),
        (&["cover.mp4", "first.mp4"], maps(["0:v:0", "1:a"], &[])),
        (&["first.mp4", "moved.mp4"], maps(["0:v", "1:a"], &[])),
        (&["first.mp4", "turned.mp4"], maps(["1:v", "0:a"], &[])),
        (&["second.mp4", "album.mp4"], maps(["0:v", "1:a"], &[])),
        (&["timecode.mp4", "second.mp4"], maps(["1:v", "0:a"], &[])),
        (
            &["first.mp4", "moved.mp4"],
            maps(["1:v", "1:a"], &["-fps_mode", "passthrough"]),
        ),
        (
            &["moved.mp4", "first.mp4", "second.mp4"],
            maps(["2:v", "1:a"], &["-crf", "30", "-b:a", "64k"]),
        ),
        (
            &["first.mp4", "second.mp4"],
            maps(["0:v", "1:a"], &["-preset", "veryfast"]),
        ),
        (
            &["first.mp4", "second.mp4"],
            maps(["0:v", "1:a"], &["-pix_fmt", "yuv420p", "-strict", "-2"]),
        ),
        (
            &["first.mp4", "second.mp4"],
            maps(["0:v", "1:a"], &["-vf", "crop=32:32:0:0", "-ar", "44100"]),
        ),
    ] {
        let [native, pinned] = files.both(inputs, &options).map(without_encoder_options);
        assert_eq!(native, pinned, "{inputs:?} {options:?}");
    }
    // The two programs' averages differ; the video is the one written alone.
    let video = |inputs: &[&str], audio: &str| {
        let options = [&["-map", "0:v", "-map", audio, "-b:v", "200k"], &encode[..]].concat();
        let result = files.native(inputs, &options, "native.mp4");
        assert!(result.status.success(), "{inputs:?}: {result:?}");
        let mut listing = files.listing("native.mp4");
        listing.packets.retain(|packet| packet["stream_index"] == 0);
        (listing.streams.swap_remove(0), listing.packets)
    };
    // An edit can end the last frame early.
    files.shorten_edit("short.mp4", "first.mp4", 30);
    for name in ["first.mp4", "short.mp4"] {
        assert_eq!(
            video(&[name, "second.mp4"], "1:a"),
            video(&[name], "0:a"),
            "{name}"
        );
    }
    let left = |name: &std::ffi::OsString| name.to_string_lossy().contains("-video");
    assert!(!files.names().iter().any(left));
}

#[test]
fn encoded_video_beside_the_audio_of_another_input_refuses_what_would_differ() {
    let files = Files::new("encode-refusals");
    files.make("plain.mp4", "64x48", "48000", ["0", "0"], &[]);
    files.make("late.mp4", "64x48", "48000", ["0.4", "0"], &[]);
    let timecode = ["-timecode", "01:00:00:00"];
    files.make("timecode.mp4", "64x48", "48000", ["0", "0"], &timecode);
    let tag = ["-metadata", "timecode=01:00:00:00", "-write_tmcd", "0"];
    let tag = [&tag[..], &["-movflags", "use_metadata_tags"]].concat();
    files.make("tagged.mp4", "64x48", "48000", ["0", "0"], &tag);
    let fragments = ["-movflags", "frag_keyframe+empty_moov"];
    files.make("fragments.mp4", "64x48", "48000", ["0", "0"], &fragments);
    let clash = ["-movie_timescale", "2147483647"];
    files.make("clash.mp4", "64x48", "48000", ["0", "0"], &clash);
    let uneven = ["-vf", "select=not(eq(n\\,5))", "-fps_mode", "passthrough"];
    files.make("uneven.mp4", "64x48", "48000", ["0", "0"], &uneven);
    files.break_track("bad-video.mp4", "plain.mp4", 0);
    files.break_track("bad-audio.mp4", "plain.mp4", 1);
    files.blank_picture("blank.mp4", "plain.mp4");
    let encode = ["-c:v", "libx264", "-c:a", "aac"];
    let first = [&["-map", "0:v", "-map", "1:a"], &encode[..]].concat();
    let second = [&["-map", "1:v", "-map", "0:a"], &encode[..]].concat();
    let and = |options: &[&'static str]| [&first[..], options].concat();
    for (inputs, options, why) in [
        (["late.mp4", "plain.mp4"], first.clone(), "start at time 0"),
        (["plain.mp4", "late.mp4"], second.clone(), "start at time 0"),
        (["timecode.mp4", "plain.mp4"], first.clone(), "timecode"),
        (["plain.mp4", "timecode.mp4"], second.clone(), "timecode"),
        // The output would carry the first input's timecode.
        (["tagged.mp4", "plain.mp4"], second.clone(), "timecode"),
        (["uneven.mp4", "plain.mp4"], first.clone(), "evenly spaced"),
        (["fragments.mp4", "plain.mp4"], second.clone(), "fragmented"),
        (["plain.mp4", "clash.mp4"], second.clone(), "above 31 bits"),
        (
            ["plain.mp4", "bad-video.mp4"],
            second.clone(),
            "a source that",
        ),
        (["plain.mp4", "blank.mp4"], second, "decoding"),
        (
            ["plain.mp4", "bad-audio.mp4"],
            first.clone(),
            "could not be read",
        ),
        (["plain.mp4", "late.mp4"], and(&["-t", "0.2"]), "trimming"),
        (
            ["plain.mp4", "late.mp4"],
            and(&["-frames:v", "3"]),
            "trimming",
        ),
        (["plain.mp4", "late.mp4"], and(&["-ss", "0.2"]), "trimming"),
        (["plain.mp4", "late.mp4"], and(&["-ar", "44100"]), "-ar"),
        (["plain.mp4", "late.mp4"], and(&["-crf", "99"]), "-crf"),
        (
            ["plain.mp4", "late.mp4"],
            and(&["-map_metadata", "-1"]),
            "-map_metadata",
        ),
    ] {
        files.refused(&inputs, &options, why);
    }
    let before = files.names();
    let mut strict = files.command(&["plain.mp4", "late.mp4"], &first, "refused.mp4");
    let result = strict.env("COREAV_STRICT_SAFE", "1").output().unwrap();
    assert_eq!(result.status.code(), Some(4), "{result:?}");
    assert!(result.stdout.is_empty());
    assert_eq!(std::fs::read(files.path("refused.mp4")).unwrap(), SENTINEL);
    assert_eq!(files.names(), before);
}

/// FFmpeg presents the encoder's delay as sound before audio that starts
/// late, and so states an earlier start. CoreAV keeps the source's start
/// (`docs/design/transcode.md`).
#[test]
fn late_audio_beside_copied_video_starts_at_its_own_time() {
    let files = Files::new("late");
    files.make("late.mp4", "64x48", "48000", ["0", "0.4"], &[]);
    files.make("third.mp4", "64x48", "48000", ["0", "0.333"], &[]);
    // Movie clocks with no tick at the start of the audio.
    for clock in ["1", "2", "3", "24"] {
        let options = ["-an", "-t", "1", "-bf", "0", "-movie_timescale", clock];
        let picture = format!("clock-{clock}.mp4");
        oracle(
            &[
                &[
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=96x64:rate=25:duration=1",
                ],
                &["-c:v", "libx264", "-pix_fmt", "yuv420p"],
                &options[..],
                &[files.path(&picture).as_str()],
            ]
            .concat(),
        );
    }
    let maps = with(&["-map", "0:v", "-map", "1:a"], &[]);
    for (inputs, options, at) in [
        (&["late.mp4"][..], SHAPE.to_vec(), 19_200),
        (&["third.mp4"], SHAPE.to_vec(), 15_984),
        (&["clock-1.mp4", "late.mp4"], maps.clone(), 19_200),
        (&["clock-2.mp4", "late.mp4"], maps.clone(), 19_200),
        (&["clock-3.mp4", "late.mp4"], maps.clone(), 19_200),
        (&["clock-24.mp4", "third.mp4"], maps, 15_984),
    ] {
        starts_late(&files, inputs, &options, at);
    }
}

fn starts_late(files: &Files, inputs: &[&str], options: &[&str], at: i64) {
    let [native, pinned] = files.both(inputs, options);
    let audio = |listing: &Listing, name: &str| listing.streams[1][name].as_i64().unwrap();
    assert_eq!(audio(&native, "start_pts"), at, "{inputs:?}");
    assert_eq!(audio(&pinned, "start_pts"), at - 1_024, "{inputs:?}");
    assert_eq!(
        audio(&native, "duration_ts"),
        audio(&pinned, "duration_ts"),
        "{inputs:?}"
    );
    assert_eq!(native.streams[0], pinned.streams[0]);
    // The coded packets and their times are FFmpeg's.
    let packets = |listing: &Listing| -> Vec<[Value; 5]> {
        let field = |packet: &Value, name: &str| packet[name].clone();
        listing
            .packets
            .iter()
            .map(|packet| {
                ["stream_index", "pts", "dts", "duration", "data_hash"]
                    .map(|name| field(packet, name))
            })
            .collect()
    };
    assert_eq!(packets(&native), packets(&pinned));
}

#[test]
fn damaged_audio_beside_copied_video_reaches_the_fallback() {
    let files = Files::new("fallback");
    files.make("plain.mp4", "64x48", "48000", ["0", "0"], &[]);
    files.break_track("bad-audio.mp4", "plain.mp4", 1);
    let options = with(&["-map", "0:v", "-map", "1:a"], &[]);
    let result = files
        .command(&["plain.mp4", "bad-audio.mp4"], &options, "native.mp4")
        .env("COREAV_FALLBACK", test_oracle::require().ffmpeg())
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains("instead"), "{stderr}");
    assert_eq!(files.listing("native.mp4").streams.len(), 2);
}

/// Scale factors 2^25 times too loud are valid AAC. With the samples as they
/// are, the encoder runs without end.
#[cfg(feature = "aac")]
#[test]
fn loud_audio_does_not_stop_the_aac_encoder() {
    let files = Files::new("loud");
    let path = files.path("loud.mp4");
    let noise = "anoisesrc=sample_rate=48000:amplitude=0.01:duration=0.7:seed=1";
    let mut args = Vec::new();
    for source in ["testsrc2=size=64x48:rate=25:duration=0.8", noise] {
        args.extend(["-f", "lavfi"]);
        args.extend(policy());
        args.extend(["-i", source]);
    }
    args.extend(["-c:v", "libx264", "-pix_fmt", "yuv420p"]);
    args.extend(["-c:a", "aac", "-ac", "1", "-b:a", "288k", &path]);
    oracle(&args);
    let packets = Command::new(test_oracle::require().ffprobe())
        .args(["-v", "error", "-select_streams", "a"])
        .args(["-show_entries", "packet=pos", "-of", "csv=p=0", &path])
        .output()
        .unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    let mut raised = 0;
    for at in String::from_utf8(packets.stdout).unwrap().lines() {
        let at: usize = at.trim_end_matches(',').parse().unwrap();
        // A single channel element: 3 bits of 0, a 4-bit tag, global_gain.
        if bytes[at] >> 5 == 0 {
            let head = u16::from_be_bytes([bytes[at], bytes[at + 1]]);
            let gain = (head >> 1 & 255) + 100;
            assert!(gain < 256);
            let head = head & !(255 << 1) | gain << 1;
            bytes[at..at + 2].copy_from_slice(&head.to_be_bytes());
            raised += 1;
        }
    }
    assert!(raised > 30);
    std::fs::write(&path, bytes).unwrap();
    for options in [&SHAPE[..], &["-vn", "-c:a", "aac"]] {
        let mut command = files.command(&["loud.mp4"], options, "native.mp4");
        let mut child = command.spawn().unwrap();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() > end {
                // The encoder first: alone, it would run on.
                let _ = Command::new("pkill")
                    .args(["-KILL", "-P", &child.id().to_string()])
                    .status();
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("{options:?} still runs");
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        assert!(status.success(), "{options:?}: {status:?}");
        let listing = files.listing("native.mp4");
        assert_eq!(listing.streams.last().unwrap()["codec_name"], "aac");
    }
}

/// FFmpeg reads a movie timescale above 2^31 - 1 as negative. The audio's
/// edit, a video without an edit and a video's delay can each raise it.
#[test]
fn copied_video_beside_encoded_audio_keeps_a_movie_timescale_ffmpeg_reads() {
    let files = Files::new("timescale");
    let uneven = ["-af", "atrim=end_sample=30003"];
    files.make("uneven.mp4", "64x48", "44100", ["0", "0"], &uneven);
    files.make("even.mp4", "64x48", "48000", ["0", "0"], &[]);
    files.make("late.mp4", "64x48", "44100", ["0", "0.4"], &[]);
    let wide = ["-an", "-bf", "0", "-movie_timescale", "90001"];
    files.make("wide.mp4", "96x64", "48000", ["0", "0"], &wide);
    for scale in ["4801", "5003", "2200001"] {
        let options = ["-an", "-use_editlist", "0"];
        let options = [&options[..], &["-video_track_timescale", scale]].concat();
        let name = format!("unedited-{scale}.mp4");
        files.make(&name, "96x64", "48000", ["0", "0"], &options);
    }
    let options = ["-video_track_timescale", "5003"];
    files.make("delayed.mp4", "96x64", "48000", ["0.7", "0.5"], &options);
    let maps = with(&["-map", "0:v", "-map", "1:a"], &[]);
    for inputs in [
        ["wide.mp4", "late.mp4"],
        ["unedited-5003.mp4", "uneven.mp4"],
        ["unedited-2200001.mp4", "even.mp4"],
        ["delayed.mp4", "uneven.mp4"],
    ] {
        files.refused(&inputs, &maps, "a movie timescale above 31 bits");
    }
    for inputs in [
        ["unedited-4801.mp4", "uneven.mp4"],
        ["unedited-5003.mp4", "even.mp4"],
        ["delayed.mp4", "even.mp4"],
    ] {
        // FFmpeg refines a video timescale below 10,000, so only the audio
        // is the same.
        let [native, pinned] = files.both(&inputs, &maps);
        assert_eq!(native.streams[1], pinned.streams[1], "{inputs:?}");
    }
    // A plain copy is not limited.
    let copy = ["-c", "copy"];
    let result = files.native(&["unedited-2200001.mp4"], &copy, "copy.mp4");
    assert!(result.status.success(), "{result:?}");
}

#[test]
fn a_copy_of_unequal_clocks_keeps_a_movie_timescale_ffmpeg_reads() {
    let files = Files::new("clocks");
    let fine = ["-movie_timescale", "24000000"];
    files.make("fine.mp4", "64x48", "48000", ["0", "0"], &fine);
    files.make("late.mp4", "64x48", "44100", ["0.5", "0.613"], &[]);
    files.make("even.mp4", "64x48", "48000", ["0", "0"], &[]);
    let copy = ["-map", "0:v", "-map", "1:a", "-c", "copy"];
    let why = "a movie timescale above 31 bits";
    files.refused(&["fine.mp4", "late.mp4"], &copy, why);
    let [native, pinned] = files.both(&["fine.mp4", "even.mp4"], &copy);
    assert_eq!(native, pinned);
}

/// The edit of a fragmented file lasts to its end, which is where the last
/// frame ends that is shown, not the last one that is decoded.
#[test]
fn a_copy_of_fragments_with_b_frames_shows_the_last_pictures() {
    let files = Files::new("fragments");
    let fragments = ["-movflags", "+frag_keyframe+empty_moov+delay_moov"];
    files.make("in.mp4", "64x48", "48000", ["0", "0"], &fragments);
    let shown = |name: &str| {
        let output = Command::new(test_oracle::require().ffmpeg())
            .args(["-v", "error", "-i", &files.path(name), "-map", "0:v"])
            .args(["-fps_mode", "passthrough", "-f", "framemd5", "-"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        output.stdout
    };
    let [native, pinned] = files.both(&["in.mp4"], &["-an", "-c", "copy"]);
    assert_eq!(native.streams[0]["nb_frames"], "20");
    assert_eq!(native, pinned);
    assert!(shown("native.mp4") == shown("oracle.mp4"));
}

/// Without fragments, the edit lasts to the latest end of a frame, as
/// FFmpeg's does, also where a pause makes that a frame before the last.
#[test]
fn a_copy_of_uneven_frames_without_an_edit_list_ends_as_ffmpegs() {
    let files = Files::new("uneven");
    let [whole, plain] = ["whole.mp4", "plain.mp4"].map(|name| files.path(name));
    let uneven = "setpts=PTS+if(gte(N\\,15)\\,20\\,0)";
    let mut args = vec!["-f", "lavfi", "-i", "testsrc2=size=64x48:rate=10"];
    args.extend(["-vf", uneven, "-fps_mode", "passthrough", "-frames:v", "20"]);
    args.extend([
        "-c:v",
        "libx264",
        "-threads:v",
        "1",
        "-g",
        "100",
        "-bf",
        "2",
    ]);
    args.extend(["-x264-params", "b-adapt=0", &whole]);
    oracle(&args);
    oracle(&["-i", &whole, "-c", "copy", "-use_editlist", "0", &plain]);
    let edit = |name: &str| {
        let bytes = std::fs::read(files.path(name)).unwrap();
        let word = |kind: &[u8; 4], at: usize| {
            let at = bytes.windows(4).position(|name| name == kind).unwrap() + at;
            u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap())
        };
        let ticks = u64::from(word(b"mvhd", 16));
        assert_eq!(word(b"elst", 8), 1, "{name}");
        u64::from(word(b"elst", 12)) * 1_000 / ticks
    };
    files.both(&["plain.mp4"], &["-c", "copy"]);
    assert_eq!([edit("native.mp4"), edit("oracle.mp4")], [5_900; 2]);
}

#[cfg(unix)]
#[test]
fn an_encoder_failure_beside_copied_video_reaches_the_fallback() {
    use std::os::unix::fs::PermissionsExt;
    let files = Files::new("encoder");
    files.make("plain.mp4", "64x48", "44100", ["0", "0"], &[]);
    // Encodes the 48 kHz trial, then fails on the source's audio.
    let program = files.path("encoder");
    let real = test_oracle::require().ffmpeg();
    let script = format!(
        "#!/bin/sh\ncase \"$*\" in *44100*) exit 1;; esac\nexec '{}' \"$@\"\n",
        Path::new(real).display()
    );
    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(files.path("out.mp4"), SENTINEL).unwrap();
    let mut command = files.command(&["plain.mp4"], &SHAPE, "out.mp4");
    let result = command.env("COREAV_FFMPEG", &program).output().unwrap();
    assert_eq!(result.status.code(), Some(4), "{result:?}");
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains("a stream the encoder fails on"), "{stderr}");
    assert_eq!(std::fs::read(files.path("out.mp4")).unwrap(), SENTINEL);

    // Clocks without a common one are found before the first encode.
    let clash = ["-movie_timescale", "2147483647"];
    files.make("clash.mp4", "64x48", "44100", ["0", "0"], &clash);
    let encode = [
        "-map", "1:v", "-map", "0:a", "-c:v", "libx264", "-c:a", "aac",
    ];
    let mut command = files.command(&["plain.mp4", "clash.mp4"], &encode, "out.mp4");
    let result = command.env("COREAV_FFMPEG", &program).output().unwrap();
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains("above 31 bits"), "{stderr}");

    // So is a clock that the encoded audio raises, before the video's encode.
    let script = format!(
        "#!/bin/sh\ncase \"$*\" in *libx264*) exit 1;; esac\nexec '{}' \"$@\"\n",
        Path::new(real).display()
    );
    std::fs::write(&program, script).unwrap();
    let fine = ["-movie_timescale", "24000000"];
    files.make("fine.mp4", "64x48", "48000", ["0", "0"], &fine);
    let uneven = ["-af", "atrim=end_sample=30003"];
    files.make("uneven.mp4", "64x48", "44100", ["0", "0"], &uneven);
    let encode = [
        "-map", "0:v", "-map", "1:a", "-c:v", "libx264", "-c:a", "aac",
    ];
    for (first, why) in [
        ("plain.mp4", "a stream the encoder fails on"),
        ("fine.mp4", "above 31 bits"),
    ] {
        let mut command = files.command(&[first, "uneven.mp4"], &encode, "out.mp4");
        command.env("COREAV_FFMPEG", &program);
        command
            .env_remove("COREAV_X264")
            .env("PATH", "/usr/bin:/bin");
        let result = command.output().unwrap();
        assert_eq!(result.status.code(), Some(4), "{first}: {result:?}");
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains(why), "{first}: {stderr}");
    }
}

#[test]
fn copied_video_beside_encoded_audio_keeps_the_chapters() {
    let files = Files::new("chapters");
    files.make("plain.mp4", "64x48", "48000", ["0", "0"], &[]);
    let chapters = files.path("chapters.txt");
    std::fs::write(
        &chapters,
        ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=300\ntitle=one\n",
    )
    .unwrap();
    oracle(&[
        "-i",
        &files.path("plain.mp4"),
        "-i",
        &chapters,
        "-map",
        "0",
        "-map_chapters",
        "1",
        "-c",
        "copy",
        "-strict",
        "-2",
        &files.path("chapters.mp4"),
    ]);

    for inputs in [&["chapters.mp4"][..], &["plain.mp4", "chapters.mp4"]] {
        let [native, expected] = files.both(inputs, &SHAPE).map(|mut listing| {
            assert_eq!(listing.streams.len(), 3, "{inputs:?}");
            let track = listing.streams[2].as_object_mut().unwrap();
            // The text style and the language of the chapter track.
            track.remove("extradata_size");
            track.remove("extradata_hash");
            track["tags"].as_object_mut().unwrap().remove("language");
            listing
        });
        assert_eq!(native, expected, "{inputs:?}");
    }
}

/// The tags of a file over 16 MiB, and a track name that `ffprobe` can't read
/// back, are left out with a warning.
#[test]
fn copied_video_beside_encoded_audio_warns_of_tags_it_leaves_out() {
    let files = Files::new("left-out");
    let name = format!("title={}", "n".repeat(28_270));
    let name = ["-metadata:s:a", &name, "-metadata", "title=Film"];
    files.make("name.mp4", "64x48", "48000", ["0", "0"], &name);
    files.make("plain.mp4", "64x48", "48000", ["0", "0"], &[]);
    for (output, lyrics) in [("long.mp4", 2 << 20), ("huge.mp4", 17 << 20)] {
        let tags = files.path("tags.txt");
        let text = format!(";FFMETADATA1\ntitle=Film\nlyrics={}\n", "l".repeat(lyrics));
        std::fs::write(&tags, text).unwrap();
        let (source, output) = (files.path("plain.mp4"), files.path(output));
        let mut args = vec!["-i", &source, "-i", &tags, "-map", "0"];
        args.extend(["-map_metadata", "1", "-c", "copy", "-strict", "-2", &output]);
        oracle(&args);
    }
    let other = with(&["-map", "0:v", "-map", "1:a"], &[]);
    let alone = vec!["-vn", "-c:a", "aac"];
    let first = vec!["-map", "0:a", "-c:a", "aac"];
    // A name in a box that the reader leaves out for its size.
    let tags = files.path("tags.txt");
    let text = format!(";FFMETADATA1\n[STREAM]\ntitle={}\n", "n".repeat(5 << 18));
    std::fs::write(&tags, text).unwrap();
    let (source, output) = (files.path("plain.mp4"), files.path("unread.mp4"));
    let mut args = vec!["-i", &source, "-i", &tags, "-map", "0"];
    args.extend(["-map_metadata:s:a", "1:s:0", "-metadata", "title=Film"]);
    args.extend(["-c", "copy", "-strict", "-2", &output]);
    oracle(&args);
    for (inputs, options, title, warned) in [
        (&["huge.mp4"][..], alone, Some("Film"), true),
        (&["long.mp4", "plain.mp4"], first, Some("Film"), false),
        (&["unread.mp4"], with(&[], &[]), Some("Film"), true),
        (&["plain.mp4", "unread.mp4"], other.clone(), None, true),
        (&["long.mp4"], with(&[], &[]), Some("Film"), false),
        (&["huge.mp4"], with(&[], &[]), None, true),
        (&["name.mp4"], with(&[], &[]), Some("Film"), true),
        // The file's tags are those of the first input.
        (&["plain.mp4", "huge.mp4"], other.clone(), None, false),
        (&["plain.mp4", "name.mp4"], other, None, true),
    ] {
        let result = files.native(inputs, &options, "out.mp4");
        let said = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "{inputs:?}: {said}");
        let found = said.matches("some tags are not in the output").count();
        assert_eq!(found, usize::from(warned), "{inputs:?}: {said}");
        let listing = files.listing("out.mp4");
        assert_eq!(
            listing.format["tags"]["title"].as_str(),
            title,
            "{inputs:?}"
        );
        let audio = listing.streams.last().unwrap();
        assert_eq!(audio["tags"].get("name"), None, "{inputs:?}");
    }
    // A chapter title counts as well.
    let chapter = "[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=300\ntitle=Caf~\n";
    std::fs::write(&tags, format!(";FFMETADATA1\n{chapter}")).unwrap();
    let output = files.path("changed.mp4");
    let mut args = vec!["-i", &source, "-i", &tags, "-map", "0"];
    args.extend(["-map_chapters", "1", "-metadata:s:a", "title=My Caf~"]);
    args.extend([
        "-metadata:s:v",
        "title=My other Caf~",
        "-c",
        "copy",
        "-strict",
        "-2",
        &output,
    ]);
    oracle(&args);
    let mut bytes = std::fs::read(&output).unwrap();
    while let Some(at) = bytes.windows(4).position(|text| text == b"Caf~") {
        bytes[at + 3] = 0xe9;
    }
    std::fs::write(&output, bytes).unwrap();
    let result = files.native(&["changed.mp4"], &SHAPE, "out.mp4");
    let said = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{said}");
    assert!(said.contains("2 texts have the character U+FFFD"), "{said}");
    // The character itself is UTF-8.
    let output = files.path("literal.mp4");
    let mut args = vec!["-i", &source, "-map", "0", "-metadata:s:a"];
    args.extend(["title=A \u{fffd}", "-c", "copy", "-strict", "-2", &output]);
    oracle(&args);
    let result = files.native(&["literal.mp4"], &SHAPE, "out.mp4");
    assert!(result.status.success(), "{result:?}");
    assert!(result.stderr.is_empty(), "{result:?}");
    // MP4 output has no place for Adobe's XMP, or for what another track says.
    let plain = std::fs::read(&source).unwrap();
    let xmp = boxed(b"udta", &boxed(b"XMP_", &vec![b' '; 3 << 19]));
    std::fs::write(files.path("xmp.mp4"), in_last(plain, &[b"moov"], &xmp)).unwrap();
    let name = format!(";FFMETADATA1\n[STREAM]\ntitle={}\n", "n".repeat(5 << 18));
    std::fs::write(&tags, name).unwrap();
    let output = files.path("picture.mp4");
    let mut args = vec!["-i", &source, "-i", &tags, "-map", "0"];
    args.extend(["-map_metadata:s:v", "1:s:0", "-c", "copy", "-strict", "-2"]);
    args.push(&output);
    oracle(&args);
    for input in ["xmp.mp4", "picture.mp4"] {
        let result = files.native(&[input], &["-vn", "-c:a", "aac"], "out.mp4");
        assert!(result.status.success(), "{input}: {result:?}");
        assert!(result.stderr.is_empty(), "{input}: {result:?}");
    }
    // QuickTime text has its length and language before it.
    let named = std::fs::read(&source).unwrap();
    let named = track_text(named, b"name", "Caf\u{e9}");
    std::fs::write(files.path("quicktime.mp4"), named).unwrap();
    for options in [&SHAPE[..], &["-vn", "-c:a", "aac"]] {
        let result = files.native(&["quicktime.mp4"], options, "out.mp4");
        assert!(result.status.success(), "{result:?}");
        let listing = files.listing("out.mp4");
        let audio = listing.streams.last().unwrap();
        assert_eq!(audio["tags"]["name"], "Caf\u{e9}", "{options:?}");
    }
}

/// Tags that measure the source's sound are false for the new one.
#[test]
fn copied_video_beside_encoded_audio_drops_what_measures_the_old_sound() {
    let files = Files::new("measured");
    let measures = [
        "iTunSMPB= 00000000 00000840 000001F4 0000000000083340",
        "iTunSMPB-eng=1",
        "BPS=123",
        "BPS-eng=123",
        "DURATION=00:01:12.345",
        "DURATION-eng=00:01:12.345",
        "NUMBER_OF_FRAMES=5",
        "NUMBER_OF_FRAMES-eng=5",
        "NUMBER_OF_BYTES=42",
        "NUMBER_OF_BYTES-eng=42",
        "_STATISTICS_WRITING_APP=Old",
        "_STATISTICS_WRITING_APP-eng=Old",
    ];
    let mut tags = vec!["-movflags", "use_metadata_tags", "-metadata", "title=Film"];
    tags.extend(["-metadata", "mood=Calm"]);
    tags.extend(measures.iter().flat_map(|tag| ["-metadata", *tag]));
    files.make("sound.mp4", "64x48", "48000", ["0", "0"], &tags);
    tags.extend(["-metadata:s:a", "handler_name=Studio"]);
    files.make("studio.mp4", "64x48", "48000", ["0", "0"], &tags);
    for input in ["sound.mp4", "studio.mp4"] {
        let read = files.listing(input);
        let read = read.format["tags"].as_object().unwrap();
        for tag in measures {
            assert!(read.contains_key(tag.split_once('=').unwrap().0), "{tag}");
        }
        let result = files.native(&[input], &SHAPE, "out.mp4");
        assert!(result.status.success(), "{input}: {result:?}");
        assert!(result.stderr.is_empty(), "{input}: {result:?}");
        let written = files.listing("out.mp4");
        let written = written.format["tags"].as_object().unwrap();
        for tag in measures {
            let name = tag.split_once('=').unwrap().0;
            assert!(!written.contains_key(name), "{input}: {name}");
        }
        assert_eq!(written["title"], "Film", "{input}");
        assert_eq!(written["mood"], "Calm", "{input}");
    }
    // As iTunes writes them. What measures the copied video stays.
    let item = |name: &str| {
        let full = |kind, text: &str| boxed(kind, &[&[0; 4], text.as_bytes()].concat());
        let data = boxed(b"data", b"\0\0\0\x01\0\0\0\x00123");
        let mean = full(b"mean", "com.apple.iTunes");
        boxed(b"----", &[mean, full(b"name", name), data].concat())
    };
    let tags = |names: &[&str]| {
        let items: Vec<u8> = names.iter().flat_map(|name| item(name)).collect();
        let handler = boxed(b"hdlr", b"\0\0\0\0\0\0\0\0mdirappl\0\0\0\0\0\0\0\0\0");
        let list = [vec![0; 4], handler, boxed(b"ilst", &items)].concat();
        boxed(b"udta", &boxed(b"meta", &list))
    };
    files.make("plain.mp4", "64x48", "48000", ["0", "0"], &[]);
    let (source, output) = (files.path("plain.mp4"), files.path("late.mp4"));
    let mut args = vec!["-i", &source, "-map", "0:a", "-map", "0:v"];
    args.extend(["-c", "copy", "-strict", "-2", &output]);
    oracle(&args);
    let file = std::fs::read(output).unwrap();
    let file = in_last(file, &[b"moov", b"trak"], &tags(&["iTunSMPB", "BPS-vid"]));
    let file = in_last(file, &[b"moov"], &tags(&["iTunSMPB", "BPS", "MOOD"]));
    std::fs::write(files.path("items.mp4"), file).unwrap();
    let result = files.native(&["items.mp4"], &SHAPE, "out.mp4");
    assert!(result.status.success(), "{result:?}");
    let written = std::fs::read(files.path("out.mp4")).unwrap();
    let count = |name: &[u8]| written.windows(name.len()).filter(|w| *w == name).count();
    let found = [&b"iTunSMPB"[..], b"BPS", b"BPS-vid", b"MOOD"].map(count);
    assert_eq!(found, [0, 1, 1, 1]);
}

#[test]
fn copied_video_beside_encoded_audio_refuses_what_would_differ() {
    let files = Files::new("refusals");
    files.make("plain.mp4", "64x48", "48000", ["0", "0"], &[]);
    // The reader cuts it at 256 bytes.
    let long = format!("handler_name={}", "n".repeat(257));
    let long = ["-metadata:s:a", &long];
    files.make("named.mp4", "64x48", "48000", ["0", "0"], &long);
    files.make(
        "forced.mp4",
        "64x48",
        "48000",
        ["0", "0"],
        &["-disposition:a", "default+visual_impaired"],
    );
    files.make("fast.mp4", "64x48", "96000", ["0", "0"], &[]);
    files.make(
        "fragments.mp4",
        "64x48",
        "48000",
        ["0", "0"],
        &["-movflags", "frag_keyframe+empty_moov"],
    );
    let clash = [
        "-movie_timescale",
        "3000005",
        "-af",
        "atrim=end_sample=30003",
    ];
    files.make("clash.mp4", "64x48", "44100", ["0", "0"], &clash);
    files.cover("cover.mp4", "plain.mp4");
    // An edit that ends the video at half its length.
    let mut bytes = std::fs::read(files.path("plain.mp4")).unwrap();
    let edit = bytes.windows(4).position(|kind| kind == b"elst").unwrap() + 12;
    let length = u32::from_be_bytes(bytes[edit..edit + 4].try_into().unwrap());
    bytes[edit..edit + 4].copy_from_slice(&(length / 2).to_be_bytes());
    std::fs::write(files.path("cut.mp4"), bytes).unwrap();
    // Without an edit list, composition offsets lowered by two frames start
    // the video before time zero.
    let signed = ["-use_editlist", "0", "-movflags", "negative_cts_offsets"];
    files.make("early.mp4", "64x48", "48000", ["0", "0"], &signed);
    let mut bytes = std::fs::read(files.path("early.mp4")).unwrap();
    let table = bytes.windows(4).position(|kind| kind == b"ctts").unwrap() + 4;
    assert_eq!(bytes[table], 1);
    let runs = u32::from_be_bytes(bytes[table + 4..table + 8].try_into().unwrap());
    for run in 0..usize::try_from(runs).unwrap() {
        let at = table + 12 + 8 * run;
        let offset = i32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
        bytes[at..at + 4].copy_from_slice(&(offset - 1024).to_be_bytes());
    }
    std::fs::write(files.path("early.mp4"), bytes).unwrap();
    files.break_track("bad-video.mp4", "plain.mp4", 0);
    files.break_track("bad-audio.mp4", "plain.mp4", 1);

    for (inputs, options, why) in [
        (&["named.mp4"][..], with(&[], &[]), "source metadata"),
        (&["forced.mp4"], with(&[], &[]), "source dispositions"),
        (&["bad-video.mp4"], with(&[], &[]), "cannot be read whole"),
        (&["bad-audio.mp4"], with(&[], &[]), "could not be read"),
        (
            &["plain.mp4", "bad-audio.mp4"],
            with(&["-map", "0:v", "-map", "1:a"], &[]),
            "could not be read",
        ),
        (&["fast.mp4"], with(&[], &[]), "8 to 64 kHz"),
        (
            &["clash.mp4"],
            with(&[], &[]),
            "a movie timescale above 31 bits",
        ),
        (&["fragments.mp4"], with(&[], &[]), "fragmented"),
        (
            &["cover.mp4"],
            with(&["-map", "0:v:1", "-map", "0:a"], &[]),
            "a cover picture",
        ),
        (&["cut.mp4"], with(&[], &[]), "presentation end"),
        (
            &["plain.mp4", "early.mp4"],
            with(&["-map", "0:v", "-map", "1:a"], &[]),
            "before time zero",
        ),
        (
            &["plain.mp4"],
            with(&[], &["-map_metadata", "-1"]),
            "-map_metadata",
        ),
        (
            &["plain.mp4"],
            with(&[], &["-frames:v", "3"]),
            "image and raw-video options",
        ),
        (&["plain.mp4"], with(&[], &["-t", "0.2"]), "trimming"),
        (&["plain.mp4"], with(&[], &["-ss", "0.2"]), "trimming"),
        (
            &["plain.mp4"],
            with(&[], &["-crf", "30"]),
            "video encoder options",
        ),
        (&["plain.mp4"], with(&[], &["-ar", "44100"]), "-ar"),
        (
            &["plain.mp4"],
            with(&[], &["-b:a", "fast"]),
            "audio bit rate",
        ),
    ] {
        files.refused(inputs, &options, why);
    }

    let output = files.path("refused.mp4");
    let before = files.names();
    for options in [&SHAPE[..], &["-c:v", "copy"]] {
        let mut strict = files.command(&["plain.mp4"], options, "refused.mp4");
        let result = strict.env("COREAV_STRICT_SAFE", "1").output().unwrap();
        assert_eq!(result.status.code(), Some(4), "{result:?}");
        assert!(result.stdout.is_empty());
        assert_eq!(std::fs::read(&output).unwrap(), SENTINEL);
        assert_eq!(files.names(), before);
    }

    let source = std::fs::read(files.path("plain.mp4")).unwrap();
    let mapped = with(&["-map", "0:v", "-map", "0:a"], &[]);
    std::fs::write(files.path("twin.mp4"), &source).unwrap();
    for inputs in [&["plain.mp4"][..], &["twin.mp4", "plain.mp4"]] {
        let result = files.native(inputs, &mapped, "plain.mp4");
        assert_eq!(result.status.code(), Some(2), "{result:?}");
        assert_eq!(std::fs::read(files.path("plain.mp4")).unwrap(), source);
    }
}
