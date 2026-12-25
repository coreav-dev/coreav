//! HLS playlists and their MPEG-TS segments against the pinned FFmpeg.
#![cfg(any(target_os = "linux", target_os = "macos"))]
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Files(PathBuf);

impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The stream, times, flags and bytes of a packet.
type Packet = (u64, Value, Value, Value, Value);

impl Files {
    fn new(name: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("ffmpeg-hls-{}-{name}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn make(&self, name: &str, args: &[&str]) -> String {
        let path = self.0.join(name).to_str().unwrap().to_owned();
        let output = Command::new(test_oracle::require().ffmpeg())
            .args(["-nostdin", "-v", "error"])
            .args(args)
            .arg(&path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        path
    }

    /// H.264 with B-frames, a keyframe every 15 frames at most, and audio.
    fn encoded(&self, name: &str, picture: &str, options: &[&str]) -> String {
        let picture = format!("testsrc2=size=96x64:duration=4:{picture}");
        let sources = ["-f", "lavfi", "-i", &picture, "-f", "lavfi", "-i"];
        let sound = ["sine=sample_rate=48000:duration=8", "-fps_mode", "vfr"];
        let video = ["-c:v", "libx264", "-threads:v", "1", "-g", "15"];
        self.make(name, &[&sources[..], &sound, &video, options].concat())
    }

    /// Runs `program` in a new folder with an output `o.m3u8`.
    fn output(&self, program: Command, name: &str, source: &str, options: &[&str]) -> PathBuf {
        let mut program = program;
        let dir = self.0.join(name);
        std::fs::create_dir(&dir).unwrap();
        let output = program.current_dir(&dir).args(["-i", source]).args(options);
        let output = output.arg("o.m3u8").output().unwrap();
        assert!(output.status.success(), "{options:?}: {output:?}");
        dir
    }

    /// The folders with the outputs of the two programs, whose playlists and
    /// file names must be equal.
    fn both(&self, name: &str, source: &str, options: &[&str]) -> [PathBuf; 2] {
        let mut reference = Command::new(test_oracle::require().ffmpeg());
        reference.args(["-nostdin", "-v", "error"]);
        let ours = self.output(coreav(), &format!("{name}-ours"), source, options);
        let theirs = self.output(reference, &format!("{name}-theirs"), source, options);
        assert_eq!(playlist(&ours), playlist(&theirs), "{name} {options:?}");
        assert_eq!(names(&ours), names(&theirs), "{name} {options:?}");
        [ours, theirs]
    }
}

fn coreav() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_coreav"));
    command.arg("ffmpeg").env("COREAV_FALLBACK", "none");
    command.env("COREAV_FFMPEG", test_oracle::require().ffmpeg());
    command.env("COREAV_X264", "/nonexistent/x264");
    command.env_remove("COREAV_STRICT_SAFE");
    command
}

fn playlist(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("o.m3u8")).unwrap()
}

/// The files of `dir`, in the order of their numbers.
fn names(dir: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir).unwrap();
    let name = |entry: std::io::Result<std::fs::DirEntry>| entry.unwrap().file_name();
    let mut names: Vec<_> = entries
        .map(|entry| name(entry).into_string().unwrap())
        .collect();
    names.sort_by_key(|name| (name.len(), name.clone()));
    names
}

/// The packets of each segment.
fn segments(dir: &Path) -> Vec<Vec<Packet>> {
    let segments = names(dir)
        .into_iter()
        .filter(|name| Path::new(name).extension().is_some_and(|end| end == "ts"));
    let read = |name: String| {
        let output = Command::new(test_oracle::require().ffprobe())
            .args(["-v", "error", "-show_data_hash", "sha256", "-show_packets"])
            .args(["-of", "json"])
            .arg(dir.join(name))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let mut value: Value = serde_json::from_slice(&output.stdout).unwrap();
        let packets = value["packets"].as_array_mut().unwrap().iter_mut();
        packets
            .map(|packet| {
                let mut take = |name: &str| packet[name].take();
                let stream = take("stream_index").as_u64().unwrap();
                let (pts, dts) = (take("pts"), take("dts"));
                (stream, pts, dts, take("flags"), take("data_hash"))
            })
            .collect()
    };
    segments.map(read).collect()
}

fn contents(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let read = |name: String| {
        let bytes = std::fs::read(dir.join(&name)).unwrap();
        (name, bytes)
    };
    names(dir).into_iter().map(read).collect()
}

/// Cuts and durations count from the first frame of either stream, and with
/// the first frame's duration; see docs/design/hls-output.md.
#[test]
fn copies_match_the_pinned_ffmpeg() {
    let files = Files::new("copies");
    let plain = files.encoded("plain.mp4", "rate=25", &[]);
    let unedited = files.encoded("unedited.mp4", "rate=25", &["-an", "-use_editlist", "0"]);
    let uneven = "rate=25,setpts='if(lt(N,20),PTS,PTS*1.7)'";
    let uneven = files.encoded("uneven.mp4", uneven, &["-g", "4"]);
    let args = ["-i", &plain, "-itsoffset", "-0.7", "-i", &plain];
    let maps = ["-map", "0:v", "-map", "1:a", "-c", "copy"];
    let early = files.make("early.mp4", &[&args[..], &maps].concat());
    // Without a list of sync samples, every sample counts as one.
    let unlisted = files.encoded("unlisted.mp4", "rate=25", &["-x264-params", "open-gop=1"]);
    let mut bytes = std::fs::read(&unlisted).unwrap();
    let list = bytes.windows(4).position(|kind| kind == b"stss").unwrap();
    bytes[list..list + 4].copy_from_slice(b"free");
    std::fs::write(&unlisted, bytes).unwrap();
    let options: [&[&str]; 5] = [
        &[],
        &["-hls_time", "1", "-hls_list_size", "0"],
        &["-hls_time", "0", "-hls_list_size", "3"],
        &["-f", "hls", "-hls_time", "00:00:01.5", "-start_number", "9"],
        &["-an", "-hls_time", "0.5", "-hls_list_size", "1"],
    ];
    let mut most = 0;
    for (name, source) in [
        ("plain", &plain),
        ("unedited", &unedited),
        ("uneven", &uneven),
        ("early", &early),
        ("unlisted", &unlisted),
    ] {
        for (number, options) in options.iter().enumerate() {
            let options = [&["-c", "copy"], *options].concat();
            let [ours, theirs] = files.both(&format!("{name}{number}"), source, &options);
            let (ours, theirs) = (segments(&ours), segments(&theirs));
            assert!(ours == theirs, "{name} {options:?}");
            most = most.max(ours.len());
        }
    }
    assert!(most > 9, "{most}");
}

#[test]
fn existing_files_are_replaced_together_or_not_at_all() {
    let files = Files::new("replaced");
    let source = files.encoded("source.mp4", "rate=25", &["-movflags", "+faststart"]);
    let options = ["-c", "copy", "-hls_time", "1"];
    let dir = files.output(coreav(), "out", &source, &options);
    let written = contents(&dir);
    for name in written.keys() {
        std::fs::write(dir.join(name), b"old").unwrap();
    }
    std::fs::write(dir.join("o99.ts"), b"old").unwrap();
    let run = |source: &str| -> Output {
        let mut command = coreav();
        command.current_dir(&dir).args(["-n", "-i", source]);
        command.args(options).arg("o.m3u8").output().unwrap()
    };

    // A sample past the end of the file is found after some segments.
    let whole = std::fs::read(&source).unwrap();
    let cut = files.0.join("cut.mp4");
    std::fs::write(&cut, &whole[..whole.len() * 3 / 4]).unwrap();
    let before = contents(&dir);
    let result = run(cut.to_str().unwrap());
    assert!(!result.status.success());
    assert!(contents(&dir) == before, "{result:?}");

    // An input in the place of a segment.
    std::fs::copy(&source, dir.join("o2.ts")).unwrap();
    let before = contents(&dir);
    let result = run("o2.ts");
    assert!(!result.status.success());
    assert!(contents(&dir) == before, "{result:?}");

    // The option -n does not keep them, as with FFmpeg.
    let result = run(&source);
    assert!(result.status.success(), "{result:?}");
    let mut expected = written;
    expected.insert("o99.ts".into(), b"old".into());
    assert!(contents(&dir) == expected);
}

#[test]
fn what_would_differ_is_left_to_the_fallback() {
    let files = Files::new("refused");
    let source = files.encoded("source.mp4", "rate=25", &[]);
    let titled = files.make(
        "titled.mp4",
        &["-i", &source, "-c", "copy", "-metadata", "title=one"],
    );
    let list = files.0.join("list.txt").to_str().unwrap().to_owned();
    std::fs::write(&list, format!("file '{source}'\n")).unwrap();
    let dir = files.0.join("out");
    std::fs::create_dir(&dir).unwrap();
    let copy = |options: &[&'static str]| [&["-c", "copy"], options].concat();
    for (source, options, output) in [
        (
            &source,
            copy(&["-hls_segment_filename", "a%d.ts"]),
            "o.m3u8",
        ),
        (&source, copy(&["-hls_flags", "single_file"]), "o.m3u8"),
        (&source, copy(&["-hls_time", "-1"]), "o.m3u8"),
        (&source, copy(&["-start_number", "-1"]), "o.m3u8"),
        (&source, copy(&["-hls_time", "1"]), "o.ts"),
        (&source, copy(&["-ss", "1"]), "o.m3u8"),
        (&source, copy(&["-t", "1"]), "o.m3u8"),
        (&source, copy(&["-vn"]), "o.m3u8"),
        (&source, copy(&["-movflags", "+faststart"]), "o.m3u8"),
        (&source, copy(&[]), "o%d.m3u8"),
        (&source, copy(&[]), "#o.m3u8"),
        (&source, copy(&[]), "o?.m3u8"),
        (&source, copy(&["-c:a", "aac"]), "o.m3u8"),
        (&titled, copy(&[]), "o.m3u8"),
        (&titled, vec!["-an"], "o.m3u8"),
        (&source, vec!["-an", "-ss", "1"], "o.m3u8"),
        (&source, vec!["-an", "-map_metadata", "-1"], "o.m3u8"),
        (&list, vec!["-an"], "o.m3u8"),
    ] {
        let mut command = coreav();
        command.current_dir(&dir);
        if source.ends_with(".txt") {
            command.args(["-f", "concat", "-safe", "0"]);
        }
        command.args(["-i", source]);
        let result = command.args(&options).arg(output).output().unwrap();
        assert_eq!(result.status.code(), Some(4), "{options:?}: {result:?}");
        assert!(names(&dir).is_empty(), "{options:?}");
    }
    for options in [["-c", "copy"], ["-c:v", "libx264"]] {
        let mut command = coreav();
        command
            .current_dir(&dir)
            .args(["-re", "-i", &source, "-an"]);
        let result = command.args(options).arg("o.m3u8").output().unwrap();
        assert_eq!(result.status.code(), Some(4), "{options:?}: {result:?}");
        assert!(names(&dir).is_empty(), "{options:?}");
    }
}

#[cfg(feature = "native-h264")]
fn shape(dir: &Path) -> String {
    let output = Command::new(test_oracle::require().ffprobe())
        .args(["-v", "error", "-select_streams", "v", "-show_entries"])
        .args(["stream=sample_aspect_ratio", "-of", "csv=p=0"])
        .arg(dir.join("o0.ts"))
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    text.lines().next().unwrap().to_owned()
}

/// FFmpeg gives the packets of the two streams of an encode another order
/// from run to run, so each stream is compared on its own.
#[cfg(feature = "native-h264")]
#[test]
fn encodes_match_the_pinned_ffmpeg() {
    let files = Files::new("encodes");
    let lossless = ["-c:a", "flac", "-strict", "-2", "-ac", "2"];
    let source = files.encoded("source.mp4", "rate=100,setsar=10/11", &lossless);
    let held = ["-level", "3.0", "-profile:v", "baseline"];
    let options: [&[&str]; 3] = [
        &[&held[..], &["-hls_time", "1", "-hls_list_size", "0"]].concat(),
        &["-c:v", "libx264", "-c:a", "aac", "-hls_time", "1"],
        &[
            "-an",
            "-preset",
            "veryfast",
            "-profile:v",
            "main",
            "-level:v",
            "31",
        ],
    ];
    for (number, options) in options.iter().enumerate() {
        let options = [&["-threads", "1"], *options].concat();
        let [ours, theirs] = files.both(&number.to_string(), &source, &options);
        let streams = |dir: &Path, stream: u64| -> Vec<Vec<Packet>> {
            let of = |packets: Vec<Packet>| {
                let packets = packets.into_iter();
                packets.filter(|packet| packet.0 == stream).collect()
            };
            segments(dir).into_iter().map(of).collect()
        };
        let video = streams(&ours, 0);
        assert!(video == streams(&theirs, 0), "{options:?}");
        assert_eq!((video.len(), video.concat().len()), (2, 400));
        let sound = streams(&ours, 1).concat();
        assert!(sound == streams(&theirs, 1).concat(), "{options:?}");
        assert_eq!(sound.is_empty(), options.contains(&"-an"));
        assert_eq!(shape(&ours), "10:11");
    }
    // The profile holds 8-bit 4:2:0 only.
    let dir = files.0.join("refused");
    std::fs::create_dir(&dir).unwrap();
    for options in [["-profile:v", "high10"], ["-level", "7"]] {
        let mut command = coreav();
        command.current_dir(&dir).args(["-i", &source]);
        let result = command.args(options).arg("o.m3u8").output().unwrap();
        assert_eq!(result.status.code(), Some(4), "{options:?}: {result:?}");
        assert!(names(&dir).is_empty(), "{options:?}");
    }
}

/// Only the H.264 stream says how wide a pixel is in HLS. The source says it
/// in the file, in its own stream, or nowhere.
#[cfg(feature = "native-h264")]
#[test]
fn a_stream_states_the_pixel_shape_that_ffmpeg_finds() {
    let files = Files::new("shapes");
    let source =
        |name: &str, shape: &str| files.encoded(name, &format!("rate=25,setsar={shape}"), &["-an"]);
    let patched = |name: &str, shape: &str, pasp: Option<[u32; 2]>, sized: bool| {
        let path = source(name, shape);
        let mut bytes = std::fs::read(&path).unwrap();
        let find = |bytes: &[u8], kind: &[u8]| bytes.windows(4).position(|w| w == kind).unwrap();
        let at = find(&bytes, b"pasp");
        match pasp {
            Some([h, v]) => {
                bytes[at + 4..at + 8].copy_from_slice(&h.to_be_bytes());
                bytes[at + 8..at + 12].copy_from_slice(&v.to_be_bytes());
            }
            None => bytes[at..at + 4].copy_from_slice(b"free"),
        }
        if sized {
            let at = find(&bytes, b"tkhd") + 80;
            bytes[at..at + 4].copy_from_slice(&(96u32 << 16).to_be_bytes());
            bytes[at + 4..at + 8].copy_from_slice(&(64u32 << 16).to_be_bytes());
        }
        std::fs::write(&path, bytes).unwrap();
        path
    };
    let matroska = |name: &str, shape: &str| {
        let source = source(&format!("{name}.mp4"), shape);
        files.make(&format!("{name}.mkv"), &["-i", &source, "-c", "copy"])
    };
    for (name, source, expected, scaled) in [
        // A track header 87.27 pixels wide.
        (
            "header",
            patched("header.mp4", "10/11", None, false),
            "29:32",
            "29:16",
        ),
        (
            "stream",
            patched("stream.mp4", "4/3", None, true),
            "4:3",
            "8:3",
        ),
        (
            "unusable",
            patched("unusable.mp4", "4/3", Some([0, 1]), true),
            "4:3",
            "8:3",
        ),
        ("square", matroska("square", "1"), "1:1", "2:1"),
        ("unknown", matroska("unknown", "0"), "N/A", "N/A"),
    ] {
        let [ours, theirs] = files.both(name, &source, &["-threads", "1"]);
        assert!(segments(&ours) == segments(&theirs), "{name}");
        assert_eq!(shape(&ours), expected, "{name}");
        for (size, expected) in [("48:64", scaled), ("48:32", expected)] {
            let filter = format!("scale={size}");
            let options = ["-c:v", "libx264", "-threads", "1", "-vf", &filter];
            let name = format!("{name}-{}", &size[3..]);
            let [ours, theirs] = files.both(&name, &source, &options);
            assert_eq!(shape(&theirs), expected, "{name}");
            assert_eq!(shape(&ours), expected, "{name}");
        }
    }
}

/// The shell keeps its process ID, which the temporary name has, for `coreav`.
#[cfg(feature = "native-h264")]
#[test]
fn a_file_with_the_temporary_name_of_an_encode_is_kept() {
    let files = Files::new("temporary");
    let source = files.encoded("source.mp4", "rate=25", &["-an"]);
    let dir = files.0.join("out");
    std::fs::create_dir(&dir).unwrap();
    let script = "echo kept > .o.m3u8.coreav-$$-mp4.part; exec \"$0\" ffmpeg -i \"$1\" o.m3u8";
    let mut command = Command::new("sh");
    command.current_dir(&dir).args(["-c", script]);
    command.args([env!("CARGO_BIN_EXE_coreav"), &source]);
    command.env("COREAV_FALLBACK", "none");
    command.env("COREAV_FFMPEG", test_oracle::require().ffmpeg());
    let output = command.output().unwrap();
    assert!(!output.status.success(), "{output:?}");
    let left = contents(&dir);
    assert_eq!(left.len(), 1, "{:?}", left.keys());
    assert!(left.values().all(|bytes| bytes == b"kept\n"), "{output:?}");
}
